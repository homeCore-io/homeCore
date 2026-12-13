//! `hc-state` — device registry and state persistence.
//!
//! Two storage back-ends:
//! - **redb** — device registry, rules, scenes, areas, users (single shared `Database`).
//! - **SQLite/rusqlite** — append-only time-series history.
//!
//! All public methods are async wrappers around `spawn_blocking`.

use anyhow::{Context, Result};
use hc_auth::User;
use hc_types::device::{Area, DeviceState, RoomLightsSnapshot};
use hc_types::event::Event;
use hc_types::rule::{Rule, Scene};
use redb::Database;
use serde_json::Value;
use std::sync::{Arc, OnceLock};
use tracing::info;
use uuid::Uuid;

pub mod alert_rule_store;
pub mod api_key_store;
pub mod audit_store;
pub mod battery_store;
pub mod device_store;
pub mod history;
pub mod plugin_runtime_store;
pub mod plugin_state_store;
pub mod refresh_token_store;
pub mod room_lights_store;
pub mod rotation_store;
pub mod rule_store;
pub mod schema_store;
pub mod user_store;

use alert_rule_store::AlertRuleStore;
use api_key_store::ApiKeyStore;
use audit_store::AuditStore;
use battery_store::BatteryStore;
use device_store::{DeviceStore, DeviceWrite};
use history::{HistoryReport, HistoryStore, HistoryWriter};
use plugin_state_store::PluginStateStore;
use refresh_token_store::RefreshTokenStore;
use room_lights_store::RoomLightsStore;
use rotation_store::RotationStore;
use rule_store::RuleStore;
use schema_store::SchemaStore;
use user_store::UserStore;

pub use api_key_store::ApiKeyRecord;
pub use audit_store::{AuditActorType, AuditEntry, AuditQuery, AuditResult};
pub use battery_store::{BatteryEdge, BatteryRecord};
pub use plugin_runtime_store::{PlacementRecord, PluginRuntimeStore, RuntimeRecord};
pub use refresh_token_store::RefreshTokenRecord;

/// A listing leaves out records that no longer deserialize, rather than
/// failing and hiding every good one with them. One warning per call names
/// every key left out, so a listing polled on a timer doesn't log per record.
pub(crate) fn warn_unreadable(what: &str, keys: &[String]) {
    if !keys.is_empty() {
        tracing::warn!(
            count = keys.len(),
            keys = %keys.join(", "),
            "skipping unreadable {what} records"
        );
    }
}

/// Combined handle to both storage back-ends.
#[derive(Clone)]
pub struct StateStore {
    devices: Arc<DeviceStore>,
    rules: Arc<RuleStore>,
    history: Arc<HistoryStore>,
    /// Writes state reports' history, in order, off the blocking pool.
    history_writer: Arc<HistoryWriter>,
    schemas: Arc<SchemaStore>,
    users: Arc<UserStore>,
    api_keys: Arc<ApiKeyStore>,
    refresh_tokens: Arc<RefreshTokenStore>,
    audit: Arc<AuditStore>,
    battery: Arc<BatteryStore>,
    alert_rules: Arc<AlertRuleStore>,
    plugin_state: Arc<PluginStateStore>,
    plugin_runtimes: Arc<PluginRuntimeStore>,
    room_lights: Arc<RoomLightsStore>,
    rotations: Arc<RotationStore>,
    /// TRANSITION(core-ids): renamed devices' history moves one device
    /// at a time, after the rename. See [`StateStore::rename_device`].
    history_moves: Arc<tokio::sync::Mutex<()>>,
    /// Where changes to the house's catalogue are announced. See [`on_change`].
    ///
    /// [`on_change`]: StateStore::on_change
    changes: Arc<OnceLock<ChangeSink>>,
    /// Test hook: run at each step of a rename, to fail one or to change a
    /// device while it runs. See [`StateStore::rename_step`].
    #[cfg(test)]
    rename_hook: Arc<std::sync::Mutex<Option<RenameHook>>>,
}

#[cfg(test)]
type RenameHook = Box<dyn Fn(&str) -> Result<()> + Send + Sync>;

/// TRANSITION(core-ids): what [`StateStore::rename_device`] moved
/// besides the device itself.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RenameReport {
    /// Other devices that named it (children, glue groups and thresholds).
    pub devices: usize,
    pub scenes: usize,
    pub rotations: usize,
    pub room_lights: usize,
    /// Alert rules and ignores.
    pub alert_rules: usize,
}

/// TRANSITION(core-ids): point what `d` says of device `from` —
/// its parent, glue `member_ids` and `source_device_id` — at `to`. Whether
/// anything changed.
fn repoint_device(d: &mut DeviceState, from: &str, to: &str) -> bool {
    let mut changed = false;
    if d.parent_device_id.as_deref() == Some(from) {
        d.parent_device_id = Some(to.to_string());
        changed = true;
    }
    if let Some(Value::Array(members)) = d.attributes.get_mut("member_ids") {
        for m in members.iter_mut() {
            if m.as_str() == Some(from) {
                *m = Value::String(to.to_string());
                changed = true;
            }
        }
    }
    if let Some(src) = d.attributes.get_mut("source_device_id") {
        if src.as_str() == Some(from) {
            *src = Value::String(to.to_string());
            changed = true;
        }
    }
    changed
}

/// Receives the events the store raises. See [`StateStore::on_change`].
type ChangeSink = Arc<dyn Fn(Event) + Send + Sync>;

impl StateStore {
    /// Announce changes to devices and scenes through `sink` from now on.
    ///
    /// **The store raises these, rather than each edit path, because the edit
    /// paths are many.** Devices are written by registration, by every state
    /// report, by a dozen API handlers, by the timer, switch and mode
    /// managers and by room edits; they are deleted from eight places. An
    /// event raised at each of those would be missing from whichever one was
    /// written next. Here, every write is seen once.
    ///
    /// Raises [`Event::DeviceAdded`], [`Event::DeviceMetadataChanged`] (not
    /// for a write that only moved state — that has its own event),
    /// [`Event::DeviceRemoved`], [`Event::SceneChanged`] and
    /// [`Event::SceneRemoved`]. Set once, at startup; later calls are ignored.
    /// A store with no sink — a test, a tool — raises nothing.
    pub fn on_change(&self, sink: impl Fn(Event) + Send + Sync + 'static) {
        let _ = self.changes.set(Arc::new(sink));
    }

    /// Test hook: a rename reaching `step`. Nothing outside tests.
    #[cfg(test)]
    fn rename_step(&self, step: &str) -> Result<()> {
        match self.rename_hook.lock().unwrap().as_ref() {
            Some(hook) => hook(step),
            None => Ok(()),
        }
    }

    #[cfg(not(test))]
    #[inline]
    fn rename_step(&self, _step: &str) -> Result<()> {
        Ok(())
    }

    fn announce(&self, event: impl FnOnce() -> Event) {
        if let Some(sink) = self.changes.get() {
            sink(event());
        }
    }

    /// Open (or create) the databases at the given paths. The audit log
    /// defaults to `<parent-of-history_db_path>/audit.db` — use
    /// [`open_with_audit`] to override.
    pub async fn open(state_db_path: &str, history_db_path: &str) -> Result<Self> {
        let audit_path = std::path::Path::new(history_db_path)
            .parent()
            .map(|d| d.join("audit.db"))
            .unwrap_or_else(|| std::path::PathBuf::from("audit.db"));
        Self::open_with_audit(state_db_path, history_db_path, audit_path.to_str().unwrap()).await
    }

