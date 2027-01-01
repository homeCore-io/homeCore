//! A stopped plugin says so before it goes.
//!
//! SIGTERM is how homeCore and a plugin runtime stop a plugin. Rust's default
//! ends the process on the spot, so every device kept reading online with its
//! last state until something noticed. The run loop now answers SIGTERM and
//! Ctrl-C by running the plugin's stop handler, if it set one with
//! [`ManagementHandle::with_stop_handler`](crate::ManagementHandle::with_stop_handler),
//! marking every registered device offline, reporting the plugin offline, and
//! disconnecting. Then the process exits, since most plugins run the SDK loop
//! on a task of its own and have nothing else that would end them.

use crate::DeviceTracker;
use rumqttc::{AsyncClient, QoS};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// What a stop handler returns.
pub type StopFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Set with [`ManagementHandle::with_stop_handler`](crate::ManagementHandle::with_stop_handler).
pub type StopHandler = Arc<dyn Fn() -> StopFuture + Send + Sync>;

/// How long the plugin's own handler may take. homeCore kills a plugin 2
/// seconds after asking it to stop, and the goodbye still has to go out.
pub(crate) const HANDLER_LIMIT: Duration = Duration::from_millis(1000);

/// From the signal to exiting, whatever happens: inside homeCore's 2 seconds.
pub(crate) const DEADLINE: Duration = Duration::from_millis(1800);

/// SIGTERM or Ctrl-C.
pub(crate) async fn signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
                return;
            }
            Err(e) => warn!(
                error = %e,
                "This plugin cannot watch for SIGTERM ({e}), so only Ctrl-C stops it cleanly. When homeCore stops it with SIGTERM it ends at once, without marking its devices offline first"
            ),
        }
    }
    if tokio::signal::ctrl_c().await.is_err() {
        // Nothing to watch: never stop from here.
        std::future::pending::<()>().await;
    }
}

