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
pub mod state_snapshot;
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
            "Leaving out {} {what} records that no longer read: {}. They stay in the state database unchanged but are not loaded or listed",
            keys.len(),
            keys.join(", ")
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
    /// The database itself, for a backup to copy.
    state_db: state_snapshot::StateDb,
    /// Where changes to the house's catalogue are announced. See [`on_change`].
    ///
    /// [`on_change`]: StateStore::on_change
    changes: Arc<OnceLock<ChangeSink>>,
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
        info!(
            %state_db_path,
            %history_db_path,
            %audit_db_path,
            "Opening homeCore's databases: state {state_db_path}, history {history_db_path}, audit {audit_db_path}"
        );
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
            state_db,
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
                state_snapshot::StateDb::new(db, &state_path),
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
            state_db,
            changes: Arc::new(OnceLock::new()),
        })
    }

    /// The state database, for a backup to copy while homeCore runs. See
    /// [`state_snapshot`].
    pub fn state_db(&self) -> state_snapshot::StateDb {
        self.state_db.clone()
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
            DeviceWrite::Added => self.announce(|| Event::DeviceAdded {
                timestamp,
                device: Box::new(state.clone()),
            }),
            DeviceWrite::MetadataChanged => self.announce(|| Event::DeviceMetadataChanged {
                timestamp,
                device: Box::new(state.clone()),
            }),
            DeviceWrite::StateOnly => {}
        }
        Ok(())
    }

    /// [`upsert_device`](Self::upsert_device) for a device the caller read
    /// and is writing back (a state report, an availability): written only
    /// if it is still there. `false`, and nothing written or announced, when
    /// someone removed it meanwhile; written whole, it came back as a new
    /// device, listed again though it had just been removed.
    pub async fn upsert_known_device(&self, state: &DeviceState) -> Result<bool> {
        if self.devices.upsert_state_only(state) {
            return Ok(true);
        }
        let store = Arc::clone(&self.devices);
        let s = state.clone();
        let Some(kind) = tokio::task::spawn_blocking(move || store.upsert_existing(&s)).await??
        else {
            return Ok(false);
        };
        if kind == DeviceWrite::MetadataChanged {
            self.announce(|| Event::DeviceMetadataChanged {
                timestamp: chrono::Utc::now(),
                device: Box::new(state.clone()),
            });
        }
        Ok(true)
    }

    /// Write what a known device reports, keeping its name, room and other
    /// metadata as they stand now; a device not there yet is written whole.
    /// In memory, like a state report: nothing is waited on. See
    /// [`DeviceStore::write_state`].
    pub async fn write_device_state(&self, state: &DeviceState) -> Result<()> {
        if self.devices.write_state(state) {
            return Ok(());
        }
        self.upsert_device(state).await
    }

    /// Change a device as it stands now and write it: for a person's edit to
    /// a device (its name, room, icon…) or anything else that changes part of
    /// a record. Returns the device as written, `None` if there is none.
    ///
    /// Use this, not `get_device` then `upsert_device`, wherever anything is
    /// awaited between the two: that wrote the whole record back as it was
    /// read and undid a state report made in between. `change` may be run
    /// twice, so it must set values rather than toggle them. See
    /// [`DeviceStore::update`].
    pub async fn update_device(
        &self,
        device_id: &str,
        change: impl Fn(&mut DeviceState) + Send + 'static,
    ) -> Result<Option<DeviceState>> {
        let store = Arc::clone(&self.devices);
        let id = device_id.to_string();
        let Some((kind, state)) =
            tokio::task::spawn_blocking(move || store.update(&id, &change)).await??
        else {
            return Ok(None);
        };
        if kind == DeviceWrite::MetadataChanged {
            self.announce(|| Event::DeviceMetadataChanged {
                timestamp: chrono::Utc::now(),
                device: Box::new(state.clone()),
            });
        }
        Ok(Some(state))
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
                tracing::warn!(
                    device_id,
                    error = %e,
                    "Removed device {device_id}, but could not clear its low battery record: {e}. If a device comes back under this id, a low battery it already reported may not be reported again"
                );
            }
            self.announce(|| Event::DeviceRemoved {
                timestamp: chrono::Utc::now(),
                device_id: device_id.to_string(),
                removed: record,
            });
        }
        Ok(removed)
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

    /// Each automation run since `cutoff` (RFC 3339, UTC): when, and whether
    /// a step failed.
    pub async fn rule_runs_since(&self, cutoff: String) -> Result<Vec<(String, bool)>> {
        let store = Arc::clone(&self.history);
        tokio::task::spawn_blocking(move || store.rule_runs_since(&cutoff)).await?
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

    /// Change some of a user's fields on the record as it is now, in one
    /// step (see [`user_store::UserStore::update_user_with`]): what else was
    /// changed since the caller last read the user is kept. Returns the
    /// record as written, `None` if there is no such user.
    pub async fn update_user_with<F>(&self, id: Uuid, change: F) -> Result<Option<User>>
    where
        F: FnOnce(&mut User) + Send + 'static,
    {
        let store = Arc::clone(&self.users);
        tokio::task::spawn_blocking(move || store.update_user_with(id, change)).await?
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

    /// An edit made through `update_device` is announced as any metadata
    /// change is, and only when it changed something.
    #[tokio::test]
    async fn a_change_to_a_device_is_announced_once_and_only_when_it_changed_something() {
        let (_dir, store, seen) = store_with_sink().await;
        store
            .upsert_device(&DeviceState::new("lamp", "Lamp", "plugin.test"))
            .await
            .unwrap();
        names(&seen);

        let room = |d: &mut DeviceState| d.area_override = Some("den".into());
        let written = store.update_device("lamp", room).await.unwrap().unwrap();
        assert_eq!(written.area_override.as_deref(), Some("den"));
        assert_eq!(names(&seen), ["metadata"]);
        store.update_device("lamp", room).await.unwrap().unwrap();
        assert!(names(&seen).is_empty(), "nothing changed");
        assert!(store.update_device("ghost", room).await.unwrap().is_none());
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
}

#[cfg(test)]
mod history_pool_tests {
    use super::*;

    /// History waiting on SQLite — a long write, a slow disk — must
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