    /// Open all stores with an explicit audit log path.
    pub async fn open_with_audit(
        state_db_path: &str,
        history_db_path: &str,
        audit_db_path: &str,
    ) -> Result<Self> {
        info!(%state_db_path, %history_db_path, %audit_db_path, "Opening state store");
        let state_path = state_db_path.to_string();
        let history_path = history_db_path.to_string();
        let audit_path = audit_db_path.to_string();

        let (
            devices,
            rules,
            history,
            schemas,
            users,
            api_keys,
            refresh_tokens,
            audit,
            battery,
            alert_rules,
            plugin_state,
            plugin_runtimes,
            room_lights,
            rotations,
        ) = tokio::task::spawn_blocking(move || {
            // Ensure parent directories exist before opening databases.
            if let Some(parent) = std::path::Path::new(&state_path).parent() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create state DB directory: {}", parent.display())
                })?;
            }
            if let Some(parent) = std::path::Path::new(&history_path).parent() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!(
                        "failed to create history DB directory: {}",
                        parent.display()
                    )
                })?;
            }
            if let Some(parent) = std::path::Path::new(&audit_path).parent() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create audit DB directory: {}", parent.display())
                })?;
            }

            // Single redb::Database shared between DeviceStore, RuleStore, and UserStore.
            let db = Arc::new(
                Database::create(&state_path).map_err(|e| explain_open_failure(e, &state_path))?,
            );
            let devices = DeviceStore::new(Arc::clone(&db))?;
            let rules = RuleStore::new(Arc::clone(&db))?;
            let history = HistoryStore::open(&history_path)?;
            let schemas = SchemaStore::new(Arc::clone(&db))?;
            let users = UserStore::new(Arc::clone(&db))?;
            let api_keys = ApiKeyStore::new(Arc::clone(&db))?;
            let refresh_tokens = RefreshTokenStore::new(Arc::clone(&db))?;
            let audit = AuditStore::open(std::path::Path::new(&audit_path))?;
            let battery = BatteryStore::new(Arc::clone(&db))?;
            let alert_rules = AlertRuleStore::new(Arc::clone(&db))?;
            let plugin_state = PluginStateStore::new(Arc::clone(&db))?;
            let plugin_runtimes = PluginRuntimeStore::new(Arc::clone(&db))?;
            let room_lights = RoomLightsStore::new(Arc::clone(&db))?;
            let rotations = RotationStore::new(Arc::clone(&db))?;
            Ok::<_, anyhow::Error>((
                devices,
                rules,
                history,
                schemas,
                users,
                api_keys,
                refresh_tokens,
                audit,
                battery,
                alert_rules,
                plugin_state,
                plugin_runtimes,
                room_lights,
                rotations,
            ))
        })
        .await??;

        let history = Arc::new(history);
        let history_writer = Arc::new(HistoryWriter::start(
            Arc::clone(&history),
            history::HISTORY_QUEUE,
        )?);
        Ok(Self {
            devices: Arc::new(devices),
            rules: Arc::new(rules),
            history,
            history_writer,
            history_moves: Arc::new(tokio::sync::Mutex::new(())),
            schemas: Arc::new(schemas),
            users: Arc::new(users),
            api_keys: Arc::new(api_keys),
            refresh_tokens: Arc::new(refresh_tokens),
            audit: Arc::new(audit),
            battery: Arc::new(battery),
            alert_rules: Arc::new(alert_rules),
            plugin_state: Arc::new(plugin_state),
            plugin_runtimes: Arc::new(plugin_runtimes),
            room_lights: Arc::new(room_lights),
            rotations: Arc::new(rotations),
            changes: Arc::new(OnceLock::new()),
            #[cfg(test)]
            rename_hook: Arc::default(),
        })
    }

    // --- Plugin-learned state (D8 split, leg 2) ---

    /// Full learned-state document a plugin has persisted, or `None`.
    /// Enrollment records for container-hosted plugin runtimes.
    ///
    /// Handed out rather than wrapped in async helpers like the device store,
    /// because every caller is an HTTP handler that already has an executor and
    /// the operations are single small reads.
    pub fn plugin_runtimes(&self) -> Arc<PluginRuntimeStore> {
        Arc::clone(&self.plugin_runtimes)
    }

    pub async fn plugin_state_get(&self, plugin_id: &str) -> Result<Option<serde_json::Value>> {
        let store = Arc::clone(&self.plugin_state);
        let id = plugin_id.to_string();
        tokio::task::spawn_blocking(move || store.get(&id)).await?
    }

    /// Replace a plugin's entire learned-state document.
    pub async fn plugin_state_put(&self, plugin_id: &str, state: &serde_json::Value) -> Result<()> {
        let store = Arc::clone(&self.plugin_state);
        let id = plugin_id.to_string();
        let state = state.clone();
        tokio::task::spawn_blocking(move || store.put(&id, &state)).await?
    }

    /// Shallow-merge a delta into a plugin's learned state; returns the merged
    /// document. See [`plugin_state_store::PluginStateStore::merge`].
    pub async fn plugin_state_merge(
        &self,
        plugin_id: &str,
        delta: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let store = Arc::clone(&self.plugin_state);
        let id = plugin_id.to_string();
        let delta = delta.clone();
        tokio::task::spawn_blocking(move || store.merge(&id, &delta)).await?
    }

    /// Drop a plugin's learned state (e.g. on deregistration).
    pub async fn plugin_state_delete(&self, plugin_id: &str) -> Result<bool> {
        let store = Arc::clone(&self.plugin_state);
        let id = plugin_id.to_string();
        tokio::task::spawn_blocking(move || store.delete(&id)).await?
    }

    /// All plugin ids with persisted learned state (for boot-time re-publish).
    pub async fn plugin_state_list_ids(&self) -> Result<Vec<String>> {
        let store = Arc::clone(&self.plugin_state);
        tokio::task::spawn_blocking(move || store.list_ids()).await?
    }

    // --- Battery latch ---

    /// Apply a new battery reading. Returns `Some(edge)` when the latch
    /// state machine transitions, `None` for noise inside the band.
    pub async fn evaluate_battery(
        &self,
        device_id: &str,
        pct: f64,
        threshold: f64,
        recover_band: f64,
    ) -> Result<Option<BatteryEdge>> {
        let store = Arc::clone(&self.battery);
        let id = device_id.to_string();
        tokio::task::spawn_blocking(move || store.evaluate(&id, pct, threshold, recover_band))
            .await?
    }

    // --- Alert time rules (H4) ---

    pub async fn list_alert_rules(&self) -> Result<Vec<hc_types::alert::AlertRule>> {
        let store = Arc::clone(&self.alert_rules);
        tokio::task::spawn_blocking(move || store.list()).await?
    }

    pub async fn get_alert_rule(&self, id: &str) -> Result<Option<hc_types::alert::AlertRule>> {
        let store = Arc::clone(&self.alert_rules);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.get(&id)).await?
    }

    pub async fn upsert_alert_rule(&self, rule: hc_types::alert::AlertRule) -> Result<()> {
        let store = Arc::clone(&self.alert_rules);
        tokio::task::spawn_blocking(move || store.upsert(&rule)).await?
    }

    /// Whether there was such a rule.
    pub async fn delete_alert_rule(&self, id: &str) -> Result<bool> {
        let store = Arc::clone(&self.alert_rules);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.delete(&id)).await?
    }

    // --- Alert ignores ---

    pub async fn list_alert_ignores(&self) -> Result<Vec<hc_types::alert::AlertIgnore>> {
        let store = Arc::clone(&self.alert_rules);
        tokio::task::spawn_blocking(move || store.list_ignores()).await?
    }

    pub async fn upsert_alert_ignore(&self, ignore: hc_types::alert::AlertIgnore) -> Result<()> {
        let store = Arc::clone(&self.alert_rules);
        tokio::task::spawn_blocking(move || store.upsert_ignore(&ignore)).await?
    }

    /// Whether there was such an ignore.
    pub async fn delete_alert_ignore(&self, id: &str) -> Result<bool> {
        let store = Arc::clone(&self.alert_rules);
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.delete_ignore(&id)).await?
    }

    // --- Plugins' kinds of alert ---

    pub async fn list_alert_topic_settings(
        &self,
    ) -> Result<Vec<hc_types::alert::AlertTopicSetting>> {
        let store = Arc::clone(&self.alert_rules);
        tokio::task::spawn_blocking(move || store.list_topic_settings()).await?
    }

    pub async fn put_alert_topic_setting(
        &self,
        setting: hc_types::alert::AlertTopicSetting,
    ) -> Result<()> {
        let store = Arc::clone(&self.alert_rules);
        tokio::task::spawn_blocking(move || store.put_topic_setting(&setting)).await?
    }

    /// Drop the battery latch entry for a device (called when the device
    /// is deleted from the registry).
    pub async fn forget_battery(&self, device_id: &str) -> Result<()> {
        let store = Arc::clone(&self.battery);
        let id = device_id.to_string();
        tokio::task::spawn_blocking(move || store.forget(&id)).await?
    }

    // --- Audit log ---

    /// Record an audit event. Returns the inserted rowid. Best-effort —
    /// failures are surfaced to callers but should be logged and not crash
    /// the originating operation.
    pub async fn record_audit(&self, entry: &AuditEntry) -> Result<i64> {
        let store = Arc::clone(&self.audit);
        let e = entry.clone();
        tokio::task::spawn_blocking(move || store.record(&e)).await?
    }

    pub async fn query_audit(&self, query: &AuditQuery) -> Result<Vec<AuditEntry>> {
        let store = Arc::clone(&self.audit);
        let q = query.clone();
        tokio::task::spawn_blocking(move || store.query(&q)).await?
    }

    pub async fn prune_audit_before(&self, cutoff: chrono::DateTime<chrono::Utc>) -> Result<usize> {
        let store = Arc::clone(&self.audit);
        tokio::task::spawn_blocking(move || store.prune_before(cutoff)).await?
    }

    pub async fn audit_count(&self) -> Result<i64> {
        let store = Arc::clone(&self.audit);
        tokio::task::spawn_blocking(move || store.count()).await?
    }

    // --- Refresh tokens ---

    pub async fn create_refresh_token(&self, record: &RefreshTokenRecord) -> Result<()> {
        let store = Arc::clone(&self.refresh_tokens);
        let r = record.clone();
        tokio::task::spawn_blocking(move || store.create(&r)).await?
    }

    pub async fn refresh_prefix_exists(&self, prefix: &str) -> Result<bool> {
        let store = Arc::clone(&self.refresh_tokens);
        let p = prefix.to_string();
        tokio::task::spawn_blocking(move || store.prefix_exists(&p)).await?
    }

    pub async fn get_refresh_by_prefix(&self, prefix: &str) -> Result<Option<RefreshTokenRecord>> {
        let store = Arc::clone(&self.refresh_tokens);
        let p = prefix.to_string();
        tokio::task::spawn_blocking(move || store.get_by_prefix(&p)).await?
    }

    pub async fn get_refresh_by_id(&self, id: Uuid) -> Result<Option<RefreshTokenRecord>> {
        let store = Arc::clone(&self.refresh_tokens);
        tokio::task::spawn_blocking(move || store.get_by_id(id)).await?
    }

    pub async fn list_refresh_by_user(&self, user_id: Uuid) -> Result<Vec<RefreshTokenRecord>> {
        let store = Arc::clone(&self.refresh_tokens);
        tokio::task::spawn_blocking(move || store.list_by_user(user_id)).await?
    }

    pub async fn mark_refresh_used(&self, id: Uuid) -> Result<()> {
        let store = Arc::clone(&self.refresh_tokens);
        let now = chrono::Utc::now();
        tokio::task::spawn_blocking(move || store.mark_used(id, now)).await?
    }

    pub async fn revoke_refresh_chain(&self, id: Uuid) -> Result<usize> {
        let store = Arc::clone(&self.refresh_tokens);
        let now = chrono::Utc::now();
        tokio::task::spawn_blocking(move || store.revoke_chain(id, now)).await?
    }

    /// Sessions ended since `since` (a token of theirs revoked), with when —
    /// so a restart remembers which access tokens no longer count.
    pub async fn ended_sessions_since(
        &self,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<(Uuid, chrono::DateTime<chrono::Utc>)>> {
        let store = self.refresh_tokens.clone();
        tokio::task::spawn_blocking(move || store.ended_since(since)).await?
    }

    pub async fn revoke_refresh(&self, id: Uuid) -> Result<bool> {
        let store = Arc::clone(&self.refresh_tokens);
        let now = chrono::Utc::now();
        tokio::task::spawn_blocking(move || store.revoke(id, now)).await?
    }

    pub async fn prune_refresh_tokens(&self) -> Result<usize> {
        let store = Arc::clone(&self.refresh_tokens);
        let now = chrono::Utc::now();
        tokio::task::spawn_blocking(move || store.prune(now)).await?
    }

    // --- API keys ---

    pub async fn create_api_key(&self, record: &ApiKeyRecord) -> Result<()> {
        let store = Arc::clone(&self.api_keys);
        let r = record.clone();
        tokio::task::spawn_blocking(move || store.create(&r)).await?
    }

    pub async fn api_key_prefix_exists(&self, prefix: &str) -> Result<bool> {
        let store = Arc::clone(&self.api_keys);
        let p = prefix.to_string();
        tokio::task::spawn_blocking(move || store.prefix_exists(&p)).await?
    }

    pub async fn get_api_key_by_prefix(&self, prefix: &str) -> Result<Option<ApiKeyRecord>> {
        let store = Arc::clone(&self.api_keys);
        let p = prefix.to_string();
        tokio::task::spawn_blocking(move || store.get_by_prefix(&p)).await?
    }

    pub async fn get_api_key_by_id(&self, id: Uuid) -> Result<Option<ApiKeyRecord>> {
        let store = Arc::clone(&self.api_keys);
        tokio::task::spawn_blocking(move || store.get_by_id(id)).await?
    }

    pub async fn list_api_keys(&self) -> Result<Vec<ApiKeyRecord>> {
        let store = Arc::clone(&self.api_keys);
        tokio::task::spawn_blocking(move || store.list()).await?
    }

    pub async fn list_api_keys_by_owner(&self, owner_uid: Uuid) -> Result<Vec<ApiKeyRecord>> {
        let store = Arc::clone(&self.api_keys);
        tokio::task::spawn_blocking(move || store.list_by_owner(owner_uid)).await?
    }

    pub async fn update_api_key(&self, record: &ApiKeyRecord) -> Result<()> {
        let store = Arc::clone(&self.api_keys);
        let r = record.clone();
        tokio::task::spawn_blocking(move || store.update(&r)).await?
    }

    pub async fn revoke_api_key(&self, id: Uuid) -> Result<bool> {
        let store = Arc::clone(&self.api_keys);
        let now = chrono::Utc::now();
        tokio::task::spawn_blocking(move || store.revoke(id, now)).await?
    }

    pub async fn delete_api_key(&self, id: Uuid) -> Result<bool> {
        let store = Arc::clone(&self.api_keys);
        tokio::task::spawn_blocking(move || store.delete(id)).await?
    }

    pub async fn list_api_keys_by_plugin(&self, plugin_id: &str) -> Result<Vec<ApiKeyRecord>> {
        let store = Arc::clone(&self.api_keys);
        let p = plugin_id.to_string();
        tokio::task::spawn_blocking(move || store.list_by_plugin(&p)).await?
    }

    pub async fn touch_api_key_last_used(&self, id: Uuid) -> Result<()> {
        let store = Arc::clone(&self.api_keys);
        let now = chrono::Utc::now();
        tokio::task::spawn_blocking(move || store.touch_last_used(id, now)).await?
    }

    pub async fn replace_api_key_secret(
        &self,
        id: Uuid,
        new_prefix: String,
        new_hash: String,
    ) -> Result<Option<ApiKeyRecord>> {
        let store = Arc::clone(&self.api_keys);
        let now = chrono::Utc::now();
        tokio::task::spawn_blocking(move || store.replace_secret(id, new_prefix, new_hash, now))
            .await?
    }

    // --- Device registry ---

    /// From memory: no disk read, so no blocking thread.
    pub async fn get_device(&self, device_id: &str) -> Result<Option<DeviceState>> {
        self.devices.get(device_id)
    }

    pub async fn upsert_device(&self, state: &DeviceState) -> Result<()> {
        // Most writes change only what a known device reports: kept in memory
        // and written at the next flush (see `DeviceStore::upsert_state_only`),
        // with nothing to announce.
        if self.devices.upsert_state_only(state) {
            return Ok(());
        }
        let store = Arc::clone(&self.devices);
        let s = state.clone();
        let kind = tokio::task::spawn_blocking(move || store.upsert(&s)).await??;
        let timestamp = chrono::Utc::now();
        match kind {
            DeviceWrite::Added => {
                // TRANSITION(core-ids): an id renamed away and now a
                // device again keeps its own history.
                self.history.forget_rename(&state.device_id);
                self.announce(|| Event::DeviceAdded {
                    timestamp,
                    device: Box::new(state.clone()),
                })
            }
            DeviceWrite::MetadataChanged => self.announce(|| Event::DeviceMetadataChanged {
                timestamp,
                device: Box::new(state.clone()),
            }),
            DeviceWrite::StateOnly => {}
        }
        Ok(())
    }

    /// A report that changed nothing but when the device was last heard and
    /// its provenance: seen by reads at once, on disk at the next
    /// [`flush_seen`](Self::flush_seen). See [`DeviceStore::note_seen`].
    pub fn note_device_seen(
        &self,
        device_id: &str,
        last_seen: chrono::DateTime<chrono::Utc>,
        last_change: Option<hc_types::device::DeviceChange>,
    ) {
        self.devices.note_seen(device_id, last_seen, last_change);
    }

    /// Put the noted "last heard" times on disk, in one commit.
    pub async fn flush_seen(&self) -> Result<usize> {
        let store = Arc::clone(&self.devices);
        tokio::task::spawn_blocking(move || store.flush_seen()).await?
    }

    /// Put device state changed only in memory on disk, in one commit (see
    /// `DeviceStore::upsert_state_only`). Run every second, at shutdown and
    /// before a backup.
    pub async fn flush_devices(&self) -> Result<usize> {
        let store = Arc::clone(&self.devices);
        tokio::task::spawn_blocking(move || store.flush()).await?
    }

    // --- Removed plugin devices ---

    pub async fn forget_device(&self, f: device_store::ForgottenDevice) -> Result<()> {
        let store = Arc::clone(&self.devices);
        tokio::task::spawn_blocking(move || store.forget(&f)).await?
    }

    pub async fn is_forgotten(&self, device_id: &str) -> Result<bool> {
        let store = Arc::clone(&self.devices);
        let id = device_id.to_string();
        tokio::task::spawn_blocking(move || store.is_forgotten(&id)).await?
    }

    /// TRANSITION(core-ids): every device moved to a new id.
    pub async fn list_renamed_devices(&self) -> Result<Vec<device_store::RenamedDevice>> {
        let store = Arc::clone(&self.devices);
        tokio::task::spawn_blocking(move || store.list_renamed()).await?
    }

    pub async fn list_forgotten(&self) -> Result<Vec<device_store::ForgottenDevice>> {
        let store = Arc::clone(&self.devices);
        tokio::task::spawn_blocking(move || store.list_forgotten()).await?
    }

    /// Whether there was such a record.
    pub async fn unforget_device(&self, device_id: &str) -> Result<bool> {
        let store = Arc::clone(&self.devices);
        let id = device_id.to_string();
        tokio::task::spawn_blocking(move || store.unforget(&id)).await?
    }

    pub async fn delete_device(&self, device_id: &str) -> Result<bool> {
        // As it was, for what follows the removal (rules naming it by name).
        let record = self.devices.get_shared(device_id);
        let store = Arc::clone(&self.devices);
        let id = device_id.to_string();
        let removed = tokio::task::spawn_blocking(move || store.delete(&id)).await??;
        if removed {
            // A device re-added under the same id starts with no battery
            // latch, so a low battery is reported again.
            if let Err(e) = self.forget_battery(device_id).await {
                tracing::warn!(device_id, error = %e, "could not clear the battery latch");
            }
            self.announce(|| Event::DeviceRemoved {
                timestamp: chrono::Utc::now(),
                device_id: device_id.to_string(),
                removed: record,
            });
        }
        Ok(removed)
    }
    /// TRANSITION(core-ids): move a device to its new id (`mode_night` →
    /// `core.mode_night`, the one-time move of core's own devices), with
    /// everything the store holds that names it: its record (name, room and
    /// the rest kept), other devices' `parent_device_id` and glue
    /// `member_ids`/`source_device_id`, its schema, history, scenes,
    /// rotations (keeping where they are; a mode is named in their choices),
    /// saved room lights, alert rules and
    /// ignores. `None` when there is no device `from`.
    ///
    /// Not a removal and an addition: a removal would turn off every rule
    /// naming the device. What lives outside the store (rule files, mode
    /// definitions, glue config) is rewritten by the caller.
    ///
    /// When `to` already exists, the old record wins: it carries what the
    /// house set by hand — unless it has nothing set by hand (see
    /// [`DeviceStore::rename`]).
    ///
    /// **What names the device moves first, the device itself last**, in one
    /// commit. A step that fails leaves the device at its old id, so the next
    /// try — which looks for it there — finishes the job; each step skips
    /// what an earlier try already moved.
    pub async fn rename_device(&self, from: &str, to: &str) -> Result<Option<RenameReport>> {
        if self.devices.get_shared(from).is_none() {
            return Ok(None);
        }
        let mut report = RenameReport::default();

        // Other devices naming it: children, and glue groups and thresholds.
        // Each is changed as it stands when written, not as listed: a
        // child's report landing meanwhile is kept.
        let swap = |v: &mut String| {
            if v == from {
                *v = to.to_string();
                true
            } else {
                false
            }
        };
        for d in self.devices.list_shared() {
            if !repoint_device(&mut DeviceState::clone(&d), from, to) {
                continue;
            }
            self.rename_step("child")?;
            let store = Arc::clone(&self.devices);
            let (id, f, t) = (d.device_id.clone(), from.to_string(), to.to_string());
            if tokio::task::spawn_blocking(move || store.modify(&id, |d| repoint_device(d, &f, &t)))
                .await??
            {
                report.devices += 1;
            }
        }

        if let Some(schema) = self.schemas.get(from)? {
            self.upsert_device_schema(to, &schema).await?;
            self.delete_device_schema(from).await?;
        }
        if let Err(e) = self.forget_battery(from).await {
            tracing::warn!(device_id = from, error = %e, "could not clear the battery latch of a renamed device");
        }

        self.rename_step("scenes")?;
        for mut scene in self.list_scenes().await? {
            if let Some(v) = scene.states.remove(from) {
                scene.states.insert(to.to_string(), v);
                self.upsert_scene(&scene).await?;
                report.scenes += 1;
            }
        }
        for mut r in self.list_rotations().await? {
            // The device it plays on, or a mode (a device too) one of its
            // choices waits for.
            let mut changed = swap(&mut r.device_id);
            for c in &mut r.choices {
                if let Some(when) = c.only_when.as_mut() {
                    for m in &mut when.modes {
                        changed |= swap(m);
                    }
                }
            }
            if changed {
                // Saving a rotation for another device starts it again;
                // this is the same device, so it keeps its place — in the
                // same commit, so a crash can't lose it in between.
                let store = Arc::clone(&self.rotations);
                let saved = r.clone();
                tokio::task::spawn_blocking(move || store.put_keeping_state(&saved)).await??;
                self.announce(|| Event::RotationChanged {
                    timestamp: chrono::Utc::now(),
                    rotation: r,
                });
                report.rotations += 1;
            }
        }
        {
            let store = Arc::clone(&self.room_lights);
            let (from, to) = (from.to_string(), to.to_string());
            report.room_lights = tokio::task::spawn_blocking(move || -> Result<usize> {
                let mut n = 0;
                for mut s in store.list()? {
                    let mut changed = false;
                    for l in &mut s.lights {
                        if l.device_id == from {
                            l.device_id = to.clone();
                            changed = true;
                        }
                    }
                    for id in &mut s.scenes {
                        if *id == from {
                            *id = to.clone();
                            changed = true;
                        }
                    }
                    if changed {
                        store.put(&s)?;
                        n += 1;
                    }
                }
                Ok(n)
            })
            .await??;
        }
        for mut rule in self.list_alert_rules().await? {
            if rule.device_ids.iter().any(|d| d == from) {
                for d in &mut rule.device_ids {
                    swap(d);
                }
                self.upsert_alert_rule(rule).await?;
                report.alert_rules += 1;
            }
        }
        for mut ignore in self.list_alert_ignores().await? {
            if ignore.device_id.as_mut().is_some_and(swap) {
                self.upsert_alert_ignore(ignore).await?;
                report.alert_rules += 1;
            }
        }

        // Last, in one commit: the device itself.
        self.rename_step("device")?;
        let moved = {
            let store = Arc::clone(&self.devices);
            let (from, to) = (from.to_string(), to.to_string());
            tokio::task::spawn_blocking(move || store.rename(&from, &to, chrono::Utc::now()))
                .await??
        };
        let Some(moved) = moved else {
            // Removed while the rest moved.
            return Ok(None);
        };

        // The history moves afterwards, not while the caller waits. A busy
        // device has a great many rows, and moving them made each rename take
        // the state bridge seconds during the 0.3.0 upgrade, holding up every
        // device report and plugin reply behind it. New readings go under the
        // new id meanwhile; the old ones follow shortly, and so does any
        // reading for the old id written late.
        self.history.note_rename(from, to);
        {
            let store = Arc::clone(&self.history);
            let moves = Arc::clone(&self.history_moves);
            let (from, to) = (from.to_string(), to.to_string());
            tokio::spawn(async move {
                let _one_at_a_time = moves.lock().await;
                let f = from.clone();
                match tokio::task::spawn_blocking(move || store.move_renamed(&f)).await {
                    Ok(Ok(rows)) => info!(from, to, rows, "Renamed device's history moved"),
                    Ok(Err(e)) => tracing::warn!(from, to, error = %e,
                        "Renamed device's history could not be moved; it stays under the old id"),
                    Err(e) => tracing::warn!(from, to, error = %e,
                        "Renamed device's history move stopped"),
                }
            });
        }

        self.announce(|| Event::DeviceRenamed {
            timestamp: chrono::Utc::now(),
            from: from.to_string(),
            to: to.to_string(),
        });
        // Clients list it under its new id from here.
        self.announce(|| Event::DeviceAdded {
            timestamp: chrono::Utc::now(),
            device: Box::new(moved.clone()),
        });
        Ok(Some(report))
    }

    /// From memory: no disk read, so no blocking thread.
    pub async fn list_devices(&self) -> Result<Vec<DeviceState>> {
        self.devices.list()
    }

    /// Every device, shared with the store's memory instead of copied: for
    /// readers that only look (listing every device copied ~200 records).
    pub fn list_devices_shared(&self) -> Vec<Arc<DeviceState>> {
        self.devices.list_shared()
    }

    /// One device, shared with the store's memory instead of copied: for
    /// readers that only look, such as a rule naming a device in its log.
    pub fn get_device_shared(&self, device_id: &str) -> Option<Arc<DeviceState>> {
        self.devices.get_shared(device_id)
    }

    /// The devices whose id starts with `prefix` (glue's `group_`, …), from
    /// memory, without copying the others.
    pub fn list_devices_with_prefix(&self, prefix: &str) -> Vec<DeviceState> {
        self.devices.list_prefix(prefix)
    }

    /// How many devices there are, without copying them.
    pub fn device_count(&self) -> usize {
        self.devices.count()
    }

    // --- Device schemas ---

    pub async fn upsert_device_schema(
        &self,
        device_id: &str,
        schema: &hc_types::DeviceSchema,
    ) -> Result<()> {
        let store = Arc::clone(&self.schemas);
        let id = device_id.to_string();
        let s = schema.clone();
        tokio::task::spawn_blocking(move || store.upsert(&id, &s)).await?
    }

    pub async fn get_device_schema(
        &self,
        device_id: &str,
    ) -> Result<Option<hc_types::DeviceSchema>> {
        self.schemas.get(device_id)
    }

    pub async fn list_device_schemas(&self) -> Result<Vec<(String, hc_types::DeviceSchema)>> {
        self.schemas.list()
    }

    pub async fn delete_device_schema(&self, device_id: &str) -> Result<bool> {
        let store = Arc::clone(&self.schemas);
        let id = device_id.to_string();
        tokio::task::spawn_blocking(move || store.delete(&id)).await?
    }

    // --- Rules ---

    pub async fn get_rule(&self, id: Uuid) -> Result<Option<Rule>> {
        let store = Arc::clone(&self.rules);
        tokio::task::spawn_blocking(move || store.get_rule(id)).await?
    }

    pub async fn upsert_rule(&self, rule: &Rule) -> Result<()> {
        let store = Arc::clone(&self.rules);
        let r = rule.clone();
        tokio::task::spawn_blocking(move || store.upsert_rule(&r)).await?
    }

    pub async fn delete_rule(&self, id: Uuid) -> Result<bool> {
        let store = Arc::clone(&self.rules);
        tokio::task::spawn_blocking(move || store.delete_rule(id)).await?
    }

    pub async fn list_rules(&self) -> Result<Vec<Rule>> {
        let store = Arc::clone(&self.rules);
        tokio::task::spawn_blocking(move || store.list_rules()).await?
    }

    // --- Scenes ---

    pub async fn get_scene(&self, id: Uuid) -> Result<Option<Scene>> {
        let store = Arc::clone(&self.rules);
        tokio::task::spawn_blocking(move || store.get_scene(id)).await?
    }

    pub async fn upsert_scene(&self, scene: &Scene) -> Result<()> {
        let store = Arc::clone(&self.rules);
        let s = scene.clone();
        tokio::task::spawn_blocking(move || store.upsert_scene(&s)).await??;
        self.announce(|| Event::SceneChanged {
            timestamp: chrono::Utc::now(),
            scene: scene.clone(),
        });
        Ok(())
    }

    pub async fn delete_scene(&self, id: Uuid) -> Result<bool> {
        let store = Arc::clone(&self.rules);
        let removed = tokio::task::spawn_blocking(move || store.delete_scene(id)).await??;
        if removed {
            self.announce(|| Event::SceneRemoved {
                timestamp: chrono::Utc::now(),
                scene_id: id,
            });
        }
        Ok(removed)
    }

    pub async fn list_scenes(&self) -> Result<Vec<Scene>> {
        let store = Arc::clone(&self.rules);
        tokio::task::spawn_blocking(move || store.list_scenes()).await?
    }

    // --- Rotations ---

    pub async fn list_rotations(&self) -> Result<Vec<hc_types::rotation::Rotation>> {
        let store = Arc::clone(&self.rotations);
        tokio::task::spawn_blocking(move || store.list()).await?
    }

    pub async fn get_rotation(&self, id: Uuid) -> Result<Option<hc_types::rotation::Rotation>> {
        let store = Arc::clone(&self.rotations);
        tokio::task::spawn_blocking(move || store.get(id)).await?
    }

    pub async fn upsert_rotation(&self, rotation: &hc_types::rotation::Rotation) -> Result<()> {
        let store = Arc::clone(&self.rotations);
        let r = rotation.clone();
        tokio::task::spawn_blocking(move || store.put(&r)).await??;
        self.announce(|| Event::RotationChanged {
            timestamp: chrono::Utc::now(),
            rotation: rotation.clone(),
        });
        Ok(())
    }

    pub async fn delete_rotation(&self, id: Uuid) -> Result<bool> {
        let store = Arc::clone(&self.rotations);
        let removed = tokio::task::spawn_blocking(move || store.delete(id)).await??;
        if removed {
            self.announce(|| Event::RotationRemoved {
                timestamp: chrono::Utc::now(),
                rotation_id: id,
            });
        }
        Ok(removed)
    }

    pub async fn rotation_state(&self, id: Uuid) -> Result<hc_types::rotation::RotationState> {
        let store = Arc::clone(&self.rotations);
        tokio::task::spawn_blocking(move || store.state(id)).await?
    }

    /// Save where a rotation is, and say so when what plays or what is
    /// missing changed.
    pub async fn put_rotation_state(
        &self,
        rotation: &hc_types::rotation::Rotation,
        before: &hc_types::rotation::RotationState,
        state: &hc_types::rotation::RotationState,
        current_name: Option<String>,
    ) -> Result<()> {
        let store = Arc::clone(&self.rotations);
        let (id, st) = (rotation.id, state.clone());
        tokio::task::spawn_blocking(move || store.put_state(id, &st)).await??;
        if before.current != state.current || before.missing != state.missing {
            self.announce(|| Event::RotationAdvanced {
                timestamp: chrono::Utc::now(),
                rotation_id: rotation.id,
                current: state.current,
                current_name: current_name.clone().or_else(|| {
                    state
                        .current
                        .and_then(|i| rotation.choices.get(i))
                        .map(|c| c.name())
                }),
                missing: state.missing.clone(),
            });
        }
        Ok(())
    }

    // --- Areas ---

    pub async fn get_area(&self, id: Uuid) -> Result<Option<Area>> {
        let store = Arc::clone(&self.rules);
        tokio::task::spawn_blocking(move || store.get_area(id)).await?
    }

    pub async fn upsert_area(&self, area: &Area) -> Result<()> {
        let store = Arc::clone(&self.rules);
        let a = area.clone();
        tokio::task::spawn_blocking(move || store.upsert_area(&a)).await?
    }

    pub async fn delete_area(&self, id: Uuid) -> Result<bool> {
        let store = Arc::clone(&self.rules);
        let removed = tokio::task::spawn_blocking(move || store.delete_area(id)).await??;
        // A room's saved lights go with it.
        self.room_lights_delete(id).await?;
        Ok(removed)
    }

    pub async fn list_areas(&self) -> Result<Vec<Area>> {
        let store = Arc::clone(&self.rules);
        tokio::task::spawn_blocking(move || store.list_areas()).await?
    }

    // --- Room lights (what Room off saved) ---

    /// What Room off last saved for a room, if anything.
    pub async fn room_lights_get(&self, room_id: Uuid) -> Result<Option<RoomLightsSnapshot>> {
        let store = Arc::clone(&self.room_lights);
        tokio::task::spawn_blocking(move || store.get(room_id)).await?
    }

    /// Replace a room's saved lights.
    pub async fn room_lights_put(&self, snapshot: &RoomLightsSnapshot) -> Result<()> {
        let store = Arc::clone(&self.room_lights);
        let snapshot = snapshot.clone();
        tokio::task::spawn_blocking(move || store.put(&snapshot)).await?
    }

    /// Forget a room's saved lights. Returns whether there were any.
    pub async fn room_lights_delete(&self, room_id: Uuid) -> Result<bool> {
        let store = Arc::clone(&self.room_lights);
        tokio::task::spawn_blocking(move || store.delete(room_id)).await?
    }

    // --- History ---

    pub async fn append_history(
        &self,
        device_id: &str,
        attribute: &str,
        value: &serde_json::Value,
    ) -> Result<()> {
        let store = Arc::clone(&self.history);
        let did = device_id.to_string();
        let attr = attribute.to_string();
        let val = value.clone();
        tokio::task::spawn_blocking(move || store.append(&did, &attr, &val)).await?
    }

    /// What one report changed, recorded at `at` (when it arrived), in one
    /// transaction. See [`HistoryStore::append_batch`].
    pub async fn append_history_batch(
        &self,
        device_id: &str,
        entries: Vec<(String, serde_json::Value)>,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        let store = Arc::clone(&self.history);
        let did = device_id.to_string();
        tokio::task::spawn_blocking(move || store.append_batch(&did, &entries, at)).await?
    }

    /// What one report changed, recorded at `at` (when it arrived), without
    /// waiting: written by the history writer, in order, on its own thread.
    /// See [`HistoryWriter`].
    pub fn queue_history(
        &self,
        device_id: &str,
        entries: Vec<(String, serde_json::Value)>,
        at: chrono::DateTime<chrono::Utc>,
    ) {
        if entries.is_empty() {
            return;
        }
        self.history_writer.queue(HistoryReport {
            device_id: device_id.to_string(),
            entries,
            at,
        });
    }

    /// Wait until every report queued with
    /// [`queue_history`](Self::queue_history) so far is written.
    pub async fn flush_history(&self) {
        self.history_writer.flush().await;
    }

    pub async fn query_history(
        &self,
        device_id: &str,
        from: chrono::DateTime<chrono::Utc>,
        to: chrono::DateTime<chrono::Utc>,
        attribute: Option<&str>,
        limit: u32,
    ) -> Result<Vec<history::HistoryEntry>> {
        let store = Arc::clone(&self.history);
        let did = device_id.to_string();
        let attr = attribute.map(str::to_string);
        tokio::task::spawn_blocking(move || store.query(&did, from, to, attr.as_deref(), limit))
            .await?
    }

    /// Delete device state history recorded before `cutoff`, in batches. See
    /// [`HistoryStore::prune_before`].
    pub async fn prune_history_before(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
    ) -> Result<usize> {
        let store = Arc::clone(&self.history);
        tokio::task::spawn_blocking(move || {
            store.prune_before(cutoff, history::HISTORY_PRUNE_BATCH)
        })
        .await?
    }

    // --- Rule fire history ---

    pub async fn append_rule_firing(
        &self,
        rule_id: String,
        fired_at: String,
        record_json: String,
    ) -> Result<()> {
        let store = Arc::clone(&self.history);
        tokio::task::spawn_blocking(move || {
            store.append_rule_firing(&rule_id, &fired_at, &record_json)
        })
        .await?
    }

    pub async fn update_rule_firing(
        &self,
        rule_id: String,
        fired_at: String,
        record_json: String,
    ) -> Result<bool> {
        let store = Arc::clone(&self.history);
        tokio::task::spawn_blocking(move || {
            store.update_rule_firing(&rule_id, &fired_at, &record_json)
        })
        .await?
    }

    pub async fn load_recent_rule_firings(
        &self,
        limit_per_rule: usize,
    ) -> Result<std::collections::HashMap<String, Vec<String>>> {
        let store = Arc::clone(&self.history);
        let lim = limit_per_rule as i64;
        tokio::task::spawn_blocking(move || store.load_recent_per_rule(lim)).await?
    }

    // --- Users ---

    pub async fn create_user(&self, user: &User) -> Result<()> {
        let store = Arc::clone(&self.users);
        let u = user.clone();
        tokio::task::spawn_blocking(move || store.create_user(&u)).await?
    }

    pub async fn get_user_by_id(&self, id: Uuid) -> Result<Option<User>> {
        let store = Arc::clone(&self.users);
        tokio::task::spawn_blocking(move || store.get_user_by_id(id)).await?
    }

    pub async fn get_user_by_username(&self, username: &str) -> Result<Option<User>> {
        let store = Arc::clone(&self.users);
        let u = username.to_string();
        tokio::task::spawn_blocking(move || store.get_user_by_username(&u)).await?
    }

    pub async fn update_user(&self, user: &User) -> Result<()> {
        let store = Arc::clone(&self.users);
        let u = user.clone();
        tokio::task::spawn_blocking(move || store.update_user(&u)).await?
    }

    pub async fn delete_user(&self, id: Uuid) -> Result<bool> {
        let store = Arc::clone(&self.users);
        tokio::task::spawn_blocking(move || store.delete_user(id)).await?
    }

    pub async fn list_users(&self) -> Result<Vec<User>> {
        let store = Arc::clone(&self.users);
        tokio::task::spawn_blocking(move || store.list_users()).await?
    }

    pub async fn user_count(&self) -> Result<usize> {
        let store = Arc::clone(&self.users);
        tokio::task::spawn_blocking(move || store.user_count()).await?
    }
}

