use anyhow::Result;
use serde_json::json;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::commands::{parse_homecore_command, PluginCommand};
use crate::config::HuePluginConfig;
use crate::hue::api::{EventstreamSignal, HueApiClient};
use crate::hue::ids;
use crate::hue::models::{AccessoryCommand, BridgeTarget, LightCommand};
use crate::hue::registry::{
    HueRegistry, RegisteredAux, RegisteredGroup, RegisteredLight, RegisteredScene,
};
use crate::sync::{self, EventApplyOutcome, SyncConfig};
use crate::translator;
use plugin_sdk_rs::types::PluginNotice;
use plugin_sdk_rs::{DevicePublisher, PluginNotices};

/// A refresh the event stream asks for waits at least this long after the
/// last one; one asked for meanwhile runs when it is up, not never.
const FALLBACK_REFRESH_COOLDOWN_SECS: u64 = 3;
/// A command still waiting this long for its bridge is not sent.
const COMMAND_TOO_LATE: Duration = Duration::from_secs(30);

/// How long after start learned state may still be on its way. Until then,
/// the devices of a bridge that is not running are kept: they may be a
/// learned bridge's whose record has not come yet.
const LEARNED_STATE_GRACE: Duration = Duration::from_secs(45);

/// An event stream down this long, on a bridge that answers requests, raises
/// a warning.
const STREAM_DOWN_WARN_AFTER: Duration = Duration::from_secs(5 * 60);

/// Request sent by the management `refresh_devices` (or
/// `cleanup_stale_devices`) action. Carries an optional progress
/// sink so the streaming action can forward bridge-by-bridge events
/// to the operator while the refresh is in flight.
pub struct RefreshRequest {
    pub progress: Option<mpsc::Sender<RefreshEvent>>,
    /// Republish every device's registration and schema, not only the ones
    /// this process has not seen before.
    ///
    /// True when a person asked. *Refresh devices* is what somebody presses
    /// when a device looks wrong, and until this existed it could not restore
    /// a schema core had lost — only restarting the plugin could, because that
    /// is what emptied the in-memory registry. False for the periodic loop,
    /// where republishing everything on every tick would be pure churn and,
    /// since `device_schema_changed` exists, an event per device per tick.
    pub force_republish: bool,
}

/// Request sent by the management `unpair_bridge` action to forget one bridge:
/// drop it from the runtime, unregister every device it owns, and report back
/// how many were removed. The runtime replies exactly once through `resp`.
pub struct UnpairRequest {
    pub bridge_id: String,
    pub resp: tokio::sync::oneshot::Sender<UnpairOutcome>,
}

/// The result of an [`UnpairRequest`], sent back to the streaming action.
pub struct UnpairOutcome {
    /// Whether a matching runtime bridge was found and dropped (false if it was
    /// only in config/learned state, or already gone).
    pub matched: bool,
    /// Number of homeCore devices unregistered as a result.
    pub devices_removed: usize,
}

/// Per-bridge progress emitted during a refresh. The streaming
/// action turns these into `ctx.progress` / `ctx.item_add` calls;
/// nothing else listens.
#[derive(Debug, Clone)]
pub enum RefreshEvent {
    /// Emitted once before any `BridgeStart` so the streaming action
    /// knows how many bridges to expect — needed to compute progress
    /// percentages while the walk is in flight.
    AllStart {
        total_bridges: usize,
    },
    BridgeStart {
        bridge_id: String,
        name: String,
    },
    BridgeDone {
        bridge_id: String,
        name: String,
        elapsed_ms: u64,
        ok: bool,
        error: Option<String>,
    },
    AllDone {
        bridges: usize,
        ok: usize,
        failed: usize,
    },
}

#[derive(Default)]
struct Counter {
    total: u64,
    recent: u64,
    by_bridge: HashMap<String, u64>,
    recent_by_bridge: HashMap<String, u64>,
    by_reason: HashMap<String, u64>,
    recent_by_reason: HashMap<String, u64>,
}

impl Counter {
    fn record(&mut self, bridge_id: &str, reason: &str) {
        self.total += 1;
        self.recent += 1;
        *self.by_bridge.entry(bridge_id.to_string()).or_default() += 1;
        *self
            .recent_by_bridge
            .entry(bridge_id.to_string())
            .or_default() += 1;
        *self.by_reason.entry(reason.to_string()).or_default() += 1;
        *self.recent_by_reason.entry(reason.to_string()).or_default() += 1;
    }

    fn reset_recent(&mut self) {
        self.recent = 0;
        self.recent_by_bridge.clear();
        self.recent_by_reason.clear();
    }
}

#[derive(Default)]
struct EventstreamMetrics {
    refresh_signal: Counter,
    incremental_applied: Counter,
    fallback_refresh: Counter,
    refresh_ignored: Counter,
    fallback_refresh_skipped: Counter,
    last_fallback_by_bridge: HashMap<String, Instant>,
}

impl EventstreamMetrics {
    /// A removed bridge's counts go with it.
    fn forget_bridge(&mut self, bridge_id: &str) {
        for c in [
            &mut self.refresh_signal,
            &mut self.incremental_applied,
            &mut self.fallback_refresh,
            &mut self.refresh_ignored,
            &mut self.fallback_refresh_skipped,
        ] {
            c.by_bridge.remove(bridge_id);
            c.recent_by_bridge.remove(bridge_id);
        }
    }
}

/// The device a command is for.
/// A command's request to the bridge, run by its bridge's command task.
type CommandCall = std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;

/// What a command says once the bridge has answered, besides its result.
enum AfterCommand {
    Nothing,
    GroupAction {
        group_rid: String,
    },
    SceneActivated {
        scene_rid: String,
        source: &'static str,
    },
    Entertainment {
        config: String,
        active: bool,
    },
}

/// A command handed to a bridge's command task.
struct SentCommand {
    device_id: String,
    /// The command's own id (`_hc.command_id`), named in its answer.
    command_id: Option<String>,
    bridge_id: String,
    operation: &'static str,
    started: Instant,
    after: AfterCommand,
    /// Read the bridge after it, when its event stream is down.
    read_after: bool,
}

/// A command queued on a bridge: its device, and its id (`_hc.command_id`).
type Waiting = (String, Option<String>);

struct CommandJob {
    sent: SentCommand,
    call: CommandCall,
}

enum Target {
    Bridge,
    Light(RegisteredLight),
    Group(RegisteredGroup),
    Scene(RegisteredScene),
    Aux(RegisteredAux),
}

pub struct Bridge {
    cfg: HuePluginConfig,
    publisher: DevicePublisher,
    sync_cfg: SyncConfig,
    apis: Vec<HueApiClient>,
    /// A bridge has run in this process. Until one has, nothing is cleaned
    /// up: starting with none (none in the settings, none found, the learned
    /// record missing its address) must not take every Hue device with it.
    had_bridges: bool,
    registry: HueRegistry,
    command_started_at: Option<Instant>,
    /// The id (`_hc.command_id`) of the command being answered, set with
    /// `command_started_at`.
    command_now: Option<String>,
    metrics: EventstreamMetrics,
    /// Core's durable learned-state view + writer, for persisting app_keys
    /// discovered by the device-command-triggered pairing path (D8) — the same
    /// channel the streaming `pair_bridge` action uses.
    learned_state: crate::pairing::LearnedState,
    state_writer: plugin_sdk_rs::PluginStateWriter,
    /// What the operator sees when a bridge stops answering. A Hue bridge that
    /// goes away leaves its lights registered but frozen, and the plugin keeps
    /// reading "active" — the log line alone scrolls past.
    notices: PluginNotices,
    /// Bridge id → whether its event stream is up. While it is, the bridge
    /// reports every change itself and nothing needs reading back.
    live: HashMap<String, bool>,
    /// Paired bridges go to the runtime through here, from the device
    /// command's pairing as from the actions'.
    new_bridge_tx: mpsc::Sender<BridgeTarget>,
    /// Bridges whose event stream asked for a refresh while one was too
    /// recent: they are read once the cooldown is up.
    refresh_owed: std::collections::HashSet<String>,
    /// Devices with a command waiting in a bridge's task, by bridge id: what
    /// is answered when the task is stopped with them in it.
    commands_waiting: HashMap<String, Vec<Waiting>>,
    /// Pairings on a bridge device, by lower-case bridge id.
    pairing_tasks: HashMap<String, tokio::task::JoinHandle<()>>,
    /// Reads running in the background, by bridge id (see
    /// [`Bridge::start_background_read`]).
    background_reads: HashMap<String, BackgroundRead>,
    /// Numbers each background read, so a result that was overtaken (its
    /// read cancelled for one done at once) is known and dropped.
    read_seq: u64,
    read_done_tx: mpsc::UnboundedSender<(String, u64, sync::Fetched)>,
    read_done_rx: Option<mpsc::UnboundedReceiver<(String, u64, sync::Fetched)>>,
    /// The bridges a resync round is still reading, and those of them that
    /// did not answer: the round's clean-up runs when the last is in.
    resync_pending: HashSet<String>,
    resync_unanswered: Vec<BridgeTarget>,
    /// Held events being applied just before a read done at once: a read
    /// they ask for is that one.
    read_follows: bool,
    /// Bridges removed, by lower-case bridge id, with the key they had: one
    /// coming back with that key (settings arriving late) stays removed; a
    /// new pairing brings a new key.
    removed_bridges: HashMap<String, (Option<String>, Instant)>,
    /// Bridge id → the error from its last refresh, or `None` when it
    /// answered. Decides whether an unreachable bridge is a warning (another
    /// still answers) or an error (none does).
    reachability: HashMap<String, Option<String>>,
    /// Bridge id → when a refresh last succeeded, for `diagnostics`.
    last_good_refresh: HashMap<String, chrono::DateTime<chrono::Utc>>,
    /// Bridge id → since when its event stream has been down (or never up).
    stream_down_since: HashMap<String, Instant>,
    /// The heartbeat's `diagnostics`: per-bridge reachability, last good
    /// refresh and event-stream state.
    diagnostics: plugin_sdk_rs::PluginDiagnostics,
    /// Bridge id → the task following its event stream.
    streams: HashMap<String, tokio::task::JoinHandle<()>>,
    /// Each bridge's command tasks, by bridge and lane: one for lights,
    /// one for rooms and scenes (see [`Bridge::queue_command`]).
    command_tasks: HashMap<
        (String, CommandLane),
        (
            mpsc::UnboundedSender<CommandJob>,
            tokio::task::JoinHandle<()>,
        ),
    >,
    /// Where the command tasks answer; the runtime takes the other end.
    command_done_tx: mpsc::UnboundedSender<(SentCommand, Result<()>)>,
    command_done_rx: Option<mpsc::UnboundedReceiver<(SentCommand, Result<()>)>>,
    /// Commands handed to each bridge's task and not answered yet.
    commands_pending: HashMap<String, usize>,
    /// When the runtime started: learned state that has not come by
    /// [`LEARNED_STATE_GRACE`] after it is taken to be none.
    started: Instant,
}

/// A read of a bridge running in the background.
struct BackgroundRead {
    seq: u64,
    task: tokio::task::JoinHandle<()>,
    /// The bridge's events that came while it ran: applied after its
    /// snapshot, so the snapshot (taken before some of them) does not
    /// undo them.
    held: Vec<Value>,
    /// More came than are held: a read follows to catch up.
    overflowed: bool,
}

/// Events of one bridge held while its read runs, at most.
const MAX_HELD_EVENTS: usize = 2000;

/// Which of a bridge's two command queues a device's commands wait in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CommandLane {
    Lights,
    Rooms,
}

/// Aborted on a stop (busy with a read past the stop's wait), the runtime is
/// dropped: its tasks are not, unless stopped here. A bridge's command task
/// went on to send what was queued, changing a light after the stop, and no
/// one answered the commands still waiting.
impl Drop for Bridge {
    fn drop(&mut self) {
        for (_, (_, task)) in self.command_tasks.drain() {
            task.abort();
        }
        for (_, task) in self.streams.drain() {
            task.abort();
        }
        for (_, task) in self.pairing_tasks.drain() {
            task.abort();
        }
        for (_, read) in self.background_reads.drain() {
            read.task.abort();
        }
        let waiting: Vec<Waiting> = self.commands_waiting.drain().flat_map(|(_, d)| d).collect();
        if waiting.is_empty() {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let publisher = self.publisher.clone();
        rt.spawn(async move {
            let result = plugin_sdk_rs::CommandResult::failed(
                "unavailable",
                "The Hue plugin is stopping; the command was not sent.",
            );
            for (device_id, command_id) in waiting {
                let said = plugin_sdk_rs::CommandResult {
                    command_id,
                    ..result.clone()
                };
                let _ = publisher.publish_command_result(&device_id, &said).await;
            }
        });
    }
}

impl Bridge {
    pub fn new(
        cfg: HuePluginConfig,
        bridges: Vec<BridgeTarget>,
        publisher: DevicePublisher,
        learned_state: crate::pairing::LearnedState,
        state_writer: plugin_sdk_rs::PluginStateWriter,
        notices: PluginNotices,
        new_bridge_tx: mpsc::Sender<BridgeTarget>,
    ) -> Self {
        let apis: Vec<HueApiClient> = bridges.into_iter().map(HueApiClient::new).collect();
        let (command_done_tx, command_done_rx) = mpsc::unbounded_channel();
        let (read_done_tx, read_done_rx) = mpsc::unbounded_channel();
        let diagnostics = publisher.diagnostics();
        let sync_cfg = SyncConfig {
            compact_motion_facets: cfg.hue.compact_motion_facets,
            publish_grouped_lights: cfg.hue.publish_grouped_lights,
            publish_grouped_lights_for: cfg.hue.publish_grouped_lights_for.clone(),
            skip_grouped_lights_for: cfg.hue.skip_grouped_lights_for.clone(),
            publish_bridge_home: cfg.hue.publish_bridge_home,
            publish_entertainment_configurations: cfg.hue.publish_entertainment_configurations,
        };
        Self {
            cfg,
            publisher,
            sync_cfg,
            had_bridges: !apis.is_empty(),
            apis,
            registry: HueRegistry::default(),
            command_started_at: None,
            command_now: None,
            metrics: EventstreamMetrics::default(),
            learned_state,
            state_writer,
            notices,
            live: HashMap::new(),
            new_bridge_tx,
            refresh_owed: Default::default(),
            commands_waiting: Default::default(),
            pairing_tasks: Default::default(),
            background_reads: HashMap::new(),
            read_seq: 0,
            read_done_tx,
            read_done_rx: Some(read_done_rx),
            resync_pending: HashSet::new(),
            resync_unanswered: Vec::new(),
            read_follows: false,
            removed_bridges: Default::default(),
            reachability: HashMap::new(),
            last_good_refresh: HashMap::new(),
            stream_down_since: HashMap::new(),
            diagnostics,
            streams: HashMap::new(),
            command_tasks: HashMap::new(),
            command_done_tx,
            command_done_rx: Some(command_done_rx),
            commands_pending: HashMap::new(),
            started: Instant::now(),
        }
    }

    /// Follow a bridge's event stream, on a task of its own.
    fn start_eventstream(&mut self, api: &HueApiClient, tx: &mpsc::Sender<EventstreamSignal>) {
        let bridge_id = api.target().bridge_id.clone();
        // Down until it says it is up: the old stream's "up" is not this
        // one's, and one that never connects never says "down".
        self.stream_down_since
            .insert(bridge_id.clone(), Instant::now());
        self.live.remove(&bridge_id);
        let api = api.clone();
        let tx = tx.clone();
        let reconnect_secs = self.cfg.hue.eventstream_reconnect_secs;
        let task = tokio::spawn(async move {
            // It retries every failure itself; an error out of it means it
            // could not start at all (no app key, no HTTP client). Said loud:
            // this bridge now reports changes only at the resync, and its
            // stream-down notice will follow.
            if let Err(e) = api.run_eventstream(tx, reconnect_secs).await {
                tracing::error!(
                    bridge = %api.target().bridge_id,
                    error = %format!("{e:#}"),
                    "Could not start Hue bridge {}'s event stream: {e:#}. Changes on this bridge are seen only at the periodic resync",
                    api.target().bridge_id
                );
            }
        });
        // One stream per bridge: two would say every event twice.
        if let Some(older) = self.streams.insert(bridge_id, task) {
            older.abort();
        }
    }

