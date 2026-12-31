//! A plugin that is gone takes its devices with it.
//!
//! A plugin stopped properly marks its devices offline as it goes. One that
//! was killed, crashed or lost its machine says nothing, and its devices kept
//! reading online for ever: the retained "online" each had published stood,
//! and nothing in core set a device unavailable. So when a plugin goes
//! offline (its goodbye, its Last Will, or its heartbeat running out), core
//! marks the devices it had online as unavailable, and announces each.
//!
//! When the plugin is heard from again without having restarted (core's own
//! link to the broker was away, say), nothing would bring those devices
//! back until each next reported. So the devices marked here are remembered,
//! and one that has not been heard from since is put back online when its
//! plugin is active again. A plugin that did restart says each device's
//! availability itself, which counts as hearing from it and wins.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use hc_state::StateStore;
use hc_types::event::Event;
use tracing::{info, warn};

use crate::EventBus;

/// Devices marked unavailable for a plugin, each with when it was last heard
/// at that moment.
type Marked = HashMap<String, Vec<(String, DateTime<Utc>)>>;

pub fn spawn(pub_bus: EventBus, store: StateStore) {
    let mut rx = pub_bus.subscribe();
    tokio::spawn(async move {
        let mut marked: Marked = HashMap::new();
        loop {
            match rx.recv().await {
                Ok(Event::PluginStatusChanged {
                    plugin_id, status, ..
                }) => match status.as_str() {
                    "offline" => went_offline(&pub_bus, &store, &plugin_id, &mut marked).await,
                    "active" => came_back(&pub_bus, &store, &plugin_id, &mut marked).await,
                    // Stopped on purpose: it said its own goodbyes.
                    "stopped" => {
                        marked.remove(&plugin_id);
                    }
                    _ => {}
                },
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    warn!(missed = n, "The watch for plugins going offline fell behind the event bus and missed {n} events; a plugin that went offline among them keeps its devices shown online until they next report or the plugin restarts");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    });
}

async fn went_offline(bus: &EventBus, store: &StateStore, plugin_id: &str, marked: &mut Marked) {
    let devices = match store.list_devices().await {
        Ok(d) => d,
        Err(e) => {
            warn!(plugin_id, error = %e, "Plugin {plugin_id} went offline, but its devices could not be read to mark them unavailable: {e}. They stay shown online until they next report or the plugin restarts");
            return;
        }
    };
    let mut done = Vec::new();
    // A plugin that is stopped marks its devices offline itself on the way
    // out, so some are often done already by the time this runs.
    let its: Vec<_> = devices
        .into_iter()
        .filter(|d| d.plugin_id == plugin_id)
        .collect();
    let all = its.len();
    for d in its.into_iter().filter(|d| d.available) {
        // Only this is changed, on the record as it stands now: a report
        // arriving meanwhile is not written over.
        match store
            .update_device(&d.device_id, |d| d.available = false)
            .await
        {
            Ok(Some(_)) => {}
            Ok(None) => continue,
            Err(e) => {
                warn!(plugin_id, device_id = %d.device_id, error = %e, "Plugin {plugin_id} went offline, but {} could not be saved as unavailable: {e}. It stays shown online until it next reports", d.device_id);
                continue;
            }
        }
        let _ = bus.publish(Event::DeviceAvailabilityChanged {
            timestamp: Utc::now(),
            device_id: d.device_id.clone(),
            device_name: Some(d.effective_name().to_string()),
            available: false,
        });
        done.push((d.device_id, d.last_seen));
    }
    if !done.is_empty() {
        info!(plugin_id, devices = done.len(), of = all, "Plugin {plugin_id} went offline before it had marked every device of its own offline; marked the {} of its {all} still shown online as unavailable. They come back when the plugin does", done.len());
        marked.insert(plugin_id.to_string(), done);
    }
}

async fn came_back(bus: &EventBus, store: &StateStore, plugin_id: &str, marked: &mut Marked) {
    let Some(devices) = marked.remove(plugin_id) else {
        return;
    };
    let mut back = 0usize;
    for (device_id, heard) in devices {
        // Heard from since, or already back: what was said then stands.
        let was = match store.get_device(&device_id).await {
            Ok(Some(d)) => d,
            Ok(None) => continue,
            Err(e) => {
                warn!(plugin_id, device_id, error = %e, "Plugin {plugin_id} is back, but {device_id} could not be read to mark it available again: {e}. It shows unavailable until it next reports");
                continue;
            }
        };
        if was.available || was.last_seen != heard {
            continue;
        }
        let d = match store
            .update_device(&device_id, move |d| {
                if d.last_seen == heard {
                    d.available = true;
                }
            })
            .await
        {
            Ok(Some(d)) if d.available => d,
            Ok(_) => continue,
            Err(e) => {
                warn!(plugin_id, device_id, error = %e, "Plugin {plugin_id} is back, but {device_id} could not be saved as available again: {e}. It shows unavailable until it next reports");
                continue;
            }
        };
        let _ = bus.publish(Event::DeviceAvailabilityChanged {
            timestamp: Utc::now(),
            device_id: device_id.clone(),
            device_name: Some(d.effective_name().to_string()),
            available: true,
        });
        back += 1;
    }
    if back > 0 {
        info!(plugin_id, devices = back, "Plugin {plugin_id} is back; its {back} devices that were marked unavailable and have not been heard from since are shown available again. Each one's own next report says otherwise if it is not");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hc_types::device::DeviceState;

    async fn store() -> (tempfile::TempDir, StateStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            dir.path().join("s.redb").to_str().unwrap(),
            dir.path().join("h.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        for (id, plugin, available) in [
            ("hue.a", "plugin.hue", true),
            ("hue.b", "plugin.hue", false),
            ("wled.x", "plugin.wled", true),
        ] {
            let mut d = DeviceState::new(id, id, plugin);
            d.available = available;
            store.upsert_device(&d).await.unwrap();
        }
        (dir, store)
    }

    async fn available(store: &StateStore, id: &str) -> bool {
        store.get_device(id).await.unwrap().unwrap().available
    }

    /// A plugin killed outright leaves no device online; back without a
    /// restart, the ones it took down return, and only those.
    #[tokio::test]
    async fn a_plugin_that_goes_takes_its_online_devices_and_brings_them_back() {
        let (_dir, store) = store().await;
        let bus = EventBus::new(16);
        let mut rx = bus.subscribe();
        let mut marked = Marked::new();

        went_offline(&bus, &store, "plugin.hue", &mut marked).await;
        assert!(!available(&store, "hue.a").await);
        assert!(available(&store, "wled.x").await, "another plugin's device");
        assert!(matches!(
            rx.try_recv(),
            Ok(Event::DeviceAvailabilityChanged { device_id, available: false, .. }) if device_id == "hue.a"
        ));
        assert!(rx.try_recv().is_err(), "one already offline is not news");

        came_back(&bus, &store, "plugin.hue", &mut marked).await;
        assert!(available(&store, "hue.a").await);
        assert!(!available(&store, "hue.b").await, "it was offline before");
    }

    /// A plugin that restarted says each device's availability itself; what
    /// it said stands.
    #[tokio::test]
    async fn a_device_heard_from_since_is_left_as_it_was_said() {
        let (_dir, store) = store().await;
        let bus = EventBus::new(16);
        let mut marked = Marked::new();
        went_offline(&bus, &store, "plugin.hue", &mut marked).await;
        // The restarted plugin reports the lamp offline: heard just now.
        let mut d = store.get_device("hue.a").await.unwrap().unwrap();
        d.last_seen = Utc::now() + chrono::Duration::seconds(1);
        store.upsert_device(&d).await.unwrap();
        came_back(&bus, &store, "plugin.hue", &mut marked).await;
        assert!(!available(&store, "hue.a").await);
    }
}