/// Turn a failure to open the state database into something an operator can act on.
///
/// The case worth naming is `UpgradeRequired`: redb 3 changed its on-disk
/// format, and redb 4 refuses a file written by redb 2 with
/// `Expected file format version 3, but file is version 2`. That is accurate
/// and tells you nothing about what to do.
///
/// homeCore 0.1.23 shipped a one-time converter for exactly this, and it was
/// removed once the only installation had run it. Anyone who later restores a
/// pre-0.1.23 backup lands here, and the way out is to run that version once —
/// not to delete the database, which is the guess the raw message invites.
fn explain_open_failure(err: redb::DatabaseError, path: &str) -> anyhow::Error {
    match err {
        redb::DatabaseError::UpgradeRequired(found) => anyhow::anyhow!(
            "{path} is a redb v{found} database and this build reads v3.\n\
             \n\
             This is a state database from homeCore 0.1.22 or earlier. Install \
             0.1.23 and start it once — it converts the file in place and keeps \
             the original as {path}.v2-backup — then upgrade to this version. \
             Do not delete the file; it is the device registry, users, API keys \
             and rules."
        ),
        other => anyhow::Error::new(other).context(format!("failed to open state DB at {path}")),
    }
}

#[cfg(test)]
mod open_failure_tests {
    use super::*;