/// The plugin's handler, then every device offline, the plugin offline, and a
/// disconnect. Everything goes through the client's queue, in that order, so
/// the run loop sends it all before the DISCONNECT.
pub(crate) async fn goodbye(
    client: AsyncClient,
    plugin_id: String,
    devices: DeviceTracker,
    handler: Option<StopHandler>,
) {
    // No heartbeat from here on: one sent after the goodbye would tell
    // homeCore the plugin is running again.
    let watch = Arc::clone(&devices.lock().unwrap().watch);
    watch.stop(&plugin_id).await;
    // First, the last heartbeat, saying this copy is stopping: homeCore
    // forgets the copy at once, and with another copy of the plugin still
    // running takes what follows (its devices offline, the plugin offline)
    // as this copy's goodbye, not the plugin's. Never waited for: the stop
    // has its own limits.
    match watch.stopping_beat() {
        Some(Ok((topic, bytes))) => {
            if let Err(e) = client.try_publish(&topic, QoS::AtMostOnce, false, bytes) {
                warn!(
                    plugin_id = %plugin_id,
                    error = %e,
                    "Plugin {plugin_id} could not send its last heartbeat, the one that says it is stopping: {e}. Its queue of messages for the broker is full or its connection is no longer running. It stops anyway; homeCore takes the offline that follows as the whole plugin stopping"
                );
            }
        }
        Some(Err(e)) => warn!(
            plugin_id = %plugin_id,
            error = %e,
            "Plugin {plugin_id} could not write its last heartbeat, the one that says it is stopping, as JSON: {e}. It stops anyway; homeCore takes the offline that follows as the whole plugin stopping"
        ),
        // No heartbeats from this plugin, so none to end them.
        None => {}
    }
    if let Some(handler) = handler {
        if tokio::time::timeout(HANDLER_LIMIT, handler())
            .await
            .is_err()
        {
            warn!(
                plugin_id = %plugin_id,
                "Plugin {plugin_id}'s own stop handler ran past its 1 s limit; marking its devices offline and stopping without waiting for it, as homeCore kills a plugin 2 s after asking it to stop"
            );
        }
    }
    let mut ids: Vec<String> = devices.lock().unwrap().snapshot().into_iter().collect();
    ids.sort();
    for id in &ids {
        let topic = match crate::device_topic(id, "availability") {
            Ok(topic) => topic,
            Err(e) => {
                warn!(
                    plugin_id = %plugin_id,
                    device_id = %id,
                    error = %e,
                    "Plugin {plugin_id} could not mark device {id} offline while stopping: the id has no device topic ({e}). It keeps its last availability in homeCore until the plugin reports it again"
                );
                continue;
            }
        };
        if let Err(e) = client
            .publish(&topic, QoS::AtLeastOnce, true, "offline".as_bytes())
            .await
        {
            warn!(
                plugin_id = %plugin_id,
                device_id = %id,
                error = %e,
                "Plugin {plugin_id} could not mark device {id} offline while stopping: {e}. Its connection to homeCore's broker is usually no longer running; the device keeps its last availability in homeCore until the plugin reports it again"
            );
        }
    }
    if let Err(e) = client
        .publish(
            format!("homecore/plugins/{plugin_id}/status"),
            QoS::AtLeastOnce,
            true,
            "offline".as_bytes(),
        )
        .await
    {
        warn!(
            plugin_id = %plugin_id,
            error = %e,
            "Plugin {plugin_id} could not report itself offline while stopping: {e}. homeCore notices it stopped when its heartbeats stop arriving"
        );
    }
    info!(
        plugin_id = %plugin_id,
        devices = ids.len(),
        "Plugin {plugin_id} stopping as asked: its {} devices and the plugin itself are marked offline in homeCore before it disconnects",
        ids.len()
    );
    if let Err(e) = client.disconnect().await {
        warn!(
            plugin_id = %plugin_id,
            error = %e,
            "Plugin {plugin_id} could not disconnect from homeCore's broker cleanly while stopping: {e}. It stops anyway; the broker drops the connection when the process ends"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DeviceTrackerInner;
    use rumqttc::Request;
    use std::sync::Mutex;

    fn tracker(ids: &[&str]) -> DeviceTracker {
        let mut inner = DeviceTrackerInner::default();
        for id in ids {
            inner.set.insert((*id).to_string());
        }
        Arc::new(Mutex::new(inner))
    }

    fn said(rx: &flume::Receiver<Request>) -> Vec<String> {
        rx.drain()
            .map(|r| match r {
                Request::Publish(p) => format!(
                    "{} {} retained={}",
                    p.topic,
                    String::from_utf8_lossy(&p.payload),
                    p.retain
                ),
                Request::Disconnect(_) => "DISCONNECT".to_string(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn the_handler_runs_then_every_device_and_the_plugin_go_offline() {
        let (tx, rx) = flume::unbounded();
        let client = AsyncClient::from_senders(tx);
        let ran = Arc::new(Mutex::new(false));
        let ran2 = Arc::clone(&ran);
        let c2 = client.clone();
        let handler: StopHandler = Arc::new(move || {
            let ran = Arc::clone(&ran2);
            let c = c2.clone();
            Box::pin(async move {
                // What a plugin leaves safe goes out before the goodbye.
                let _ = c
                    .publish(
                        "homecore/devices/heat/a/cmd",
                        QoS::AtLeastOnce,
                        false,
                        "off",
                    )
                    .await;
                *ran.lock().unwrap() = true;
            })
        });

        goodbye(
            client,
            "plugin.test".into(),
            tracker(&["light.b", "light.a"]),
            Some(handler),
        )
        .await;

        assert!(*ran.lock().unwrap());
        assert_eq!(
            said(&rx),
            vec![
                "homecore/devices/heat/a/cmd off retained=false",
                "homecore/devices/light/a/availability offline retained=true",
                "homecore/devices/light/b/availability offline retained=true",
                "homecore/plugins/plugin.test/status offline retained=true",
                "DISCONNECT",
            ]
        );
    }

    #[tokio::test]
    async fn a_handler_that_hangs_does_not_stop_the_goodbye() {
        let (tx, rx) = flume::unbounded();
        let client = AsyncClient::from_senders(tx);
        let handler: StopHandler = Arc::new(|| Box::pin(std::future::pending()));

        goodbye(
            client,
            "plugin.test".into(),
            tracker(&["light.a"]),
            Some(handler),
        )
        .await;

        let said = said(&rx);
        assert_eq!(said.len(), 3, "{said:?}");
        assert_eq!(said.last().map(String::as_str), Some("DISCONNECT"));
    }
}
