//! Main bridge event loop.
//!
//! Maintains the LIP TCP connection, translates events in both directions,
//! and manages hold timers for keypad buttons.
//!
//! Reconnection is handled internally: on any LIP error `run_once` returns
//! Err and the outer loop in `run` reconnects with exponential backoff.

use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info, warn};

use crate::config::{DeviceKind, LutronConfig};
use crate::devices::{DeviceEntry, SceneEntry, TimeclockEntry};
use crate::lip::connection::{connect, send_cmd, send_keepalive, LipReader};
use crate::lip::liveness::{Liveness, KEEPALIVE_REPLY};
use crate::lip::protocol::{
    button_for_led_component, cmd_device_action, cmd_timeclock_enable, cmd_timeclock_execute,
    error_words, is_led_state, led_component_for_button, led_component_for_phantom_button,
    query_device_led, query_output, DeviceAction, LipMessage, OccupancyState, OutputAction,
    LED_COMPONENT_OFFSET, PHANTOM_LED_COMPONENT_OFFSET, QUERY_TIME,
};
use plugin_sdk_rs::types::PluginNotice;
use plugin_sdk_rs::{DevicePublisher, PluginNotices, PluginStateWriter};

/// Why a command was not sent while there is no session.
const REPEATER_AWAY: &str = "The Main Repeater is not connected, so this was not sent";