    /// The message has to name the version that converts the file. Without it
    /// the operator gets redb's "expected file format version 3" and a
    /// database they are tempted to delete.
    #[test]
    fn an_old_format_database_is_explained_not_just_reported() {
        let e = explain_open_failure(
            redb::DatabaseError::UpgradeRequired(2),
            "/var/lib/state.redb",
        );
        let msg = e.to_string();
        assert!(
            msg.contains("0.1.23"),
            "must name the converting release: {msg}"
        );
        assert!(
            msg.contains("v2-backup"),
            "must say a backup is kept: {msg}"
        );
        assert!(
            msg.contains("Do not delete"),
            "must warn against deleting: {msg}"
        );
        assert!(
            msg.contains("/var/lib/state.redb"),
            "must name the file: {msg}"
        );
    }

    /// Anything else keeps redb's own wording — inventing an explanation for a
    /// failure we do not understand would be worse than passing it through.
    #[test]
    fn other_failures_are_passed_through_with_context() {
        let e = explain_open_failure(redb::DatabaseError::DatabaseAlreadyOpen, "/tmp/state.redb");
        let msg = format!("{e:#}");
        assert!(msg.contains("/tmp/state.redb"));
        assert!(
            !msg.contains("0.1.23"),
            "must not claim a migration is needed: {msg}"
        );
    }
}

