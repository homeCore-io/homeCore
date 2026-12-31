//! hc-runtime-host — hosts homeCore plugins written in languages other than Rust.
//!
//! The operator runs this in a container; homeCore never manages it. The admin
//! adds the runtime in homeCore, which shows a connection key once; the
//! operator pastes it into this runtime's page (port 8790) or sets
//! `HC_RUNTIME_KEY`. With a key, the host checks in with homeCore, logs in to
//! the broker as an ordinary plugin, and converges on what homeCore says should
//! run here.
//!
//! One binary serves every language. What differs per language (how to create
//! an environment, install an artifact and launch it) is described in
//! `adapter.toml`, baked into the image, so a Node or .NET runtime is a new base
//! image rather than a new program. See `docs/pluginRuntimesPlan.md`.

mod adapter;
mod broker;
mod check;
mod core_client;
mod install;
mod key_store;
mod logs;
mod page;
mod plugin;
mod reconcile;
#[cfg(test)]
mod source_plugins;
mod supervisor;

use anyhow::{Context, Result};
use hc_api_types::plugin_runtimes::{ConnectionKey, HelloRequest, RuntimeCapabilities};
use page::{Phase, PluginRow, Shared};
use std::path::PathBuf;
use std::sync::Arc;

/// Read an environment variable, or fall back.
fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// A plugin that keeps dying reaches the operator's screen, not just the
/// container logs.
///
/// Keyed per plugin so two flapping plugins do not overwrite each other's
/// notice, and cleared on recovery because a notice is state.
fn report_crash_loop(notices: &plugin_sdk_rs::PluginNotices, plugin_id: &str, looping: bool) {
    use plugin_sdk_rs::types::PluginNotice;
    let code = format!("crash_loop.{plugin_id}");
    if looping {
        let message = crash_message(plugin_id);
        let remedy = crash_remedy(&message);
        notices.raise(PluginNotice::error(code, message).with_remedy(remedy));
    } else {
        notices.clear(&code);
    }
}

/// Say on the runtime's record in homeCore that a plugin was not started
/// because it is to run contained and cannot be here (`why`), or take that
/// away (`None`).
fn report_cannot_contain(
    notices: &plugin_sdk_rs::PluginNotices,
    plugin_id: &str,
    why: Option<&str>,
) {
    use plugin_sdk_rs::types::PluginNotice;
    let code = format!("cannot_contain.{plugin_id}");
    match why {
        Some(why) => notices.raise(
            PluginNotice::error(
                code,
                format!(
                    "{plugin_id} was not started. It is set to run contained (kept to its \
                     own folder), and that could not be done on this runtime: {why}."
                ),
            )
            .with_remedy(
                "An admin can run it without containment from the plugin's page in homeCore. \
                 It could then read everything this runtime can, including the runtime's key. \
                 Or run this runtime on Linux 5.13 or later, with a container setup that \
                 allows Landlock.",
            ),
        ),
        None => notices.clear(&code),
    }
}

/// "keeps exiting", with what it last printed: usually the reason.
fn crash_message(plugin_id: &str) -> String {
    let last: Vec<String> = logs::book()
        .tail(plugin_id, 3)
        .into_iter()
        .map(|l| l.text)
        .collect();
    if last.is_empty() {
        return format!(
            "{plugin_id} keeps exiting and is being restarted. It printed nothing first."
        );
    }
    let mut said = last.join(" / ");
    if said.chars().count() > 300 {
        said = said.chars().take(300).collect::<String>() + "…";
    }
    format!("{plugin_id} keeps exiting and is being restarted. Last output: {said}")
}

/// What to do about a plugin that keeps exiting. One that was refused
/// something says so in its last output, and for a plugin kept to its own
/// folder that is most often the containment at work: a file outside its
/// folder, or a port it did not ask for.
fn crash_remedy(message: &str) -> String {
    const REFUSED: [&str; 5] = [
        "Permission denied",
        "PermissionError",
        "EACCES",
        "Operation not permitted",
        "EPERM",
    ];
    let logs = "Its full output is on the runtime's page, under Logs.";
    if REFUSED.iter().any(|r| message.contains(r)) {
        format!(
            "It was refused something. A plugin kept to its own folder cannot read files \
             outside it or open a port its package did not ask for, any free port included; if \
             this is one, its author has to change that, or you can run it without containment \
             on its page in homeCore. {logs}"
        )
    } else {
        format!("Check its settings. {logs}")
    }
}