    /// Stop following a bridge's event stream.
    fn stop_eventstream(&mut self, bridge_id: &str) {
        self.streams.retain(|id, task| {
            let keep = !id.eq_ignore_ascii_case(bridge_id);
            if !keep {
                task.abort();
            }
            keep
        });
        self.live
            .retain(|id, _| !id.eq_ignore_ascii_case(bridge_id));
    }

    /// Drop a bridge from the runtime and forget its devices.
    async fn unpair(&mut self, requested: &str) -> UnpairOutcome {
        // Find the runtime bridge (by id or host, case-insensitive) and drop
        // it so it stops syncing.
        let idx = self.apis.iter().position(|a| {
            let t = a.target();
            crate::config::same_bridge(&t.bridge_id, &t.host, requested, requested)
        });
        let old_key = idx.and_then(|i| self.apis[i].current_app_key());
        let target = match idx {
            Some(i) => self.apis.remove(i).target().clone(),
            // Not running (config-only, or already gone). Build a target from
            // the requested id so we can still compute its device id and
            // clear any lingering registry rows.
            None => crate::hue::models::BridgeTarget {
                name: String::new(),
                bridge_id: requested.to_string(),
                host: String::new(),
                app_key: None,
                verify_tls: true,
                allow_self_signed: true,
            },
        };
        let bridge_device_id = target.device_id();
        crate::ui_actions::cancel_pairing_of(&target.bridge_id);
        self.removed_bridges.insert(
            target.bridge_id.to_ascii_lowercase(),
            (old_key.or_else(|| target.app_key.clone()), Instant::now()),
        );
        let removed = self
            .registry
            .remove_all_for_bridge(&target.bridge_id, &bridge_device_id);
        let devices_removed = removed.len();
        self.stop_eventstream(&target.bridge_id);
        // Commands still waiting for it are for devices now gone: answered
        // here, before what is known of the bridge goes. One the task had
        // already sent, its answer still queued, is skipped there (its bridge
        // is gone), so each gets one answer.
        for lane in [CommandLane::Lights, CommandLane::Rooms] {
            if let Some((_, task)) = self.command_tasks.remove(&(target.bridge_id.clone(), lane)) {
                task.abort();
            }
        }
        let waiting = self
            .commands_waiting
            .remove(&target.bridge_id)
            .unwrap_or_default();
        self.answer_dropped(
            &waiting,
            "The Hue bridge was removed; the command was not sent.",
        )
        .await;
        self.forget_bridge(&target.bridge_id);
        // The page's rooms list too: its rooms stayed listed, each with a
        // working switch, until the plugin restarted.
        crate::ui_actions::set_rooms(self.registry.rooms());
        info!(
            bridge_id = %target.bridge_id,
            matched = idx.is_some(),
            devices_removed,
            "Removing Hue bridge {}: stopped reading it and unregistered {devices_removed} of its device(s){}",
            target.bridge_id,
            if idx.is_some() { "" } else { " (it was not running)" }
        );
        // Reconcile so the SDK unregisters the now-absent devices from
        // homeCore and persists the smaller published set.
        self.reconcile_published_ids_and(&[], Some(&bridge_device_id))
            .await;
        UnpairOutcome {
            matched: idx.is_some(),
            devices_removed,
        }
    }

    fn unreachable_notice_code(bridge_id: &str) -> String {
        format!("bridge_unreachable_{}", bridge_id.to_ascii_lowercase())
    }

    fn stream_notice_code(bridge_id: &str) -> String {
        format!("event_stream_down_{}", bridge_id.to_ascii_lowercase())
    }

    /// One notice per bridge that did not answer its last refresh. A warning
    /// while another bridge still answers — part of the house still works —
    /// and an error when none does. Bridges are read one at a time, so until
    /// each has been tried once a bridge not yet tried counts as unknown, not
    /// as down: the first unreachable bridge of two is a warning until the
    /// second has had its turn.
    fn update_reachability_notices(&self) {
        let any_reachable = self.reachability.values().any(Option::is_none);
        let all_tried = self
            .apis
            .iter()
            .all(|api| self.reachability.contains_key(&api.target().bridge_id));
        let none_answer = all_tried && !any_reachable;
        for api in &self.apis {
            let target = api.target();
            let code = Self::unreachable_notice_code(&target.bridge_id);
            match self.reachability.get(&target.bridge_id) {
                Some(Some(error)) => {
                    let message = format!(
                        "Cannot reach the Hue bridge {} at {} — {error}. Its lights stay \
                         listed but will not respond or report state.",
                        target.name, target.host
                    );
                    let notice = if none_answer {
                        PluginNotice::error(code, message)
                    } else {
                        PluginNotice::warning(code, message)
                    };
                    self.notices.raise(notice.with_remedy(
                        "Check the bridge is powered and on the network. If its address has \
                         changed, correct it on this page; if it was factory reset, add it \
                         again — the stored app key will no longer be accepted.",
                    ));
                }
                _ => self.notices.clear(&code),
            }
        }
    }

    /// The event stream is how a bridge reports changes as they happen.
    /// Down for more than [`STREAM_DOWN_WARN_AFTER`] — on a bridge that does
    /// answer requests — is worth a warning: changes made in the Hue app or by
    /// a switch only show up at the next resync.
    fn update_stream_notices(&self, now: Instant) {
        for api in &self.apis {
            let target = api.target();
            let code = Self::stream_notice_code(&target.bridge_id);
            let reachable = matches!(self.reachability.get(&target.bridge_id), Some(None));
            let down_for = self
                .stream_down_since
                .get(&target.bridge_id)
                .map(|since| now.saturating_duration_since(*since));
            match down_for {
                Some(d) if reachable && d >= STREAM_DOWN_WARN_AFTER => {
                    self.notices.raise(
                        PluginNotice::warning(
                            code,
                            // Worded without the running minute count: a
                            // changed message is a changed notice, re-sent
                            // every minute.
                            format!(
                                "The Hue bridge {} answers, but its event stream has been down \
                                 for more than {} minutes. Changes made in the Hue app or with \
                                 a switch show up only at the next resync.",
                                target.name,
                                STREAM_DOWN_WARN_AFTER.as_secs() / 60
                            ),
                        )
                        .with_remedy(
                            "Usually it comes back by itself. If it does not, restart the \
                             bridge (unplug it for ten seconds), then this plugin.",
                        ),
                    );
                }
                _ => self.notices.clear(&code),
            }
        }
    }

    /// The bridge device's `live`: whether its event stream is up, which the
    /// plugin page shows as "Live" or "Checked every … s".
    async fn publish_live(&mut self, device_id: &str, live: bool) {
        // A bridge that is not answering is said offline once; a state now
        // would bring it back online in homeCore. Its next good read says
        // `live` with the rest.
        if self.registry.bridge_is_offline(device_id) {
            return;
        }
        self.registry.state_touched(device_id);
        if let Err(e) = self
            .publisher
            .publish_state_partial(device_id, &json!({ "live": live }))
            .await
        {
            warn!(device_id, live, error = %e, "Could not tell homeCore that Hue bridge {device_id}'s event stream is {}: {e}. Its plugin page may show the wrong mode until the next read", if live { "up" } else { "down" });
        }
    }

    /// The event stream of `bridge_id` went up or down.
    fn note_stream(&mut self, bridge_id: &str, live: bool, now: Instant) {
        if live {
            self.stream_down_since.remove(bridge_id);
        } else {
            self.stream_down_since
                .entry(bridge_id.to_string())
                .or_insert(now);
        }
        self.update_stream_notices(now);
        self.update_diagnostics();
    }

    /// Per-bridge facts for the heartbeat's `diagnostics`.
    fn update_diagnostics(&self) {
        let mut bridges = serde_json::Map::new();
        for api in &self.apis {
            let t = api.target();
            let stream = if !self.cfg.hue.eventstream_enabled || !api.has_app_key() {
                "off"
            } else if self.live.get(&t.bridge_id).copied().unwrap_or(false) {
                "up"
            } else {
                "down"
            };
            let error = self.reachability.get(&t.bridge_id).cloned().flatten();
            bridges.insert(
                t.bridge_id.clone(),
                json!({
                    "name": t.name,
                    "host": t.host,
                    "reachable": self.reachability.get(&t.bridge_id).map(Option::is_none),
                    "last_error": error,
                    "last_good_refresh": self
                        .last_good_refresh
                        .get(&t.bridge_id)
                        .map(|at| at.to_rfc3339()),
                    "event_stream": stream,
                    "event_stream_down_secs": self
                        .stream_down_since
                        .get(&t.bridge_id)
                        .map(|since| since.elapsed().as_secs()),
                }),
            );
        }
        self.diagnostics.set("bridges", Value::Object(bridges));
    }

    /// A bridge was unpaired: forget what was said about it.
    fn forget_bridge(&mut self, bridge_id: &str) {
        // Its command task was stopped with whatever it held: none answers.
        self.commands_pending.remove(bridge_id);
        self.reachability.remove(bridge_id);
        self.last_good_refresh.remove(bridge_id);
        self.stream_down_since.remove(bridge_id);
        self.refresh_owed.remove(bridge_id);
        self.metrics.last_fallback_by_bridge.remove(bridge_id);
        self.commands_waiting.remove(bridge_id);
        if let Some(task) = self.pairing_tasks.remove(&bridge_id.to_ascii_lowercase()) {
            task.abort();
        }
        if let Some(read) = self.background_reads.remove(bridge_id) {
            read.task.abort();
        }
        self.resync_pending.remove(bridge_id);
        self.resync_unanswered.retain(|t| t.bridge_id != bridge_id);
        self.metrics.forget_bridge(bridge_id);
        self.notices
            .clear(&Self::unreachable_notice_code(bridge_id));
        self.notices.clear(&Self::stream_notice_code(bridge_id));
        self.update_reachability_notices();
        self.update_diagnostics();
    }

    /// Reconcile the SDK's persisted device_id snapshot against the
    /// in-memory registry and unregister anything that's gone stale
    /// (registered before but not currently live), except the devices of
    /// the bridges in `unanswered`: what the registry holds for a bridge
    /// that didn't answer is no evidence its devices are gone.
    ///
    /// This used to be all or nothing: one bridge that never answered (say,
    /// unplugged for good) stopped stale devices on every other bridge from
    /// ever being cleaned up.
    ///
    /// Only a bridge that was read with its key says which devices it has.
    /// One without a key yet (its key still on its way from core's learned
    /// state at startup) answers with its public summary alone, and one known
    /// only from learned state is not running at all: both keep their
    /// devices. Until learned state has arrived, devices of no running bridge
    /// are kept too, as they may be a learned bridge's. These once wiped
    /// every Hue device after a restart where core was slow to answer.
    async fn reconcile_published_ids(&self, unanswered: &[BridgeTarget]) {
        self.reconcile_published_ids_and(unanswered, None).await;
    }

    /// [`reconcile_published_ids`](Self::reconcile_published_ids), and
    /// always clean up `forgotten` (a bridge just unpaired, whose learned
    /// record may outlive it).
    async fn reconcile_published_ids_and(
        &self,
        unanswered: &[BridgeTarget],
        forgotten: Option<&str>,
    ) {
        if !self.had_bridges && forgotten.is_none() {
            debug!("No Hue bridge has run yet; keeping every Hue device");
            return;
        }
        // Every id this plugin publishes for a bridge is the bridge's own or
        // starts with it (`hue.<bridge>_<rid>`).
        if !unanswered.is_empty() {
            let bridges: Vec<&str> = unanswered.iter().map(|t| t.bridge_id.as_str()).collect();
            info!(
                ?bridges,
                "Cleaning up Hue devices that are gone, but keeping every device of bridge(s) {} because they did not answer this read (they may only be offline)",
                bridges.join(", ")
            );
        }
        let mut kept: Vec<String> = unanswered.iter().map(|t| t.device_id()).collect();
        kept.extend(
            self.apis
                .iter()
                .filter(|a| !a.has_app_key())
                .map(|a| a.target().device_id()),
        );
        let learned = self.learned_state.lock().unwrap().clone();
        if let Some(bridges) = learned
            .as_ref()
            .and_then(|l| l.get("bridges"))
            .and_then(|b| b.as_object())
        {
            kept.extend(
                bridges
                    .keys()
                    .filter(|id| {
                        !self
                            .apis
                            .iter()
                            .any(|a| a.target().bridge_id.eq_ignore_ascii_case(id))
                    })
                    .map(|id| ids::device_id(id, None)),
            );
        }
        for b in &kept {
            ids::know_bridge(b);
        }
        if let Some(f) = forgotten {
            kept.retain(|b| !b.eq_ignore_ascii_case(f));
        }
        let running: Vec<String> = self.apis.iter().map(|a| a.target().device_id()).collect();
        // Core sends learned state only once the plugin has written some (a
        // bridge paired from the page), so an install whose keys are all in
        // its settings never gets any: after the grace, devices of a bridge
        // taken out of the settings are cleaned up again.
        let learned_seen = learned.is_some() || self.started.elapsed() >= LEARNED_STATE_GRACE;
        let forgotten = forgotten.unwrap_or("").to_string();
        let live = self.registry.all_device_ids();
        match self
            .publisher
            .reconcile_devices_in_scope(live, |id| {
                if ids::belongs_to_bridge(id, &forgotten) {
                    return true;
                }
                if kept.iter().any(|b| ids::belongs_to_bridge(id, b)) {
                    return false;
                }
                learned_seen || running.iter().any(|b| ids::belongs_to_bridge(id, b))
            })
            .await
        {
            Ok(report) => {
                if !report.stale_unregistered.is_empty() {
                    info!(
                        count = report.stale_unregistered.len(),
                        devices = ?report.stale_unregistered,
                        "Removed {} Hue device(s) from homeCore that their bridges no longer have",
                        report.stale_unregistered.len()
                    );
                }
            }
            Err(e) => {
                warn!(error = %e, "Could not clean up Hue devices that their bridges no longer have: {e}. Any such devices stay in homeCore; tried again at the next resync or Refresh devices");
            }
        }
    }

    /// Read one bridge and publish what it has. A bridge that does not
    /// answer is said so — as a notice on the plugin page and an alert on the
    /// bridge — and both clear when it answers again, on whatever refresh
    /// that is: startup, the periodic resync, or one a person asked for.
    async fn refresh(&mut self, api: &HueApiClient) -> Result<()> {
        // A read of it running in the background is overtaken by this one;
        // the events it held are older than this read, so they go first.
        self.settle_background_read(&api.target().bridge_id).await;
        let fetched = sync::fetch_bridge_state(api).await;
        self.apply_read(api, fetched).await
    }

    /// Read `api`'s bridge in the background: the runtime goes on with
    /// commands, and other bridges, while it waits for the answer (a read of
    /// a slow or absent bridge held them for up to its 8 s timeout). The
    /// bridge's events meanwhile are held and applied after the snapshot.
    /// A read already running for it is the one.
    fn start_background_read(&mut self, api: &HueApiClient) {
        let bridge_id = api.target().bridge_id.clone();
        if self.background_reads.contains_key(&bridge_id) {
            return;
        }
        self.read_seq += 1;
        let seq = self.read_seq;
        let done = self.read_done_tx.clone();
        let api = api.clone();
        let id = bridge_id.clone();
        let task = tokio::spawn(async move {
            let fetched = sync::fetch_bridge_state(&api).await;
            let _ = done.send((id, seq, fetched));
        });
        self.background_reads.insert(
            bridge_id,
            BackgroundRead {
                seq,
                task,
                held: Vec::new(),
                overflowed: false,
            },
        );
    }