#[cfg(test)]
mod change_tests {
    use super::*;
    use std::sync::Mutex;

    async fn store_with_sink() -> (tempfile::TempDir, StateStore, Arc<Mutex<Vec<Event>>>) {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        store.on_change(move |e| sink.lock().unwrap().push(e));
        (dir, store, seen)
    }

    fn names(seen: &Mutex<Vec<Event>>) -> Vec<&'static str> {
        seen.lock()
            .unwrap()
            .drain(..)
            .map(|e| match e {
                Event::DeviceAdded { .. } => "added",
                Event::DeviceMetadataChanged { .. } => "metadata",
                Event::DeviceRemoved { .. } => "removed",
                Event::SceneChanged { .. } => "scene",
                Event::SceneRemoved { .. } => "scene_removed",
                _ => "other",
            })
            .collect()
    }

    /// A device deleted while its battery was low, then added again under the
    /// same id, reports low again. Its latch used to outlive it.
    #[tokio::test]
    async fn deleting_a_device_forgets_its_low_battery() {
        let (_dir, store, _) = store_with_sink().await;
        let sensor = DeviceState::new("sensor", "Sensor", "plugin.test");
        store.upsert_device(&sensor).await.unwrap();
        let low = || store.evaluate_battery("sensor", 5.0, 20.0, 5.0);
        assert_eq!(low().await.unwrap(), Some(BatteryEdge::WentLow));
        assert_eq!(low().await.unwrap(), None, "latched");

        store.delete_device("sensor").await.unwrap();
        store.upsert_device(&sensor).await.unwrap();
        assert_eq!(low().await.unwrap(), Some(BatteryEdge::WentLow));
    }

    /// Every write is seen, whoever made it; a state report — by far the
    /// commonest write — announces nothing here, since it has its own event.
    #[tokio::test]
    async fn device_writes_are_announced_by_what_they_changed() {
        let (_dir, store, seen) = store_with_sink().await;
        let mut lamp = DeviceState::new("lamp", "Lamp", "plugin.test");
        store.upsert_device(&lamp).await.unwrap();
        assert_eq!(names(&seen), ["added"]);

        lamp.attributes.insert("on".into(), serde_json::json!(true));
        lamp.last_seen = chrono::Utc::now();
        lamp.available = false;
        store.upsert_device(&lamp).await.unwrap();
        assert!(names(&seen).is_empty(), "a state report is not metadata");

        lamp.area_override = Some("den".into());
        store.upsert_device(&lamp).await.unwrap();
        lamp.ui_hint = Some("light".into());
        store.upsert_device(&lamp).await.unwrap();
        assert_eq!(names(&seen), ["metadata", "metadata"]);

        assert!(store.delete_device("lamp").await.unwrap());
        assert!(!store.delete_device("lamp").await.unwrap());
        assert_eq!(names(&seen), ["removed"], "only what was there is removed");
    }

    #[tokio::test]
    async fn scene_writes_are_announced() {
        let (_dir, store, seen) = store_with_sink().await;
        let scene = Scene {
            id: Uuid::new_v4(),
            name: "Movie".into(),
            states: Default::default(),
        };
        store.upsert_scene(&scene).await.unwrap();
        store.delete_scene(scene.id).await.unwrap();
        assert_eq!(names(&seen), ["scene", "scene_removed"]);
    }

    /// A device moved to its new id takes along everything the store holds
    /// that names it, keeps what was set by hand, and is announced as a
    /// rename, not a removal (which would turn off its rules).
    #[tokio::test]
    async fn a_renamed_device_takes_everything_that_names_it() {
        let (_dir, store, seen) = store_with_sink().await;
        let mut lamp = DeviceState::new("hue_a", "Hall lamp", "plugin.hue");
        lamp.area = Some("hall".into());
        store.upsert_device(&lamp).await.unwrap();
        let mut bulb = DeviceState::new("hue_b", "Bulb", "plugin.hue");
        bulb.parent_device_id = Some("hue_a".into());
        store.upsert_device(&bulb).await.unwrap();
        let mut group = DeviceState::new("group_hall", "Hall", "core.glue");
        group
            .attributes
            .insert("member_ids".into(), serde_json::json!(["hue_a", "other"]));
        store.upsert_device(&group).await.unwrap();
        let scene = Scene {
            id: Uuid::new_v4(),
            name: "Evening".into(),
            states: [("hue_a".to_string(), serde_json::json!({"on": true}))].into(),
        };
        store.upsert_scene(&scene).await.unwrap();
        let rotation: hc_types::rotation::Rotation = serde_json::from_value(serde_json::json!({
            "id": Uuid::new_v4(), "name": "Colours", "device_id": "hue_a", "choices": []
        }))
        .unwrap();
        store.upsert_rotation(&rotation).await.unwrap();
        let mut at = store.rotation_state(rotation.id).await.unwrap();
        at.current = Some(2);
        let rs = Arc::clone(&store.rotations);
        rs.put_state(rotation.id, &at).unwrap();
        let room = Uuid::new_v4();
        store
            .room_lights_put(&RoomLightsSnapshot {
                room_id: room,
                saved_at: chrono::Utc::now(),
                lights: vec![hc_types::device::SavedLight {
                    device_id: "hue_a".into(),
                    on: true,
                    settings: Default::default(),
                }],
                scenes: vec![],
            })
            .await
            .unwrap();
        let ignore: hc_types::alert::AlertIgnore =
            serde_json::from_value(serde_json::json!({"id": "i1", "device_id": "hue_a"})).unwrap();
        store.upsert_alert_ignore(ignore).await.unwrap();
        store
            .append_history("hue_a", "on", &serde_json::json!(true))
            .await
            .unwrap();
        seen.lock().unwrap().clear();

        let report = store
            .rename_device("hue_a", "hue.a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            report,
            RenameReport {
                devices: 2,
                scenes: 1,
                rotations: 1,
                room_lights: 1,
                alert_rules: 1,
            }
        );
        assert!(store.get_device("hue_a").await.unwrap().is_none());
        let moved = store.get_device("hue.a").await.unwrap().unwrap();
        assert_eq!(
            (moved.name.as_str(), moved.area.as_deref()),
            ("Hall lamp", Some("hall"))
        );
        let bulb = store.get_device("hue_b").await.unwrap().unwrap();
        assert_eq!(bulb.parent_device_id.as_deref(), Some("hue.a"));
        let group = store.get_device("group_hall").await.unwrap().unwrap();
        assert_eq!(
            group.attributes["member_ids"],
            serde_json::json!(["hue.a", "other"])
        );
        let scene = store.get_scene(scene.id).await.unwrap().unwrap();
        assert!(scene.states.contains_key("hue.a") && !scene.states.contains_key("hue_a"));
        let rotation = store.get_rotation(rotation.id).await.unwrap().unwrap();
        assert_eq!(rotation.device_id, "hue.a");
        assert_eq!(
            store.rotation_state(rotation.id).await.unwrap().current,
            Some(2)
        );
        let saved = store.room_lights_get(room).await.unwrap().unwrap();
        assert_eq!(saved.lights[0].device_id, "hue.a");
        let ignores = store.list_alert_ignores().await.unwrap();
        assert_eq!(ignores[0].device_id.as_deref(), Some("hue.a"));
        // The history follows after the rename, not during it.
        let far = chrono::Duration::days(1);
        let now = chrono::Utc::now();
        let mut hist = Vec::new();
        for _ in 0..100 {
            hist = store
                .query_history("hue.a", now - far, now + far, None, 10)
                .await
                .unwrap();
            if !hist.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(hist.len(), 1);
        assert!(store
            .query_history("hue_a", now - far, now + far, None, 10)
            .await
            .unwrap()
            .is_empty());

        let events = seen.lock().unwrap().clone();
        assert!(events.iter().any(|e| matches!(e,
            Event::DeviceRenamed { from, to, .. } if from == "hue_a" && to == "hue.a")));
        assert!(!events
            .iter()
            .any(|e| matches!(e, Event::DeviceRemoved { .. })));

        // Kept for what follows ids outside homeCore; a second move updates
        // the first.
        let renamed = store.list_renamed_devices().await.unwrap();
        assert_eq!(
            renamed
                .iter()
                .map(|r| (r.from.as_str(), r.to.as_str()))
                .collect::<Vec<_>>(),
            [("hue_a", "hue.a")]
        );
        store
            .rename_device("hue.a", "hue.b")
            .await
            .unwrap()
            .unwrap();
        let mut renamed: Vec<(String, String)> = store
            .list_renamed_devices()
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.from, r.to))
            .collect();
        renamed.sort();
        assert_eq!(
            renamed,
            [
                ("hue.a".into(), "hue.b".into()),
                ("hue_a".into(), "hue.b".into())
            ]
        );
        store
            .rename_device("hue.b", "hue.a")
            .await
            .unwrap()
            .unwrap();

        // Nothing to move.
        assert_eq!(store.rename_device("hue_a", "hue.a").await.unwrap(), None);
    }

    /// History for `id` within a day of now, waiting up to two seconds for
    /// it to reach `want` rows (renamed history moves in the background).
    async fn history_of(store: &StateStore, id: &str, want: usize) -> usize {
        let far = chrono::Duration::days(1);
        let mut n = 0;
        for _ in 0..100 {
            let now = chrono::Utc::now();
            n = store
                .query_history(id, now - far, now + far, None, 100)
                .await
                .unwrap()
                .len();
            if n == want {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        n
    }

    /// A report for the old id that was taken in before the rename but
    /// written after its history moved (each write is its own task) lands
    /// with the device, not under an id nothing has any more.
    #[tokio::test]
    async fn history_written_late_for_the_old_id_follows_the_rename() {
        let (_dir, store, _) = store_with_sink().await;
        let lamp = DeviceState::new("hue_a", "Lamp", "plugin.hue");
        store.upsert_device(&lamp).await.unwrap();
        let on = vec![("on".to_string(), serde_json::json!(true))];
        let at = chrono::Utc::now();
        store
            .append_history_batch("hue_a", on.clone(), at)
            .await
            .unwrap();

        store
            .rename_device("hue_a", "hue.a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(history_of(&store, "hue.a", 1).await, 1, "moved");
        store
            .append_history_batch("hue_a", on, at + chrono::Duration::milliseconds(1))
            .await
            .unwrap();

        assert_eq!(history_of(&store, "hue.a", 2).await, 2);
        assert_eq!(history_of(&store, "hue_a", 0).await, 0, "nothing stranded");
    }

    fn renamed_pairs(renamed: Vec<device_store::RenamedDevice>) -> Vec<(String, String)> {
        let mut out: Vec<_> = renamed.into_iter().map(|r| (r.from, r.to)).collect();
        out.sort();
        out
    }

    /// A rename that fails part-way leaves the device where it was, so the
    /// registration's next try finds it and finishes the job. Moving the
    /// device first left what names it on the old id for good: the retry
    /// found no old device and returned.
    #[tokio::test]
    async fn a_rename_that_fails_part_way_is_finished_by_the_next_try() {
        let (_dir, store, seen) = store_with_sink().await;
        store
            .upsert_device(&DeviceState::new("hue_a", "Lamp", "plugin.hue"))
            .await
            .unwrap();
        let scene = Scene {
            id: Uuid::new_v4(),
            name: "Evening".into(),
            states: [("hue_a".to_string(), serde_json::json!({"on": true}))].into(),
        };
        store.upsert_scene(&scene).await.unwrap();

        *store.rename_hook.lock().unwrap() = Some(Box::new(|step| {
            anyhow::ensure!(step != "scenes", "disk full");
            Ok(())
        }));
        assert!(store.rename_device("hue_a", "hue.a").await.is_err());
        *store.rename_hook.lock().unwrap() = None;
        seen.lock().unwrap().clear();

        assert!(
            store
                .rename_device("hue_a", "hue.a")
                .await
                .unwrap()
                .is_some(),
            "the retry finds the device still to move"
        );
        assert!(store.get_device("hue_a").await.unwrap().is_none());
        assert!(store.get_device("hue.a").await.unwrap().is_some());
        let scene = store.get_scene(scene.id).await.unwrap().unwrap();
        assert!(scene.states.contains_key("hue.a") && !scene.states.contains_key("hue_a"));
        assert!(seen.lock().unwrap().iter().any(|e| matches!(e,
            Event::DeviceRenamed { from, to, .. } if from == "hue_a" && to == "hue.a")));
    }

    /// A child that reports while its parent is renamed keeps its report:
    /// the rename used to write back the copy it listed before.
    #[tokio::test]
    async fn a_child_reporting_during_a_rename_keeps_its_report() {
        let (_dir, store, _) = store_with_sink().await;
        store
            .upsert_device(&DeviceState::new("hue_a", "Lamp", "plugin.hue"))
            .await
            .unwrap();
        let mut bulb = DeviceState::new("hue_b", "Bulb", "plugin.hue");
        bulb.parent_device_id = Some("hue_a".into());
        bulb.attributes
            .insert("on".into(), serde_json::json!(false));
        store.upsert_device(&bulb).await.unwrap();

        let devices = Arc::clone(&store.devices);
        *store.rename_hook.lock().unwrap() = Some(Box::new(move |step| {
            if step == "child" {
                let mut b = devices.get("hue_b").unwrap().unwrap();
                b.attributes.insert("on".into(), serde_json::json!(true));
                assert!(devices.upsert_state_only(&b));
            }
            Ok(())
        }));
        store
            .rename_device("hue_a", "hue.a")
            .await
            .unwrap()
            .unwrap();

        let bulb = store.get_device("hue_b").await.unwrap().unwrap();
        assert_eq!(bulb.parent_device_id.as_deref(), Some("hue.a"));
        assert_eq!(bulb.attributes["on"], serde_json::json!(true), "kept");
    }

    /// An id renamed away and then taken by another device again is a device,
    /// not an old name: GET /devices/renamed must not send it elsewhere.
    #[tokio::test]
    async fn an_id_that_is_a_device_again_is_not_listed_as_renamed() {
        let (_dir, store, _) = store_with_sink().await;
        for id in ["a", "c"] {
            store
                .upsert_device(&DeviceState::new(id, id, "plugin.test"))
                .await
                .unwrap();
        }
        store.rename_device("a", "b").await.unwrap().unwrap();
        store.rename_device("c", "a").await.unwrap().unwrap();
        assert_eq!(
            renamed_pairs(store.list_renamed_devices().await.unwrap()),
            [("c".to_string(), "a".to_string())]
        );

        // Nor when it comes back as a device of its own.
        store.rename_device("a", "d").await.unwrap().unwrap();
        store
            .upsert_device(&DeviceState::new("a", "A again", "plugin.test"))
            .await
            .unwrap();
        let renamed = renamed_pairs(store.list_renamed_devices().await.unwrap());
        assert!(!renamed.iter().any(|(from, _)| from == "a"));
        assert!(renamed.iter().any(|(from, _)| from == "c"));
    }

    /// A bare old record (made from a stray report: no name or room of its
    /// own) moving onto a device that has them doesn't wipe them.
    #[tokio::test]
    async fn a_bare_old_record_does_not_overwrite_the_new_one() {
        let (_dir, store, _) = store_with_sink().await;
        store
            .upsert_device(&DeviceState::new("hue_a", "hue_a", "hue"))
            .await
            .unwrap();
        let mut lamp = DeviceState::new("hue.a", "Hall lamp", "plugin.hue");
        lamp.area = Some("hall".into());
        store.upsert_device(&lamp).await.unwrap();

        store
            .rename_device("hue_a", "hue.a")
            .await
            .unwrap()
            .unwrap();
        let kept = store.get_device("hue.a").await.unwrap().unwrap();
        assert_eq!(
            (
                kept.name.as_str(),
                kept.area.as_deref(),
                kept.plugin_id.as_str()
            ),
            ("Hall lamp", Some("hall"), "plugin.hue")
        );
        assert!(store.get_device("hue_a").await.unwrap().is_none());
    }
}

#[cfg(test)]
mod history_pool_tests {
    use super::*;

    /// History waiting on SQLite — a long rename move, a slow disk — must
    /// not hold up device writes, which use the same blocking pool.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[allow(clippy::await_holding_lock)] // holding SQLite is the point
    async fn stalled_history_does_not_hold_up_device_writes() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open(
            dir.path().join("state.redb").to_str().unwrap(),
            dir.path().join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let history = Arc::clone(&store.history);
        let held = history.hold();

        // A report each, as the state bridge records them: more than
        // tokio's blocking pool (512 threads) while SQLite is held. Each
        // used to be a `spawn_blocking` of its own.
        let start = chrono::Utc::now();
        for i in 0..600 {
            let on = vec![("on".to_string(), serde_json::json!(i % 2 == 0))];
            store.queue_history("lamp", on, start + chrono::Duration::milliseconds(i));
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        let lamp = DeviceState::new("lamp", "Lamp", "plugin.test");
        let write = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            store.upsert_device(&lamp),
        )
        .await;
        drop(held);
        assert!(write.is_ok(), "a device write waited behind history");

        // And none of it is lost once SQLite is free.
        store.flush_history().await;
        let rows = store
            .query_history(
                "lamp",
                start - chrono::Duration::seconds(1),
                start + chrono::Duration::seconds(10),
                None,
                1000,
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 600);
    }
}
