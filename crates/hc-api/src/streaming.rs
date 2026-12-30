//! Core-side streaming plumbing (Phase 2a of `pluginCapabilitiesPlan.md`).
//!
//! Responsibilities:
//! - Track active streaming requests for `concurrency:"single"` enforcement.
//! - Listen to MQTT messages on the event bus and release tracker entries
//!   when a terminal stage (`complete`/`error`/`canceled`/`timeout`) is
//!   observed on the stream topic.
//! - Inject synthetic `timeout` terminals per request's `timeout_ms`.
//! - Inject synthetic `{stage:"error", data:{reason:"plugin_offline"}}`
//!   on every active stream when a plugin drops offline.
//!
//! The [`StreamingRegistry`] is cloneable (internal `Arc`) and stored on
//! [`crate::AppState`]. Handler code calls [`StreamingRegistry::reserve`]
//! and [`StreamingRegistry::release`]; background tasks drive the rest.

use chrono::Utc;
use hc_core::EventBus;
use hc_mqtt_client::PublishHandle;
use hc_types::event::Event;
use hc_types::Concurrency;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex};
use tracing::{debug, warn};

/// Per-request tracker entry.
#[derive(Clone, Debug)]
pub struct StreamingEntry {
    pub plugin_id: String,
    pub action_id: String,
    pub concurrency: Concurrency,
}

/// Ordered cache of stream events per request_id. The plan deliberately
/// clears the retained MQTT message on terminal so late subscribers don't
/// see stale state, but that makes fast actions (which finish before the
/// HTTP client can open SSE) appear as empty drawers. This cache bridges
/// that window: state_bridge still lives on MQTT retained, but an
/// in-process cache lets the SSE handler replay events emitted before
/// the subscriber attached.
///
/// Entries are pruned `ENTRY_TTL_SECS` after the terminal event so the
/// cache doesn't grow without bound.
#[derive(Clone, Default)]
pub struct StreamCache {
    inner: Arc<Mutex<HashMap<String, CachedStream>>>,
}

const ENTRY_TTL_SECS: u64 = 60;
const MAX_EVENTS_PER_REQUEST: usize = 256;

#[derive(Clone)]
struct CachedStream {
    events: Vec<Value>,
    terminal_at: Option<std::time::Instant>,
}

impl StreamCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// What one plugin's stream has carried so far. Keyed by plugin and
    /// request together: by request id alone, any reader could replay a
    /// stream through another plugin's URL, and a plugin could add events
    /// to another plugin's stream by publishing under its request id.
    pub async fn snapshot(&self, plugin_id: &str, request_id: &str) -> Vec<Value> {
        let guard = self.inner.lock().await;
        guard
            .get(&cache_key(plugin_id, request_id))
            .map(|c| c.events.clone())
            .unwrap_or_default()
    }

    async fn append(&self, request_id: String, event: Value, is_terminal: bool) {
        let mut guard = self.inner.lock().await;
        let entry = guard.entry(request_id).or_insert_with(|| CachedStream {
            events: Vec::new(),
            terminal_at: None,
        });
        // The terminal always goes in, even past the cap: a replay that ends
        // without one leaves a late reader waiting on a stream already over.
        if entry.events.len() < MAX_EVENTS_PER_REQUEST || is_terminal {
            entry.events.push(event);
        }
        if is_terminal {
            entry.terminal_at = Some(std::time::Instant::now());
        }
    }

    async fn gc(&self) {
        let now = std::time::Instant::now();
        let mut guard = self.inner.lock().await;
        guard.retain(|_rid, c| match c.terminal_at {
            Some(t) => now.duration_since(t) < std::time::Duration::from_secs(ENTRY_TTL_SECS),
            None => true,
        });
    }
}

/// Which live events an SSE reader has already had from the replay.
///
/// The reader subscribes to the bus before it snapshots the cache, so the
/// live channel can begin with the snapshot's last few events again, in the
/// same order. Those, and only those, are skipped: the first live event that
/// is not the next of them ends the overlap. Matching whole payloads rather
/// than `ts` keeps distinct events that share a timestamp, which fast text
/// deltas do.
pub struct ReplayOverlap {
    snapshot: Vec<Value>,
    /// Where the overlap is in the snapshot, once found.
    next: Option<usize>,
    done: bool,
}