    /// A background read came back: its snapshot is applied, then the
    /// events held while it ran.
    async fn finish_background_read(
        &mut self,
        bridge_id: String,
        seq: u64,
        fetched: sync::Fetched,
    ) {
        if self
            .background_reads
            .get(&bridge_id)
            .is_none_or(|r| r.seq != seq)
        {
            // Overtaken by a read done at once, or the bridge removed.
            return;
        }
        let Some(read) = self.background_reads.remove(&bridge_id) else {
            return;
        };
        let Some(api) = self
            .apis
            .iter()
            .find(|a| a.target().bridge_id == bridge_id)
            .cloned()
        else {
            return;
        };
        if let Err(e) = self.apply_read(&api, fetched).await {
            debug!(bridge = %bridge_id, error = %format!("{e:#}"), "Background read of the Hue bridge failed");
        }
        for payload in read.held {
            self.apply_data(bridge_id.clone(), payload).await;
        }
        if read.overflowed {
            self.refresh_owed.insert(bridge_id);
        }
    }

    /// Cancel a background read of `bridge_id` for one done now, applying
    /// the events it held first: they came before the read now done.
    async fn settle_background_read(&mut self, bridge_id: &str) {
        let Some(read) = self.background_reads.remove(bridge_id) else {
            return;
        };
        read.task.abort();
        self.read_follows = true;
        for payload in read.held {
            self.apply_data(bridge_id.to_string(), payload).await;
        }
        self.read_follows = false;
    }

    /// Publish what a read of `api`'s bridge brought back.
    async fn apply_read(&mut self, api: &HueApiClient, fetched: sync::Fetched) -> Result<()> {
        // A pairing on its bridge device publishes its progress there, which
        // homeCore takes as a sign of life: while one runs (and once after
        // it ends), a failed read must say "offline" again, not find it said.
        let paired_on = api.target().bridge_id.to_ascii_lowercase();
        if let Some(task) = self.pairing_tasks.get(&paired_on) {
            if task.is_finished() {
                self.pairing_tasks.remove(&paired_on);
            }
            self.registry
                .forget_bridge_offline(&api.target().device_id());
            // Its progress partials change the bridge's state: its next
            // full state goes out.
            self.registry.state_touched(&api.target().device_id());
        }
        // Borrow individual fields to avoid borrowing all of `self` — callers
        // often hold an `api` reference from `self.apis` at the same time.
        let live = self
            .live
            .get(&api.target().bridge_id)
            .copied()
            .unwrap_or(false);
        let result = sync::apply_bridge_state(
            &self.publisher,
            &mut self.registry,
            api,
            &self.sync_cfg,
            live,
            fetched,
        )
        .await;
        // Failed once with its stream up: sync said nothing of it either.
        // (Set below, after the read.)
        let tolerated =
            result.is_err() && live && self.registry.failed_read_count(&api.target().bridge_id) < 2;
        let target = api.target();
        match &result {
            Ok(()) => {
                // The refresh says the bridge's whole state; whether its event
                // stream is up is the runtime's to add.
                // Its full state said `live` already: no second write. What
                // was owed is read now.
                self.refresh_owed.remove(&target.bridge_id);
                self.reachability.insert(target.bridge_id.clone(), None);
                self.last_good_refresh
                    .insert(target.bridge_id.clone(), chrono::Utc::now());
            }
            Err(e) if tolerated => {
                // One failed read with the event stream up: retried at once,
                // and nothing said of it (no notice, no alert) unless the
                // retry fails too.
                warn!(bridge = %target.bridge_id, host = %target.host, error = %format!("{e:#}"), "Could not read Hue bridge {} at {}: {e:#}. Its event stream is up, so it is read again shortly; its devices are left as they are unless that read fails too", target.bridge_id, target.host);
                self.refresh_owed.insert(target.bridge_id.clone());
            }
            Err(e) => {
                warn!(bridge = %target.bridge_id, host = %target.host, error = %format!("{e:#}"), "Could not read Hue bridge {} at {}: {e:#}. It is shown as unreachable on the plugin's page; read again {}", target.bridge_id, target.host, if live { "shortly" } else { "at the next resync" });
                // Its event stream still up, the bridge is there: one read
                // failed (a 503 in a burst, a slow answer). Read again soon,
                // not at the next resync; its devices stay as they were
                // unless that one fails too.
                if live {
                    self.refresh_owed.insert(target.bridge_id.clone());
                }
                self.reachability
                    .insert(target.bridge_id.clone(), Some(format!("{e:#}")));
            }
        }
        // The notice used to carry no bridge in its id.
        self.notices.clear("bridge_unreachable");
        self.update_reachability_notices();
        self.update_diagnostics();
        if api.has_app_key() {
            let update = self
                .registry
                .bridge_update_state(&target.device_id())
                .map(str::to_string);
            self.registry
                .set_alerts_if_changed(
                    &self.publisher,
                    &target.device_id(),
                    crate::alerts::for_bridge(
                        result.is_ok() || tolerated,
                        &target.host,
                        update.as_deref(),
                    ),
                )
                .await;
        }
        crate::ui_actions::set_rooms(self.registry.rooms());
        // The last bridge of a resync round in: its clean-up runs now.
        if self.resync_pending.remove(&target.bridge_id) {
            if result.is_err() {
                self.resync_unanswered.push(target.clone());
            }
            if self.resync_pending.is_empty() {
                let unanswered = std::mem::take(&mut self.resync_unanswered);
                self.reconcile_published_ids(&unanswered).await;
            }
        }
        result
    }