/// Best-effort hostname, for the admin's list in homeCore.
fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string("/proc/sys/kernel/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "unknown".into())
}

/// What this image can host: its adapter's kind and platform, unless the image
/// sets `HC_RUNTIME_KIND` / `HC_RUNTIME_ABI`, which must then agree with it.
///
/// Baked in at build time rather than discovered, because the key names what
/// the runtime was added for: a runtime that guessed its own platform wrong
/// would be handed builds that cannot run.
fn capabilities(adapter: &adapter::Adapter) -> RuntimeCapabilities {
    RuntimeCapabilities {
        kind: env_or("HC_RUNTIME_KIND", &adapter.kind),
        abi: platform_abi(&env_or("HC_RUNTIME_ABI", &adapter.abi)),
        arch: env_or("HC_RUNTIME_ARCH", std::env::consts::ARCH),
    }
}

/// The platform part of `HC_RUNTIME_ABI`.
///
/// Images before host 0.2.3 set `cp312-manylinux_2_28`, and a container
/// updated in place (Portainer, Unraid, Watchtower) keeps the old image's
/// environment, which then overrides the new image's. The Python part means
/// nothing now that each plugin brings its own, so it is dropped with a
/// warning instead of refusing to start.
fn platform_abi(raw: &str) -> String {
    let platform = hc_api_types::plugin_runtimes::platform_of(raw);
    if platform != raw {
        tracing::warn!(
            set = raw,
            using = platform,
            "HC_RUNTIME_ABI still names an interpreter, left over from an older image; \
             using the platform alone. Remove HC_RUNTIME_ABI from the container's settings"
        );
    }
    platform.to_string()
}

#[tokio::main]
async fn main() -> Result<()> {
    // Listen for a stop from now on, so none is missed between waits.
    let _ = stopping();
    tracing_subscriber::fmt()
        // Also kept for the runtime's page; plain text reads there and in a
        // container log alike.
        .with_writer(logs::Tee)
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "hc_runtime_host=info".into()),
        )
        .init();

    let data_dir = PathBuf::from(env_or("HC_RUNTIME_DATA", "/var/lib/hc-runtime"));
    // Everything language-specific, and the only reason this binary can host
    // any language without knowing anything about it. Loaded first: an image
    // shipped without an adapter cannot host anything, and finding that out at
    // startup beats finding out the first time something is placed here.
    let adapter_path = PathBuf::from(env_or("HC_RUNTIME_ADAPTER", "/etc/hc-runtime/adapter.toml"));
    let adapter = adapter::Adapter::load(&adapter_path)?;
    let caps = capabilities(&adapter);
    if adapter.kind != caps.kind || adapter.abi != caps.abi {
        anyhow::bail!(
            "this image says it hosts {} {} but its adapter is {} {}",
            caps.kind,
            caps.abi,
            adapter.kind,
            adapter.abi
        );
    }

    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .context("building HTTP client")?;

    let from_env = key_store::from_env();
    let key_from_env = matches!(from_env, Ok(Some(_)));
    let (problem, first_key) = match from_env {
        Ok(Some(k)) => (None, Some(k)),
        Ok(None) => match key_store::load(&data_dir) {
            Ok(k) => (None, k),
            Err(e) => (Some(format!("{e:#}")), None),
        },
        Err(e) => (Some(format!("{e:#}")), None),
    };

    let port: u16 = env_or("HC_RUNTIME_PAGE_PORT", "8790")
        .parse()
        .unwrap_or(8790);

    let (new_key_tx, mut new_key_rx) = tokio::sync::watch::channel::<Option<ConnectionKey>>(None);
    let shared = Arc::new(Shared {
        status: Default::default(),
        current: Default::default(),
        new_key: new_key_tx,
        looping: Default::default(),
        data_dir: data_dir.clone(),
        hello: HelloRequest {
            capabilities: caps.clone(),
            host_version: env!("CARGO_PKG_VERSION").to_string(),
            hostname: hostname(),
            network_mode: env_or("HC_RUNTIME_NETWORK_MODE", "unknown"),
            page_port: (port != 0).then_some(port),
            page_url: std::env::var("HC_RUNTIME_PAGE_URL")
                .ok()
                .map(|u| u.trim().trim_end_matches('/').to_string())
                .filter(|u| !u.is_empty()),
        },
        broker_pin: std::env::var("HC_RUNTIME_BROKER_HOST")
            .ok()
            .filter(|v| !v.trim().is_empty()),
        http: http.clone(),
    });
    shared.set(|s| {
        s.kind = caps.kind.clone();
        s.abi = caps.abi.clone();
        s.arch = caps.arch.clone();
        s.key_from_env = key_from_env;
        s.message = problem;
    });

    if port != 0 {
        tokio::spawn(page::serve(shared.clone(), port));
    }

    // Wait for a key: one saved or set already, or the first pasted on the page.
    let key = match first_key {
        Some(k) => k,
        None => {
            tracing::info!(%port, "no key yet; paste one on this runtime's page");
            loop {
                tokio::select! {
                    changed = new_key_rx.changed() => {
                        if changed.is_err() { return Ok(()); }
                        if let Some(k) = new_key_rx.borrow_and_update().clone() { break k; }
                    }
                    _ = terminate() => return Ok(()),
                }
            }
        }
    };

    let outcome = run(shared.clone(), adapter, key, &mut new_key_rx).await;
    match outcome {
        Ok(Ended::Stopped) => Ok(()),
        // A new key from the page. The SDK connection and every hosted plugin
        // belong to the old one; starting this program again is the one way to
        // be sure none of it lingers. Same PID, so tini and the container never
        // notice.
        Ok(Ended::NewKey) => restart_self(),
        Err(e) => Err(e),
    }
}