impl ReplayOverlap {
    pub fn new(snapshot: Vec<Value>) -> Self {
        let done = snapshot.is_empty();
        Self {
            snapshot,
            next: None,
            done,
        }
    }

    /// True when `event` repeats one the replay sent, so it is skipped.
    pub fn already_sent(&mut self, event: &Value) -> bool {
        if self.done {
            return false;
        }
        let hit = match self.next {
            None => self.snapshot.iter().position(|e| e == event),
            Some(i) => (self.snapshot.get(i) == Some(event)).then_some(i),
        };
        match hit {
            Some(i) => {
                self.next = Some(i + 1);
                self.done = i + 1 >= self.snapshot.len();
                true
            }
            None => {
                self.done = true;
                false
            }
        }
    }
}

/// Subscribe to the raw bus, mirror stream events into a [`StreamCache`].
/// Call from main.rs (production) or the test harness, once per process.
pub fn spawn_stream_cache_populator(raw_bus: &EventBus, cache: StreamCache) {
    let mut rx = raw_bus.subscribe();
    tokio::spawn(async move {
        let mut gc_interval = tokio::time::interval(std::time::Duration::from_secs(ENTRY_TTL_SECS));
        // Skip the first immediate tick.
        gc_interval.tick().await;
        loop {
            tokio::select! {
                msg = rx.recv() => {
                    match msg {
                        Ok(Event::MqttMessage { topic, payload, .. }) => {
                            let Some((pid, request_id)) = parse_stream_topic(&topic) else {
                                continue;
                            };
                            // Empty retained-clear — not a real event; skip.
                            if payload.is_empty() {
                                continue;
                            }
                            let Ok(val) = serde_json::from_slice::<Value>(&payload) else {
                                continue;
                            };
                            let is_term = val
                                .get("stage")
                                .and_then(Value::as_str)
                                .map(is_terminal)
                                .unwrap_or(false);
                            cache.append(cache_key(&pid, &request_id), val, is_term).await;
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!(
                                missed = n,
                                "Stream cache: fell behind the event bus and missed {n} messages; \
                                 output of plugin command streams among them was not kept, so a \
                                 client replaying a stream will not see it"
                            );
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = gc_interval.tick() => {
                    cache.gc().await;
                }
            }
        }
    });
}

/// Who started a streaming request, kept past its end so its SSE replay and
/// its `respond`/`cancel` stay theirs. An action the manifest opens to every
/// signed-in person (`requires_role: signed_in`) may be a private
/// conversation; only its starter, or an admin, may read or answer it.
#[derive(Clone, Debug)]
pub struct StreamOwner {
    pub plugin_id: String,
    pub action_id: String,
    /// [`crate::plugin_access::starter_key`] of whoever started it.
    pub starter: String,
    /// The action is open to every signed-in person, so the stream is its
    /// starter's alone.
    pub open: bool,
    at: std::time::Instant,
}

impl StreamOwner {
    pub fn new(plugin_id: String, action_id: String, starter: String, open: bool) -> Self {
        Self {
            plugin_id,
            action_id,
            starter,
            open,
            at: std::time::Instant::now(),
        }
    }
}

/// How long a stream's starter is remembered. Long past any stream's end:
/// a conversation waiting on a person's answer can sit for a while.
const OWNER_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Cloneable registry of active streaming requests.
#[derive(Clone, Default)]
pub struct StreamingRegistry {
    inner: Arc<Mutex<HashMap<String, StreamingEntry>>>,
    timeout_cancel: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<()>>>>,
    owners: Arc<Mutex<HashMap<String, StreamOwner>>>,
}

impl StreamingRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the `request_id` of an active `concurrency:"single"` stream
    /// for `(plugin_id, action_id)`, if any. Used to short-circuit a new
    /// invocation with `status:"busy"`.
    pub async fn active_single(&self, plugin_id: &str, action_id: &str) -> Option<String> {
        let map = self.inner.lock().await;
        map.iter()
            .find(|(_, e)| {
                e.plugin_id == plugin_id
                    && e.action_id == action_id
                    && matches!(e.concurrency, Concurrency::Single)
            })
            .map(|(rid, _)| rid.clone())
    }

    /// Reserve a slot. Called right after core mints the `request_id` and
    /// before forwarding the command to the plugin. Spawning a timeout
    /// task here (if `timeout_ms` set) is optional per-caller.
    pub async fn reserve(&self, request_id: String, entry: StreamingEntry) {
        let mut map = self.inner.lock().await;
        map.insert(request_id, entry);
    }

    /// Reserve a slot unless `entry` is a one-at-a-time action that is
    /// already running, in which case the running request's id comes back.
    ///
    /// One step, under one lock. Asking [`Self::active_single`] and then
    /// calling [`Self::reserve`] let two requests sent together both find
    /// the action free and both start it.
    pub async fn try_reserve(
        &self,
        request_id: String,
        entry: StreamingEntry,
    ) -> Result<(), String> {
        let mut map = self.inner.lock().await;
        if matches!(entry.concurrency, Concurrency::Single) {
            let running = map.iter().find(|(_, e)| {
                e.plugin_id == entry.plugin_id
                    && e.action_id == entry.action_id
                    && matches!(e.concurrency, Concurrency::Single)
            });
            if let Some((active, _)) = running {
                return Err(active.clone());
            }
        }
        map.insert(request_id, entry);
        Ok(())
    }

    /// Release a slot on observed terminal, synthetic timeout, or plugin
    /// offline. Idempotent.
    pub async fn release(&self, request_id: &str) -> Option<StreamingEntry> {
        // Cancel any pending timeout task.
        if let Some(tx) = self.timeout_cancel.lock().await.remove(request_id) {
            let _ = tx.send(());
        }
        self.inner.lock().await.remove(request_id)
    }

    /// Remember who started `request_id`. Not released with the slot: the
    /// replay cache outlives it, and so must the check on who reads it.
    pub async fn record_owner(&self, request_id: String, owner: StreamOwner) {
        let mut map = self.owners.lock().await;
        map.retain(|_, o| o.at.elapsed() < OWNER_TTL);
        map.insert(request_id, owner);
    }

    /// Who started `request_id`, if core still remembers.
    pub async fn owner(&self, request_id: &str) -> Option<StreamOwner> {
        self.owners.lock().await.get(request_id).cloned()
    }

    pub async fn entries_for_plugin(&self, plugin_id: &str) -> Vec<(String, StreamingEntry)> {
        self.inner
            .lock()
            .await
            .iter()
            .filter(|(_, e)| e.plugin_id == plugin_id)
            .map(|(rid, e)| (rid.clone(), e.clone()))
            .collect()
    }

    /// Install a timeout cancel channel for `request_id` so the caller
    /// can race the sleep against a terminal observation.
    async fn install_timeout_cancel(
        &self,
        request_id: String,
        tx: tokio::sync::oneshot::Sender<()>,
    ) {
        self.timeout_cancel.lock().await.insert(request_id, tx);
    }
}

/// Background task: watch the event bus for stream events on
/// `homecore/plugins/+/commands/+/events`. On any terminal stage, release
/// the corresponding registry entry so the concurrency slot frees up.
pub fn spawn_terminal_observer(registry: StreamingRegistry, event_bus: &EventBus) {
    let mut rx = event_bus.subscribe();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(Event::MqttMessage { topic, payload, .. }) => {
                    let Some((_plugin_id, request_id)) = parse_stream_topic(&topic) else {
                        continue;
                    };
                    // Empty retained-clear — ignore.
                    if payload.is_empty() {
                        continue;
                    }
                    let Ok(val) = serde_json::from_slice::<Value>(&payload) else {
                        continue;
                    };
                    let stage = val.get("stage").and_then(Value::as_str).unwrap_or("");
                    if is_terminal(stage) {
                        registry.release(&request_id).await;
                    }
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(
                        missed = n,
                        "Streams: fell behind the event bus and missed {n} messages; a plugin \
                         command stream that finished among them stays open until it times out"
                    );
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// Spawn a timeout task that publishes a synthetic terminal `timeout`
/// event (retained) + retained-clear after the given deadline if the
/// registry still holds the request.
pub async fn schedule_timeout(
    registry: &StreamingRegistry,
    publish: PublishHandle,
    plugin_id: String,
    request_id: String,
    timeout_ms: u64,
) {
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
    registry
        .install_timeout_cancel(request_id.clone(), cancel_tx)
        .await;
    let registry_clone = registry.clone();
    tokio::spawn(async move {
        let sleep = tokio::time::sleep(std::time::Duration::from_millis(timeout_ms));
        tokio::pin!(sleep);
        tokio::select! {
            _ = &mut sleep => {
                // Only inject if the request is still outstanding. A race
                // with a terminal that just landed is OK — release() above
                // will have been called first.
                if registry_clone.release(&request_id).await.is_none() {
                    return;
                }
                let topic = format!(
                    "homecore/plugins/{plugin_id}/commands/{request_id}/events"
                );
                let ev = json!({
                    "stage": "timeout",
                    "request_id": request_id,
                    "ts": Utc::now().to_rfc3339(),
                    "message": "core-injected timeout",
                });
                if let Ok(bytes) = serde_json::to_vec(&ev) {
                    if let Err(e) = publish.publish(&topic, bytes).await {
                        warn!(
                            error = %e,
                            plugin_id = %plugin_id,
                            request_id = %request_id,
                            "Command {request_id} to {plugin_id} timed out after {timeout_ms} ms, \
                             but the timeout could not be published to {topic}: {e}. A client \
                             watching that stream is not told it ended"
                        );
                    }
                }
                // Retained clear.
                let _ = publish.publish(&topic, Vec::new()).await;
            }
            _ = cancel_rx => {
                debug!(request_id, "timeout task canceled — terminal observed first");
            }
        }
    });
}

/// Called by the plugin-offline sweep when a plugin's status flips to
/// `offline`. Publishes a synthetic terminal error on every open stream
/// belonging to that plugin and releases each slot.
pub async fn inject_plugin_offline(
    registry: &StreamingRegistry,
    publish: &PublishHandle,
    plugin_id: &str,
) {
    for (request_id, _entry) in registry.entries_for_plugin(plugin_id).await {
        // Release first so the observer doesn't race with us.
        registry.release(&request_id).await;

        let topic = format!("homecore/plugins/{plugin_id}/commands/{request_id}/events");
        let ev = json!({
            "stage": "error",
            "request_id": request_id,
            "ts": Utc::now().to_rfc3339(),
            "message": "plugin went offline",
            "data": { "reason": "plugin_offline" },
        });
        if let Ok(bytes) = serde_json::to_vec(&ev) {
            if let Err(e) = publish.publish(&topic, bytes).await {
                warn!(
                    error = %e,
                    plugin_id,
                    request_id = %request_id,
                    "{plugin_id} went offline with command {request_id} open, but that could not \
                     be published to {topic}: {e}. A client watching that stream is not told it \
                     ended"
                );
            }
        }
        let _ = publish.publish(&topic, Vec::new()).await;
    }
}

fn cache_key(plugin_id: &str, request_id: &str) -> String {
    format!("{plugin_id}/{request_id}")
}

/// Return `Some((plugin_id, request_id))` if `topic` matches
/// `homecore/plugins/{id}/commands/{rid}/events`.
fn parse_stream_topic(topic: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = topic.split('/').collect();
    if parts.len() == 6
        && parts[0] == "homecore"
        && parts[1] == "plugins"
        && parts[3] == "commands"
        && parts[5] == "events"
    {
        Some((parts[2].to_string(), parts[4].to_string()))
    } else {
        None
    }
}

fn is_terminal(stage: &str) -> bool {
    matches!(stage, "complete" | "error" | "canceled" | "timeout")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_stream_topic() {
        let got = parse_stream_topic("homecore/plugins/hc-captest/commands/r-abc/events");
        assert_eq!(got, Some(("hc-captest".into(), "r-abc".into())));
    }

    #[test]
    fn rejects_unrelated_topics() {
        assert!(parse_stream_topic("homecore/devices/x/state").is_none());
        assert!(parse_stream_topic("homecore/plugins/x/capabilities").is_none());
        assert!(parse_stream_topic("homecore/plugins/x/commands/r/events/extra").is_none());
    }

    #[tokio::test]
    async fn reserve_and_release_roundtrip() {
        let reg = StreamingRegistry::new();
        let entry = StreamingEntry {
            plugin_id: "p".into(),
            action_id: "a".into(),
            concurrency: Concurrency::Single,
        };
        reg.reserve("r-1".into(), entry.clone()).await;
        assert_eq!(reg.active_single("p", "a").await.as_deref(), Some("r-1"));
        let out = reg.release("r-1").await;
        assert!(out.is_some());
        assert!(reg.active_single("p", "a").await.is_none());
    }

    #[tokio::test]
    async fn multi_concurrency_does_not_block() {
        let reg = StreamingRegistry::new();
        reg.reserve(
            "r-1".into(),
            StreamingEntry {
                plugin_id: "p".into(),
                action_id: "a".into(),
                concurrency: Concurrency::Multi,
            },
        )
        .await;
        assert!(reg.active_single("p", "a").await.is_none());
    }

    /// Two requests for a one-at-a-time action sent together both found it
    /// free (the look and the reservation were separate steps) and both
    /// reached the plugin. However many ask at once, one gets the slot and
    /// the rest are told which request holds it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_one_at_a_time_action_starts_once_however_many_ask_together() {
        let reg = StreamingRegistry::new();
        let mut asks = Vec::new();
        for n in 0..32 {
            let reg = reg.clone();
            asks.push(tokio::spawn(async move {
                reg.try_reserve(
                    format!("r-{n}"),
                    StreamingEntry {
                        plugin_id: "p".into(),
                        action_id: "a".into(),
                        concurrency: Concurrency::Single,
                    },
                )
                .await
            }));
        }
        let mut won = Vec::new();
        let mut busy = Vec::new();
        for (n, ask) in asks.into_iter().enumerate() {
            match ask.await.unwrap() {
                Ok(()) => won.push(format!("r-{n}")),
                Err(active) => busy.push(active),
            }
        }
        assert_eq!(won.len(), 1, "{won:?}");
        assert_eq!(busy.len(), 31);
        assert!(busy.iter().all(|active| *active == won[0]), "{busy:?}");
        // Another action, and one that may run many times, are not held up.
        for (rid, action, concurrency) in [
            ("o-1", "other", Concurrency::Single),
            ("m-1", "many", Concurrency::Multi),
            ("m-2", "many", Concurrency::Multi),
        ] {
            let entry = StreamingEntry {
                plugin_id: "p".into(),
                action_id: action.into(),
                concurrency,
            };
            assert!(reg.try_reserve(rid.into(), entry).await.is_ok(), "{rid}");
        }
        // Once it ends, it can be started again.
        reg.release(&won[0]).await;
        let again = StreamingEntry {
            plugin_id: "p".into(),
            action_id: "a".into(),
            concurrency: Concurrency::Single,
        };
        assert!(reg.try_reserve("r-next".into(), again).await.is_ok());
    }
}

#[cfg(test)]
mod replay_overlap_tests {
    use super::*;

    fn ev(n: u32, ts: &str) -> Value {
        json!({ "stage": "progress", "ts": ts, "data": { "text": format!("part {n}") } })
    }

    #[test]
    fn events_sharing_a_timestamp_all_get_through() {
        let mut o = ReplayOverlap::new(Vec::new());
        let ts = "2026-11-16T10:00:00Z";
        assert!(!o.already_sent(&ev(1, ts)));
        assert!(!o.already_sent(&ev(2, ts)));
        assert!(!o.already_sent(&ev(3, ts)));
    }

    #[test]
    fn the_snapshots_tail_is_skipped_once_and_nothing_after() {
        let ts = "2026-11-16T10:00:00Z";
        let snap = vec![ev(1, ts), ev(2, ts), ev(3, ts)];
        let mut o = ReplayOverlap::new(snap);
        // The live channel opens with the last two again.
        assert!(o.already_sent(&ev(2, ts)));
        assert!(o.already_sent(&ev(3, ts)));
        // Then new events, even ones equal to something replayed earlier.
        assert!(!o.already_sent(&ev(4, ts)));
        assert!(!o.already_sent(&ev(1, ts)));
    }

    #[test]
    fn a_live_event_that_is_new_ends_the_overlap() {
        let snap = vec![ev(1, "a"), ev(2, "b")];
        let mut o = ReplayOverlap::new(snap);
        assert!(!o.already_sent(&ev(9, "z")));
        assert!(
            !o.already_sent(&ev(2, "b")),
            "past the overlap, nothing is skipped"
        );
    }
}