    pub async fn run(
        mut self,
        mut hc_rx: mpsc::Receiver<(String, Value)>,
        mut refresh_rx: mpsc::Receiver<RefreshRequest>,
        mut new_bridge_rx: mpsc::Receiver<crate::hue::models::BridgeTarget>,
        mut unpair_rx: mpsc::Receiver<UnpairRequest>,
        mut stop_rx: mpsc::Receiver<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<()> {
        // Told to stop before the runtime could be aborted: read nothing,
        // say nothing; the stop handler ends the process.
        if crate::STOPPING.load(std::sync::atomic::Ordering::SeqCst) {
            return std::future::pending().await;
        }
        info!(
            bridges = self.apis.len(),
            "Hue runtime started with {} bridge(s); reading each now",
            self.apis.len()
        );

        let (event_tx, mut event_rx) = mpsc::channel::<EventstreamSignal>(128);

        if self.cfg.hue.eventstream_enabled {
            for api in self.apis.clone() {
                if api.has_app_key() {
                    self.start_eventstream(&api, &event_tx);
                }
            }
        }

        let mut unanswered = Vec::new();
        for api in self.apis.clone() {
            if let Err(e) = self.refresh(&api).await {
                warn!(bridge = %api.target().bridge_id, error = %e, "The first read of Hue bridge {} at start failed: {e:#}. Its devices are kept, not cleaned up; it is read again at the next resync", api.target().bridge_id);
                unanswered.push(api.target().clone());
            }
        }
        // Cross-restart cleanup runs once after the startup sync. A bridge
        // that was unreachable keeps its devices: better a few ghosts in
        // homeCore than wiping devices that were only offline for a while.
        self.reconcile_published_ids(&unanswered).await;

        // First tick one period from now: the startup read above was the
        // first, and an interval's immediate tick read every bridge again.
        let mut command_done_rx = self.command_done_rx.take().expect("the runtime runs once");
        let mut read_done_rx = self.read_done_rx.take().expect("the runtime runs once");
        let resync_every = Duration::from_secs(self.cfg.hue.resync_interval_secs.max(5));
        let mut resync_tick =
            tokio::time::interval_at(tokio::time::Instant::now() + resync_every, resync_every);
        let mut heartbeat_tick =
            tokio::time::interval(Duration::from_secs(self.cfg.hue.heartbeat_secs.max(5)));
        let mut owed_tick =
            tokio::time::interval(Duration::from_secs(FALLBACK_REFRESH_COOLDOWN_SECS));
        // Missed ticks (the loop busy, or the owed tick switched off while
        // nothing was owed) are not made up all at once on return.
        for tick in [&mut resync_tick, &mut heartbeat_tick, &mut owed_tick] {
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        }

        loop {
            tokio::select! {
                Some(ack) = stop_rx.recv() => {
                    // The plugin is stopping: the SDK marks every device
                    // offline next. Go quiet first, so no read or event
                    // after that marks one online again.
                    for (_, task) in self.streams.drain() {
                        task.abort();
                    }
                    for (_, (_, task)) in self.command_tasks.drain() {
                        task.abort();
                    }
                    for (_, task) in self.pairing_tasks.drain() {
                        task.abort();
                    }
                    for (_, read) in self.background_reads.drain() {
                        read.task.abort();
                    }
                    let waiting: Vec<Waiting> = self.commands_waiting.drain().flat_map(|(_, d)| d).collect();
                    self.answer_dropped(&waiting, "The Hue plugin is stopping; the command was not sent.").await;
                    info!("hc-hue is stopping: no more reads or events from the Hue bridges, and {} waiting command(s) answered as not sent", waiting.len());
                    let _ = ack.send(());
                    return std::future::pending().await;
                }
                Some((sent, result)) = command_done_rx.recv() => {
                    self.command_done(sent, result).await;
                }
                msg = hc_rx.recv() => {
                    let Some((device_id, payload)) = msg else {
                        info!("The command channel from homeCore closed, so the Hue runtime stops and the plugin exits");
                        break;
                    };
                    if let Err(e) = self.handle_homecore_command(&device_id, payload).await {
                        warn!(device_id, error = %e, "A homeCore command to Hue device {device_id} could not be carried out: {e:#}. It is not retried");
                    }
                }
                signal_msg = event_rx.recv() => {
                    let Some(signal) = signal_msg else {
                        continue;
                    };
                    self.handle_signal(signal).await;
                }
                // Each bridge read in the background; the round's clean-up
                // runs when the last is in (see `apply_read`). A round still
                // out (a slow bridge) is not started over.
                _ = resync_tick.tick(), if self.resync_pending.is_empty() => {
                    if self.apis.is_empty() {
                        self.reconcile_published_ids(&[]).await;
                    }
                    self.resync_unanswered.clear();
                    for api in self.apis.clone() {
                        self.resync_pending.insert(api.target().bridge_id.clone());
                        self.start_background_read(&api);
                    }
                }
                Some((bridge_id, seq, fetched)) = read_done_rx.recv() => {
                    self.finish_background_read(bridge_id, seq, fetched).await;
                }
                sig = refresh_rx.recv() => {
                    match sig {
                        Some(req) => {
                            info!("Refresh devices was asked for{}; reading {} Hue bridge(s) now", if req.force_republish { " (saying every device again)" } else { "" }, self.apis.len());
                            let progress = req.progress;
                            if req.force_republish {
                                // A person asked, so say everything again —
                                // see `forget_publications`.
                                let ids: Vec<String> = self
                                    .apis
                                    .iter()
                                    .map(|a| a.target().bridge_id.clone())
                                    .collect();
                                self.registry
                                    .forget_publications(ids.iter().map(String::as_str));
                            }
                            let mut ok_count = 0usize;
                            let mut failed_count = 0usize;
                            let mut unanswered = Vec::new();
                            let total = self.apis.len();
                            // The progress sends below can only fail when the
                            // action that asked has ended (cancelled, the page
                            // closed); the refresh itself goes on and reports
                            // failures through `refresh`. Harmless to drop.
                            if let Some(p) = &progress {
                                let _ = p
                                    .send(RefreshEvent::AllStart {
                                        total_bridges: total,
                                    })
                                    .await;
                            }
                            for api in self.apis.clone() {
                                let target = api.target().clone();
                                if let Some(p) = &progress {
                                    let _ = p
                                        .send(RefreshEvent::BridgeStart {
                                            bridge_id: target.bridge_id.clone(),
                                            name: target.name.clone(),
                                        })
                                        .await;
                                }
                                let started = Instant::now();
                                let result = self.refresh(&api).await;
                                let elapsed_ms = started.elapsed().as_millis() as u64;
                                let (ok, error) = match &result {
                                    Ok(()) => (true, None),
                                    Err(e) => (false, Some(e.to_string())),
                                };
                                if ok {
                                    ok_count += 1;
                                } else {
                                    failed_count += 1;
                                    unanswered.push(target.clone());
                                }
                                if let Err(e) = result {
                                    warn!(bridge = %target.bridge_id, error = %e, "Refresh devices: could not read Hue bridge {} at {}: {e:#}. Its devices are kept; it is read again at the next resync", target.bridge_id, target.host);
                                }
                                if let Some(p) = &progress {
                                    let _ = p
                                        .send(RefreshEvent::BridgeDone {
                                            bridge_id: target.bridge_id,
                                            name: target.name,
                                            elapsed_ms,
                                            ok,
                                            error,
                                        })
                                        .await;
                                }
                            }
                            self.reconcile_published_ids(&unanswered).await;
                            if let Some(p) = progress {
                                let _ = p
                                    .send(RefreshEvent::AllDone {
                                        bridges: total,
                                        ok: ok_count,
                                        failed: failed_count,
                                    })
                                    .await;
                            }
                        }
                        None => {
                            // Sender dropped — fine, keep the loop alive.
                        }
                    }
                }
                new = new_bridge_rx.recv() => {
                    match new {
                        Some(target) if self.came_back_removed(&target) => {
                            info!(bridge_id = %target.bridge_id, "Hue bridge {} was removed, and came back with its old key; it stays removed. Pair it again to use it", target.bridge_id);
                        }
                        Some(target) => {
                            self.notices.clear("no_bridges");
                            self.removed_bridges.remove(&target.bridge_id.to_ascii_lowercase());
                            // Dedup: re-pairing an already-running bridge (possibly
                            // with a different-case bridge_id, or targeted by host)
                            // must not add a second runtime bridge / device.
                            // Distinct new bridges (no match by id or host) are
                            // still added — multi-bridge.
                            let running = self.apis.iter().position(|a| {
                                let t = a.target();
                                crate::config::same_bridge(
                                    &t.bridge_id, &t.host, &target.bridge_id, &target.host,
                                )
                            });
                            if let Some(idx) = running {
                                // "Already running" does not mean "already working":
                                // discovery registers every bridge it finds, including
                                // unpaired ones (auth_required, no app_key). That is
                                // the normal case for a first pairing, so the existing
                                // entry must ADOPT the new key — dropping it here left
                                // the bridge unauthorized with no devices until the
                                // plugin was restarted, which looked like pairing had
                                // silently failed.
                                let mut api = self.apis[idx].clone();
                                // A new key (re-paired after the old one was
                                // taken away) is as good as a first one: read
                                // now and restart its stream with it.
                                let was_authorized = api.has_app_key()
                                    && (target.app_key.is_none()
                                        || target.app_key == api.current_app_key());
                                if let Some(app_key) = target.app_key.clone() {
                                    api.set_app_key(app_key);
                                }
                                // Paired at another address: it moved (a new DHCP
                                // lease). Reads, commands and its event stream go
                                // there from now, not after a restart.
                                let moved = !target.host.is_empty() && target.host != api.target().host;
                                if moved {
                                    info!(bridge_id = %target.bridge_id, from = %api.target().host, to = %target.host, "Hue bridge {} moved from {} to {} (a new DHCP lease, probably); reads, commands and its event stream go there from now", target.bridge_id, api.target().host, target.host);
                                    api = api.moved_to(&target.host);
                                    self.apis[idx] = api.clone();
                                    if self.cfg.hue.eventstream_enabled && api.has_app_key() {
                                        self.start_eventstream(&api, &event_tx);
                                    }
                                }
                                info!(
                                    bridge_id = %target.bridge_id,
                                    host = %target.host,
                                    newly_authorized = !was_authorized && api.has_app_key(),
                                    "Hue bridge {} at {} was paired again while running; using its new key",
                                    target.bridge_id,
                                    target.host
                                );
                                // Going unauthorized → authorized is the moment this
                                // bridge becomes usable: start its eventstream and pull
                                // its devices now rather than waiting for the next
                                // resync tick.
                                if (!was_authorized || moved) && api.has_app_key() {
                                    if self.cfg.hue.eventstream_enabled && !moved {
                                        self.start_eventstream(&api, &event_tx);
                                    }
                                    if let Err(e) = self.refresh(&api).await {
                                        warn!(
                                            error = %e,
                                            "Hue bridge {} was just paired, but the first read of it failed: {e:#}. It is read again at the next resync",
                                            target.bridge_id
                                        );
                                    }
                                }
                            } else {
                                info!(
                                    bridge_id = %target.bridge_id,
                                    host = %target.host,
                                    "Hue bridge {} at {} was paired on the plugin's page; registering it and starting to read it",
                                    target.bridge_id,
                                    target.host
                                );
                                let api = HueApiClient::new(target.clone());
                                self.apis.push(api.clone());
                                self.had_bridges = true;
                                crate::register_bridge_device(&self.publisher, api.target()).await;
                                // Spawn eventstream task for the new bridge if enabled.
                                if self.cfg.hue.eventstream_enabled && api.has_app_key() {
                                    self.start_eventstream(&api, &event_tx);
                                }
                                if let Err(e) = self.refresh(&api).await {
                                    warn!(bridge = %target.bridge_id, error = %e, "Hue bridge {} was just paired, but the first read of it failed: {e:#}. It is read again at the next resync", target.bridge_id);
                                }
                            }
                        }
                        None => {
                            // Sender dropped — fine.
                        }
                    }
                }
                req = unpair_rx.recv() => {
                    if let Some(req) = req {
                        let outcome = self.unpair(&req.bridge_id).await;
                        // Fails only when the action that asked has gone; the
                        // unpair is done either way and logged in `unpair`.
                        let _ = req.resp.send(outcome);
                    }
                    // Sender dropped → this arm just won't fire again.
                }
                _ = owed_tick.tick(), if !self.refresh_owed.is_empty() => {
                    for bridge_id in self.refresh_owed.clone() {
                        if !self.should_run_fallback_refresh(&bridge_id) {
                            continue;
                        }
                        self.refresh_owed.remove(&bridge_id);
                        if let Some(api) = self.apis.iter().find(|a| a.target().bridge_id == bridge_id).cloned() {
                            self.refresh_bridge_with_reason(&bridge_id, "owed", &api).await;
                        }
                    }
                }
                _ = heartbeat_tick.tick() => {
                    if let Err(e) = self.publisher.publish_plugin_status("active").await {
                        warn!(error = %e, "Could not send hc-hue's heartbeat status (active) to homeCore: {e}. Tried again at the next heartbeat in {} s", self.cfg.hue.heartbeat_secs.max(5));
                    }
                    self.update_stream_notices(Instant::now());
                    self.update_diagnostics();
                    let m = &self.metrics;
                    let fallback_ratio = Self::fallback_ratio_pct(
                        m.incremental_applied.total,
                        m.fallback_refresh.total,
                    );
                    let recent_fallback_ratio = Self::fallback_ratio_pct(
                        m.incremental_applied.recent,
                        m.fallback_refresh.recent,
                    );
                    debug!(
                        bridges_total = self.registry.bridge_count(),
                        bridges_online = self.registry.online_count(),
                        lights_total = self.registry.light_count(),
                        groups_total = self.registry.group_count(),
                        scenes_total = self.registry.scene_count(),
                        aux_total = self.registry.aux_count(),
                        eventstream_enabled = self.cfg.hue.eventstream_enabled,
                        eventstream_refresh_signal_total = m.refresh_signal.total,
                        eventstream_incremental_applied_total = m.incremental_applied.total,
                        eventstream_incremental_applied_bridges = m.incremental_applied.by_bridge.len(),
                        eventstream_fallback_refresh_total = m.fallback_refresh.total,
                        eventstream_fallback_ratio_pct = fallback_ratio,
                        eventstream_fallback_refresh_bridges = m.fallback_refresh.by_bridge.len(),
                        eventstream_refresh_ignored_total = m.refresh_ignored.total,
                        eventstream_fallback_refresh_skipped_total = m.fallback_refresh_skipped.total,
                        eventstream_refresh_signal_recent = m.refresh_signal.recent,
                        eventstream_incremental_applied_recent = m.incremental_applied.recent,
                        eventstream_incremental_applied_recent_bridges = m.incremental_applied.recent_by_bridge.len(),
                        eventstream_fallback_refresh_recent = m.fallback_refresh.recent,
                        eventstream_fallback_refresh_recent_bridges = m.fallback_refresh.recent_by_bridge.len(),
                        eventstream_refresh_ignored_recent = m.refresh_ignored.recent,
                        eventstream_fallback_refresh_skipped_recent = m.fallback_refresh_skipped.recent,
                        eventstream_fallback_ratio_recent_pct = recent_fallback_ratio,
                        state_bytes = self.registry.total_summary_bytes(),
                        "Hue plugin heartbeat"
                    );

                    let metrics = json!({
                        "plugin_id": self.publisher.plugin_id(),
                        "eventstream_enabled": self.cfg.hue.eventstream_enabled,
                        "eventstream_refresh_signal_total": m.refresh_signal.total,
                        "eventstream_incremental_applied_total": m.incremental_applied.total,
                        "eventstream_incremental_applied_by_bridge": m.incremental_applied.by_bridge,
                        "eventstream_fallback_refresh_total": m.fallback_refresh.total,
                        "eventstream_fallback_ratio_pct": fallback_ratio,
                        "eventstream_fallback_refresh_by_bridge": m.fallback_refresh.by_bridge,
                        "eventstream_fallback_refresh_reason_total": m.fallback_refresh.by_reason,
                        "eventstream_refresh_ignored_total": m.refresh_ignored.total,
                        "eventstream_refresh_ignored_reason_total": m.refresh_ignored.by_reason,
                        "eventstream_refresh_signal_reason_total": m.refresh_signal.by_reason,
                        "eventstream_fallback_refresh_skipped_total": m.fallback_refresh_skipped.total,
                        "eventstream_fallback_refresh_skipped_by_bridge": m.fallback_refresh_skipped.by_bridge,
                        "eventstream_fallback_refresh_skipped_reason_total": m.fallback_refresh_skipped.by_reason,
                        "eventstream_refresh_signal_recent": m.refresh_signal.recent,
                        "eventstream_incremental_applied_recent": m.incremental_applied.recent,
                        "eventstream_incremental_applied_recent_by_bridge": m.incremental_applied.recent_by_bridge,
                        "eventstream_fallback_refresh_recent": m.fallback_refresh.recent,
                        "eventstream_fallback_refresh_recent_by_bridge": m.fallback_refresh.recent_by_bridge,
                        "eventstream_fallback_refresh_reason_recent": m.fallback_refresh.recent_by_reason,
                        "eventstream_refresh_ignored_recent": m.refresh_ignored.recent,
                        "eventstream_refresh_ignored_reason_recent": m.refresh_ignored.recent_by_reason,
                        "eventstream_refresh_signal_reason_recent": m.refresh_signal.recent_by_reason,
                        "eventstream_fallback_refresh_skipped_recent": m.fallback_refresh_skipped.recent,
                        "eventstream_fallback_refresh_skipped_recent_by_bridge": m.fallback_refresh_skipped.recent_by_bridge,
                        "eventstream_fallback_refresh_skipped_reason_recent": m.fallback_refresh_skipped.recent_by_reason,
                        "eventstream_fallback_ratio_recent_pct": recent_fallback_ratio,
                    });
                    if let Err(e) = self.publisher.publish_event("plugin_metrics", &metrics).await {
                        warn!(error = %e, "Could not send hc-hue's event stream metrics (plugin_metrics) to homeCore: {e}. These are dropped; new ones are sent at the next heartbeat");
                    }

                    self.metrics.refresh_signal.reset_recent();
                    self.metrics.incremental_applied.reset_recent();
                    self.metrics.fallback_refresh.reset_recent();
                    self.metrics.refresh_ignored.reset_recent();
                    self.metrics.fallback_refresh_skipped.reset_recent();
                }
            }
        }

        if let Err(e) = self.publisher.publish_plugin_status("offline").await {
            warn!(error = %e, "hc-hue is stopping but could not tell homeCore it is offline: {e}. homeCore may show it active until it notices the plugin is gone");
        }
        Ok(())
    }

    /// One message from a bridge's event stream. Never fails: a refresh
    /// that fails has already said so (log, notice, alert), and returning the
    /// error used to end the runtime — which `main` then answered by
    /// connecting a second MQTT client under the same id.
    async fn handle_signal(&mut self, signal: EventstreamSignal) {
        match signal {
            EventstreamSignal::Refresh { bridge_id, reason } => {
                self.metrics.refresh_signal.record(&bridge_id, &reason);
                if let Some(api) = self
                    .apis
                    .iter()
                    .find(|a| a.target().bridge_id == bridge_id)
                    .cloned()
                {
                    self.refresh_bridge_with_reason(&bridge_id, &reason, &api)
                        .await;
                }
            }
            EventstreamSignal::Live { bridge_id, live } => {
                // Only for a bridge still here: one queued before an unpair
                // stopped its stream put `live` back for a bridge with none.
                if let Some(api) = self
                    .apis
                    .iter()
                    .find(|a| a.target().bridge_id == bridge_id)
                    .cloned()
                {
                    let was = self.live.insert(bridge_id.clone(), live);
                    self.note_stream(&bridge_id, live, Instant::now());
                    let device_id = api.target().device_id();
                    self.publish_live(&device_id, live).await;
                    // Back after a gap: whatever changed meanwhile was said
                    // to nobody, so read it. Its first connection needs no
                    // read when the bridge was just read: the startup read
                    // covers it.
                    let just_read = self
                        .last_good_refresh
                        .get(&bridge_id)
                        .is_some_and(|t| (chrono::Utc::now() - *t).num_seconds() < 10);
                    if live && was != Some(true) && !(was.is_none() && just_read) {
                        if let Err(e) = self.refresh(&api).await {
                            warn!(bridge = %bridge_id, error = %e, "Hue bridge {bridge_id}'s event stream is back, but reading what changed meanwhile failed: {e:#}. It is read again at the next resync");
                        }
                    }
                }
            }
            EventstreamSignal::Data { bridge_id, payload } => {
                // Its read is running: held, and applied after its snapshot.
                if let Some(read) = self.background_reads.get_mut(&bridge_id) {
                    if read.held.len() < MAX_HELD_EVENTS {
                        read.held.push(payload);
                    } else {
                        read.overflowed = true;
                    }
                    return;
                }
                self.apply_data(bridge_id, payload).await;
            }
        }
    }

    /// Apply one event-stream message of `bridge_id`.
    async fn apply_data(&mut self, bridge_id: String, payload: Value) {
        if let Some(api) = self
            .apis
            .iter()
            .find(|a| a.target().bridge_id == bridge_id)
            .cloned()
        {
            let outcome = match sync::apply_eventstream_update(
                &self.publisher,
                &mut self.registry,
                &bridge_id,
                &payload,
            )
            .await
            {
                Ok(outcome) => outcome,
                Err(e) => {
                    // One event that could not be applied is not a reason to
                    // stop the plugin: read the bridge instead.
                    warn!(bridge = %bridge_id, error = %format!("{e:#}"), "Could not apply an event from Hue bridge {bridge_id}: {e:#}. The event is skipped and the whole bridge read instead");
                    EventApplyOutcome::NeedsRefresh {
                        reason: "apply_failed".into(),
                    }
                }
            };
            match outcome {
                EventApplyOutcome::Applied => {
                    self.metrics
                        .incremental_applied
                        .record(&bridge_id, "applied");
                }
                EventApplyOutcome::Ignored { reason } => {
                    self.metrics.refresh_ignored.record("", &reason);
                }
                EventApplyOutcome::NeedsRefresh { reason } => {
                    if self.should_run_fallback_refresh(&bridge_id) {
                        self.metrics.fallback_refresh.record(&bridge_id, &reason);
                        self.refresh_bridge_with_reason(&bridge_id, &reason, &api)
                            .await;
                    } else {
                        self.metrics
                            .fallback_refresh_skipped
                            .record(&bridge_id, &reason);
                        self.refresh_owed.insert(bridge_id.clone());
                    }
                }
            }
        }
    }

    async fn handle_homecore_command(&mut self, device_id: &str, payload: Value) -> Result<()> {
        self.command_now = plugin_sdk_rs::command_id(&payload).map(str::to_string);
        let cmd = parse_homecore_command(payload);
        self.command_started_at = Some(Instant::now());

        let Some((target, api)) = self.target_of(device_id) else {
            self.report_unrouted(device_id).await;
            return Ok(());
        };
        let bridge_id = api.target().bridge_id.clone();
        // Not answering: the command would wait its turn and its timeout
        // only to fail, and a burst of them made minutes of queue.
        // Its event stream up says it is there, whatever one failed read said.
        let bridge_down = self.registry.bridge_is_offline(&api.target().device_id())
            && !self
                .live
                .get(&api.target().bridge_id)
                .copied()
                .unwrap_or(false);
        let down = || Err(anyhow::anyhow!("the Hue bridge is not answering"));

        // Commands every kind of device takes.
        match &cmd {
            PluginCommand::Raw(raw) => {
                if bridge_down {
                    return self.finish(device_id, "raw", down(), None).await;
                }
                let (raw, api) = (raw.clone(), api.clone());
                let call: CommandCall =
                    Box::pin(async move { api.execute_raw_command(&raw).await });
                self.queue_command(
                    device_id,
                    &bridge_id,
                    "raw",
                    call,
                    AfterCommand::Nothing,
                    false,
                );
                return Ok(());
            }
            PluginCommand::Invalid(why) => {
                let r = Err(anyhow::anyhow!("{why}"));
                return self.finish(device_id, "command", r, None).await;
            }
            PluginCommand::SetAvailability(online) => {
                // Online by hand while its bridge is down would stick: the
                // failed reads after it have nothing new to say.
                // Down by its reads too, its stream still up.
                if *online
                    && (bridge_down || self.registry.bridge_is_offline(&api.target().device_id()))
                {
                    return self
                        .finish(device_id, "set_availability", down(), None)
                        .await;
                }
                // Kept, so the command's result (a state patch, which homeCore
                // takes as a sign of life) does not undo an "offline".
                self.registry.set_reachable(device_id, *online);
                // Noted as said, so a read that finds the same says nothing.
                self.registry.online_touched(device_id);
                self.registry.online_unchanged(device_id, *online);
                let r = self
                    .publisher
                    .publish_availability(device_id, *online)
                    .await;
                return self.finish(device_id, "set_availability", r, None).await;
            }
            PluginCommand::Refresh => {
                let r = self.refresh(&api).await;
                self.observe(device_id, "refresh", &r).await;
                return Ok(());
            }
            _ => {}
        }

        // What the bridge is asked: checked and worked out here, sent by the
        // bridge's own command task (see [`Bridge::queue_command`]).
        let (operation, call, after): (&'static str, CommandCall, AfterCommand) = match (
            &target, cmd,
        ) {
            (Target::Bridge, PluginCommand::PairBridge) => {
                // Pairing says how it goes on the bridge device, which would
                // put a bridge that is not answering back online. A bridge
                // that answers but refuses the key (taken away in the Hue
                // app) is the one pairing is for.
                let key_refused = self
                    .reachability
                    .get(&bridge_id)
                    .and_then(|r| r.as_deref())
                    .is_some_and(|e| e.contains("401") || e.contains("403"));
                if bridge_down && !key_refused {
                    return self.finish(device_id, "pair_bridge", down(), None).await;
                }
                // Pairing says how it goes on the bridge, which homeCore takes
                // as a sign of life: its next failed read must say "offline"
                // again, not find it already said.
                // Any bridge said offline, not only one refusing its key: with
                // its stream up, Pair reaches one whose reads failed too.
                if self.registry.bridge_is_offline(&api.target().device_id()) {
                    self.registry
                        .forget_bridge_offline(&api.target().device_id());
                }
                self.spawn_device_pairing(device_id, &api).await;
                // Answered now: the button can take 30 s, past homeCore's wait.
                // How it goes is in the bridge's pairing state.
                let mut started = plugin_sdk_rs::CommandResult::ok();
                started.command_id = self.command_now.clone();
                if let Err(e) = self
                    .publisher
                    .publish_command_result(device_id, &started)
                    .await
                {
                    warn!(device_id, error = %e, "Could not send the result of a command to Hue device {device_id} back to homeCore: {e}. The caller is not told how the command went");
                }
                return Ok(());
            }
            (Target::Light(binding), PluginCommand::SetLightState(c)) => {
                let c = match Self::validate_light_command(binding, &c) {
                    Ok(c) => c,
                    Err(e) => {
                        return self
                            .finish(device_id, "set_light_state", Err(e), None)
                            .await
                    }
                };
                let rid = binding.light_rid.clone();
                (
                    "set_light_state",
                    Box::pin(async move { api.execute_light_command(&rid, &c).await }),
                    AfterCommand::Nothing,
                )
            }
            (Target::Group(binding), PluginCommand::SetLightState(c)) => {
                if let Err(e) = Self::validate_grouped_light_command(&c) {
                    return self
                        .finish(device_id, "set_group_state", Err(e), None)
                        .await;
                }
                let rid = binding.group_rid.clone();
                let group_rid = rid.clone();
                (
                    "set_group_state",
                    Box::pin(async move { api.execute_grouped_light_command(&rid, &c).await }),
                    AfterCommand::GroupAction { group_rid },
                )
            }
            (
                Target::Light(_) | Target::Group(_) | Target::Scene(_),
                PluginCommand::ActivateScene { scene_id, recall },
            ) => {
                // The scene named, on this bridge: smart or not is the scene's
                // (a room showing "Natural light" sent it as a plain scene),
                // and a room shows only its own (another room's lit that one).
                let named = match (&target, scene_id) {
                    (_, Some(id)) => match self.registry.scene_on_bridge(&bridge_id, &id) {
                        Some(s) => Some(s),
                        // Not read yet (just made in the Hue app): its own id
                        // goes to the bridge, which says if it has it.
                        None if !self.registry.scene_known_elsewhere(&bridge_id, &id) => {
                            Some(crate::hue::registry::RegisteredScene {
                                bridge_id: bridge_id.clone(),
                                scene_rid: id,
                                reports_status: false,
                                smart: false,
                                group_rid: None,
                            })
                        }
                        None => {
                            let r = Err(anyhow::anyhow!("that is not one of this bridge's scenes"));
                            return self.finish(device_id, "activate_scene", r, None).await;
                        }
                    },
                    (Target::Scene(_), None) => None,
                    _ => {
                        let r = Err(anyhow::anyhow!("missing scene_id"));
                        return self.finish(device_id, "activate_scene", r, None).await;
                    }
                };
                if let (Target::Group(g), Some(s)) = (&target, &named) {
                    let room_or_zone = matches!(g.kind.as_deref(), Some("room" | "zone"));
                    if let (true, Some(room), Some(of)) = (room_or_zone, &g.owner_rid, &s.group_rid)
                    {
                        if room != of {
                            let r = Err(anyhow::anyhow!("that scene is another room's"));
                            return self.finish(device_id, "activate_scene", r, None).await;
                        }
                    }
                }
                let (scene_rid, smart) = match (&target, &named) {
                    (_, Some(s)) => (s.scene_rid.clone(), s.smart),
                    (Target::Scene(b), None) => (b.scene_rid.clone(), b.smart),
                    _ => {
                        let r = Err(anyhow::anyhow!("missing scene_id"));
                        return self.finish(device_id, "activate_scene", r, None).await;
                    }
                };
                let source = match target {
                    Target::Scene(_) => "scene_device_command",
                    Target::Group(_) => "group_device_command",
                    _ => "light_device_command",
                };
                let rid = scene_rid.clone();
                (
                    "activate_scene",
                    Box::pin(async move {
                        if smart {
                            api.activate_smart_scene(&rid, true).await
                        } else {
                            api.activate_scene(&rid, &recall).await
                        }
                    }),
                    AfterCommand::SceneActivated { scene_rid, source },
                )
            }
            (
                Target::Light(binding),
                PluginCommand::ApplySceneToLight {
                    scene_id,
                    transition_ms,
                },
            ) => {
                let command = match scene_id {
                    None => Err(anyhow::anyhow!("missing scene_id")),
                    Some(id) => {
                        // The Hue scene's own id, or its homeCore device id.
                        let scene_rid = self.registry.scene_rid_for(&id).unwrap_or(id);
                        self.registry
                            .scene_matcher(&binding.bridge_id)
                            .ok_or_else(|| anyhow::anyhow!("this bridge's scenes are not read yet"))
                            .and_then(|m| {
                                m.part_of(&scene_rid, &binding.light_rid)
                                    .map(|p| p.command(transition_ms))
                                    .map_err(anyhow::Error::msg)
                            })
                            .and_then(|c| Self::validate_light_command(binding, &c))
                    }
                };
                let c = match command {
                    Ok(c) => c,
                    Err(e) => return self.finish(device_id, "apply_scene", Err(e), None).await,
                };
                let rid = binding.light_rid.clone();
                (
                    "apply_scene",
                    Box::pin(async move { api.execute_light_command(&rid, &c).await }),
                    AfterCommand::Nothing,
                )
            }
            (Target::Aux(binding), PluginCommand::SetAccessoryState(c)) => {
                if let Err(e) = Self::validate_accessory_command(&binding.resource_type, &c) {
                    return self
                        .finish(device_id, "set_accessory_state", Err(e), None)
                        .await;
                }
                let c = Self::fit_accessory_command(binding, c);
                let (kind, rid) = (binding.resource_type.clone(), binding.resource_rid.clone());
                (
                    "set_accessory_state",
                    Box::pin(async move { api.execute_accessory_command(&kind, &rid, &c).await }),
                    AfterCommand::Nothing,
                )
            }
            (Target::Aux(binding), PluginCommand::SetEntertainmentActive { config_id, active }) => {
                let config = config_id
                    .clone()
                    .unwrap_or_else(|| binding.resource_rid.clone());
                if let Err(e) = Self::validate_entertainment_target(&binding.resource_type)
                    .and_then(|()| Self::validate_entertainment_command(config_id.as_deref()))
                {
                    self.publish_entertainment_command_context(
                        device_id,
                        &config,
                        active,
                        false,
                        Some(&e.to_string()),
                    )
                    .await;
                    return self
                        .finish(device_id, "set_entertainment_active", Err(e), None)
                        .await;
                }
                let rid = config.clone();
                (
                    "set_entertainment_active",
                    Box::pin(async move { api.execute_entertainment_command(&rid, active).await }),
                    AfterCommand::Entertainment { config, active },
                )
            }
            (Target::Group(b), PluginCommand::SaveScene { name }) => {
                let Some(owner) = b.owner_rid.clone() else {
                    let r = Err(anyhow::anyhow!(
                        "this group has no room or zone to save a scene in"
                    ));
                    return self.finish(device_id, "save_scene", r, None).await;
                };
                (
                    "save_scene",
                    Box::pin(async move { api.save_scene(&owner, &name).await }),
                    AfterCommand::Nothing,
                )
            }
            (Target::Scene(b), PluginCommand::RenameScene { name }) if !b.smart => {
                let rid = b.scene_rid.clone();
                (
                    "rename_scene",
                    Box::pin(async move { api.rename_scene(&rid, &name).await }),
                    AfterCommand::Nothing,
                )
            }
            (Target::Scene(b), PluginCommand::DeleteScene) if !b.smart => {
                let rid = b.scene_rid.clone();
                (
                    "delete_scene",
                    Box::pin(async move { api.delete_scene(&rid).await }),
                    AfterCommand::Nothing,
                )
            }
            (_, other) => {
                warn!(device_id, command = ?other, "Hue device {device_id} does not take this command ({other:?}): its kind of device has no such command. Answered as unsupported");
                let operation = match other {
                    PluginCommand::SetLightState(_) => "set_light_state",
                    PluginCommand::ActivateScene { .. } => "activate_scene",
                    PluginCommand::SetAccessoryState(_) => "set_accessory_state",
                    PluginCommand::SetEntertainmentActive { .. } => "set_entertainment_active",
                    PluginCommand::PairBridge => "pair_bridge",
                    PluginCommand::SaveScene { .. } => "save_scene",
                    PluginCommand::RenameScene { .. } => "rename_scene",
                    PluginCommand::DeleteScene => "delete_scene",
                    PluginCommand::ApplySceneToLight { .. } => "apply_scene",
                    _ => "command",
                };
                let r = Err(anyhow::anyhow!("unsupported target type"));
                return self.finish(device_id, operation, r, None).await;
            }
        };

        if bridge_down {
            return self.finish(device_id, operation, down(), None).await;
        }
        self.queue_command(device_id, &bridge_id, operation, call, after, true);
        Ok(())
    }

    /// Hand a command to its bridge's command task, started on first use.
    ///
    /// The bridge takes about ten light and one room command a second, and
    /// the client waits its turn. Waited for here, a burst of room commands
    /// held everything else: other bridges' commands, event-stream changes,
    /// reads. One task per bridge waits instead, sending in the order asked
    /// (the second of "on, then off" is never sent first), and answers on
    /// `command_done`, where the runtime reports how it went.
    fn queue_command(
        &mut self,
        device_id: &str,
        bridge_id: &str,
        operation: &'static str,
        call: CommandCall,
        after: AfterCommand,
        read_after: bool,
    ) {
        let job = CommandJob {
            sent: SentCommand {
                device_id: device_id.to_string(),
                command_id: self.command_now.clone(),
                bridge_id: bridge_id.to_string(),
                operation,
                started: self.command_started_at.unwrap_or_else(Instant::now),
                after,
                read_after,
            },
            call,
        };
        // Rooms and scenes wait their turn (one a second) apart from lights
        // (ten a second): in one queue, a light tapped after "all off" in
        // eight rooms waited up to seven seconds behind them. A device is
        // always in the same lane, so its own commands keep their order.
        let lane = if self.registry.get_group_binding(device_id).is_some()
            || self.registry.get_scene_binding(device_id).is_some()
            || device_id.eq_ignore_ascii_case(&crate::hue::ids::device_id(bridge_id, None))
        {
            CommandLane::Rooms
        } else {
            CommandLane::Lights
        };
        let key = (bridge_id.to_string(), lane);
        let tx = match self.command_tasks.get(&key) {
            Some((tx, _)) if !tx.is_closed() => tx.clone(),
            _ => {
                let (tx, mut rx) = mpsc::unbounded_channel::<CommandJob>();
                let done = self.command_done_tx.clone();
                let task = tokio::spawn(async move {
                    while let Some(CommandJob { sent, call }) = rx.recv().await {
                        // Waited too long (the bridge was slow or away): sent
                        // now, a light would answer a motion long gone.
                        let result = if sent.started.elapsed() > COMMAND_TOO_LATE {
                            Err(anyhow::anyhow!(
                                "not sent: the Hue bridge took too long to get to it"
                            ))
                        } else {
                            call.await
                        };
                        if done.send((sent, result)).is_err() {
                            break;
                        }
                    }
                });
                self.command_tasks.insert(key, (tx.clone(), task));
                tx
            }
        };
        *self
            .commands_pending
            .entry(bridge_id.to_string())
            .or_default() += 1;
        self.commands_waiting
            .entry(bridge_id.to_string())
            .or_default()
            .push((device_id.to_string(), self.command_now.clone()));
        if let Err(mpsc::error::SendError(job)) = tx.send(job) {
            if let Some(n) = self.commands_pending.get_mut(bridge_id) {
                *n = n.saturating_sub(1);
            }
            warn!(
                bridge = bridge_id,
                operation = job.sent.operation,
                "The command queue of Hue bridge {bridge_id} has stopped, so {} to {} was not sent. It is answered as unavailable",
                job.sent.operation,
                job.sent.device_id
            );
            if let Some(waiting) = self.commands_waiting.get_mut(bridge_id) {
                if let Some(i) = waiting.iter().rposition(|(d, _)| *d == job.sent.device_id) {
                    waiting.remove(i);
                }
            }
            let mut result = plugin_sdk_rs::CommandResult::failed(
                "unavailable",
                "The Hue bridge's command queue has stopped; the command was not sent.",
            );
            result.command_id = job.sent.command_id.clone();
            let publisher = self.publisher.clone();
            let device_id = job.sent.device_id.clone();
            tokio::spawn(async move {
                if let Err(e) = publisher.publish_command_result(&device_id, &result).await {
                    warn!(device_id, error = %e, "Could not send the result of a command to Hue device {device_id} back to homeCore: {e}. The caller is not told how the command went");
                }
            });
        }
    }

    /// A command the bridge's task sent: say how it went, and what follows.
    async fn command_done(&mut self, sent: SentCommand, result: Result<()>) {
        if let Some(n) = self.commands_pending.get_mut(&sent.bridge_id) {
            *n = n.saturating_sub(1);
        }
        // Its bridge removed meanwhile: answered by the Remove already.
        if !self
            .apis
            .iter()
            .any(|a| a.target().bridge_id == sent.bridge_id)
        {
            return;
        }
        if let Some(waiting) = self.commands_waiting.get_mut(&sent.bridge_id) {
            if let Some(i) = waiting
                .iter()
                .position(|(d, id)| *d == sent.device_id && *id == sent.command_id)
                .or_else(|| waiting.iter().position(|(d, _)| *d == sent.device_id))
            {
                waiting.remove(i);
            }
        }
        // Its device went meanwhile (the light deleted in the Hue app): its
        // command still gets an answer, or homeCore says nobody answered.
        if self.target_of(&sent.device_id).is_none() {
            debug!(device_id = %sent.device_id, operation = sent.operation, "A command answered for a device that is gone");
            let mut gone = plugin_sdk_rs::CommandResult::failed(
                "not_found",
                "That Hue device is gone from its bridge.",
            );
            gone.command_id = sent.command_id.clone();
            if let Err(e) = self
                .publisher
                .publish_command_result(&sent.device_id, &gone)
                .await
            {
                warn!(device_id = %sent.device_id, error = %e, "Could not tell homeCore that a command to Hue device {} failed because the device is gone from its bridge: {e}. The caller is not told how the command went", sent.device_id);
            }
            return;
        }
        self.command_started_at = Some(sent.started);
        self.command_now = sent.command_id.clone();
        let device_id = sent.device_id.as_str();
        match &sent.after {
            AfterCommand::Nothing => {}
            AfterCommand::GroupAction { group_rid } => {
                if result.is_ok() {
                    self.emit_group_action_event(device_id, group_rid, "group_device_command")
                        .await;
                }
            }
            AfterCommand::SceneActivated { scene_rid, source } => {
                if result.is_ok() {
                    self.emit_scene_activated_event(device_id, scene_rid, source)
                        .await;
                }
            }
            AfterCommand::Entertainment { config, active } => {
                let err = result.as_ref().err().map(|e| e.to_string());
                self.publish_entertainment_command_context(
                    device_id,
                    config,
                    *active,
                    result.is_ok(),
                    err.as_deref(),
                )
                .await;
                if result.is_ok() {
                    self.emit_entertainment_action_event(
                        device_id,
                        config,
                        *active,
                        "entertainment_device_command",
                    )
                    .await;
                }
            }
        }
        let changed = sent.read_after.then_some(sent.bridge_id.as_str());
        let _ = self
            .finish(device_id, sent.operation, result, changed)
            .await;
    }

    /// Report a command's outcome and, after a change, catch up with the
    /// bridge — but only when its event stream is not already telling us:
    /// with the stream up, the bridge reports the change by itself, and
    /// reading every resource after each command was twenty requests
    /// between one tap and the next.
    async fn finish(
        &mut self,
        device_id: &str,
        operation: &str,
        result: Result<()>,
        changed_bridge: Option<&str>,
    ) -> Result<()> {
        let ok = result.is_ok();
        self.observe(device_id, operation, &result).await;
        if let (true, Some(bridge_id)) = (ok, changed_bridge) {
            // One read after a burst, not one per command: with more of the
            // bridge's commands still waiting, the last one reads (or the
            // owed read does, if the last one fails).
            let waiting = self.commands_pending.get(bridge_id).copied().unwrap_or(0) > 0;
            if !self.live.get(bridge_id).copied().unwrap_or(false) && waiting {
                self.refresh_owed.insert(bridge_id.to_string());
            } else if !self.live.get(bridge_id).copied().unwrap_or(false) {
                // This read covers what the burst's earlier commands owed.
                self.refresh_owed.remove(bridge_id);
                if let Some(api) = self
                    .apis
                    .iter()
                    .find(|a| a.target().bridge_id == bridge_id)
                    .cloned()
                {
                    if let Err(e) = self.refresh(&api).await {
                        // What the burst owed is still owed.
                        self.refresh_owed.insert(bridge_id.to_string());
                        // Not recorded as the device's last command: that
                        // succeeded, and the next read said it had failed.
                        warn!(device_id, error = %format!("{e:#}"), "A command to Hue device {device_id} went through, but reading its bridge afterwards failed: {e:#}. The bridge is read again shortly");
                    }
                }
            }
        }
        Ok(())
    }

    async fn observe(&mut self, device_id: &str, operation: &str, result: &Result<()>) {
        let err = result.as_ref().err().map(|e| format!("{e:#}"));
        self.observe_command_result(device_id, operation, result.is_ok(), err.as_deref())
            .await;
    }

    /// Which device a command is for, and the bridge that has it.
    fn target_of(&self, device_id: &str) -> Option<(Target, HueApiClient)> {
        let api_for = |bridge_id: &str| {
            self.apis
                .iter()
                .find(|a| a.target().bridge_id == bridge_id)
                .cloned()
        };
        if let Some(api) = self
            .apis
            .iter()
            .find(|a| a.target().device_id() == device_id)
        {
            return Some((Target::Bridge, api.clone()));
        }
        if let Some(b) = self.registry.get_light_binding(device_id) {
            return Some((Target::Light(b.clone()), api_for(&b.bridge_id)?));
        }
        if let Some(b) = self.registry.get_group_binding(device_id) {
            return Some((Target::Group(b.clone()), api_for(&b.bridge_id)?));
        }
        if let Some(b) = self.registry.get_scene_binding(device_id) {
            return Some((Target::Scene(b.clone()), api_for(&b.bridge_id)?));
        }
        if let Some(b) = self.registry.get_aux_binding(device_id) {
            return Some((Target::Aux(b.clone()), api_for(&b.bridge_id)?));
        }
        None
    }

    /// Pairing asked of the bridge device. It waits up to half a minute for
    /// the link button, so it runs on its own: the runtime used to sleep in
    /// here, and every light stopped answering until somebody pressed it.
    async fn spawn_device_pairing(&mut self, device_id: &str, api: &HueApiClient) {
        info!(device_id, bridge_id = %api.target().bridge_id, "Pairing with Hue bridge {} at {} was asked for; waiting up to 30 s for its link button to be pressed", api.target().bridge_id, api.target().host);
        self.publish_bridge_pairing_progress(
            device_id,
            &api.target().bridge_id,
            "started",
            true,
            None,
        )
        .await;
        let api = api.clone();
        let device_id = device_id.to_string();
        let publisher = self.publisher.clone();
        let learned = self.learned_state.clone();
        let writer = self.state_writer.clone();
        let new_bridge_tx = self.new_bridge_tx.clone();
        let settings_host = crate::config::settings_host(
            &self.cfg.bridges,
            &api.target().bridge_id,
            &api.target().host,
        );
        let bridge_id = api.target().bridge_id.to_ascii_lowercase();
        let task = tokio::spawn(async move {
            let mut outcome = Err("Nobody pressed the link button in time.".to_string());
            for _ in 0..15 {
                match api.pair_bridge("homecore#hc_hue").await {
                    Ok(key) => {
                        outcome = Ok(key);
                        break;
                    }
                    Err(e) if Self::is_link_button_not_pressed_error(&e.to_string()) => {
                        if crate::STOPPING.load(std::sync::atomic::Ordering::SeqCst) {
                            return;
                        }
                        if let Err(e) = publisher
                            .publish_state_partial(
                                &device_id,
                                &json!({ "pairing_last_phase": "waiting_link_button" }),
                            )
                            .await
                        {
                            warn!(device_id, error = %e, "Could not show on Hue bridge device {device_id} that pairing is waiting for its link button: {e}. Pairing goes on");
                        }
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                    Err(e) => {
                        outcome = Err(e.to_string());
                        break;
                    }
                }
            }
            let patch = match outcome {
                Ok(app_key) => {
                    crate::pairing::learned_known(&learned).await;
                    // One write at a time, held to its persist: two built from the
                    // same document each dropped the other's change.
                    let _one_at_a_time = crate::pairing::LEARNED_WRITES.lock().await;
                    let delta = crate::pairing::learned_write(&learned, |current| {
                        crate::config::build_bridge_state_delta(
                            current,
                            api.target(),
                            &app_key,
                            &settings_host,
                        )
                    });
                    if let Err(e) = writer.persist(&delta).await {
                        warn!(device_id, error = %e, "Paired Hue bridge {}, but homeCore could not save its key: {e:#}. It runs now, but needs pairing again after the plugin restarts", api.target().bridge_id);
                    }
                    let mut paired = api.target().clone();
                    paired.app_key = Some(app_key);
                    if new_bridge_tx.send(paired).await.is_err() {
                        // The key is kept; the runtime is going away and the
                        // next start uses it.
                        warn!(device_id, "Paired Hue bridge {}, but the Hue runtime has stopped, so it is not used now. Its key is kept; the bridge is used after the plugin restarts", api.target().bridge_id);
                    }
                    json!({ "pairing_in_progress": false, "pairing_status": "paired",
                            "pairing_last_phase": "paired", "pairing_last_result": "success",
                            "pairing_last_error": null })
                }
                Err(e) => {
                    warn!(device_id, error = %e, "Pairing with Hue bridge {} at {} failed: {e}. Shown on the bridge's device; pair it again to retry", api.target().bridge_id, api.target().host);
                    json!({ "pairing_in_progress": false, "pairing_status": "failed",
                            "pairing_last_phase": "failed", "pairing_last_result": "failed",
                            "pairing_last_error": e })
                }
            };
            if crate::STOPPING.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            if let Err(e) = publisher.publish_state_partial(&device_id, &patch).await {
                warn!(device_id, error = %e, "Could not show how pairing ended on Hue bridge device {device_id}: {e}. Its state may still say pairing is under way");
            }
        });
        // One per bridge; a Remove stops it (it re-added the bridge when the
        // button was pressed after).
        if let Some(older) = self.pairing_tasks.insert(bridge_id, task) {
            older.abort();
        }
    }

    /// A bridge removed here, offered again with the key it had (settings
    /// arriving late re-offer every bridge they name): not a new pairing.
    fn came_back_removed(&self, target: &crate::hue::models::BridgeTarget) -> bool {
        self.removed_bridges
            .get(&target.bridge_id.to_ascii_lowercase())
            .is_some_and(|(key, when)| {
                // A pairing that finished just as the Remove came (its new
                // key already on the way) is the bridge coming back too.
                target.app_key.is_none()
                    || target.app_key == *key
                    || when.elapsed() < Duration::from_secs(10)
            })
    }

    /// Commands dropped with their bridge's task: each still answered.
    async fn answer_dropped(&self, waiting: &[Waiting], why: &str) {
        let result = plugin_sdk_rs::CommandResult::failed("unavailable", why);
        for (device_id, command_id) in waiting {
            let said = plugin_sdk_rs::CommandResult {
                command_id: command_id.clone(),
                ..result.clone()
            };
            if let Err(e) = self
                .publisher
                .publish_command_result(device_id, &said)
                .await
            {
                warn!(device_id, error = %e, "Could not send the result of a command to Hue device {device_id} back to homeCore: {e}. The caller is not told how the command went");
            }
        }
    }

    /// A command for a device with our prefix but no binding.
    async fn report_unrouted(&self, device_id: &str) {
        // A device id of this instance's but with no registry
        // binding — we published it at some point and have since stopped
        // managing it. Dropping it as "not ours" makes the command vanish with
        // no error anywhere, so say so loudly. It cannot catch a device
        // orphaned across a restart (the SDK subscribes per device, so its
        // commands never reach us); core detects that one instead — see
        // `GET /api/v1/devices/orphaned`.
        if !Self::is_own_device_id(device_id) {
            debug!(device_id, "Ignoring command for non-Hue device");
            return;
        }
        warn!(
            device_id,
            "Dropped a command to Hue device {device_id}: it is still registered in \
             homeCore, but this plugin no longer manages it (it is gone from its bridge, \
             or publish_grouped_lights or publish_bridge_home turned it off). Remove the \
             stale device, or check those settings"
        );
        // Not `observe_command_result`: its state patch would refresh this
        // device's `last_seen` and disguise the staleness that marks it.
        let payload = translator::command_result_event(translator::CommandResult {
            plugin_id: self.publisher.plugin_id(),
            device_id,
            operation: "unrouted",
            success: false,
            error: Some("device not managed by this plugin"),
            error_code: Some("unmanaged_device"),
            latency_ms: 0,
            retry_count: 0,
        });
        if let Err(e) = self
            .publisher
            .publish_event("plugin_command_result", &payload)
            .await
        {
            warn!(device_id, error = %e, "Could not send the plugin_command_result event for the dropped command to unmanaged Hue device {device_id}: {e}. The event is dropped");
        }
        let mut result = plugin_sdk_rs::CommandResult::failed(
            "unmanaged_device",
            "This Hue device is no longer managed by the plugin, so the command was not sent. \
             Remove the stale device or check the grouped-light settings.",
        );
        result.command_id = self.command_now.clone();
        if let Err(e) = self
            .publisher
            .publish_command_result(device_id, &result)
            .await
        {
            warn!(device_id, error = %e, "Could not send the result of a command to Hue device {device_id} back to homeCore: {e}. The caller is not told how the command went");
        }
    }

    /// Fit a motion sensitivity into the sensor's own range: older sensors
    /// go to 2, newer ones to 4, and the bridge says which
    /// (`sensitivity_max`). One that has not said is sent what was asked, and
    /// the bridge refuses it if it is too high.
    fn fit_accessory_command(binding: &RegisteredAux, mut c: AccessoryCommand) -> AccessoryCommand {
        if let (Some(s), Some(max)) = (c.motion_sensitivity, binding.motion_sensitivity_max) {
            c.motion_sensitivity = Some(s.min(max));
        }
        c
    }

    fn validate_accessory_command(resource_type: &str, command: &AccessoryCommand) -> Result<()> {
        if command.enabled.is_none() && command.motion_sensitivity.is_none() {
            anyhow::bail!("empty accessory command");
        }

        if command.motion_sensitivity.is_some() && resource_type != "motion" {
            anyhow::bail!(
                "motion_sensitivity is only supported for motion resources (target type: {resource_type})"
            );
        }

        if command.enabled.is_some()
            && !matches!(
                resource_type,
                "motion" | "temperature" | "light_level" | "contact"
            )
        {
            anyhow::bail!("enabled is not supported for accessory resource type: {resource_type}");
        }

        Ok(())
    }

    /// Whether a command asks for anything at all.
    fn is_empty_light_command(c: &LightCommand) -> bool {
        c.on.is_none()
            && c.brightness_pct.is_none()
            && c.brightness_step.is_none()
            && c.color_temp_mirek.is_none()
            && c.color_xy.is_none()
            && c.effect.is_none()
            && c.dynamic_speed.is_none()
            && c.gradient_points.is_none()
            && c.identify.is_none()
            && !c.breathe
            && c.signal.is_none()
    }

    /// Check a command against what this light can do, and fit a colour
    /// temperature into the light's own range: Hue's 153–500 mirek is the
    /// widest any lamp has, and a lamp that stops at, say, 454 refuses 500.
    fn validate_light_command(
        binding: &RegisteredLight,
        command: &LightCommand,
    ) -> Result<LightCommand> {
        if Self::is_empty_light_command(command) {
            anyhow::bail!("empty light command");
        }

        if command.gradient_points.is_some() && !binding.supports_gradient {
            anyhow::bail!("gradient_points not supported for this light");
        }

        if command.identify == Some(true) && !binding.supports_identify {
            anyhow::bail!("identify not supported for this light");
        }

        if command.identify == Some(false) {
            anyhow::bail!("identify must be true when provided");
        }

        if let Some(effect) = &command.effect {
            if !binding.effect_values.is_empty()
                && !binding.effect_values.iter().any(|v| v == effect)
            {
                anyhow::bail!("effect '{effect}' not supported for this light");
            }
        }

        let mut fitted = command.clone();
        if let Some(mirek) = command.color_temp_mirek {
            let Some((min, max)) = binding.mirek_range else {
                anyhow::bail!("color_temp not supported for this light");
            };
            fitted.color_temp_mirek = Some(mirek.clamp(min, max));
        }
        Ok(fitted)
    }

    /// A room or zone takes what all its lights share — power, brightness,
    /// white, colour, a fade, a pulse, a flash — but not what only one lamp
    /// has: an effect, a gradient, being identified.
    fn validate_grouped_light_command(command: &LightCommand) -> Result<()> {
        if Self::is_empty_light_command(command) {
            anyhow::bail!("no writable fields for grouped_light command");
        }

        if command.effect.is_some()
            || command.dynamic_speed.is_some()
            || command.gradient_points.is_some()
            || command.identify.is_some()
        {
            anyhow::bail!("grouped_light does not support advanced light fields");
        }

        Ok(())
    }

    fn validate_entertainment_target(resource_type: &str) -> Result<()> {
        if resource_type != "entertainment_configuration" {
            anyhow::bail!(
                "entertainment command is only supported for entertainment_configuration resources (target type: {resource_type})"
            );
        }
        Ok(())
    }

    fn validate_entertainment_command(config_id: Option<&str>) -> Result<()> {
        if let Some(id) = config_id {
            if id.trim().is_empty() {
                anyhow::bail!("missing entertainment config_id");
            }
        }
        Ok(())
    }

    fn should_run_fallback_refresh(&mut self, bridge_id: &str) -> bool {
        let now = Instant::now();
        match self.metrics.last_fallback_by_bridge.get(bridge_id) {
            Some(last)
                if now.duration_since(*last)
                    < Duration::from_secs(FALLBACK_REFRESH_COOLDOWN_SECS) =>
            {
                false
            }
            _ => {
                self.metrics
                    .last_fallback_by_bridge
                    .insert(bridge_id.to_string(), now);
                true
            }
        }
    }

    /// A refresh the event stream asked for. A failure is logged and noticed
    /// by `refresh` itself; it is not passed on, so the runtime keeps going.
    async fn refresh_bridge_with_reason(
        &mut self,
        bridge_id: &str,
        reason: &str,
        api: &HueApiClient,
    ) {
        debug!(bridge_id, reason, "Refreshing Hue bridge state");
        self.start_background_read(api);
    }

    fn fallback_ratio_pct(incremental_applied_total: u64, fallback_refresh_total: u64) -> f64 {
        let base = incremental_applied_total + fallback_refresh_total;
        if base == 0 {
            0.0
        } else {
            (fallback_refresh_total as f64 / base as f64) * 100.0
        }
    }

    async fn observe_command_result(
        &mut self,
        device_id: &str,
        operation: &str,
        success: bool,
        error: Option<&str>,
    ) {
        let error_code = Self::classify_command_error(error);
        let latency_ms = self
            .command_started_at
            .as_ref()
            .map(|t| t.elapsed().as_millis())
            .unwrap_or(0);
        let retry_count = 0;
        // How long it took stays in the event below, not in the device's
        // state: different every time, it made every command a change that
        // homeCore wrote to history.
        let patch = translator::command_result_patch(operation, success, error, error_code);
        // The same result as the last command's (a light switched on and on
        // again): nothing in its state changes, so nothing is sent.
        let same = self.registry.command_result_is(device_id, &patch);
        // Kept, so the next full read says it too and does not wipe it.
        self.registry.set_command_result(device_id, &patch);
        // Not for a device that is offline: homeCore takes any state as a
        // sign of life, and a command to a light on a bridge that stopped
        // answering put it back online when it failed. Its `cmd/result`
        // below still says how it went.
        let offline =
            self.registry.is_unreachable(device_id) || self.registry.bridge_is_offline(device_id);
        if !same {
            self.registry.state_touched(device_id);
        }
        if offline || same {
        } else if let Err(e) = self
            .publisher
            .publish_state_partial(device_id, &patch)
            .await
        {
            warn!(device_id, operation, error = %e, "Could not record the result of {operation} on Hue device {device_id}'s state: {e}. Its last command result shown in homeCore is out of date until the next read");
        }

        // `cmd/result` goes before the older `plugin_command_result` event:
        // homeCore ignores that event from a plugin once it has heard
        // `cmd/result` from it, so in this order one command can't settle two.
        //
        // The catch-up read after a command is not the command: its outcome
        // must not confirm or fail what the person asked for.
        if operation != "refresh_after_command" {
            let mut result = if success {
                plugin_sdk_rs::CommandResult::ok()
            } else {
                plugin_sdk_rs::CommandResult::failed(
                    error_code.unwrap_or("command_failed"),
                    error.unwrap_or("The Hue bridge did not accept the command."),
                )
            };
            result.command_id = self.command_now.clone();
            if let Err(e) = self
                .publisher
                .publish_command_result(device_id, &result)
                .await
            {
                warn!(device_id, operation, error = %e, "Could not send the result of {operation} on Hue device {device_id} back to homeCore: {e}. The caller is not told how the command went");
            }
        }

        let payload = translator::command_result_event(translator::CommandResult {
            plugin_id: self.publisher.plugin_id(),
            device_id,
            operation,
            success,
            error,
            error_code,
            latency_ms,
            retry_count,
        });
        if let Err(e) = self
            .publisher
            .publish_event("plugin_command_result", &payload)
            .await
        {
            warn!(device_id, operation, error = %e, "Could not send the plugin_command_result event for {operation} on Hue device {device_id}: {e}. The event is dropped; the command itself is not affected");
        }
    }

    /// Whether `device_id` is one this plugin publishes: this instance's,
    /// whichever bridge. True even for devices it no longer has a registry
    /// binding for — that gap is exactly what makes an unroutable command
    /// worth reporting rather than silently dropping.
    fn is_own_device_id(device_id: &str) -> bool {
        ids::is_own(device_id)
    }

    fn classify_command_error(error: Option<&str>) -> Option<&'static str> {
        let err = error?.to_ascii_lowercase();

        // Told apart, so a rule or a screen can say "bridge away" rather
        // than "bad request".
        if err.contains("is not answering") {
            return Some("unavailable");
        }
        if err.contains("took too long") {
            return Some("timeout");
        }
        if err.contains("not one of this bridge's scenes")
            || err.contains("scene is another room's")
            || err.contains("scenes are not read yet")
        {
            return Some("not_found");
        }
        if err.contains("a gradient takes") || err.contains("unknown signal kind") {
            return Some("invalid_field_value");
        }
        if err.contains("unknown device_id") {
            return Some("unknown_device");
        }
        if err.contains("unsupported target type") {
            return Some("unsupported_target_type");
        }
        if err.contains("missing scene_id") {
            return Some("missing_required_field");
        }
        if err.contains("missing entertainment config_id") || err.contains(" needs a ") {
            return Some("missing_required_field");
        }
        if err.contains("unknown action") {
            return Some("unknown_action");
        }
        if err.contains("nothing a hue device takes") {
            return Some("invalid_command");
        }
        if err.contains("empty accessory command") {
            return Some("empty_command");
        }
        if err.contains("empty light command") {
            return Some("empty_command");
        }
        if err.contains("only supported for") || err.contains("not supported for") {
            return Some("unsupported_field_for_resource");
        }
        if err.contains("must be true") {
            return Some("invalid_field_value");
        }
        if err.contains("no writable fields") {
            return Some("no_writable_fields");
        }
        if err.contains("link button") {
            return Some("pairing_button_required");
        }
        if err.contains("failed") || err.contains("request") || err.contains("refused it") {
            return Some("execution_failed");
        }

        Some("command_error")
    }

    fn is_link_button_not_pressed_error(error: &str) -> bool {
        error
            .to_ascii_lowercase()
            .contains("link button not pressed")
    }

    async fn emit_scene_activated_event(&self, device_id: &str, scene_id: &str, source: &str) {
        let payload = translator::scene_activated_event(
            self.publisher.plugin_id(),
            device_id,
            scene_id,
            source,
        );
        if let Err(e) = self
            .publisher
            .publish_event("scene_activated", &payload)
            .await
        {
            warn!(device_id, scene_id, error = %e, "Hue scene {scene_id} ({device_id}) was activated, but the scene_activated event could not be sent to homeCore: {e}. The event is dropped; the scene itself is on");
        }
    }

    async fn emit_group_action_event(&self, device_id: &str, group_id: &str, source: &str) {
        let payload =
            translator::group_action_event(self.publisher.plugin_id(), device_id, group_id, source);
        if let Err(e) = self
            .publisher
            .publish_event("group_action_applied", &payload)
            .await
        {
            warn!(device_id, group_id, error = %e, "A command to Hue group {group_id} ({device_id}) was applied, but the group_action_applied event could not be sent to homeCore: {e}. The event is dropped");
        }
    }

    async fn emit_entertainment_action_event(
        &self,
        device_id: &str,
        config_id: &str,
        active: bool,
        source: &str,
    ) {
        let payload = translator::entertainment_action_event(
            self.publisher.plugin_id(),
            device_id,
            config_id,
            active,
            source,
        );
        if let Err(e) = self
            .publisher
            .publish_event("entertainment_action_applied", &payload)
            .await
        {
            warn!(device_id, config_id, error = %e, "Hue entertainment area {config_id} ({device_id}) was switched, but the entertainment_action_applied event could not be sent to homeCore: {e}. The event is dropped");
        }
    }

    async fn publish_entertainment_command_context(
        &mut self,
        device_id: &str,
        config_id: &str,
        active: bool,
        success: bool,
        error: Option<&str>,
    ) {
        // Not for a device said offline: any state puts it back online.
        if self.registry.is_unreachable(device_id) || self.registry.bridge_is_offline(device_id) {
            return;
        }
        let action = if active { "start" } else { "stop" };
        let mut patch = json!({
            "last_entertainment_command_config_id": config_id,
            "last_entertainment_command_action": action,
            "last_entertainment_command_active": active,
            "last_entertainment_command_success": success,
        });
        if let Some(err) = error {
            patch["last_entertainment_command_error"] = json!(err);
        } else {
            patch["last_entertainment_command_error"] = Value::Null;
        }

        self.registry.state_touched(device_id);
        if let Err(e) = self
            .publisher
            .publish_state_partial(device_id, &patch)
            .await
        {
            warn!(device_id, config_id, error = %e, "Could not record the last command on Hue entertainment area {config_id} ({device_id}) in its state: {e}. It shows the previous one until the next change");
        }
    }

    async fn publish_bridge_pairing_progress(
        &mut self,
        device_id: &str,
        bridge_id: &str,
        phase: &str,
        in_progress: bool,
        error: Option<&str>,
    ) {
        let status = if in_progress {
            "in_progress"
        } else if error.is_some() {
            "failed"
        } else {
            "paired"
        };

        let mut patch = json!({
            "pairing_in_progress": in_progress,
            "pairing_status": status,
            "pairing_last_phase": phase,
            "pairing_last_result": if error.is_some() { "failed" } else if in_progress { "in_progress" } else { "success" },
        });

        if let Some(err) = error {
            patch["pairing_last_error"] = json!(err);
        } else {
            patch["pairing_last_error"] = Value::Null;
        }

        self.registry.state_touched(device_id);
        if let Err(e) = self
            .publisher
            .publish_state_partial(device_id, &patch)
            .await
        {
            warn!(device_id, bridge_id, error = %e, "Could not show the pairing progress of Hue bridge {bridge_id} on its device {device_id}: {e}. Pairing goes on; its state may show an older step");
        }

        let event = translator::bridge_pairing_event(
            self.publisher.plugin_id(),
            device_id,
            bridge_id,
            phase,
            if error.is_some() {
                Some(false)
            } else if in_progress {
                None
            } else {
                Some(true)
            },
            error,
        );
        if let Err(e) = self
            .publisher
            .publish_event("bridge_pairing_status", &event)
            .await
        {
            warn!(device_id, bridge_id, error = %e, "Could not send the bridge_pairing_status event for Hue bridge {bridge_id}: {e}. The event is dropped; pairing goes on");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_bridge() -> Bridge {
        let publisher = DevicePublisher::test_instance("plugin.hue");
        let bridge = BridgeTarget {
            name: "Test Bridge".to_string(),
            bridge_id: "bridge-1".to_string(),
            host: "127.0.0.1".to_string(),
            app_key: None,
            verify_tls: true,
            allow_self_signed: true,
        };
        Bridge::new(
            HuePluginConfig::default(),
            vec![bridge],
            publisher,
            std::sync::Arc::new(std::sync::Mutex::new(None)),
            plugin_sdk_rs::PluginStateWriter::test_instance("plugin.hue"),
            plugin_sdk_rs::PluginNotices::test_instance(),
            mpsc::channel(1).0,
        )
    }

    /// A bridge on a closed local port: every request is refused at once.
    /// Nothing real is contacted.
    fn unreachable_target(id: &str) -> BridgeTarget {
        BridgeTarget {
            name: format!("Bridge {id}"),
            bridge_id: id.to_string(),
            host: "127.0.0.1:1".to_string(),
            app_key: None,
            verify_tls: true,
            allow_self_signed: true,
        }
    }

    fn bridge_with(targets: Vec<BridgeTarget>) -> (Bridge, plugin_sdk_rs::PluginNotices) {
        let notices = plugin_sdk_rs::PluginNotices::test_instance();
        let bridge = Bridge::new(
            HuePluginConfig::default(),
            targets,
            // Its event loop is gone, so every publish fails — status
            // included, which also used to end the runtime.
            DevicePublisher::test_instance("plugin.hue"),
            std::sync::Arc::new(std::sync::Mutex::new(None)),
            plugin_sdk_rs::PluginStateWriter::test_instance("plugin.hue"),
            notices.clone(),
            mpsc::channel(1).0,
        );
        (bridge, notices)
    }

    async fn refresh_once(tx: &mpsc::Sender<RefreshRequest>) -> (usize, usize) {
        let (ptx, mut prx) = mpsc::channel(16);
        tx.send(RefreshRequest {
            progress: Some(ptx),
            force_republish: false,
        })
        .await
        .expect("runtime still running");
        loop {
            match tokio::time::timeout(Duration::from_secs(20), prx.recv()).await {
                Ok(Some(RefreshEvent::AllDone { ok, failed, .. })) => return (ok, failed),
                Ok(Some(_)) => continue,
                other => panic!("runtime stopped answering: {}", other.is_ok()),
            }
        }
    }

    /// The bug behind two `plugin.hue` clients in one process: a failed
    /// refresh (or status publish) ended `Bridge::run`, and `main` then
    /// connected again. The runtime must keep going instead.
    #[tokio::test]
    async fn run_keeps_going_after_refresh_and_status_failures() {
        let (bridge, notices) = bridge_with(vec![unreachable_target("b1")]);
        let (hc_tx, hc_rx) = mpsc::channel(4);
        let (refresh_tx, refresh_rx) = mpsc::channel(4);
        let (_new_tx, new_rx) = mpsc::channel(1);
        let (_unpair_tx, unpair_rx) = mpsc::channel(1);
        let (_stop_tx, stop_rx) = mpsc::channel(1);
        let run = tokio::spawn(bridge.run(hc_rx, refresh_rx, new_rx, unpair_rx, stop_rx));

        // Startup refresh, resync and heartbeat ticks have all fired and
        // failed by the time the first manual refresh is answered.
        assert_eq!(refresh_once(&refresh_tx).await, (0, 1));
        assert!(
            !run.is_finished(),
            "a failed refresh must not end the runtime"
        );
        assert_eq!(refresh_once(&refresh_tx).await, (0, 1));
        assert!(notices
            .current()
            .iter()
            .any(|n| n.code == "bridge_unreachable_b1"));

        // It ends when, and only when, its command channel closes.
        drop(hc_tx);
        let ended = tokio::time::timeout(Duration::from_secs(20), run)
            .await
            .expect("ends once commands stop")
            .unwrap();
        assert!(ended.is_ok());
    }

    /// A bridge's commands wait their turn in its own task, not in the
    /// runtime: queuing returns at once, and they reach the bridge and
    /// answer in the order they were asked.
    #[tokio::test]
    async fn a_bridges_commands_go_in_order_without_holding_the_runtime() {
        let (mut bridge, _notices) = bridge_with(vec![unreachable_target("b1")]);
        let mut done = bridge.command_done_rx.take().unwrap();
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let call = |n: u8, wait_ms: u64| -> CommandCall {
            let sent = sent.clone();
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                sent.lock().unwrap().push(n);
                Ok(())
            })
        };
        let asked = Instant::now();
        bridge.queue_command(
            "hue.b1_l",
            "b1",
            "first",
            call(1, 200),
            AfterCommand::Nothing,
            false,
        );
        bridge.queue_command(
            "hue.b1_l",
            "b1",
            "second",
            call(2, 0),
            AfterCommand::Nothing,
            false,
        );
        assert!(
            asked.elapsed() < Duration::from_millis(100),
            "queuing waits for nothing"
        );

        let a = tokio::time::timeout(Duration::from_secs(5), done.recv())
            .await
            .unwrap()
            .unwrap();
        let b = tokio::time::timeout(Duration::from_secs(5), done.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!((a.0.operation, b.0.operation), ("first", "second"));
        assert_eq!(*sent.lock().unwrap(), vec![1, 2], "sent in the order asked");
    }

    /// Asked to stop, the runtime answers and goes quiet, but does not end:
    /// ending would end the process before the SDK marks devices offline.
    #[tokio::test]
    async fn stopping_goes_quiet_and_answers() {
        let (bridge, _notices) = bridge_with(vec![unreachable_target("b1")]);
        let (_hc_tx, hc_rx) = mpsc::channel(4);
        let (_refresh_tx, refresh_rx) = mpsc::channel(4);
        let (_new_tx, new_rx) = mpsc::channel(1);
        let (_unpair_tx, unpair_rx) = mpsc::channel(1);
        let (stop_tx, stop_rx) = mpsc::channel(1);
        let run = tokio::spawn(bridge.run(hc_rx, refresh_rx, new_rx, unpair_rx, stop_rx));
        let (ack, done) = tokio::sync::oneshot::channel();
        stop_tx.send(ack).await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), done)
            .await
            .expect("answers")
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!run.is_finished(), "quiet, not ended");
        run.abort();
    }