enum Ended {
    Stopped,
    NewKey,
}

/// Connect with `key` and converge, until stopped or handed a new key.
///
/// A problem connecting is shown on the page and retried; it never ends the
/// container, because the fix (open the broker, reset the login, fix a
/// firewall) happens somewhere else and the runtime should notice by itself.
async fn run(
    shared: Arc<Shared>,
    adapter: adapter::Adapter,
    key: ConnectionKey,
    new_key: &mut tokio::sync::watch::Receiver<Option<ConnectionKey>>,
) -> Result<Ended> {
    if let Ok(mut c) = shared.current.lock() {
        *c = Some(key.clone());
    }
    let broker_host = page::broker_host(&key, &shared.broker_pin);
    shared.set(|s| {
        s.state = Phase::Connecting;
        s.url = Some(key.url.clone());
        s.broker = Some(format!("{broker_host} : {}", key.broker_port));
        s.username = Some(key.username.clone());
    });
    tracing::info!(url = %key.url, runtime_id = %key.runtime_id, "connecting");

    // Check in and log in to the broker, retrying with the reason on the page.
    // The broker login is in the loop too: the check above can pass and the
    // login still fail a moment later (homeCore restarting), and that ended
    // the container.
    let check_in = Arc::new(tokio::sync::Notify::new());
    // Restarts homeCore asks for (`restart_plugin`), carried out by the reconciler.
    let restarts = reconcile::RestartRequests::default();
    let mut wait = std::time::Duration::from_secs(5);
    let (name, notices) = loop {
        let attempt = async {
            let name = page::test_key(&shared, &key).await?;
            let notices = plugin::connect_and_register(
                &key,
                &broker_host,
                &shared.hello.capabilities,
                env!("CARGO_PKG_VERSION"),
                check_in.clone(),
                restarts.clone(),
            )
            .await?;
            anyhow::Ok((name, notices))
        };
        match attempt.await {
            Ok(done) => break done,
            Err(e) => {
                let msg = format!("{e:#}");
                tracing::warn!(error = %msg, "not connected yet; trying again");
                shared.set(|s| {
                    s.state = Phase::Problem;
                    s.message = Some(msg);
                });
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = new_key.changed() => return Ok(Ended::NewKey),
            _ = terminate() => return Ok(Ended::Stopped),
        }
        wait = (wait * 2).min(std::time::Duration::from_secs(60));
    };

    tracing::info!(plugin_id = %key.username, %name, "connected to homeCore");
    shared.set(|s| {
        s.state = Phase::Connected;
        s.message = None;
        s.name = Some(name);
        s.last_heard = Some(chrono::Utc::now());
    });

    let client =
        core_client::CoreClient::new(shared.http.clone(), &key.url, &key.runtime_id, &key.secret);
    let crash_notices = notices.clone();
    let crash_shared = shared.clone();
    // How each hosted plugin is contained, told to homeCore when it changes
    // and at every poll besides: homeCore keeps it in memory, so one that
    // restarted is told again.
    let contain_states = std::sync::Arc::new(reconcile::ContainStates::default());
    let mut reconciler = reconcile::Reconciler::new(
        shared.data_dir.clone(),
        adapter,
        client,
        move |plugin_id, looping| {
            report_crash_loop(&crash_notices, plugin_id, looping);
            if let Ok(mut set) = crash_shared.looping.lock() {
                if looping {
                    set.insert(plugin_id.to_string());
                } else {
                    set.remove(plugin_id);
                }
            }
        },
    )
    // Core writes each hosted plugin's broker address from its own point of
    // view; make it the one this container can dial.
    .with_broker(broker::BrokerHost::new(&key.url, shared.broker_pin.clone()))
    .with_restarts(restarts.clone())
    .with_contain_reporter({
        let notices = notices.clone();
        move |plugin_id, why| report_cannot_contain(&notices, plugin_id, why)
    })
    .with_contain_states(contain_states.clone());
    let checkin =
        core_client::CoreClient::new(shared.http.clone(), &key.url, &key.runtime_id, &key.secret);

    let interval = std::time::Duration::from_secs(
        env_or("HC_RUNTIME_POLL_SECS", "30")
            .parse()
            .unwrap_or(30)
            .max(5),
    );

    // Telling homeCore how the plugins here are contained: when it changes,
    // and at every poll. A failure is logged there and tried again.
    tokio::spawn({
        let states = contain_states.clone();
        let teller = core_client::CoreClient::new(
            shared.http.clone(),
            &key.url,
            &key.runtime_id,
            &key.secret,
        );
        async move {
            loop {
                tokio::select! {
                    _ = states.changed() => {}
                    _ = tokio::time::sleep(interval) => {}
                }
                teller.containment(&states.all()).await;
            }
        }
    });

    // Converge, forever. Core holds the desired state and this is the loop that
    // catches up with it, including everything that happened while the
    // container was down, which is the same case as everything else.
    let mut announced_empty = false;
    loop {
        match checkin.hello(&shared.hello).await {
            Ok(answer) => shared.set(|s| {
                s.state = Phase::Connected;
                s.message = None;
                s.last_heard = Some(chrono::Utc::now());
                s.outdated = answer
                    .min_host_version
                    .filter(|min| page::older(env!("CARGO_PKG_VERSION"), min))
                    .map(|min| {
                        format!(
                            "This runtime is version {}, and homeCore expects {min} or later. \
                             Pull the newer image and restart the container.",
                            env!("CARGO_PKG_VERSION")
                        )
                    });
            }),
            // The key was reset or the runtime removed. Its plugins' own logins
            // may be gone too, and nothing here should keep running for a
            // homeCore that has let go of it. Stop them and start again, which
            // also drops this runtime's broker connection; the fresh start
            // shows why on the page and waits for a new key.
            Err(e) if e.downcast_ref::<core_client::KeyRefused>().is_some() => {
                tracing::warn!(error = %e, "homeCore refused this runtime's key; stopping hosted plugins");
                reconciler.stop_all().await;
                return Ok(Ended::NewKey);
            }
            Err(e) => shared.set(|s| {
                s.state = Phase::Problem;
                s.message = Some(format!("{e:#}"));
            }),
        }
        match reconciler.pass().await {
            Ok(pass) => {
                if pass.changed_anything() {
                    tracing::info!(
                        started = ?pass.started, restarted = ?pass.restarted,
                        stopped = ?pass.stopped, "reconciled"
                    );
                }
                for (plugin_id, error) in &pass.failed {
                    tracing::warn!(%plugin_id, %error, "still not provisioned");
                }
                // An empty runtime and a broken one look identical in the plugin
                // list unless one of them says which it is.
                let empty = reconciler.hosted() == 0;
                if empty && !announced_empty {
                    plugin::announce_empty(&notices, &shared.hello.capabilities.kind);
                } else if !empty && announced_empty {
                    plugin::clear_empty(&notices);
                }
                announced_empty = empty;
            }
            // Everything keeps running. Stopping plugins because the list could
            // not be fetched would turn a core restart into an outage in every
            // runtime at once.
            Err(e) => tracing::warn!(
                error = %format!("{e:#}"),
                "could not reach homeCore for the desired state; keeping what is running"
            ),
        }
        let looping = shared.looping.lock().map(|l| l.clone()).unwrap_or_default();
        let rows: Vec<PluginRow> = reconciler
            .hosted_list()
            .into_iter()
            .map(|h| PluginRow {
                looping: looping.contains(&h.plugin_id),
                plugin_id: h.plugin_id,
                version: h.version,
                since: h.since,
            })
            .collect();
        shared.set(|s| s.plugins = rows);

        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            // homeCore changed what this runtime should run and said so.
            _ = check_in.notified() => tracing::info!("homeCore asked for a check-in"),
            _ = new_key.changed() => {
                tracing::info!("a new key was saved; stopping hosted plugins to reconnect with it");
                reconciler.stop_all().await;
                return Ok(Ended::NewKey);
            }
            // A container stop is a SIGTERM, and the hosted plugins are this
            // process's children. Left to the container runtime they are killed
            // a moment later, mid-publish, with core still holding whatever
            // they last said.
            _ = terminate() => {
                tracing::info!("shutting down; stopping hosted plugins");
                reconciler.stop_all().await;
                return Ok(Ended::Stopped);
            }
        }
    }
}