/// Why a command was not done: a `cmd/result` code, and words for the person
/// running the house.
type Failure = (&'static str, String);

/// How a command went: `Err` when it was not done.
type Outcome = Result<Reply, Failure>;

/// A command that went well so far.
#[derive(Debug)]
enum Reply {
    /// Done here; nothing went to the repeater.
    Done,
    /// Lines went to the repeater. Whether it took them is known once it has
    /// answered the [`Fence`] sent after them; if it refused, `Revert` puts
    /// back what was published for it ahead of that.
    Sent(Option<Revert>),
}

/// What a refused command's early publish is put back to.
#[derive(Debug, Clone, Copy)]
enum Revert {
    /// The timeclock event (index) was enabled or not before.
    Timeclock(usize, bool),
    /// The scene (index) was active or not before.
    Scene(usize, bool),
}

/// A command from homeCore being answered: its device, and its own id
/// (`_hc.command_id`), which the answer names.
#[derive(Debug, Clone)]
struct Asked {
    hc_id: String,
    command_id: Option<String>,
}

impl Asked {
    fn of(hc_id: String, payload: &serde_json::Value) -> Self {
        Self {
            command_id: plugin_sdk_rs::command_id(payload).map(str::to_string),
            hc_id,
        }
    }
}

/// A `?SYSTEM,1` sent after some lines, and what it is for.
///
/// The repeater says nothing about a line that worked, and `~ERROR,N` for one
/// it refused — without naming the line. It works through its lines in order,
/// so an error that comes before a fence's `~SYSTEM` answer belongs to the
/// lines sent before that fence and after the one ahead of it. A fence after
/// every command, the startup queries and each keepalive keeps every error
/// with what caused it, and the command is answered only then: `ok` because
/// the repeater took it, not because it was written to a socket.
#[derive(Debug)]
struct Fence {
    /// The command it closes; `None` for the plugin's own lines.
    asked: Option<Asked>,
    sent: std::time::Instant,
    /// The repeater's first `~ERROR` against these lines.
    error: Option<Failure>,
    revert: Option<Revert>,
}

/// A hold timer ran out: the keypad, the button, and which press it timed.
type HoldFired = (u32, u32, u64);

fn invalid(words: impl Into<String>) -> Outcome {
    Err(("invalid_params", words.into()))
}

fn unsent() -> Outcome {
    Err((
        "unreachable",
        "It could not be sent to the Main Repeater".into(),
    ))
}

/// What a command still waiting is told when its session ends.
const DROPPED: &str = "The connection to the Main Repeater dropped before it confirmed this";

// ---------------------------------------------------------------------------
// Bridge
// ---------------------------------------------------------------------------

pub struct Bridge {
    /// integration_id → device
    devices: HashMap<u32, DeviceEntry>,
    /// hc_id → integration_id (for routing homeCore commands)
    hc_to_id: HashMap<String, u32>,
    /// Scenes list
    scenes: Vec<SceneEntry>,
    /// hc_id → scene index
    hc_to_scene: HashMap<String, usize>,
    /// Timeclock events list
    time_clocks: Vec<TimeclockEntry>,
    /// hc_id → timeclock index
    hc_to_tc: HashMap<String, usize>,
    /// (main_repeater_id, button_component) → scene index
    repeater_button_to_scene: HashMap<(u32, u32), usize>,
    /// Active hold timers: (keypad_integration_id, button_component) → cancel sender
    hold_timers: HashMap<(u32, u32), (u64, oneshot::Sender<()>)>,
    /// Presses counted, so a hold timer names the press it belongs to.
    presses: u64,
    /// Buttons pressed (or held) and not yet released: (keypad, button).
    down: std::collections::HashSet<(u32, u32)>,
    /// Fences sent and not yet answered, oldest first.
    fences: std::collections::VecDeque<Fence>,
    /// The repeater has answered a time query this session.
    time_answered: bool,
    /// This repeater doesn't answer time queries: commands are answered
    /// when sent (no fences) and the keepalive asks a zone's level instead.
    /// Per session: a session that died just after login looks the same for
    /// a moment, and must not cost the next one its error reporting.
    no_fences: bool,
    publisher: DevicePublisher,
    lutron_cfg: LutronConfig,
    global_fade: f64,
    hold_threshold_ms: u64,
    /// What to tell the operator on the plugin page when the repeater is not
    /// answering. The reconnect loop below is silent apart from a log line, so
    /// without this the plugin reads "active" while controlling nothing.
    notices: PluginNotices,
    /// Whether the session is up, for the plugin page's `status` action.
    link: crate::ui_actions::LinkHandle,
    /// Keeps the household's button names in the learned state.
    state_writer: PluginStateWriter,
}

impl Bridge {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        devices: Vec<DeviceEntry>,
        scenes: Vec<SceneEntry>,
        time_clocks: Vec<TimeclockEntry>,
        publisher: DevicePublisher,
        lutron_cfg: LutronConfig,
        notices: PluginNotices,
        link: crate::ui_actions::LinkHandle,
        state_writer: PluginStateWriter,
    ) -> Self {
        let global_fade = lutron_cfg.default_fade_secs;
        let hold_threshold_ms = lutron_cfg.hold_threshold_ms;

        let mut dev_map = HashMap::new();
        let mut hc_to_id = HashMap::new();
        for dev in devices {
            hc_to_id.insert(dev.hc_id.clone(), dev.config.integration_id);
            dev_map.insert(dev.config.integration_id, dev);
        }

        let mut hc_to_scene = HashMap::new();
        let mut repeater_button_to_scene = HashMap::new();
        let mut scene_list = Vec::new();
        for (i, s) in scenes.into_iter().enumerate() {
            hc_to_scene.insert(s.hc_id.clone(), i);
            repeater_button_to_scene
                .insert((s.config.main_repeater_id, s.config.button_component), i);
            scene_list.push(s);
        }

        let mut hc_to_tc = HashMap::new();
        let mut tc_list = Vec::new();
        for (i, tc) in time_clocks.into_iter().enumerate() {
            hc_to_tc.insert(tc.hc_id.clone(), i);
            tc_list.push(tc);
        }

        Self {
            devices: dev_map,
            hc_to_id,
            scenes: scene_list,
            hc_to_scene,
            repeater_button_to_scene,
            time_clocks: tc_list,
            hc_to_tc,
            hold_timers: HashMap::new(),
            presses: 0,
            down: std::collections::HashSet::new(),
            fences: std::collections::VecDeque::new(),
            time_answered: false,
            no_fences: false,
            publisher,
            lutron_cfg,
            global_fade,
            hold_threshold_ms,
            notices,
            link,
            state_writer,
        }
    }

    // -----------------------------------------------------------------------
    // Outer reconnect loop
    // -----------------------------------------------------------------------

    pub async fn run(
        mut self,
        mut homecore_rx: mpsc::Receiver<(String, serde_json::Value)>,
        mut learned_rx: mpsc::UnboundedReceiver<serde_json::Value>,
    ) {
        // At least a second: a hand-edited 0 would double to 0 for ever and
        // reconnect in a hot loop.
        let base = Duration::from_secs(self.lutron_cfg.reconnect_delay_secs.max(1));
        let mut backoff = base;

        loop {
            // While there is no session nothing waits for one: a command
            // that arrives is refused, never sent late — a garage door that
            // opens minutes after someone gave up on it is worse than an error.
            let mut was_up = false;
            let ended = match self.connect_refusing(&mut homecore_rx).await {
                None => Ok(()),
                Some(Err(e)) => Err(e),
                Some(Ok((reader, write_tx))) => {
                    was_up = true;
                    self.run_once(reader, write_tx, &mut homecore_rx, &mut learned_rx)
                        .await
                }
            };
            if was_up {
                // It connected and logged in: this is a fresh failure, not
                // the next of a run of them.
                backoff = base;
            }
            // Commands still waiting for the repeater's word: it will not
            // come now, and the next session starts with nothing in flight.
            for f in std::mem::take(&mut self.fences) {
                if let Some(asked) = f.asked {
                    let hc_id = asked.hc_id.as_str();
                    warn!(
                        hc_id,
                        "The session with the Main Repeater ended before it confirmed a command for {hc_id}; the command is reported to homeCore as unreachable and not retried"
                    );
                    self.answer(&asked, Err(("unreachable", DROPPED.into())))
                        .await;
                }
            }
            match ended {
                Ok(()) => {
                    // homeCore channel closed — clean shutdown
                    info!(
                        host = %self.lutron_cfg.host,
                        "homeCore's command channel closed, so the plugin is stopping and the session with the Main Repeater at {} is ended",
                        self.lutron_cfg.host
                    );
                    return;
                }
                Err(e) => {
                    crate::ui_actions::lost(&self.link, &e.to_string());
                    error!(
                        host = %self.lutron_cfg.host,
                        port = self.lutron_cfg.port,
                        error = %e,
                        backoff_secs = backoff.as_secs(),
                        "Lost or could not open the session with the Main Repeater at {}:{}: {e}. Every device, scene and timeclock event is marked offline; reconnecting in {} s",
                        self.lutron_cfg.host,
                        self.lutron_cfg.port,
                        backoff.as_secs()
                    );
                    // Every load, scene and keypad this plugin owns is now
                    // inert. That is worth a page-level notice, not just a log
                    // line that scrolls: the plugin stays "active" throughout.
                    self.notices.raise(
                        PluginNotice::error(
                            "repeater_unreachable",
                            format!(
                                "Cannot reach the Main Repeater at {}:{} — {e}. Lights, \
                                 scenes and keypads served by this plugin will not respond.",
                                self.lutron_cfg.host, self.lutron_cfg.port
                            ),
                        )
                        .with_remedy(
                            "Check that the repeater is powered and on the network, that \
                             [lutron].host is its address, and that Telnet Support is \
                             enabled in the RadioRA 2 software's Integration tab — the \
                             plugin speaks LIP on port 23.",
                        ),
                    );
                    // Nothing served through the repeater can be reached
                    // until it is back; registration says online again then.
                    for id in self.all_ids() {
                        if let Err(e) = self.publisher.publish_availability(&id, false).await {
                            warn!(
                                hc_id = %id,
                                error = %e,
                                "Could not mark {id} offline in homeCore after the repeater connection was lost: {e}. It shows online until the next availability update gets through"
                            );
                        }
                    }
                    // Cancel any pending hold timers before reconnecting
                    self.hold_timers.clear();
                    self.let_go_of_buttons().await;
                    if self.wait_refusing(backoff, &mut homecore_rx).await {
                        info!(
                            host = %self.lutron_cfg.host,
                            "homeCore's command channel closed while waiting to reconnect to the Main Repeater at {}, so the plugin is stopping",
                            self.lutron_cfg.host
                        );
                        return;
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(60));
                }
            }
        }
    }

    /// Connect and log in, refusing every command that arrives meanwhile.
    /// `None` when homeCore's channel closed.
    async fn connect_refusing(
        &mut self,
        homecore_rx: &mut mpsc::Receiver<(String, serde_json::Value)>,
    ) -> Option<anyhow::Result<(LipReader, mpsc::Sender<String>)>> {
        let cfg = self.lutron_cfg.clone();
        let connecting = connect(&cfg.host, cfg.port, &cfg.username, &cfg.password);
        tokio::pin!(connecting);
        loop {
            tokio::select! {
                r = &mut connecting => return Some(r),
                cmd = homecore_rx.recv() => match cmd {
                    Some((hc_id, payload)) => {
                        self.refuse(&Asked::of(hc_id, &payload), REPEATER_AWAY).await
                    }
                    None => return None,
                },
            }
        }
    }

    /// Wait out a backoff, refusing every command that arrives meanwhile.
    /// True when homeCore's channel closed.
    async fn wait_refusing(
        &mut self,
        delay: Duration,
        homecore_rx: &mut mpsc::Receiver<(String, serde_json::Value)>,
    ) -> bool {
        let until = tokio::time::sleep(delay);
        tokio::pin!(until);
        loop {
            tokio::select! {
                _ = &mut until => return false,
                cmd = homecore_rx.recv() => match cmd {
                    Some((hc_id, payload)) => {
                        self.refuse(&Asked::of(hc_id, &payload), REPEATER_AWAY).await
                    }
                    None => return true,
                },
            }
        }
    }

    /// A command not sent: say so on `cmd/result`, for one of ours.
    async fn refuse(&self, asked: &Asked, why: &str) {
        let hc_id = asked.hc_id.as_str();
        warn!(
            hc_id,
            why,
            "Refused a command for {hc_id}: {why}. Reported to homeCore as unreachable; it is not retried"
        );
        self.answer(asked, Err(("unreachable", why.to_string())))
            .await;
    }

    /// Say how a command went on `cmd/result`, once, for one of ours.
    async fn answer(&self, asked: &Asked, outcome: Result<(), Failure>) {
        let hc_id = asked.hc_id.as_str();
        if !self.knows(hc_id) {
            return;
        }
        let mut result = match &outcome {
            Ok(()) => plugin_sdk_rs::CommandResult::ok(),
            Err((code, words)) => plugin_sdk_rs::CommandResult::failed(*code, words.as_str()),
        };
        result.command_id = asked.command_id.clone();
        if let Err(e) = self.publisher.publish_command_result(hc_id, &result).await {
            warn!(
                hc_id,
                error = %e,
                "Could not publish the result of a command for {hc_id} to homeCore: {e}. The caller is not told how it went"
            );
        }
    }

    /// Follow lines just sent with a fence, so the repeater's verdict on
    /// them is known. For a command, its answer waits until then.
    async fn fence(
        &mut self,
        write_tx: &mpsc::Sender<String>,
        asked: Option<Asked>,
        revert: Option<Revert>,
    ) {
        if self.no_fences {
            // Nothing will say how it went: sent is as far as can be known.
            if let Some(asked) = &asked {
                self.answer(asked, Ok(())).await;
            }
            return;
        }
        if let Err(e) = send_cmd(write_tx, QUERY_TIME).await {
            warn!(
                hc_id = ?asked.as_ref().map(|a| &a.hc_id),
                error = %e,
                "Could not send the time query (?SYSTEM,1) that tells whether the Main Repeater took the lines just sent: {e}. The connection is going down; any command waiting on it is reported unreachable"
            );
            if let Some(asked) = &asked {
                self.answer(asked, Err(("unreachable", DROPPED.into())))
                    .await;
            }
            return;
        }
        self.fences.push_back(Fence {
            asked,
            sent: std::time::Instant::now(),
            error: None,
            revert,
        });
    }

    /// The repeater has gone quiet with fences waiting and has never answered
    /// a time query this session: take it for one that doesn't, rather than
    /// end every session over it. Each waiting command gets what is known
    /// (an error the repeater sent, else ok), and from now on commands are
    /// answered when sent, as before fences existed.
    async fn stop_fencing(&mut self) {
        warn!(
            host = %self.lutron_cfg.host,
            waiting = self.fences.len(),
            "The Main Repeater at {} has not answered a time query (?SYSTEM,1) this session, so it is taken not to support them: for the rest of the session commands are reported done when sent, and a refusal cannot be tied to its command",
            self.lutron_cfg.host
        );
        self.no_fences = true;
        for f in std::mem::take(&mut self.fences) {
            if let Some(asked) = f.asked {
                match f.error {
                    None => self.answer(&asked, Ok(())).await,
                    Some(failure) => {
                        if let Some(r) = f.revert {
                            self.revert(r).await;
                        }
                        self.answer(&asked, Err(failure)).await;
                    }
                }
            }
        }
    }

    /// A line the repeater always answers, for the keepalive once it is
    /// known not to answer time queries: a zone's level.
    fn level_query(&self) -> Option<String> {
        self.devices
            .values()
            .filter(|d| d.is_output())
            .map(|d| d.config.integration_id)
            .min()
            .map(query_output)
    }

    /// The repeater answered the oldest fence: everything before it is done.
    async fn settle_fence(&mut self) {
        let Some(f) = self.fences.pop_front() else {
            // The keepalive of an earlier session, or a time query someone
            // else asked: nothing here is waiting on it.
            debug!("A time answer with no fence waiting");
            return;
        };
        let Some(asked) = f.asked else {
            if let Some((_, words)) = f.error {
                warn!(
                    error = %words,
                    "The Main Repeater refused a line the plugin sent on its own account (a state query or keepalive): {words}. Nothing else is done about it"
                );
            }
            return;
        };
        let hc_id = asked.hc_id.as_str();
        match f.error {
            None => self.answer(&asked, Ok(())).await,
            Some(failure) => {
                warn!(
                    hc_id,
                    error = %failure.1,
                    "The Main Repeater refused a command for {hc_id}: {}. Any state published ahead of it is put back, and the failure is reported to homeCore",
                    failure.1
                );
                if let Some(r) = f.revert {
                    self.revert(r).await;
                }
                self.answer(&asked, Err(failure)).await;
            }
        }
    }

    /// Put back what was published for a command the repeater refused.
    async fn revert(&mut self, r: Revert) {
        let (hc_id, patch) = match r {
            Revert::Timeclock(i, was) => {
                self.time_clocks[i].enabled = was;
                (
                    self.time_clocks[i].hc_id.clone(),
                    serde_json::json!({ "enabled": was }),
                )
            }
            Revert::Scene(i, was) => {
                self.scenes[i].active = was;
                (
                    self.scenes[i].hc_id.clone(),
                    serde_json::json!({ "active": was }),
                )
            }
        };
        if let Err(e) = self.publisher.publish_state_partial(&hc_id, &patch).await {
            warn!(
                hc_id,
                error = %e,
                "The Main Repeater refused a command for {hc_id}, and the state published ahead of it could not be put back: {e}. homeCore shows the wrong state until the next change is heard"
            );
        }
    }

    /// The session ended with buttons down. Their release, if it came, went
    /// with the connection, so each would read "press" (or "hold") for good.
    /// Each goes back to `release` in its `button_N` — the state only, not
    /// the `released` event: nobody saw it let go, and a release automation
    /// should not run for a release that did not happen.
    async fn let_go_of_buttons(&mut self) {
        let mut down: Vec<(u32, u32)> = self.down.drain().collect();
        down.sort_unstable();
        for (keypad, button) in down {
            let Some(dev) = self.devices.get(&keypad) else {
                continue;
            };
            let hc_id = dev.hc_id.clone();
            warn!(
                hc_id,
                button,
                "Button {button} on {} ({hc_id}) was down when the session with the Main Repeater ended, so its release was never heard; it is shown released, without a released event",
                dev.config.name
            );
            let patch = serde_json::json!({ format!("button_{button}"): "release" });
            if let Err(e) = self.publisher.publish_state_partial(&hc_id, &patch).await {
                warn!(
                    hc_id,
                    button,
                    error = %e,
                    "Could not show button {button} on {hc_id} as released: {e}. It reads pressed in homeCore until the button is next used"
                );
            }
        }
    }

    /// Every device, scene and timeclock event this plugin publishes.
    fn all_ids(&self) -> Vec<String> {
        self.devices
            .values()
            .map(|d| d.hc_id.clone())
            .chain(self.scenes.iter().map(|s| s.hc_id.clone()))
            .chain(self.time_clocks.iter().map(|t| t.hc_id.clone()))
            .collect()
    }

    /// Whether `hc_id` is one of this plugin's devices, scenes or events.
    fn knows(&self, hc_id: &str) -> bool {
        self.hc_to_id.contains_key(hc_id)
            || self.hc_to_scene.contains_key(hc_id)
            || self.hc_to_tc.contains_key(hc_id)
    }

    // -----------------------------------------------------------------------
    // Single connection run (returns Err on any LIP failure)
    // -----------------------------------------------------------------------

    async fn run_once(
        &mut self,
        mut reader: LipReader,
        write_tx: mpsc::Sender<String>,
        homecore_rx: &mut mpsc::Receiver<(String, serde_json::Value)>,
        learned_rx: &mut mpsc::UnboundedReceiver<serde_json::Value>,
    ) -> anyhow::Result<()> {
        // Connected and logged in: whatever the last failure was, it is over.
        // Clearing here rather than in the caller means a repeater that drops
        // and recovers leaves nothing stale on the page.
        self.notices.clear("repeater_unreachable");
        crate::ui_actions::connected(&self.link);

        // Re-register all devices, scenes, and timeclock events with homeCore on every connection.
        // This ensures homeCore always has current device info (name, area, type)
        // from the config file, even after a homeCore restart.
        self.register_all_devices().await;

        // Each timeclock event as this plugin last left it (enabled at start).
        // The RA2 has no query command for individual event enabled state.
        self.publish_timeclock_initial_states().await;

        // Publish initial active=false for all scenes.  The RA2 main repeater may
        // not respond to LED queries for phantom buttons — unsolicited LED events
        // will update to true when scenes are actually activated.
        self.publish_scene_initial_states().await;

        // Query initial state for all controllable devices, fenced so that
        // an error against a query is not taken for the first command's.
        self.query_all_states(&write_tx).await;
        self.time_answered = false;
        self.no_fences = false;
        self.fence(&write_tx, None, None).await;

        // Channel for hold timer fire events: (keypad_id, button_component)
        let (hold_tx, mut hold_rx) = mpsc::channel::<HoldFired>(32);

        // Whether the repeater is still there: a half-open connection
        // otherwise looks connected for ~15 minutes.
        let mut alive = Liveness::new(std::time::Instant::now());
        let mut watch = tokio::time::interval(Duration::from_secs(1));
        watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        info!(
            host = %self.lutron_cfg.host,
            "Listening to the Main Repeater at {}: {} device(s), {} scene(s) and {} timeclock event(s) online, and each zone asked its level",
            self.lutron_cfg.host,
            self.devices.len(),
            self.scenes.len(),
            self.time_clocks.len()
        );

        loop {
            tokio::select! {
                // ── LIP events from the RA2 repeater ──────────────────────
                result = reader.read_message() => {
                    let msg = result?;
                    alive.heard(std::time::Instant::now());
                    self.handle_lip_message(msg, &write_tx, &hold_tx).await;
                }

                // ── Commands from homeCore ─────────────────────────────────
                cmd = homecore_rx.recv() => {
                    match cmd {
                        Some((hc_id, payload)) => {
                            let asked = Asked::of(hc_id.clone(), &payload);
                            match self.handle_homecore_command(&hc_id, payload, &write_tx).await {
                                Ok(Reply::Sent(revert)) => {
                                    self.fence(&write_tx, Some(asked), revert).await;
                                }
                                Ok(Reply::Done) => self.answer(&asked, Ok(())).await,
                                Err(failure) => self.answer(&asked, Err(failure)).await,
                            }
                        }
                        None => return Ok(()), // homeCore channel closed
                    }
                }

                // ── The learned state: the household's button names ────
                Some(doc) = learned_rx.recv() => {
                    self.adopt_button_names(&doc).await;
                }

                // ── Hold timer fired ──────────────────────────────────────
                Some(fired) = hold_rx.recv() => {
                    self.handle_hold_event(fired).await;
                }

                // ── Keepalive heartbeat ───────────────────────────────────
                _ = watch.tick() => {
                    let now = std::time::Instant::now();
                    if let Some(why) = alive.check(now) {
                        anyhow::bail!("{why}");
                    }
                    // A command the repeater has not worked through in this
                    // long will not be: the session is as good as gone.
                    // (A long run of startup queries is still being answered
                    // while lines keep arriving, so silence is what counts.)
                    if let Some(f) = self.fences.front() {
                        if now.duration_since(f.sent) > KEEPALIVE_REPLY
                            && alive.quiet_for(now) > KEEPALIVE_REPLY
                        {
                            if !self.time_answered {
                                // Never once answered: a repeater that
                                // doesn't, not a dead session.
                                self.stop_fencing().await;
                                alive.heard(now);
                            } else {
                                anyhow::bail!(
                                    "the repeater didn't answer within {} s",
                                    KEEPALIVE_REPLY.as_secs()
                                );
                            }
                        }
                    }
                    if alive.keepalive_due(now) {
                        if self.no_fences {
                            match self.level_query() {
                                Some(q) => send_cmd(&write_tx, &q).await?,
                                None => send_keepalive(&write_tx).await?,
                            }
                        } else {
                            send_keepalive(&write_tx).await?;
                            self.fences.push_back(Fence {
                                asked: None,
                                sent: now,
                                error: None,
                                revert: None,
                            });
                        }
                        alive.sent_keepalive(now);
                    }
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // LIP event handlers
    // -----------------------------------------------------------------------

    async fn handle_lip_message(
        &mut self,
        msg: LipMessage,
        _write_tx: &mpsc::Sender<String>,
        hold_tx: &mpsc::Sender<HoldFired>,
    ) {
        match msg {
            LipMessage::Output {
                integration_id,
                action: OutputAction::ZoneLevel,
                value,
            } => {
                if let Some(dev) = self.devices.get_mut(&integration_id) {
                    // Remembered for `{"on": true}`, which comes back to it.
                    dev.remember_level(value);
                    if let Some(state) = dev.translate_output_state(value) {
                        let hc_id = dev.hc_id.clone();
                        if let Err(e) = self.publisher.publish_state(&hc_id, &state).await {
                            warn!(
                                hc_id,
                                level = value,
                                error = %e,
                                "Could not publish the new level {value:.0} % of {hc_id} (integration ID {integration_id}) to homeCore: {e}. homeCore shows the old state until the next change gets through"
                            );
                        }
                    }
                }
            }

            LipMessage::Group {
                integration_id,
                state,
            } => {
                if state == OccupancyState::Unknown {
                    debug!(id = integration_id, "Ignoring unparseable occupancy state");
                    return;
                }
                if let Some(dev) = self.devices.get(&integration_id) {
                    let occupied = state == OccupancyState::Occupied;
                    let patch = dev.translate_occupancy_state(occupied);
                    let hc_id = dev.hc_id.clone();
                    if let Err(e) = self.publisher.publish_state(&hc_id, &patch).await {
                        warn!(
                            hc_id,
                            occupied,
                            error = %e,
                            "Could not publish that {hc_id} (integration ID {integration_id}) is now {} to homeCore: {e}. homeCore shows the old state until the next change gets through",
                            if occupied { "occupied" } else { "vacant" }
                        );
                    }
                }
            }

            LipMessage::Device {
                integration_id,
                component,
                action,
            } => {
                self.handle_device_event(integration_id, component, action, hold_tx)
                    .await;
            }

            LipMessage::Prompt => {
                debug!("GNET> prompt received");
            }

            LipMessage::System { action, value } => {
                debug!(action, value, "Repeater answered a system query");
                if action == 1 {
                    self.time_answered = true;
                    self.settle_fence().await;
                }
            }

            LipMessage::Error(code) => {
                // Against the lines before the oldest fence still waiting;
                // the first error is the one that is told.
                let (kind, words) = error_words(&code);
                match self.fences.front_mut() {
                    Some(f) => {
                        debug!(lip_error = %code, for_command = ?f.asked.as_ref().map(|a| &a.hc_id), "The repeater refused a line");
                        f.error.get_or_insert((kind, words));
                    }
                    None => {
                        warn!(
                            lip_error = %code,
                            error = %words,
                            "The Main Repeater sent an error ({code}: {words}) while no command was waiting for its answer, so it cannot be tied to anything and is ignored"
                        );
                    }
                }
            }

            LipMessage::Unknown(s) if !s.is_empty() => {
                debug!(line = %s, "Unrecognised LIP line");
            }

            _ => {}
        }
    }

    async fn handle_device_event(
        &mut self,
        integration_id: u32,
        component: u32,
        action: DeviceAction,
        hold_tx: &mpsc::Sender<HoldFired>,
    ) {
        // Check for phantom scene LED events on the main repeater.
        // These arrive as ~DEVICE,{repeater_id},{led_component},9,{state}.
        if let DeviceAction::Led(state) = action {
            if let Some((scene_idx, button)) =
                scene_for_led(&self.repeater_button_to_scene, integration_id, component)
            {
                let scene = &self.scenes[scene_idx];
                let hc_id = scene.hc_id.clone();
                // 255 means no LED is assigned to this phantom button — the
                // shape a scene tied to a Pico has, since a Pico has no LEDs.
                // `> 0` used to read that as the scene being active; now it is
                // also the one answer that can retire a scene's `on`.
                if !is_led_state(state) {
                    self.scenes[scene_idx].reports_state = Some(false);
                    self.republish_scene_schema(scene_idx).await;
                    return;
                }
                let on = state > 0; // 1=on, 2=flash, 3=rapid → all active
                                    // Partial: a full publish would replace the retained state and
                                    // with it the `phantom_button` / `led_component` beside it.
                let patch = serde_json::json!({ "active": on });
                self.scenes[scene_idx].active = on;
                if let Err(e) = self.publisher.publish_state_partial(&hc_id, &patch).await {
                    warn!(
                        hc_id,
                        on,
                        error = %e,
                        "Could not publish that scene {hc_id} is now {} (its LED changed): {e}. homeCore shows the old state until the next change gets through",
                        if on { "active" } else { "inactive" }
                    );
                }
                // A real state confirms the LED. Only republishes when it
                // contradicts what was declared — a scene that answered 255
                // once and has since been given an LED in programming.
                // Confirmed: this scene really is LED-backed. The schema
                // republishes only if that contradicts what was declared, but
                // the LED number is published either way — the common case is
                // a scene confirming the assumption, which changes no schema
                // and left the number unsaid.
                let first_answer = self.scenes[scene_idx].reports_state != Some(true);
                self.scenes[scene_idx].reports_state = Some(true);
                self.republish_scene_schema(scene_idx).await;
                if first_answer {
                    let cfg = self.scenes[scene_idx].config.clone();
                    let plumbing = crate::schema::scene_plumbing_state(&cfg, true);
                    if let Err(e) = self
                        .publisher
                        .publish_state_partial(&hc_id, &plumbing)
                        .await
                    {
                        warn!(
                            hc_id,
                            error = %e,
                            "Could not publish the LED details of scene {hc_id} after it first reported its LED: {e}. They are published again on the next connection to the repeater"
                        );
                    }
                }
                debug!(
                    hc_id,
                    on,
                    led_state = state,
                    component,
                    button,
                    "Scene LED state updated"
                );
                return;
            }
        }

        let Some(dev) = self.devices.get(&integration_id) else {
            return;
        };

        if !dev.is_button_device() {
            return;
        }

        let hc_id = dev.hc_id.clone();
        let has_leds = matches!(dev.config.kind, DeviceKind::Keypad | DeviceKind::Vcrx);

        // CCI events on VCRX — contact closure inputs, published as the
        // shared `open` bool, numbered: `cci_{N}_open`.
        // CCI press (action 3) = contact closed, release (action 4) = contact open.
        if dev.is_cci_component(component) {
            let closed = matches!(action, DeviceAction::Press);
            let attr = crate::schema::cci_attribute(component);
            let patch = serde_json::json!({ &attr: crate::schema::cci_open(closed) });
            self.publish_partial(&hc_id, &patch).await;
            debug!(hc_id, component, closed, "CCI state changed");
            return;
        }

        match action {
            DeviceAction::Press => {
                let attr = format!("button_{component}");
                // **Which button, last.** `button_N` accumulates the last
                // action *per button*, so a keypad's state says which buttons
                // have ever fired and in no order at all — a client asking
                // "what happened here?" had nothing to show but a dash. This
                // is the one fact the state was missing, and the plugin is the
                // only place that knows it.
                let named = self
                    .devices
                    .get(&integration_id)
                    .and_then(|dev| {
                        crate::schema::buttons_named(&dev.config, &dev.button_labels)
                            .into_iter()
                            .find(|(b, _)| *b == component)
                            .map(|(_, label)| label)
                    })
                    .unwrap_or_else(|| format!("Button {component}"));
                let patch = serde_json::json!({
                    &attr: "press",
                    "pushed": component,
                    "last_button": component,
                    "last_button_name": named,
                });
                self.publish_partial(&hc_id, &patch).await;
                self.clear_button_event(&hc_id, "pushed").await;
                self.down.insert((integration_id, component));

                // Start software hold timer (fires if button is not released within threshold)
                let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
                self.presses += 1;
                let press = self.presses;
                self.hold_timers
                    .insert((integration_id, component), (press, cancel_tx));
                let tx = hold_tx.clone();
                let threshold = self.hold_threshold_ms;
                tokio::spawn(async move {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(threshold)) => {
                            // Harmless if it fails: the session that started it is over.
                            let _ = tx.send((integration_id, component, press)).await;
                        }
                        _ = cancel_rx => {}
                    }
                });
            }

            DeviceAction::Release => {
                self.down.remove(&(integration_id, component));
                // Cancel hold timer (press was short)
                if let Some((_, cancel)) = self.hold_timers.remove(&(integration_id, component)) {
                    // Harmless if it fails: the timer has already run out.
                    let _ = cancel.send(());
                }
                let attr = format!("button_{component}");
                let patch = serde_json::json!({ &attr: "release", "released": component });
                self.publish_partial(&hc_id, &patch).await;
                self.clear_button_event(&hc_id, "released").await;
            }

            DeviceAction::DoubleClick => {
                self.down.remove(&(integration_id, component));
                // Cancel any pending hold timer
                if let Some((_, cancel)) = self.hold_timers.remove(&(integration_id, component)) {
                    // Harmless if it fails: the timer has already run out.
                    let _ = cancel.send(());
                }
                let attr = format!("button_{component}");
                let patch =
                    serde_json::json!({ &attr: "double_click", "double_tapped": component });
                self.publish_partial(&hc_id, &patch).await;
                self.clear_button_event(&hc_id, "double_tapped").await;
            }

            DeviceAction::Led(state) => {
                // Keypads and VCRX have LEDs.  The RA2 sends LED events using the LED
                // component number (button + 80).  Convert back to button number for
                // the attribute name.
                if has_leds {
                    // A button with no LED assigned reports 255; publishing it
                    // would put an uninterpretable number on the device.
                    if !is_led_state(state) {
                        debug!(hc_id, component, "No LED assigned to this button");
                        return;
                    }
                    if let Some(button) = button_for_led_component(component) {
                        let attr = format!("led_{button}");
                        let patch = serde_json::json!({ &attr: state });
                        self.publish_partial(&hc_id, &patch).await;
                    } else {
                        debug!(
                            hc_id,
                            component, state, "LED event with unexpected component number"
                        );
                    }
                }
            }
        }
    }

    async fn handle_hold_event(&mut self, (keypad_id, button, press): HoldFired) {
        // Only the timer of the press still down holds it. A fire queued
        // while the loop was busy may arrive after the release (the entry is
        // gone) or after a newer press of the same button (another entry).
        match self.hold_timers.get(&(keypad_id, button)) {
            Some((current, _)) if *current == press => {
                self.hold_timers.remove(&(keypad_id, button));
            }
            _ => {
                debug!(keypad_id, button, "A hold for a press already over");
                return;
            }
        }

        if let Some(dev) = self.devices.get(&keypad_id) {
            let hc_id = dev.hc_id.clone();
            let attr = format!("button_{button}");
            let patch = serde_json::json!({ &attr: "hold", "held": button });
            self.publish_partial(&hc_id, &patch).await;
            self.clear_button_event(&hc_id, "held").await;
        }
    }

    /// A partial state publish, its failure logged: homeCore's view of the
    /// device is behind the room until the next one gets through.
    async fn publish_partial(&self, hc_id: &str, patch: &serde_json::Value) {
        if let Err(e) = self.publisher.publish_state_partial(hc_id, patch).await {
            warn!(
                hc_id,
                error = %e,
                "Could not publish a state change for {hc_id} to homeCore: {e}. homeCore shows the old state until the next change gets through"
            );
        }
    }

    /// homeCore's button trigger reads `pushed` / `held` / `released` /
    /// `double_tapped` — the button's number, set as it happens and cleared
    /// at once, so the same button twice is two changes and two events.
    async fn clear_button_event(&self, hc_id: &str, key: &str) {
        let patch = serde_json::json!({ key: null });
        self.publish_partial(hc_id, &patch).await;
    }

    // -----------------------------------------------------------------------
    // homeCore command handler
    // -----------------------------------------------------------------------

    /// Act on one command from homeCore, and say how it went.
    ///
    /// Every command gets exactly one answer: at once when it is refused here
    /// or needs nothing from the repeater, and otherwise once the repeater
    /// has answered the [`Fence`] sent after its lines — `ok`, or the
    /// `~ERROR` it gave them.
    async fn handle_homecore_command(
        &mut self,
        hc_id: &str,
        cmd: serde_json::Value,
        write_tx: &mpsc::Sender<String>,
    ) -> Outcome {
        // Action style — `{"action":"activate"}` — is what a declared action
        // sends. Rewrite it into the attribute form the branches below speak,
        // before any of them run: a scene and a shade take declared actions
        // too, and normalising inside the device branch left theirs unhandled.
        let cmd = normalise_action_style(&cmd);

        // Timeclock event commands
        if let Some(&tc_idx) = self.hc_to_tc.get(hc_id) {
            let tc = &self.time_clocks[tc_idx];
            let tid = tc.config.timeclock_id;
            let eidx = tc.config.event_index;

            // `enabled` is what the device publishes and what its schema
            // declares writable; `enable` is the original wire key. A client
            // echoing back what it read used to be ignored.
            if let Some(enable) = cmd["enable"].as_bool().or_else(|| cmd["enabled"].as_bool()) {
                let lip_cmd = cmd_timeclock_enable(tid, eidx, enable);
                if let Err(e) = send_cmd(write_tx, &lip_cmd).await {
                    warn!(
                        hc_id,
                        enable,
                        error = %e,
                        "Could not send {lip_cmd} to the Main Repeater for timeclock event {hc_id}: {e}. The connection is going down; the command is reported unreachable and not retried"
                    );
                    return unsent();
                }
                // Kept to say again on the next connection.
                let was = std::mem::replace(&mut self.time_clocks[tc_idx].enabled, enable);
                // Optimistic state update — no query available for individual event state
                let patch = serde_json::json!({ "enabled": enable });
                let hc_id_owned = hc_id.to_string();
                if let Err(e) = self
                    .publisher
                    .publish_state_partial_for_command(
                        &hc_id_owned,
                        &patch,
                        &cmd,
                        self.publisher.plugin_id(),
                    )
                    .await
                {
                    warn!(
                        hc_id,
                        enable,
                        error = %e,
                        "Could not publish that timeclock event {hc_id} is now {}: {e}. homeCore shows the old setting until the next connection to the repeater publishes it again",
                        if enable { "enabled" } else { "disabled" }
                    );
                }
                info!(
                    hc_id,
                    enable,
                    "Timeclock event {} ({hc_id}) {} as asked by homeCore; waiting for the Main Repeater to confirm",
                    self.time_clocks[tc_idx].config.name,
                    if enable { "enabled" } else { "disabled" }
                );
                return Ok(Reply::Sent(Some(Revert::Timeclock(tc_idx, was))));
            } else if cmd["execute"].as_bool() == Some(true) {
                let lip_cmd = cmd_timeclock_execute(tid, eidx);
                if let Err(e) = send_cmd(write_tx, &lip_cmd).await {
                    warn!(
                        hc_id,
                        error = %e,
                        "Could not send {lip_cmd} to the Main Repeater to run timeclock event {hc_id}: {e}. The connection is going down; the command is reported unreachable and not retried"
                    );
                    return unsent();
                }
                info!(
                    hc_id,
                    "Ran timeclock event {} ({hc_id}) as asked by homeCore; waiting for the Main Repeater to confirm",
                    self.time_clocks[tc_idx].config.name
                );
            } else {
                warn!(
                    hc_id,
                    ?cmd,
                    "Timeclock event {hc_id} was sent a command it does not take ({cmd}); it takes enabled or execute. Refused and reported to homeCore as invalid"
                );
                return invalid("A timeclock event takes enabled or execute");
            }
            return Ok(Reply::Sent(None));
        }

        // Scene activation
        if let Some(&scene_idx) = self.hc_to_scene.get(hc_id) {
            if cmd["activate"].as_bool() != Some(true) {
                return invalid("A scene only takes activate");
            }
            let scene = &self.scenes[scene_idx];
            let rid = scene.config.main_repeater_id;
            let btn = scene.config.button_component;
            let press = cmd_device_action(rid, btn, 3);
            let release = cmd_device_action(rid, btn, 4);
            if send_cmd(write_tx, &press).await.is_err() {
                return unsent();
            }
            // Small gap between press and release
            tokio::time::sleep(Duration::from_millis(100)).await;
            if send_cmd(write_tx, &release).await.is_err() {
                return unsent();
            }

            // Optimistic state update — the RA2 may not send LED events
            // for programmatic phantom button activations.
            let patch = serde_json::json!({ "active": true });
            let was = std::mem::replace(&mut self.scenes[scene_idx].active, true);
            if let Err(e) = self.publisher.publish_state_partial(hc_id, &patch).await {
                warn!(
                    hc_id,
                    error = %e,
                    "Could not publish that scene {hc_id} is active after activating it: {e}. homeCore shows it as before until its LED reports"
                );
            }

            info!(
                scene = %hc_id,
                button = btn,
                "Activated scene {} ({hc_id}) as asked by homeCore, by pressing phantom button {btn} on the Main Repeater (integration ID {rid}); waiting for it to confirm",
                self.scenes[scene_idx].config.name
            );
            return Ok(Reply::Sent(Some(Revert::Scene(scene_idx, was))));
        }

        // Regular device command
        let Some(&integration_id) = self.hc_to_id.get(hc_id) else {
            return Err(("not_found", "This plugin has no such device".into()));
        };
        // Naming a button stays here; nothing goes to the repeater.
        if cmd.get("action").and_then(serde_json::Value::as_str) == Some("set_button_name") {
            return self.set_button_name(integration_id, &cmd).await;
        }
        let Some(dev) = self.devices.get(&integration_id) else {
            return Err(("not_found", "This plugin has no such device".into()));
        };
        // press_button requires an async press+release with a gap — handle before
        // translate_command (which is synchronous and cannot produce the delay).
        if matches!(dev.config.kind, DeviceKind::Keypad | DeviceKind::Vcrx) {
            // A button the keypad does not have: the repeater would only log
            // an `~ERROR`, so it is refused here, where the buttons are known.
            let asked = cmd["press_button"]
                .as_u64()
                .or_else(|| cmd["set_led"]["button"].as_u64());
            if let Some(b) = asked {
                let all = &dev.config.all_buttons;
                if !all.is_empty() && !all.contains(&(b as u32)) {
                    return invalid(format!("{} has no button {b}", dev.config.name));
                }
            }
            if let Some(btn) = cmd["press_button"].as_u64() {
                let button = btn as u32;
                let press = cmd_device_action(integration_id, button, 3);
                let release = cmd_device_action(integration_id, button, 4);
                if let Err(e) = send_cmd(write_tx, &press).await {
                    warn!(
                        hc_id,
                        button,
                        error = %e,
                        "Could not send the press of button {button} on {} ({hc_id}) to the Main Repeater: {e}. The connection is going down; the command is reported unreachable and not retried",
                        dev.config.name
                    );
                    return unsent();
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                if let Err(e) = send_cmd(write_tx, &release).await {
                    warn!(
                        hc_id,
                        button,
                        error = %e,
                        "Pressed button {button} on {} ({hc_id}) but could not send its release to the Main Repeater: {e}. The connection is going down; the command is reported unreachable and not retried",
                        dev.config.name
                    );
                    return unsent();
                }
                info!(
                    hc_id,
                    button,
                    "Pressed and released button {button} on {} ({hc_id}) as asked by homeCore; waiting for the Main Repeater to confirm",
                    dev.config.name
                );
                return Ok(Reply::Sent(None));
            }
        }

        let lip_cmds = dev.translate_command(&cmd, self.global_fade);
        if lip_cmds.is_empty() {
            warn!(
                hc_id,
                ?cmd,
                "{} ({hc_id}) was sent a command it does not take ({cmd}). Refused and reported to homeCore as invalid",
                dev.config.name
            );
            return invalid(format!("{} doesn't take that", dev.config.name));
        }
        for lip_cmd in lip_cmds {
            if let Err(e) = send_cmd(write_tx, &lip_cmd).await {
                warn!(
                    hc_id,
                    error = %e,
                    "Could not send {lip_cmd} to the Main Repeater for {} ({hc_id}): {e}. The connection is going down; the command is reported unreachable and not retried",
                    dev.config.name
                );
                return unsent();
            }
        }
        debug!(hc_id, "Command sent to RA2");
        Ok(Reply::Sent(None))
    }

    /// `{"action": "set_button_name", "button": 3, "name": "Movie"}`: keep the
    /// household's name for a button, or with no name (or an empty one) go
    /// back to the engraving. Kept in the learned state, one key per button,
    /// then said on the keypad at once.
    async fn set_button_name(&mut self, integration_id: u32, cmd: &serde_json::Value) -> Outcome {
        let Some(dev) = self.devices.get_mut(&integration_id) else {
            return Err(("not_found", "This plugin has no such device".into()));
        };
        let hc_id = dev.hc_id.clone();
        if !matches!(
            dev.config.kind,
            DeviceKind::Keypad | DeviceKind::Pico | DeviceKind::Vcrx
        ) {
            warn!(
                hc_id,
                "Could not name a button on {} ({hc_id}): it is not a keypad, Pico or VCRX and has no buttons. Refused and reported to homeCore as invalid",
                dev.config.name
            );
            return invalid("This device has no buttons");
        }
        let Some(button) = cmd.get("button").and_then(as_number).map(|b| b as u32) else {
            warn!(
                hc_id,
                ?cmd,
                "Could not name a button on {} ({hc_id}): the command ({cmd}) gives no valid button number. Refused and reported to homeCore as invalid",
                dev.config.name
            );
            return invalid("Which button? The button number is missing");
        };
        if !dev.config.all_buttons.is_empty() && !dev.config.all_buttons.contains(&button) {
            warn!(
                hc_id,
                button,
                "Could not name button {button} on {} ({hc_id}): it has no such button. Refused and reported to homeCore as invalid",
                dev.config.name
            );
            return invalid(format!("{} has no button {button}", dev.config.name));
        }
        let name = cmd
            .get("name")
            .and_then(serde_json::Value::as_str)
            .and_then(crate::labels::clean);
        let changed = match &name {
            Some(n) => dev.button_labels.insert(button, n.clone()).as_ref() != Some(n),
            None => dev.button_labels.remove(&button).is_some(),
        };
        if !changed {
            debug!(hc_id, button, "set_button_name: unchanged");
            return Ok(Reply::Done);
        }
        let delta = crate::labels::delta(&dev.config.local_id(), button, name.as_deref());
        if let Err(e) = self.state_writer.persist(&delta).await {
            // Said on the keypad anyway; it is lost at the next restart.
            warn!(
                hc_id,
                button,
                error = %e,
                "Could not save the name of button {button} on {hc_id} to homeCore's learned state: {e}. The name is shown now but lost when the plugin restarts"
            );
        }
        info!(
            hc_id,
            button,
            name = ?name,
            "Button {button} on {hc_id} is now {}, as asked by homeCore",
            match &name {
                Some(n) => format!("named \"{n}\""),
                None => "back to its engraving".to_string(),
            }
        );
        self.publish_buttons(integration_id).await;
        Ok(Reply::Done)
    }

    /// The household's names, from a learned-state document: once shortly
    /// after start, then whenever it changes. Republishes each keypad whose
    /// names changed.
    async fn adopt_button_names(&mut self, doc: &serde_json::Value) {
        let mut all = crate::labels::from_doc(doc);
        let mut changed = Vec::new();
        for (id, dev) in self.devices.iter_mut() {
            let labels = all.remove(&dev.config.local_id()).unwrap_or_default();
            if labels != dev.button_labels {
                dev.button_labels = labels;
                changed.push(*id);
            }
        }
        if !changed.is_empty() {
            info!(
                devices = changed.len(),
                "Applied the household's button names from homeCore's learned state: {} keypad(s) changed and republished",
                changed.len()
            );
        }
        for id in changed {
            self.publish_buttons(id).await;
        }
    }

    /// A keypad's schema and button names, said again after a name changed.
    async fn publish_buttons(&self, integration_id: u32) {
        let Some(dev) = self.devices.get(&integration_id) else {
            return;
        };
        if let Some(schema) =
            crate::schema::device_schema_json_named(&dev.config, &dev.button_labels)
        {
            if let Err(e) = self
                .publisher
                .register_device_schema_json(&dev.hc_id, &schema)
                .await
            {
                warn!(
                    hc_id = %dev.hc_id,
                    error = %e,
                    "Could not publish the schema of {} ({}) after a button name changed: {e}. It is published again on the next connection to the repeater",
                    dev.config.name,
                    dev.hc_id
                );
            }
        }
        // No catalogue left (the last name cleared on a keypad discovery never
        // listed): clear the names rather than leave the old ones standing.
        let cat = crate::schema::button_catalogue_named(&dev.config, &dev.button_labels)
            .unwrap_or_else(|| serde_json::json!({ "button_names": null }));
        if let Err(e) = self.publisher.publish_state_partial(&dev.hc_id, &cat).await {
            warn!(
                hc_id = %dev.hc_id,
                error = %e,
                "Could not publish the button names of {} ({}): {e}. They are published again on the next connection to the repeater",
                dev.config.name,
                dev.hc_id
            );
        }
    }

    /// Republish one scene's schema when what it can report has changed.
    ///
    /// The schema topic is retained, so this is said once and stays said; the
    /// guard is what keeps an LED event from republishing on every press.
    async fn republish_scene_schema(&mut self, scene_idx: usize) {
        let declares = self.scenes[scene_idx].declares_status();
        if declares == self.scenes[scene_idx].declared_status {
            return;
        }
        self.scenes[scene_idx].declared_status = declares;

        let hc_id = self.scenes[scene_idx].hc_id.clone();
        let schema = crate::schema::scene_schema_json(declares);
        if let Err(e) = self
            .publisher
            .register_device_schema_json(&hc_id, &schema)
            .await
        {
            warn!(
                hc_id,
                declares,
                error = %e,
                "Scene {hc_id} turned out {} its state through an LED, but its new schema could not be published: {e}. It is published again on the next connection to the repeater",
                if declares { "to report" } else { "not to report" }
            );
        } else {
            info!(
                hc_id,
                declares,
                "Scene {hc_id} turned out {} its state through an LED, so its schema was republished",
                if declares { "to report" } else { "not to report" }
            );
        }
    }

    // -----------------------------------------------------------------------
    // Device registration (sent on every LIP connection)
    // -----------------------------------------------------------------------

    async fn register_all_devices(&self) {
        for dev in self.devices.values() {
            if let Err(e) = self
                .publisher
                .register_device_full(
                    &dev.hc_id,
                    &dev.config.name,
                    Some(dev.homecore_device_type()),
                    dev.config.area.as_deref(),
                    None,
                )
                .await
            {
                warn!(
                    hc_id = %dev.hc_id,
                    error = %e,
                    "Could not register {} ({}) with homeCore after connecting to the repeater: {e}. It is tried again on the next connection",
                    dev.config.name,
                    dev.hc_id
                );
            }
            if let Err(e) = self.publisher.publish_availability(&dev.hc_id, true).await {
                warn!(
                    hc_id = %dev.hc_id,
                    error = %e,
                    "Could not mark {} ({}) online in homeCore after connecting to the repeater: {e}. It shows offline until the next connection",
                    dev.config.name,
                    dev.hc_id
                );
            }
            // Buttons: the list DbXML has always known, finally said out loud.
            if let Some(schema) =
                crate::schema::device_schema_json_named(&dev.config, &dev.button_labels)
            {
                if let Err(e) = self
                    .publisher
                    .register_device_schema_json(&dev.hc_id, &schema)
                    .await
                {
                    warn!(
                        hc_id = %dev.hc_id,
                        error = %e,
                        "Could not publish the schema of {} ({}) after connecting to the repeater: {e}. Clients may not show its controls until the next connection",
                        dev.config.name,
                        dev.hc_id
                    );
                }
            }
            // Names this device no longer publishes (`brightness`,
            // `occupancy`, `cci_N`), removed from the retained state.
            if let Some(gone) = crate::schema::retired_state(&dev.config) {
                if let Err(e) = self
                    .publisher
                    .publish_state_partial(&dev.hc_id, &gone)
                    .await
                {
                    warn!(
                        hc_id = %dev.hc_id,
                        error = %e,
                        "Could not remove attributes {} ({}) no longer publishes from its state: {e}. They stay shown until the next connection to the repeater",
                        dev.config.name,
                        dev.hc_id
                    );
                }
            }
            if let Some(cat) =
                crate::schema::button_catalogue_named(&dev.config, &dev.button_labels)
            {
                if let Err(e) = self.publisher.publish_state_partial(&dev.hc_id, &cat).await {
                    warn!(
                        hc_id = %dev.hc_id,
                        error = %e,
                        "Could not publish the button list of {} ({}): {e}. It is published again on the next connection to the repeater",
                        dev.config.name,
                        dev.hc_id
                    );
                }
            }
        }
        for scene in &self.scenes {
            if let Err(e) = self
                .publisher
                .register_device_full(&scene.hc_id, &scene.config.name, Some("scene"), None, None)
                .await
            {
                warn!(
                    hc_id = %scene.hc_id,
                    error = %e,
                    "Could not register scene {} ({}) with homeCore after connecting to the repeater: {e}. It is tried again on the next connection",
                    scene.config.name,
                    scene.hc_id
                );
            }
            // Scenes have no hardware availability signal — mark online whenever
            // the LIP connection is up.
            if let Err(e) = self
                .publisher
                .publish_availability(&scene.hc_id, true)
                .await
            {
                warn!(
                    hc_id = %scene.hc_id,
                    error = %e,
                    "Could not mark scene {} ({}) online in homeCore after connecting to the repeater: {e}. It shows offline until the next connection",
                    scene.config.name,
                    scene.hc_id
                );
            }
            // Whether this one reports its own state is learned from its LED,
            // so a reconnect re-states what we know rather than forgetting it.
            let schema = crate::schema::scene_schema_json(scene.declares_status());
            if let Err(e) = self
                .publisher
                .register_device_schema_json(&scene.hc_id, &schema)
                .await
            {
                warn!(
                    hc_id = %scene.hc_id,
                    error = %e,
                    "Could not publish the schema of scene {} ({}) after connecting to the repeater: {e}. Clients may not offer it until the next connection",
                    scene.config.name,
                    scene.hc_id
                );
            }
            // The LED number waits until the repeater has answered for this
            // scene — see `scene_plumbing_state`. `reports_state` is an
            // assumption until then, and a state publish cannot unsay a key.
            let plumbing = crate::schema::scene_plumbing_state(
                &scene.config,
                scene.reports_state == Some(true),
            );
            if let Err(e) = self
                .publisher
                .publish_state_partial(&scene.hc_id, &plumbing)
                .await
            {
                warn!(
                    hc_id = %scene.hc_id,
                    error = %e,
                    "Could not publish the phantom button and LED details of scene {} ({}): {e}. They are published again on the next connection to the repeater",
                    scene.config.name,
                    scene.hc_id
                );
            }
        }
        for tc in &self.time_clocks {
            if let Err(e) = self
                .publisher
                .register_device_full(
                    &tc.hc_id,
                    &tc.config.name,
                    Some("timeclock_event"),
                    tc.config.area.as_deref(),
                    None,
                )
                .await
            {
                warn!(
                    hc_id = %tc.hc_id,
                    error = %e,
                    "Could not register timeclock event {} ({}) with homeCore after connecting to the repeater: {e}. It is tried again on the next connection",
                    tc.config.name,
                    tc.hc_id
                );
            }
            if let Err(e) = self.publisher.publish_availability(&tc.hc_id, true).await {
                warn!(
                    hc_id = %tc.hc_id,
                    error = %e,
                    "Could not mark timeclock event {} ({}) online in homeCore after connecting to the repeater: {e}. It shows offline until the next connection",
                    tc.config.name,
                    tc.hc_id
                );
            }
            let schema = crate::schema::timeclock_schema_json();
            if let Err(e) = self
                .publisher
                .register_device_schema_json(&tc.hc_id, &schema)
                .await
            {
                warn!(
                    hc_id = %tc.hc_id,
                    error = %e,
                    "Could not publish the schema of timeclock event {} ({}) after connecting to the repeater: {e}. Clients may not offer its controls until the next connection",
                    tc.config.name,
                    tc.hc_id
                );
            }
        }
        info!(
            "Connected to the Main Repeater, so registered again with homeCore and marked online: {} device(s), {} scene(s), {} timeclock event(s)",
            self.devices.len(),
            self.scenes.len(),
            self.time_clocks.len()
        );
    }

    // -----------------------------------------------------------------------
    // Timeclock state on connect: what this plugin last sent (enabled until
    // it has sent otherwise), since RA2 cannot be asked
    // -----------------------------------------------------------------------

    async fn publish_timeclock_initial_states(&self) {
        for tc in &self.time_clocks {
            let patch = serde_json::json!({ "enabled": tc.enabled });
            if let Err(e) = self.publisher.publish_state(&tc.hc_id, &patch).await {
                warn!(
                    hc_id = %tc.hc_id,
                    error = %e,
                    "Could not publish whether timeclock event {} ({}) is enabled after connecting to the repeater: {e}. It is published again on the next connection",
                    tc.config.name,
                    tc.hc_id
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // Scene state on connect: as last known (off at the start); the LED
    // query's answer updates it
    // -----------------------------------------------------------------------

    async fn publish_scene_initial_states(&self) {
        for scene in &self.scenes {
            // **One full publish, carrying everything.** This used to send a
            // bare `{"on": false}`, which replaced the retained state — and
            // with it the `phantom_button` that `register_all_devices` had
            // just published moments earlier. Every scene that then confirmed
            // its LED kept a schema declaring plumbing attributes its state no
            // longer had, so "this scene supports status, via LED 103" could
            // not be shown for the scenes that actually do. The same goes for
            // a confirmed LED on a reconnect, and for `active`: off and back
            // on at every reconnect was two changes, and an automation on
            // the scene becoming active ran again.
            let mut state = crate::schema::scene_plumbing_state(
                &scene.config,
                scene.reports_state == Some(true),
            );
            state["active"] = serde_json::json!(scene.active);
            if let Err(e) = self.publisher.publish_state(&scene.hc_id, &state).await {
                warn!(
                    hc_id = %scene.hc_id,
                    error = %e,
                    "Could not publish the state of scene {} ({}) after connecting to the repeater: {e}. It is published again when its LED reports or on the next connection",
                    scene.config.name,
                    scene.hc_id
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // Initial state query
    // -----------------------------------------------------------------------

    async fn query_all_states(&self, write_tx: &mpsc::Sender<String>) {
        for dev in self.devices.values() {
            if dev.is_output() {
                let q = query_output(dev.config.integration_id);
                if let Err(e) = send_cmd(write_tx, &q).await {
                    warn!(
                        hc_id = %dev.hc_id,
                        error = %e,
                        "Could not ask the Main Repeater the level of {} ({}): {e}. The connection is going down; it is asked again on the next connection",
                        dev.config.name,
                        dev.hc_id
                    );
                }
            } else if dev.is_group() {
                // RA2 does not answer ?GROUP queries. Do not invent a vacant/clear
                // state on startup; that can overwrite the last known occupied state
                // until a real ~GROUP transition arrives from the repeater.
                debug!(hc_id = %dev.hc_id, "Skipping synthetic initial occupancy state");
            } else if matches!(dev.config.kind, DeviceKind::Keypad | DeviceKind::Vcrx) {
                // Query LED state for each configured button.
                // LED component = button + 80 (Lutron Integration Guide universal offset).
                for &button in dev.button_components() {
                    let led_comp = led_component_for_button(button);
                    let q = query_device_led(dev.config.integration_id, led_comp);
                    if let Err(e) = send_cmd(write_tx, &q).await {
                        warn!(
                            hc_id = %dev.hc_id,
                            button,
                            error = %e,
                            "Could not ask the Main Repeater the LED of button {button} on {} ({}): {e}. The connection is going down; it is asked again on the next connection",
                            dev.config.name,
                            dev.hc_id
                        );
                    }
                }
            }
        }

        // Query LED state for phantom scene buttons on the main repeater.
        // Main repeater uses LED component = button + 100 (not +80 like keypads).
        for scene in &self.scenes {
            let led_comp = led_component_for_phantom_button(scene.config.button_component);
            let q = query_device_led(scene.config.main_repeater_id, led_comp);
            if let Err(e) = send_cmd(write_tx, &q).await {
                warn!(
                    hc_id = %scene.hc_id,
                    button = scene.config.button_component,
                    error = %e,
                    "Could not ask the Main Repeater the LED of scene {} ({}), phantom button {}: {e}. The connection is going down; it is asked again on the next connection",
                    scene.config.name,
                    scene.hc_id,
                    scene.config.button_component
                );
            }
        }
    }
}

/// Which scene, if any, an LED event on this integration ID is about — and the
/// phantom button it belongs to.
///
/// **The offsets overlap.** A main repeater's phantom LEDs are `button + 100`
/// and a keypad's are `button + 80`, so component 106 is button 6's LED while
/// 106 − 80 = 26 is also a perfectly real phantom button number. Trying +80
/// first and taking whichever subtraction happened to land on a configured
/// scene meant a house with scenes on both button 6 and button 26 reported
/// button 6's LED against button 26's scene — and, since a scene's schema is
/// now learned from these events, would have declared the wrong scene able to
/// report its state.
///
/// This map only ever holds main-repeater phantom buttons, so +100 is the
/// offset that applies. +80 stays as a fallback for a repeater that answers
/// with the keypad offset, but it is consulted only when +100 matches nothing.
fn scene_for_led(
    scenes: &HashMap<(u32, u32), usize>,
    integration_id: u32,
    component: u32,
) -> Option<(usize, u32)> {
    for offset in [PHANTOM_LED_COMPONENT_OFFSET, LED_COMPONENT_OFFSET] {
        let Some(button) = component.checked_sub(offset).filter(|&b| b > 0) else {
            continue;
        };
        if let Some(&idx) = scenes.get(&(integration_id, button)) {
            return Some((idx, button));
        }
    }
    None
}

/// Rewrite a declared action into the attribute form the translator speaks.
///
/// `{"action":"press_button","button":3}` becomes `{"press_button":3}`, and
/// `{"action":"set_led","button":3,"state":1}` becomes the nested `set_led`
/// object. Anything else passes through untouched, so attribute-style callers
/// and older rules are unaffected.
fn normalise_action_style(cmd: &serde_json::Value) -> serde_json::Value {
    let Some(action) = cmd.get("action").and_then(serde_json::Value::as_str) else {
        return cmd.clone();
    };
    match action {
        "press_button" => match cmd.get("button").and_then(as_number) {
            Some(b) => serde_json::json!({ "press_button": b }),
            None => cmd.clone(),
        },
        "set_led" => {
            let button = cmd.get("button").and_then(as_number).unwrap_or(0);
            // The declared param is an enum, so the state may arrive as "1".
            let state = cmd.get("state").and_then(as_number).unwrap_or(0);
            serde_json::json!({ "set_led": { "button": button, "state": state } })
        }
        // The verbs that take no parameters: a scene's `activate`, a shade's
        // raise/lower/stop. Each is a boolean the translator already reads.
        "activate" | "raise" | "lower" | "stop" | "execute" => serde_json::json!({ action: true }),
        _ => cmd.clone(),
    }
}

/// A whole number, sent as a number or — from an enum or a picker — a string.
fn as_number(v: &serde_json::Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| {
            v.as_f64()
                .filter(|f| *f >= 0.0 && f.fract() == 0.0)
                .map(|f| f as u64)
        })
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

#[cfg(test)]
mod scene_led_tests {
    use super::*;

    /// **The overlap that misattributed a scene's state.** Phantom LEDs are
    /// `button + 100`, keypad LEDs are `button + 80`, and both subtractions
    /// land on real phantom button numbers: component 106 is button 6's LED,
    /// but 106 − 80 = 26 is a button someone may well have a scene on. The
    /// +100 reading is the one that applies to this map.
    #[test]
    fn the_phantom_offset_wins_when_both_would_match() {
        let mut scenes = HashMap::new();
        scenes.insert((1, 6), 0); // Deck On, phantom button 6
        scenes.insert((1, 26), 1); // some other scene, phantom button 26

        assert_eq!(scene_for_led(&scenes, 1, 106), Some((0, 6)));
    }

    /// A repeater that answers with the keypad offset is still understood —
    /// but only when the phantom reading matches nothing.
    #[test]
    fn the_keypad_offset_is_a_fallback_not_a_first_guess() {
        let mut scenes = HashMap::new();
        scenes.insert((1, 26), 1);

        assert_eq!(scene_for_led(&scenes, 1, 106), Some((1, 26)));
    }

    #[test]
    fn an_led_on_another_device_is_not_a_scene() {
        let mut scenes = HashMap::new();
        scenes.insert((1, 6), 0);

        assert_eq!(scene_for_led(&scenes, 9, 106), None);
        assert_eq!(scene_for_led(&scenes, 1, 199), None);
    }
}

#[cfg(test)]
mod action_style_tests {
    use super::*;
    use serde_json::json;

    /// A declared action and a hand-written attribute payload must reach the
    /// same place — one implementation of what "press button 3" means.
    #[test]
    fn action_style_becomes_attribute_style() {
        assert_eq!(
            normalise_action_style(&json!({"action": "press_button", "button": 3})),
            json!({"press_button": 3})
        );
        assert_eq!(
            normalise_action_style(&json!({"action": "set_led", "button": 3, "state": 1})),
            json!({"set_led": {"button": 3, "state": 1}})
        );
    }

    /// The declared `state` param is an enum, so it arrives as a string.
    #[test]
    fn a_stringly_led_state_still_parses() {
        assert_eq!(
            normalise_action_style(&json!({"action": "set_led", "button": 2, "state": "3"})),
            json!({"set_led": {"button": 2, "state": 3}})
        );
    }

    /// Attribute-style callers and existing rules are untouched.
    /// A scene and a shade take declared actions too, and theirs carry no
    /// parameters — `{"action":"activate"}` has to reach the same place as the
    /// hand-written `{"activate":true}`.
    #[test]
    fn a_parameterless_verb_becomes_its_boolean() {
        for verb in ["activate", "raise", "lower", "stop", "execute"] {
            assert_eq!(
                normalise_action_style(&json!({ "action": verb })),
                json!({ verb: true }),
            );
        }
    }

    /// The shapes the vocabulary check suggests for keypad automations — every
    /// declared action, written `{"action": …}` — all land on a key the
    /// translator reads, and the LED one produces the LIP command.
    #[test]
    fn every_declared_keypad_action_is_accepted_in_action_form() {
        use crate::config::{DeviceConfig, DeviceKind};
        use crate::devices::DeviceEntry;
        let cfg = DeviceConfig {
            integration_id: 72,
            name: "Hall".into(),
            kind: DeviceKind::Keypad,
            area: None,
            fade_secs: None,
            invert_position: false,
            buttons: vec![1, 2, 3],
            all_buttons: vec![1, 2, 3],
            button_names: vec![],
            ccis: vec![],
        };
        let schema = crate::schema::device_schema_json(&cfg).unwrap();
        let ids: Vec<&str> = schema["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].as_str().unwrap())
            .collect();
        // `set_button_name` is the bridge's own; nothing goes to the repeater.
        assert_eq!(ids, ["press_button", "set_led", "set_button_name"]);

        assert_eq!(
            normalise_action_style(&json!({"action": "press_button", "button": "2"})),
            json!({"press_button": 2})
        );
        let dev = DeviceEntry::new(cfg, "lutron.72".into());
        let led = normalise_action_style(&json!({"action": "set_led", "button": 3, "state": "2"}));
        assert_eq!(dev.translate_command(&led, 0.0), vec!["#DEVICE,72,83,9,2"]);
        // The key form older automations used still works.
        assert_eq!(
            dev.translate_command(&json!({"set_led": {"button": 3, "state": 1}}), 0.0),
            vec!["#DEVICE,72,83,9,1"]
        );
    }

    #[test]
    fn anything_else_passes_through() {
        let raw = json!({"press_button": 5});
        assert_eq!(normalise_action_style(&raw), raw);
        let unknown = json!({"action": "fly"});
        assert_eq!(normalise_action_style(&unknown), unknown);
    }
}

/// The bridge against a stand-in repeater on loopback and a broker that keeps
/// what it is told.
#[cfg(test)]
mod session_tests {
    use super::*;
    use crate::config::DeviceConfig;
    use crate::test_support::{self, Published};
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    fn device(integration_id: u32, name: &str, kind: DeviceKind) -> DeviceConfig {
        DeviceConfig {
            integration_id,
            name: name.into(),
            kind,
            area: None,
            fade_secs: None,
            invert_position: false,
            buttons: vec![],
            all_buttons: vec![],
            button_names: vec![],
            ccis: vec![],
        }
    }

    /// A repeater that hangs up on the first `refuse` connections, then logs
    /// each later one in and hands over every line it is sent. Each session's
    /// sender says something to the plugin; dropping it ends that session.
    ///
    /// Like a real one after `#MONITORING,12,2`, it prints no prompt once
    /// logged in. It answers `?SYSTEM,1` with the time, and refuses anything
    /// for integration ID 99 with `~ERROR,2` (no such object).
    struct Repeater {
        port: u16,
        lines: mpsc::UnboundedReceiver<String>,
        logins: mpsc::UnboundedReceiver<mpsc::UnboundedSender<&'static str>>,
    }

    async fn repeater(refuse: usize) -> Repeater {
        repeater_answering_time(refuse, true).await
    }

    /// The same, but one that never answers `?SYSTEM,1`, as some firmware
    /// might not.
    async fn repeater_answering_time(refuse: usize, answers_time: bool) -> Repeater {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (line_tx, lines) = mpsc::unbounded_channel();
        let (login_tx, logins) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut n = 0;
            while let Ok((s, _)) = listener.accept().await {
                n += 1;
                if n <= refuse {
                    drop(s);
                    continue;
                }
                let (r, mut w) = s.into_split();
                let mut r = BufReader::new(r).lines();
                let line_tx = line_tx.clone();
                let (say_tx, mut say) = mpsc::unbounded_channel::<&'static str>();
                let _ = login_tx.send(say_tx);
                tokio::spawn(async move {
                    w.write_all(b"login: ").await.unwrap();
                    let _ = r.next_line().await;
                    w.write_all(b"password: ").await.unwrap();
                    let _ = r.next_line().await;
                    w.write_all(b"GNET> ").await.unwrap();
                    loop {
                        tokio::select! {
                            l = r.next_line() => match l {
                                Ok(Some(l)) => {
                                    let answer: &[u8] = if l == "?SYSTEM,1" {
                                        if answers_time { b"~SYSTEM,1,12:00:00\r\n" } else { b"" }
                                    } else if l.starts_with("#OUTPUT,99,")
                                        || l.starts_with("#DEVICE,99,")
                                    {
                                        b"~ERROR,2\r\n"
                                    } else {
                                        b""
                                    };
                                    let _ = line_tx.send(l);
                                    let _ = w.write_all(answer).await;
                                }
                                _ => return,
                            },
                            s = say.recv() => match s {
                                Some(s) => { let _ = w.write_all(s.as_bytes()).await; }
                                None => return,
                            },
                        }
                    }
                });
            }
        });
        Repeater {
            port,
            lines,
            logins,
        }
    }

    async fn bridge(
        plugin_id: &str,
        port: u16,
        devices: Vec<DeviceConfig>,
    ) -> (Bridge, Published, Vec<String>) {
        let (publisher, published) = test_support::publisher(plugin_id).await;
        let mut ids = vec![];
        let devices = devices
            .into_iter()
            .map(|d| {
                let id = publisher.device_id(&d.local_id()).unwrap();
                ids.push(id.clone());
                DeviceEntry::new(d, id)
            })
            .collect();
        let cfg = LutronConfig {
            host: "127.0.0.1".into(),
            port,
            reconnect_delay_secs: 1,
            ..Default::default()
        };
        let b = Bridge::new(
            devices,
            vec![],
            vec![],
            publisher,
            cfg,
            PluginNotices::test_instance(),
            crate::ui_actions::link(),
            PluginStateWriter::test_instance(plugin_id),
        );
        (b, published, ids)
    }

    /// Lines the repeater got within `ms`.
    async fn lines_for(r: &mut Repeater, ms: u64) -> Vec<String> {
        let mut got = vec![];
        let end = tokio::time::Instant::now() + Duration::from_millis(ms);
        while let Ok(Some(l)) = tokio::time::timeout_at(end, r.lines.recv()).await {
            got.push(l);
        }
        got
    }

    /// A repeater that never answers the time query must not cost the
    /// house its lights: after one quiet spell the plugin stops fencing,
    /// answers what was waiting, and goes on answering commands when sent
    /// (as before fences), on the same session.
    #[tokio::test]
    async fn a_repeater_that_never_answers_the_time_is_still_used() {
        let mut r = repeater_answering_time(0, false).await;
        let (b, published, ids) = bridge(
            "plugin.lutron-no-time",
            r.port,
            vec![device(12, "Hall", DeviceKind::Dimmer)],
        )
        .await;
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (_learned_tx, learned_rx) = mpsc::unbounded_channel();
        tokio::spawn(b.run(cmd_rx, learned_rx));
        let _session = tokio::time::timeout(Duration::from_secs(5), r.logins.recv())
            .await
            .expect("it connects")
            .unwrap();
        assert!(
            published
                .until(3, |p| p.text_on(&ids[0], "availability") == ["online"])
                .await
        );
        cmd_tx
            .send((ids[0].clone(), json!({"brightness_pct": 50})))
            .await
            .unwrap();
        // The fence waits out KEEPALIVE_REPLY (10 s), then gives up on fences.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while published.json_on(&ids[0], "cmd/result").is_empty()
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let said = published.json_on(&ids[0], "cmd/result");
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(said[0]["ok"], true, "{said:?}");
        // The next is answered at once, with no time query after it, and
        // the session that never answered the time was not dropped.
        let _ = lines_for(&mut r, 100).await;
        cmd_tx
            .send((ids[0].clone(), json!({"brightness_pct": 20})))
            .await
            .unwrap();
        let sent = lines_for(&mut r, 800).await;
        assert!(
            sent.iter().any(|l| l.starts_with("#OUTPUT,12,1,20")),
            "{sent:?}"
        );
        assert!(!sent.iter().any(|l| l == "?SYSTEM,1"), "{sent:?}");
        assert_eq!(published.json_on(&ids[0], "cmd/result").len(), 2);
        assert!(r.logins.try_recv().is_err(), "it reconnected");
    }

    /// **A garage door that opened by itself.** The command channel was not
    /// read while the repeater was away, so a pulse asked for then — and
    /// long given up on by whoever asked — went out the moment it came back.
    #[tokio::test]
    async fn a_command_while_the_repeater_is_away_is_not_sent_when_it_returns() {
        let mut r = repeater(1).await;
        let (b, published, ids) = bridge(
            "plugin.lutron-away",
            r.port,
            vec![device(40, "Garage door", DeviceKind::CcoPulsed)],
        )
        .await;
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (_learned_tx, learned_rx) = mpsc::unbounded_channel();
        tokio::spawn(b.run(cmd_rx, learned_rx));
        // The first connection is hung up on; the bridge is in its backoff.
        tokio::time::sleep(Duration::from_millis(300)).await;
        cmd_tx
            .send((ids[0].clone(), json!({"action": "activate"})))
            .await
            .unwrap();
        let _session = tokio::time::timeout(Duration::from_secs(5), r.logins.recv())
            .await
            .expect("it reconnects")
            .unwrap();
        let sent = lines_for(&mut r, 1500).await;
        assert!(
            !sent.iter().any(|l| l == "#OUTPUT,40,6"),
            "the pulse went out late: {sent:?}"
        );
        // And whoever asked was told at once.
        let said = published.json_on(&ids[0], "cmd/result");
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(said[0]["ok"], false);
        assert_eq!(said[0]["code"], "unreachable");
    }

    /// Every command ends in one `cmd/result`: a command nothing here can do
    /// used to be a warning in the log and nothing else, so the rule that
    /// sent it waited out homeCore's timeout and said "no answer".
    #[tokio::test]
    async fn every_command_is_answered_and_a_bad_one_refused() {
        let mut r = repeater(0).await;
        let mut keypad = device(72, "Hall keypad", DeviceKind::Keypad);
        keypad.buttons = vec![1, 2, 3];
        keypad.all_buttons = vec![1, 2, 3];
        let (b, published, ids) = bridge(
            "plugin.lutron-answers",
            r.port,
            vec![device(12, "Hall", DeviceKind::Dimmer), keypad],
        )
        .await;
        let (dimmer, keypad) = (ids[0].clone(), ids[1].clone());
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (_learned_tx, learned_rx) = mpsc::unbounded_channel();
        tokio::spawn(b.run(cmd_rx, learned_rx));
        let _session = tokio::time::timeout(Duration::from_secs(5), r.logins.recv())
            .await
            .expect("it connects")
            .unwrap();
        assert!(
            published
                .until(3, |p| p.text_on(&keypad, "availability") == ["online"])
                .await
        );

        for cmd in [
            (dimmer.clone(), json!({"brightness_pct": 40})),
            (dimmer.clone(), json!({"color_temp": 3000})),
            (
                keypad.clone(),
                json!({"action": "set_led", "button": 3, "state": "1"}),
            ),
            // Not an LED state: refused, not turned into a rapid flash.
            (
                keypad.clone(),
                json!({"action": "set_led", "button": 3, "state": "7"}),
            ),
        ] {
            cmd_tx.send(cmd).await.unwrap();
        }
        let sent = lines_for(&mut r, 1500).await;
        assert!(
            sent.contains(&"#OUTPUT,12,1,40.00,1".to_string()),
            "{sent:?}"
        );
        assert!(sent.contains(&"#DEVICE,72,83,9,1".to_string()), "{sent:?}");
        assert!(!sent.contains(&"#DEVICE,72,83,9,3".to_string()), "{sent:?}");

        // A refusal here is answered at once; a sent command once the
        // repeater has worked through it — so not necessarily in order.
        let d = published.json_on(&dimmer, "cmd/result");
        assert_eq!(d.len(), 2, "{d:?}");
        assert_eq!(d.iter().filter(|r| r["ok"] == true).count(), 1, "{d:?}");
        assert!(d.iter().any(|r| r["code"] == "invalid_params"), "{d:?}");
        let k = published.json_on(&keypad, "cmd/result");
        assert_eq!(k.len(), 2, "{k:?}");
        assert_eq!(k.iter().filter(|r| r["ok"] == true).count(), 1, "{k:?}");
    }

    /// **The repeater's refusal was only logged.** A command it answered
    /// with `~ERROR` was reported done the moment it was written. Each
    /// command is followed by a time query now, so the error is told against
    /// the command that caused it — not the one after it.
    #[tokio::test]
    async fn a_refusal_is_told_against_the_command_that_caused_it() {
        let mut r = repeater(0).await;
        let (b, published, ids) = bridge(
            "plugin.lutron-refused",
            r.port,
            vec![
                device(99, "Gone", DeviceKind::Dimmer),
                device(12, "Hall", DeviceKind::Dimmer),
            ],
        )
        .await;
        let (gone, hall) = (ids[0].clone(), ids[1].clone());
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (_learned_tx, learned_rx) = mpsc::unbounded_channel();
        tokio::spawn(b.run(cmd_rx, learned_rx));
        let _session = tokio::time::timeout(Duration::from_secs(5), r.logins.recv())
            .await
            .expect("it connects")
            .unwrap();
        assert!(
            published
                .until(3, |p| p.text_on(&hall, "availability") == ["online"])
                .await
        );
        // Back to back: the second is on the wire before the first's error.
        cmd_tx
            .send((gone.clone(), json!({"brightness_pct": 40})))
            .await
            .unwrap();
        cmd_tx
            .send((hall.clone(), json!({"brightness_pct": 40})))
            .await
            .unwrap();
        assert!(
            published
                .until(3, |p| !p.json_on(&gone, "cmd/result").is_empty()
                    && !p.json_on(&hall, "cmd/result").is_empty())
                .await
        );
        let g = published.json_on(&gone, "cmd/result");
        assert_eq!(g.len(), 1, "{g:?}");
        assert_eq!(g[0]["ok"], false);
        assert_eq!(g[0]["code"], "not_found");
        let h = published.json_on(&hall, "cmd/result");
        assert_eq!(h.len(), 1, "{h:?}");
        assert_eq!(h[0]["ok"], true, "{h:?}");
        let sent = lines_for(&mut r, 300).await;
        assert!(sent.iter().any(|l| l == "?SYSTEM,1"), "{sent:?}");
    }

    /// **A keypad press never started a button trigger.** homeCore's button
    /// trigger reads `pushed` / `held` / `released` / `double_tapped` — the
    /// button's number, set as it happens — and a keypad published only
    /// `button_N`, so an automation made with "when a button is pushed" on a
    /// Lutron keypad never ran.
    #[tokio::test]
    async fn a_keypad_press_reaches_the_button_trigger() {
        let mut r = repeater(0).await;
        let mut keypad = device(72, "Hall keypad", DeviceKind::Keypad);
        keypad.buttons = vec![1, 2, 3];
        keypad.all_buttons = vec![1, 2, 3];
        let (b, published, ids) = bridge("plugin.lutron-press", r.port, vec![keypad]).await;
        let (_cmd_tx, cmd_rx) = mpsc::channel(16);
        let (_learned_tx, learned_rx) = mpsc::unbounded_channel();
        tokio::spawn(b.run(cmd_rx, learned_rx));
        let session = tokio::time::timeout(Duration::from_secs(5), r.logins.recv())
            .await
            .expect("it connects")
            .unwrap();
        session
            .send("~DEVICE,72,2,3\r\n~DEVICE,72,2,4\r\n~DEVICE,72,3,6\r\n")
            .unwrap();
        let has = |p: &Published, k: &str, n: u64| {
            p.json_on(&ids[0], "state/partial")
                .iter()
                .any(|v| v[k] == json!(n))
        };
        assert!(
            published
                .until(3, |p| has(p, "pushed", 2)
                    && has(p, "released", 2)
                    && has(p, "double_tapped", 3))
                .await,
            "{:?}",
            published.json_on(&ids[0], "state/partial")
        );
        // Cleared at once, so the same button twice is two changes.
        let partials = published.json_on(&ids[0], "state/partial");
        let i = partials
            .iter()
            .position(|v| v["pushed"] == json!(2))
            .unwrap();
        assert!(partials[i + 1..]
            .iter()
            .any(|v| v.get("pushed") == Some(&serde_json::Value::Null)));
        // And the schema says so.
        let schema =
            crate::schema::device_schema_json(&device(72, "K", DeviceKind::Keypad)).unwrap();
        for k in ["pushed", "held", "released", "double_tapped"] {
            assert!(schema["attributes"].get(k).is_some(), "{k}");
        }
    }

    /// **A button pressed for good.** A press whose release went with the
    /// connection left `button_2` reading "press" until it was next touched.
    /// It is put back to `release` — without the `released` event, since
    /// nobody saw it let go.
    #[tokio::test]
    async fn a_button_down_when_the_session_ends_is_shown_released() {
        let mut r = repeater(0).await;
        let mut keypad = device(72, "Hall keypad", DeviceKind::Keypad);
        keypad.all_buttons = vec![1, 2, 3];
        let (b, published, ids) = bridge("plugin.lutron-letgo", r.port, vec![keypad]).await;
        let (_cmd_tx, cmd_rx) = mpsc::channel(16);
        let (_learned_tx, learned_rx) = mpsc::unbounded_channel();
        tokio::spawn(b.run(cmd_rx, learned_rx));
        let session = tokio::time::timeout(Duration::from_secs(5), r.logins.recv())
            .await
            .expect("it connects")
            .unwrap();
        session.send("~DEVICE,72,2,3\r\n").unwrap();
        let partials = |p: &Published| p.json_on(&ids[0], "state/partial");
        assert!(
            published
                .until(3, |p| partials(p).iter().any(|v| v["button_2"] == "press"))
                .await
        );
        drop(session);
        assert!(
            published
                .until(3, |p| partials(p).last().map(|v| v["button_2"].clone())
                    == Some(json!("release")))
                .await,
            "{:?}",
            partials(&published)
        );
        assert!(
            !partials(&published).iter().any(|v| v["released"] == 2),
            "no release event for a release nobody saw"
        );
    }

    /// **A hold after the release.** A hold timer that ran out while the
    /// loop was busy (a press_button's 100 ms, a scene's) queued its "hold",
    /// and a release read first left the button reading `hold`, the held
    /// automation running for a button already let go. Likewise the timer of
    /// an earlier press of the same button must not hold a newer one.
    #[tokio::test]
    async fn a_hold_that_arrives_after_its_release_is_ignored() {
        let mut keypad = device(72, "Hall keypad", DeviceKind::Keypad);
        keypad.all_buttons = vec![1, 2, 3];
        let (mut b, published, ids) = bridge("plugin.lutron-hold", 1, vec![keypad]).await;
        let (hold_tx, mut hold_rx) = mpsc::channel(8);
        b.lutron_cfg.hold_threshold_ms = 50;
        b.hold_threshold_ms = 50;

        // Pressed; its timer runs out; the release is read before the fire.
        b.handle_device_event(72, 2, DeviceAction::Press, &hold_tx)
            .await;
        let fired = hold_rx.recv().await.unwrap();
        b.handle_device_event(72, 2, DeviceAction::Release, &hold_tx)
            .await;
        b.handle_hold_event(fired).await;

        // Pressed again; the first press's timer fire arriving now is stale.
        b.handle_device_event(72, 2, DeviceAction::Press, &hold_tx)
            .await;
        b.handle_hold_event(fired).await;

        tokio::time::sleep(Duration::from_millis(300)).await;
        let partials = published.json_on(&ids[0], "state/partial");
        assert!(
            !partials.iter().any(|v| v["button_2"] == "hold"),
            "{partials:?}"
        );
        // The second press's own timer still holds it.
        let second = hold_rx.recv().await.unwrap();
        b.handle_hold_event(second).await;
        assert!(
            published
                .until(2, |p| p
                    .json_on(&ids[0], "state/partial")
                    .iter()
                    .any(|v| v["button_2"] == "hold"))
                .await
        );
    }

    /// **A disabled timeclock event read "enabled" after a reconnect.** RA2
    /// cannot be asked whether an event is enabled, so the plugin says what
    /// it last sent — but every connection published `enabled: true`, so a
    /// rule that disabled an event (holidays, say) was contradicted by the
    /// first network blip, while the repeater still had it disabled.
    #[tokio::test]
    async fn a_reconnect_keeps_a_timeclock_event_disabled() {
        let mut r = repeater(0).await;
        let (publisher, published) = test_support::publisher("plugin.lutron-tc").await;
        let tc = crate::config::TimeclockConfig {
            timeclock_id: 1,
            event_index: 3,
            name: "Porch at dusk".into(),
            area: None,
        };
        let id = publisher.device_id(&tc.local_id()).unwrap();
        let b = Bridge::new(
            vec![],
            vec![],
            vec![TimeclockEntry::new(tc, id.clone())],
            publisher,
            LutronConfig {
                host: "127.0.0.1".into(),
                port: r.port,
                reconnect_delay_secs: 1,
                ..Default::default()
            },
            PluginNotices::test_instance(),
            crate::ui_actions::link(),
            PluginStateWriter::test_instance("plugin.lutron-tc"),
        );
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (_learned_tx, learned_rx) = mpsc::unbounded_channel();
        tokio::spawn(b.run(cmd_rx, learned_rx));
        let session = r.logins.recv().await.unwrap();
        assert!(
            published
                .until(3, |p| !p.json_on(&id, "state").is_empty())
                .await
        );
        cmd_tx
            .send((id.clone(), json!({"enabled": false})))
            .await
            .unwrap();
        assert!(lines_for(&mut r, 500)
            .await
            .contains(&"#TIMECLOCK,1,6,3,2".to_string()));
        drop(session);
        let _again = tokio::time::timeout(Duration::from_secs(5), r.logins.recv())
            .await
            .expect("it reconnects")
            .unwrap();
        assert!(
            published
                .until(3, |p| p.json_on(&id, "state").len() >= 2)
                .await
        );
        let states = published.json_on(&id, "state");
        assert_eq!(states.last().unwrap()["enabled"], false, "{states:?}");
    }

    /// **Every reconnect switched each active scene off and on again.** The
    /// connection published `active: false` for every scene, and the LED
    /// query's answer put it back — two state changes, and an automation on
    /// "the scene became active" ran again, on every network blip.
    #[tokio::test]
    async fn a_reconnect_does_not_turn_an_active_scene_off() {
        let mut r = repeater(0).await;
        let plugin_id = "plugin.lutron-scene";
        let (publisher, published) = test_support::publisher(plugin_id).await;
        let scene = crate::config::SceneConfig {
            name: "Deck On".into(),
            main_repeater_id: 1,
            button_component: 6,
        };
        let id = publisher.device_id(&scene.local_id()).unwrap();
        let b = Bridge::new(
            vec![],
            vec![SceneEntry::new(scene, id.clone())],
            vec![],
            publisher,
            LutronConfig {
                host: "127.0.0.1".into(),
                port: r.port,
                reconnect_delay_secs: 1,
                ..Default::default()
            },
            PluginNotices::test_instance(),
            crate::ui_actions::link(),
            PluginStateWriter::test_instance(plugin_id),
        );
        let (_cmd_tx, cmd_rx) = mpsc::channel(16);
        let (_learned_tx, learned_rx) = mpsc::unbounded_channel();
        tokio::spawn(b.run(cmd_rx, learned_rx));
        let session = r.logins.recv().await.unwrap();
        session.send("~DEVICE,1,106,9,1\r\n").unwrap();
        assert!(
            published
                .until(3, |p| p
                    .json_on(&id, "state/partial")
                    .iter()
                    .any(|v| v["active"] == true))
                .await
        );
        drop(session);
        let _again = tokio::time::timeout(Duration::from_secs(5), r.logins.recv())
            .await
            .expect("it reconnects")
            .unwrap();
        assert!(
            published
                .until(3, |p| p.json_on(&id, "state").len() >= 2)
                .await
        );
        let states = published.json_on(&id, "state");
        assert_eq!(states[0]["active"], false, "unknown at the start");
        assert_eq!(states.last().unwrap()["active"], true, "{states:?}");
        // The whole state is replaced, so the LED it has confirmed stays in it.
        assert_eq!(states.last().unwrap()["led_component"], 106, "{states:?}");
    }

    /// A press or a light for a button the keypad does not have went to the
    /// repeater anyway and was reported done; the repeater's `~ERROR` is only
    /// logged. The keypad's own buttons are known, so it is refused here.
    #[tokio::test]
    async fn a_button_the_keypad_lacks_is_refused() {
        let mut keypad = device(72, "Hall keypad", DeviceKind::Keypad);
        keypad.buttons = vec![1, 2, 3];
        keypad.all_buttons = vec![1, 2, 3, 18, 19];
        let (mut b, _published, ids) = bridge("plugin.lutron-nobutton", 1, vec![keypad]).await;
        let (tx, mut rx) = mpsc::channel(8);
        for cmd in [
            json!({"action": "press_button", "button": 9}),
            json!({"action": "set_led", "button": 9, "state": "1"}),
        ] {
            let out = b.handle_homecore_command(&ids[0], cmd.clone(), &tx).await;
            assert_eq!(
                out.map(|_| ()).map_err(|e| e.0),
                Err("invalid_params"),
                "{cmd}"
            );
        }
        assert!(rx.try_recv().is_err(), "nothing went to the repeater");
        // Its own buttons still work.
        let out = b
            .handle_homecore_command(
                &ids[0],
                json!({"action": "press_button", "button": 18}),
                &tx,
            )
            .await;
        assert!(out.is_ok());
        assert_eq!(rx.try_recv().unwrap(), "#DEVICE,72,18,3\r\n");
    }

    /// The repeater going away left every load "online": homeCore showed
    /// working lights and rules kept commanding them, while nothing could
    /// reach them.
    #[tokio::test]
    async fn losing_the_repeater_takes_its_devices_offline() {
        let mut r = repeater(0).await;
        let (b, published, ids) = bridge(
            "plugin.lutron-lost",
            r.port,
            vec![device(12, "Hall", DeviceKind::Dimmer)],
        )
        .await;
        let (_cmd_tx, cmd_rx) = mpsc::channel(16);
        let (_learned_tx, learned_rx) = mpsc::unbounded_channel();
        tokio::spawn(b.run(cmd_rx, learned_rx));
        let session = tokio::time::timeout(Duration::from_secs(5), r.logins.recv())
            .await
            .expect("it connects")
            .unwrap();
        assert!(
            published
                .until(3, |p| p.text_on(&ids[0], "availability") == ["online"])
                .await
        );
        drop(session); // the repeater hangs up
        assert!(
            published
                .until(3, |p| p
                    .text_on(&ids[0], "availability")
                    .contains(&"offline".to_string()))
                .await,
            "{:?}",
            published.text_on(&ids[0], "availability")
        );
    }
}