    /// Removing a bridge stops following its event stream. The task used to
    /// run on until the plugin restarted — the plugin page does not restart
    /// it — reconnecting to a bridge nobody uses, and once the bridge was
    /// added again a second stream ran beside the new one, so every event (a
    /// button press too) arrived twice.
    #[tokio::test]
    async fn removing_a_bridge_stops_its_event_stream() {
        let mut target = unreachable_target("b1");
        target.app_key = Some("key".into());
        let (mut bridge, _) = bridge_with(vec![target]);
        let (tx, mut rx) = mpsc::channel(4);
        let api = bridge.apis[0].clone();
        bridge.start_eventstream(&api, &tx);
        drop(tx);

        let outcome = bridge.unpair("b1").await;
        assert!(outcome.matched);

        // Once its task has stopped nothing holds a sender, and the channel
        // closes; a task still running keeps it open.
        let closed = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        assert!(
            matches!(closed, Ok(None)),
            "the removed bridge's event stream is still running"
        );
    }

    #[tokio::test]
    async fn a_failed_refresh_from_the_event_stream_is_absorbed() {
        let (mut bridge, notices) = bridge_with(vec![unreachable_target("b1")]);
        // Returns `()`: there is no error left to end the runtime with.
        bridge
            .handle_signal(EventstreamSignal::Refresh {
                bridge_id: "b1".into(),
                reason: "test".into(),
            })
            .await;
        // The read runs in the background; its answer is applied when it
        // comes back.
        let (id, seq, fetched) = bridge
            .read_done_rx
            .as_mut()
            .expect("the runtime has not taken it")
            .recv()
            .await
            .expect("the read answers");
        bridge.finish_background_read(id, seq, fetched).await;
        assert!(notices
            .current()
            .iter()
            .any(|n| n.code == "bridge_unreachable_b1"));
        let diag = bridge.diagnostics.current();
        assert_eq!(diag["bridges"]["b1"]["reachable"], false);
    }