/// Start this program again in place, with the same arguments.
fn restart_self() -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let exe = std::env::current_exe().context("finding this program to restart it")?;
        let err = std::process::Command::new(exe)
            .args(std::env::args_os().skip(1))
            .exec();
        Err(err).context("restarting with the new key")
    }
    #[cfg(not(unix))]
    {
        anyhow::bail!("a new key was saved; restart the runtime to use it")
    }
}

/// Resolve when the operator, or the container runtime, asks this to stop.
///
/// The signals are listened for from the first call to the end of the
/// process, not only while something awaits this: tokio drops a signal no
/// listener holds, and this used to listen afresh on each wait. A SIGTERM
/// that arrived during a check-in or a reconcile pass, between two waits,
/// was lost, and the container was killed at the end of its stop timeout,
/// hosted plugins and all, instead of stopping them.
async fn terminate() {
    let _ = stopping().wait_for(|s| *s).await;
}

/// The process's one stop listener, started on first use; `main` starts it
/// first thing.
fn stopping() -> tokio::sync::watch::Receiver<bool> {
    static STOP: std::sync::OnceLock<tokio::sync::watch::Receiver<bool>> =
        std::sync::OnceLock::new();
    STOP.get_or_init(listen_for_stop).clone()
}

/// A receiver that turns true at the first SIGTERM or SIGINT from now on.
/// The signals are registered before this returns, so none is missed.
fn listen_for_stop() -> tokio::sync::watch::Receiver<bool> {
    let (tx, rx) = tokio::sync::watch::channel(false);
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) {
            (Ok(mut term), Ok(mut int)) => {
                tokio::spawn(async move {
                    tokio::select! {
                        _ = term.recv() => {}
                        _ = int.recv() => {}
                    }
                    let _ = tx.send(true);
                    // Kept, so a receiver waiting still sees true.
                    std::future::pending::<()>().await;
                });
            }
            // Nothing to do about it, and it must not take the host down.
            (Err(e), _) | (_, Err(e)) => {
                tracing::warn!(error = %e, "could not listen for SIGTERM");
                tokio::spawn(async move {
                    let _keep = tx;
                    std::future::pending::<()>().await;
                });
            }
        }
    }
    #[cfg(not(unix))]
    {
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            let _ = tx.send(true);
            std::future::pending::<()>().await;
        });
    }
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plugin_that_was_refused_something_is_told_what_containment_refuses() {
        let refused = crash_remedy(
            "plugin.x keeps exiting and is being restarted. Last output: sock.bind(a) / \
             PermissionError: [Errno 13] Permission denied",
        );
        assert!(
            refused.contains("a port its package did not ask for, any free port included"),
            "{refused}"
        );
        assert!(refused.contains("run it without containment"), "{refused}");
        let other = crash_remedy(
            "plugin.x keeps exiting and is being restarted. Last output: KeyError: 'host'",
        );
        assert_eq!(
            other,
            "Check its settings. Its full output is on the runtime's page, under Logs."
        );
    }

    #[test]
    fn an_abi_left_over_from_an_older_image_becomes_its_platform() {
        assert_eq!(platform_abi("cp312-manylinux_2_28"), "manylinux_2_28");
        assert_eq!(platform_abi("manylinux_2_28"), "manylinux_2_28");
    }
    /// A SIGTERM that arrives while nothing is waiting for it (during a
    /// check-in or a reconcile pass) is still seen by the next wait.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stop_between_waits_is_not_lost() {
        let mut stop = listen_for_stop();
        nix::sys::signal::kill(nix::unistd::Pid::this(), nix::sys::signal::Signal::SIGTERM)
            .unwrap();
        // Busy elsewhere for a while, not waiting.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), stop.wait_for(|s| *s))
            .await
            .expect("the SIGTERM was lost")
            .unwrap();
    }
}