    #[test]
    fn one_unreachable_bridge_is_a_warning_while_another_answers_and_an_error_when_none_do() {
        use plugin_sdk_rs::types::NoticeLevel;
        let (mut bridge, notices) =
            bridge_with(vec![unreachable_target("b1"), unreachable_target("b2")]);
        bridge
            .reachability
            .insert("b1".into(), Some("timed out".into()));
        bridge.reachability.insert("b2".into(), None);
        bridge.update_reachability_notices();
        let cur = notices.current();
        assert_eq!(cur.len(), 1);
        assert_eq!(cur[0].code, "bridge_unreachable_b1");
        assert_eq!(cur[0].level, NoticeLevel::Warning);

        bridge
            .reachability
            .insert("b2".into(), Some("timed out".into()));
        bridge.update_reachability_notices();
        let cur = notices.current();
        assert_eq!(cur.len(), 2);
        assert!(cur.iter().all(|n| n.level == NoticeLevel::Error));

        // Both back: both cleared.
        bridge.reachability.insert("b1".into(), None);
        bridge.reachability.insert("b2".into(), None);
        bridge.update_reachability_notices();
        assert!(notices.current().is_empty());
    }

    #[test]
    fn at_startup_the_first_bridge_down_is_a_warning_until_every_bridge_is_tried() {
        use plugin_sdk_rs::types::NoticeLevel;
        let (mut bridge, notices) =
            bridge_with(vec![unreachable_target("b1"), unreachable_target("b2")]);
        // b1 tried and down; b2 not tried yet: unknown, not down.
        bridge
            .reachability
            .insert("b1".into(), Some("timed out".into()));
        bridge.update_reachability_notices();
        let cur = notices.current();
        assert_eq!(cur.len(), 1);
        assert_eq!(cur[0].level, NoticeLevel::Warning);
        // b2 answers: still a warning.
        bridge.reachability.insert("b2".into(), None);
        bridge.update_reachability_notices();
        assert_eq!(notices.current()[0].level, NoticeLevel::Warning);

        // The other way: b2, when its turn comes, is down too: an error.
        let (mut bridge, notices) =
            bridge_with(vec![unreachable_target("b1"), unreachable_target("b2")]);
        bridge
            .reachability
            .insert("b1".into(), Some("timed out".into()));
        bridge.update_reachability_notices();
        bridge
            .reachability
            .insert("b2".into(), Some("timed out".into()));
        bridge.update_reachability_notices();
        let cur = notices.current();
        assert_eq!(cur.len(), 2);
        assert!(cur.iter().all(|n| n.level == NoticeLevel::Error));
    }

    #[test]
    fn an_event_stream_down_five_minutes_on_an_answering_bridge_warns() {
        let (mut bridge, notices) = bridge_with(vec![unreachable_target("b1")]);
        bridge.reachability.insert("b1".into(), None);
        let t0 = Instant::now();
        bridge.note_stream("b1", false, t0);
        bridge.update_stream_notices(t0 + Duration::from_secs(4 * 60));
        assert!(notices.current().is_empty(), "not yet");
        bridge.update_stream_notices(t0 + Duration::from_secs(5 * 60));
        let cur = notices.current();
        assert_eq!(cur.len(), 1);
        assert_eq!(cur[0].code, "event_stream_down_b1");
        assert_eq!(cur[0].level, plugin_sdk_rs::types::NoticeLevel::Warning);
        // Word for word the same a few minutes on, so it is not re-raised
        // every minute.
        bridge.update_stream_notices(t0 + Duration::from_secs(9 * 60));
        assert_eq!(notices.current()[0].message, cur[0].message);
        assert!(cur[0].message.contains("more than 5 minutes"));
        // A second "down" does not restart the clock.
        bridge.note_stream("b1", false, t0 + Duration::from_secs(5 * 60));
        assert_eq!(notices.current().len(), 1);
        bridge.note_stream("b1", true, t0 + Duration::from_secs(6 * 60));
        assert!(notices.current().is_empty());
    }
    #[test]
    fn validates_motion_sensitivity_only_for_motion() {
        let cmd = AccessoryCommand {
            enabled: None,
            motion_sensitivity: Some(1),
        };

        assert!(Bridge::validate_accessory_command("motion", &cmd).is_ok());
        assert!(Bridge::validate_accessory_command("temperature", &cmd).is_err());
    }

    #[test]
    fn motion_sensitivity_fits_the_sensors_own_range() {
        let binding = |max| RegisteredAux {
            bridge_id: "b1".into(),
            resource_type: "motion".into(),
            resource_rid: "m1".into(),
            publish_device_id: "hue.b1_m1".into(),
            motion_sensitivity_max: max,
        };
        let asked = |s| AccessoryCommand {
            enabled: None,
            motion_sensitivity: Some(s),
        };
        let fit =
            |max, s| Bridge::fit_accessory_command(&binding(max), asked(s)).motion_sensitivity;
        // A newer sensor goes to 4; the old fixed 2 cut it short.
        assert_eq!(fit(Some(4), 4), Some(4));
        assert_eq!(fit(Some(4), 9), Some(4));
        assert_eq!(fit(Some(2), 4), Some(2));
        // Not said: the bridge decides, and refuses out loud.
        assert_eq!(fit(None, 3), Some(3));

        let mut aux = crate::hue::models::HueAuxDevice {
            bridge_id: "b1".into(),
            area: None,
            owner_rid: "d1".into(),
            resource_type: "motion".into(),
            resource_id: "m1".into(),
            device_id: "hue.b1_m1".into(),
            name: "Hall".into(),
            attributes: json!({ "motion_sensitivity_max": 4 }),
        };
        let caps = translator::aux_capabilities(&aux);
        assert_eq!(caps["motion_sensitivity"]["maximum"], json!(4));
        aux.attributes = json!({});
        let caps = translator::aux_capabilities(&aux);
        assert_eq!(caps["motion_sensitivity"]["maximum"], json!(2));
    }

    #[test]
    fn validates_enabled_resource_support() {
        let cmd = AccessoryCommand {
            enabled: Some(true),
            motion_sensitivity: None,
        };

        assert!(Bridge::validate_accessory_command("motion", &cmd).is_ok());
        assert!(Bridge::validate_accessory_command("light_level", &cmd).is_ok());
        assert!(Bridge::validate_accessory_command("device_power", &cmd).is_err());
    }

    #[test]
    fn rejects_empty_accessory_command() {
        let cmd = AccessoryCommand {
            enabled: None,
            motion_sensitivity: None,
        };
        assert!(Bridge::validate_accessory_command("motion", &cmd).is_err());
    }

    #[test]
    fn recognizes_own_device_ids_even_without_a_binding() {
        // A grouped light dropped from config keeps its registration in
        // homeCore and still routes commands here.  It must be recognized as
        // ours so the command is reported rather than silently discarded.
        // Any bridge of this instance's.
        assert!(Bridge::is_own_device_id("hue.001788fffe6841b3"));
        assert!(Bridge::is_own_device_id(
            "hue.001788fffe6841b3_03113f8a-204d-4887-b9a0-00d385620886"
        ));
        assert!(Bridge::is_own_device_id("hue.ecb5fafffe0a1b2c_f891081e"));
        assert!(!Bridge::is_own_device_id("hue-2.001788fffe6841b3"));
        assert!(!Bridge::is_own_device_id("lutron.72"));
        assert!(!Bridge::is_own_device_id("caseta_10"));
        // An id without an instance is never this plugin's.
        assert!(!Bridge::is_own_device_id(
            "hue_001788fffe6841b3_light_03113f8a"
        ));
    }

    #[test]
    fn classifies_common_command_errors() {
        assert_eq!(
            Bridge::classify_command_error(Some("unsupported target type")),
            Some("unsupported_target_type")
        );
        assert_eq!(
            Bridge::classify_command_error(Some("unknown device_id")),
            Some("unknown_device")
        );
        assert_eq!(
            Bridge::classify_command_error(Some(
                "motion_sensitivity is only supported for motion resources"
            )),
            Some("unsupported_field_for_resource")
        );
        assert_eq!(
            Bridge::classify_command_error(Some("the Hue bridge is not answering")),
            Some("unavailable")
        );
        assert_eq!(
            Bridge::classify_command_error(Some(
                "not sent: the Hue bridge took too long to get to it"
            )),
            Some("timeout")
        );
        assert_eq!(
            Bridge::classify_command_error(Some("that is not one of this bridge's scenes")),
            Some("not_found")
        );
        assert_eq!(
            Bridge::classify_command_error(Some("empty light command")),
            Some("empty_command")
        );
        assert_eq!(
            Bridge::classify_command_error(Some("identify must be true when provided")),
            Some("invalid_field_value")
        );
        assert_eq!(
            Bridge::classify_command_error(Some("missing entertainment config_id")),
            Some("missing_required_field")
        );
        assert_eq!(Bridge::classify_command_error(None), None);
        // What the parser refuses, each with its own code.
        for (payload, code) in [
            (json!({ "action": "rename" }), "missing_required_field"),
            (json!({ "action": "frobnicate" }), "unknown_action"),
            (json!({ "brightness_pct": "50" }), "invalid_command"),
        ] {
            let PluginCommand::Invalid(why) = parse_homecore_command(payload.clone()) else {
                panic!("{payload} is refused");
            };
            assert_eq!(
                Bridge::classify_command_error(Some(&why)),
                Some(code),
                "{payload}"
            );
        }
    }

    #[test]
    fn fallback_ratio_pct_handles_edge_and_normal_cases() {
        assert_eq!(Bridge::fallback_ratio_pct(0, 0), 0.0);
        assert_eq!(Bridge::fallback_ratio_pct(10, 0), 0.0);
        assert_eq!(Bridge::fallback_ratio_pct(0, 5), 100.0);
        assert_eq!(Bridge::fallback_ratio_pct(3, 1), 25.0);
    }

    #[test]
    fn detects_link_button_not_pressed_errors() {
        assert!(Bridge::is_link_button_not_pressed_error(
            "Hue pairing failed: link button not pressed"
        ));
        assert!(Bridge::is_link_button_not_pressed_error(
            "LINK BUTTON NOT PRESSED"
        ));
        assert!(!Bridge::is_link_button_not_pressed_error(
            "connection timeout"
        ));
    }

    #[test]
    fn fallback_refresh_is_debounced_per_bridge() {
        let mut bridge = test_bridge();

        assert!(bridge.should_run_fallback_refresh("bridge-1"));
        assert!(!bridge.should_run_fallback_refresh("bridge-1"));
        assert!(bridge.should_run_fallback_refresh("bridge-2"));
    }

    #[test]
    fn validates_entertainment_target_type() {
        assert!(Bridge::validate_entertainment_target("entertainment_configuration").is_ok());
        assert!(Bridge::validate_entertainment_target("motion").is_err());
    }

    #[test]
    fn validates_entertainment_command_config_id() {
        assert!(Bridge::validate_entertainment_command(None).is_ok());
        assert!(Bridge::validate_entertainment_command(Some("cfg-1")).is_ok());
        assert!(Bridge::validate_entertainment_command(Some("   ")).is_err());
    }

    #[test]
    fn validates_light_command_non_empty() {
        let binding = RegisteredLight {
            bridge_id: "b1".to_string(),
            light_rid: "l1".to_string(),
            supports_gradient: true,
            supports_identify: true,
            effect_values: vec!["candle".to_string()],
            mirek_range: Some((153, 500)),
        };

        let empty = LightCommand::default();
        assert!(Bridge::validate_light_command(&binding, &empty).is_err());

        let with_effect = LightCommand {
            effect: Some("candle".to_string()),
            ..Default::default()
        };
        assert!(Bridge::validate_light_command(&binding, &with_effect).is_ok());

        let with_identify = LightCommand {
            identify: Some(true),
            ..Default::default()
        };
        assert!(Bridge::validate_light_command(&binding, &with_identify).is_ok());
    }

    #[test]
    fn validates_light_command_against_supported_capabilities() {
        let binding = RegisteredLight {
            bridge_id: "b1".to_string(),
            light_rid: "l1".to_string(),
            supports_gradient: false,
            supports_identify: false,
            effect_values: vec!["prism".to_string()],
            mirek_range: None,
        };

        let gradient = LightCommand {
            gradient_points: Some(vec![(0.1, 0.2)]),
            ..Default::default()
        };
        assert!(Bridge::validate_light_command(&binding, &gradient).is_err());

        let identify = LightCommand {
            identify: Some(true),
            ..Default::default()
        };
        assert!(Bridge::validate_light_command(&binding, &identify).is_err());

        let invalid_effect = LightCommand {
            effect: Some("candle".to_string()),
            ..Default::default()
        };
        assert!(Bridge::validate_light_command(&binding, &invalid_effect).is_err());

        let invalid_identify = LightCommand {
            identify: Some(false),
            ..Default::default()
        };
        assert!(Bridge::validate_light_command(&binding, &invalid_identify).is_err());

        // No colour temperature on this lamp: said, not sent.
        let warm = LightCommand {
            color_temp_mirek: Some(300),
            ..Default::default()
        };
        assert!(Bridge::validate_light_command(&binding, &warm).is_err());
    }

    #[test]
    fn colour_temperature_fits_the_lamps_own_range() {
        // A lamp that goes from 6535 K down to 2200 K only.
        let binding = RegisteredLight {
            bridge_id: "b1".to_string(),
            light_rid: "l1".to_string(),
            supports_gradient: false,
            supports_identify: false,
            effect_values: vec![],
            mirek_range: Some((153, 454)),
        };
        let fit = |m: u16| {
            let c = LightCommand {
                color_temp_mirek: Some(m),
                ..Default::default()
            };
            Bridge::validate_light_command(&binding, &c)
                .unwrap()
                .color_temp_mirek
        };
        assert_eq!(fit(500), Some(454));
        assert_eq!(fit(300), Some(300));
        assert_eq!(fit(153), Some(153));

        let mut light = crate::hue::models::HueLight::sample();
        light.mirek_min = Some(153);
        light.mirek_max = Some(454);
        assert_eq!(RegisteredLight::mirek_range_of(&light), Some((153, 454)));
        light.mirek_max = None;
        assert_eq!(RegisteredLight::mirek_range_of(&light), Some((153, 500)));
        light.supports_color_temp = false;
        assert_eq!(RegisteredLight::mirek_range_of(&light), None);
    }

    #[test]
    fn validates_grouped_light_command_supported_fields_only() {
        let ok = LightCommand {
            on: Some(true),
            ..Default::default()
        };
        assert!(Bridge::validate_grouped_light_command(&ok).is_ok());

        let unsupported = LightCommand {
            effect: Some("candle".to_string()),
            ..Default::default()
        };
        assert!(Bridge::validate_grouped_light_command(&unsupported).is_err());
    }
}

#[cfg(test)]
mod bridge_scope_tests {
    use crate::hue::ids;
    use crate::hue::models::BridgeTarget;

    /// A bridge's devices are its own id and those starting with it, and no
    /// other bridge's on the same instance (one bridge id may be the start of
    /// another's), and never an id without an instance.
    #[test]
    fn a_bridges_devices_are_its_own_only() {
        let target = |id: &str| BridgeTarget {
            name: id.into(),
            bridge_id: id.into(),
            host: "h".into(),
            app_key: None,
            verify_tls: false,
            allow_self_signed: false,
        };
        let a = target("001788FFFE68");
        let longer = target("001788FFFE6841");
        let bridge = a.device_id();
        assert_eq!(bridge, "hue.001788fffe68");
        for rid in ["L1", "g", "s", "m"] {
            let id = a.resource_device_id(rid);
            assert!(ids::belongs_to_bridge(&id, &bridge), "{id}");
            assert!(!ids::belongs_to_bridge(
                &longer.resource_device_id(rid),
                &bridge
            ));
        }
        assert!(ids::belongs_to_bridge(&bridge, &bridge));
        assert!(!ids::belongs_to_bridge(&longer.device_id(), &bridge));
        assert!(!ids::belongs_to_bridge(
            "hue_001788fffe68_light_l1",
            &bridge
        ));
    }
}
