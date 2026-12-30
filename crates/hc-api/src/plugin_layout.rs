//! Moving an installed plugin's files into its own folder, once.
//!
//! Before core 0.3.25 every installed plugin kept its settings in one shared
//! folder, `config/plugins/<id>.toml`, with its device list and other files
//! beside them and its logs in the shared `config/logs/`. Each now has one
//! folder of its own (see [`crate::plugin_config_store`]):
//!
//! ```text
//! plugins/<id>/data/config/<id>.toml     settings, and what sits beside them
//! plugins/<id>/data/logs/                its logs
//! ```
//!
//! [`migrate_all`] moves a house from the old layout to the new at start,
//! before any plugin runs. Per plugin it is all or nothing, and safe to
//! interrupt at any point:
//!
//! 1. A marker is written in the plugin's folder (`data/.moving-in.json`)
//!    listing every file that is to be copied and where to.
//! 2. Everything but the settings file is copied and compared with its
//!    original.
//! 3. The settings file is copied under a temporary name, compared, and
//!    renamed into place. **That rename is the switch**: from then on
//!    [`PluginConfigStore::path_for`] answers with the new file.
//! 4. The plugin's installed record is pointed at the new file.
//! 5. The old files are removed, then the marker.
//!
//! Stopped before the switch, the next start finds the marker without the
//! settings file, removes what was copied and starts over. Stopped after it,
//! the next start finds both and finishes the removal. A step that fails
//! before the switch takes the copies away again and leaves the plugin on
//! its old files, working, to be tried again at the next start.
//!
//! Only plugins homeCore installed (those with a record in `managed.toml`)
//! are moved. A plugin listed in homecore.toml by hand stays where its
//! operator put it, one placed on a plugin runtime has only a settings file
//! here and keeps it in `config/plugins/`, and a file there that belongs to
//! no installed plugin is left alone.
//!
//! TRANSITION(third-party-plugins): this whole module exists for houses
//! installed before core 0.3.25. To remove it once none are left:
//! - this file and `pub mod plugin_layout` in `lib.rs`;
//! - the block in `homecore/src/main.rs` that calls [`needed`] and
//!   [`migrate_all`] (with its backup) and pushes [`Summary::notice`];
//! - `migrate_plugin` in the install handler (`handlers.rs`), and the
//!   `NOT_MOVED` notice handling there and in the heartbeat (`lib.rs`);
//! - the "not in its own folder" refusal in `plugin_manager::contain`;
//! - the two old-layout tests in `backup.rs`, and "Where a plugin's files
//!   are" in `docs/plugin-development.md`.
//!
//! [`PluginConfigStore::path_for`] falling back to `config/plugins/` stays:
//! hand-listed and runtime-placed plugins keep their settings there.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::managed_plugins::{ManagedPluginStore, ManagedRecord};
use crate::plugin_config_store::{
    own_config_path, plugin_data_dir, PluginConfigStore, CONFIG_DIR_NAME,
};

/// The notice on a plugin whose files could not be moved to its own folder.
pub const NOT_MOVED: &str = "folder_not_moved";

/// The marker of a move in progress, in the plugin's `data/` folder.
const MARKER: &str = ".moving-in.json";

/// Where things were and where they go.
#[derive(Debug, Clone)]
pub struct Layout {
    /// `config/plugins`: every plugin's settings, before.
    pub shared_config: PathBuf,
    /// `config/logs`: every plugin's logs, before.
    pub shared_logs: PathBuf,
    /// `plugins`: each installed plugin's folder.
    pub plugins_dir: PathBuf,
}

impl Layout {
    /// The layout of a home folder.
    pub fn of_home(base: &Path) -> Self {
        Self {
            shared_config: base.join("config").join("plugins"),
            shared_logs: base.join("config").join("logs"),
            plugins_dir: base.join("plugins"),
        }
    }

    fn store(&self) -> PluginConfigStore {
        PluginConfigStore::new(self.shared_config.clone())
            .with_plugin_folders(self.plugins_dir.clone())
    }
}

/// Files an official plugin keeps beside its settings under a name that does
/// not say whose it is, by package. A second copy of the package has the
/// same names with its mark in them (`plugin_sdk_rs::instance_file`).
const KNOWN_FILES: &[(&str, &[&str])] = &[
    ("plugin.caseta", &[".caseta-memory.json"]),
    (
        "plugin.ecowitt",
        &[".cached-gateway-ip", ".unpaired-since.json"],
    ),
    ("plugin.espresense", &[".espresense.json"]),
    ("plugin.reolink", &["reolink-files"]),
    ("plugin.roku", &[".roku-files"]),
    (
        "plugin.weather",
        &[".weather-files", ".weather-places.json"],
    ),
    ("plugin.wled", &["backups"]),
    ("plugin.yolink", &[".yolink-state.json"]),
    ("plugin.zwave", &[".zwave-code-names.json"]),
];

/// `name` as a second copy of a package has it: the copy's mark before the
/// extension, or after a name with none. The SDK's rule, kept in step with
/// `plugin_sdk_rs::instance_file`.
fn copy_name(name: &str, instance: &str) -> String {
    match name.rsplit_once('.') {
        Some((base, ext)) if !base.is_empty() => format!("{base}.{instance}.{ext}"),
        _ => format!("{name}.{instance}"),
    }
}

/// Whether a name carries `mark` (a copy's instance, `zwave-2`) as a part of
/// its own between dots, or at its end.
fn carries(name: &str, mark: &str) -> bool {
    name.ends_with(&format!(".{mark}")) || name.contains(&format!(".{mark}."))
}

/// One installed plugin, as the attribution needs it.
struct Who<'a> {
    id: &'a str,
    package: &'a str,
    /// Its program's file name (`hc-zwave`), which its logs are named for.
    program: Option<String>,
}

impl<'a> Who<'a> {
    fn of(rec: &'a ManagedRecord) -> Self {
        Self {
            id: &rec.id,
            package: rec.package(),
            program: Path::new(&rec.binary)
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string),
        }
    }

    fn instance(&self) -> &str {
        hc_types::device_id::instance_of(self.id)
    }

    fn is_copy(&self) -> bool {
        self.id != self.package
    }
}

/// Whether the file or folder `name`, beside the settings in the shared
/// folder, is `who`'s. `others` are the other installed plugins, whose own
/// files must not be taken for `who`'s.
fn is_beside(name: &str, who: &Who<'_>, others: &[Who<'_>]) -> bool {
    let id = who.id;
    if name == format!("{id}.toml") || name == "managed.toml" {
        return false;
    }
    // What the SDK names for the plugin: `.published-device-ids.<id>.json`.
    let named_for =
        |id: &str| name.ends_with(&format!(".{id}.json")) || name.ends_with(&format!(".{id}"));
    if named_for(id) {
        // `…plugin.zwave.json` is not `plugin.zwave`'s when a plugin with a
        // longer id that ends the same way is installed.
        return !others
            .iter()
            .any(|o| o.id.len() > id.len() && named_for(o.id));
    }
    let known = KNOWN_FILES
        .iter()
        .find(|(package, _)| *package == who.package)
        .map(|(_, names)| *names)
        .unwrap_or_default();
    if who.is_copy() {
        // A copy's files carry its mark.
        return known.iter().any(|k| copy_name(k, who.instance()) == name)
            || carries(name, who.instance());
    }
    if known.contains(&name) {
        return true;
    }
    // A name that starts with the plugin's own (`.zwave-…`, `.roku-files`),
    // unless it carries another plugin's mark or another installed plugin's
    // name fits it better (`.zwave-js-…` with `plugin.zwave-js` installed).
    let mine = who.instance();
    let starts_as = |inst: &str| {
        let bare = name.strip_prefix('.').unwrap_or(name);
        name.starts_with('.') && (bare == inst || bare.starts_with(&format!("{inst}.")))
            || bare.starts_with(&format!("{inst}-"))
    };
    starts_as(mine)
        && !others.iter().any(|o| {
            (o.is_copy() && carries(name, o.instance()))
                || (o.instance().len() > mine.len() && starts_as(o.instance()))
        })
}

/// Whether the log file `name` in the shared logs folder is `who`'s: the
/// SDK names them for the program (`hc-zwave.log`, `hc-zwave.2026-12-01.log.gz`)
/// and, for a second copy, for the copy (`hc-zwave-2.log`).
fn is_log_of(name: &str, who: &Who<'_>) -> bool {
    let by_instance = format!("hc-{}", who.instance());
    let mut prefixes = vec![by_instance];
    if !who.is_copy() {
        prefixes.extend(who.program.clone());
    }
    prefixes
        .iter()
        .any(|p| !p.is_empty() && name.starts_with(&format!("{p}.")))
}

/// A file or folder to copy, and where to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Item {
    from: PathBuf,
    to: PathBuf,
}

/// The marker's content: all that a later start needs to finish or undo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Plan {
    plugin_id: String,
    /// The settings file: copied last, its arrival is the switch.
    settings: Item,
    /// Its other files and folders, and its logs.
    items: Vec<Item>,
    /// Old files that are removed and not copied: locks and half-written
    /// temporary files beside the settings.
    discard: Vec<PathBuf>,
}

/// A point in one plugin's move, for a test to stop or fail it at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The marker is written; nothing is copied yet.
    Marked,
    /// One of its files (not the settings) has been copied.
    Copied,
    /// Every copy matched its original; the settings are not moved yet.
    Verified,
    /// The settings file is in its new place: the plugin now lives there.
    Switched,
    /// Its installed record points at the new file.
    Recorded,
    /// The old files are gone; the marker is still there.
    Cleared,
}

/// What a test makes of a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Interrupt {
    /// Go on.
    No,
    /// The step failed with this.
    Fail(String),
    /// homeCore stopped here, with no chance to tidy up.
    Stop,
}

/// How one plugin's move went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Moved now (or a move a start before began was finished).
    Moved,
    /// Already in its own folder.
    AlreadyThere,
    /// It has no settings file in the shared folder to move.
    NothingToMove,
    /// Not moved, and why. It still runs on its old files.
    Failed(String),
    /// Stopped by a test, as if homeCore had been killed.
    Stopped,
}

/// How the whole move went.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    pub moved: Vec<String>,
    pub already_there: Vec<String>,
    pub nothing_to_move: Vec<String>,
    /// Plugin id and why.
    pub failed: Vec<(String, String)>,
}

impl Summary {
    /// The notice for a plugin that was not moved.
    pub fn notice(why: &str) -> hc_types::PluginNotice {
        hc_types::PluginNotice::error(
            NOT_MOVED,
            format!(
                "This plugin's settings and files could not be moved into its own folder: \
                 {why}. It runs on its old files in the shared folder meanwhile, and cannot \
                 be contained there."
            ),
        )
        .with_remedy(
            "homeCore tries again each time it starts. Fix what is named above (often a full \
             disk or a file that cannot be read), then restart homeCore."
                .to_string(),
        )
    }
}

/// Whether any installed plugin still has its settings in the shared folder:
/// what a start checks before making a backup and moving them.
pub fn needed(layout: &Layout, managed: &ManagedPluginStore) -> bool {
    let store = layout.store();
    managed.records().iter().any(|rec| {
        (!store.in_own_folder(&rec.id) && store.shared_path_for(&rec.id).is_file())
            || marker_path(layout, &rec.id).is_file()
    })
}

/// Move every installed plugin still on the old layout into its own folder,
/// and say how it went in one log line.
pub fn migrate_all(layout: &Layout, managed: &ManagedPluginStore) -> Summary {
    migrate_all_with(layout, managed, &|_, _| Interrupt::No)
}

/// [`migrate_all`], with each step of each plugin offered to `at` first.
pub fn migrate_all_with(
    layout: &Layout,
    managed: &ManagedPluginStore,
    at: &dyn Fn(&str, Step) -> Interrupt,
) -> Summary {
    let records = managed.records();
    let mut summary = Summary::default();
    for rec in &records {
        let others: Vec<Who<'_>> = records
            .iter()
            .filter(|r| r.id != rec.id)
            .map(Who::of)
            .collect();
        match migrate_one(layout, managed, rec, &others, at) {
            Outcome::Moved => summary.moved.push(rec.id.clone()),
            Outcome::AlreadyThere => summary.already_there.push(rec.id.clone()),
            Outcome::NothingToMove => summary.nothing_to_move.push(rec.id.clone()),
            Outcome::Stopped => return summary,
            Outcome::Failed(why) => {
                tracing::error!(
                    plugin_id = %rec.id,
                    "Could not move {}'s settings and files into its own folder {}: {why}. \
                     Nothing of it was changed: it runs on its old files in {} as before. \
                     homeCore tries again at its next start",
                    rec.id,
                    plugin_data_dir(&layout.plugins_dir, &rec.id).display(),
                    layout.shared_config.display()
                );
                summary.failed.push((rec.id.clone(), why));
            }
        }
    }
    if !summary.moved.is_empty() || !summary.failed.is_empty() {
        tracing::info!(
            moved = summary.moved.len(),
            already_there = summary.already_there.len(),
            failed = summary.failed.len(),
            "Each installed plugin now keeps its settings, files and logs in its own folder \
             under {}: {} moved, {} already there, {} failed{}",
            layout.plugins_dir.display(),
            summary.moved.len(),
            summary.already_there.len(),
            summary.failed.len(),
            if summary.failed.is_empty() {
                String::new()
            } else {
                format!(
                    " ({}); those run on their old files and are tried again at the next start",
                    summary
                        .failed
                        .iter()
                        .map(|(id, _)| id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        );
    }
    summary
}

/// Move one installed plugin into its own folder now, when it is still on
/// the shared one: for an install that adopted settings kept there. Only
/// for a plugin that is not running.
pub fn migrate_plugin(layout: &Layout, managed: &ManagedPluginStore, id: &str) -> Outcome {
    let records = managed.records();
    let Some(rec) = records.iter().find(|r| r.id == id) else {
        return Outcome::NothingToMove;
    };
    let others: Vec<Who<'_>> = records.iter().filter(|r| r.id != id).map(Who::of).collect();
    migrate_one(layout, managed, rec, &others, &|_, _| Interrupt::No)
}

fn marker_path(layout: &Layout, id: &str) -> PathBuf {
    plugin_data_dir(&layout.plugins_dir, id).join(MARKER)
}

fn migrate_one(
    layout: &Layout,
    managed: &ManagedPluginStore,
    rec: &ManagedRecord,
    others: &[Who<'_>],
    at: &dyn Fn(&str, Step) -> Interrupt,
) -> Outcome {
    let id = rec.id.as_str();
    // The id becomes a folder name: one that would not be its own is not moved.
    if crate::plugin_config_store::slug(id) != id {
        return Outcome::NothingToMove;
    }
    let own = own_config_path(&layout.plugins_dir, id);
    let shared = layout.shared_config.join(format!("{id}.toml"));
    let marker = marker_path(layout, id);

    // A move a start before this one began.
    match read_marker(&marker) {
        Ok(Some(plan)) if own.is_file() => {
            // Past the switch: finish it.
            return finish(managed, rec, &plan, &marker, at);
        }
        Ok(Some(plan)) => {
            // Before the switch: take away what was copied and start over.
            if let Err(e) = undo(&plan, &marker) {
                return Outcome::Failed(format!(
                    "a move begun at an earlier start could not be undone ({e})"
                ));
            }
        }
        Ok(None) => {}
        Err(e) => {
            // An unreadable marker says nothing of what was copied. With the
            // settings in place the plugin is moved; without, start over.
            if !own.is_file() {
                if let Err(e2) = std::fs::remove_file(&marker) {
                    return Outcome::Failed(format!(
                        "the marker of an earlier move ({}) cannot be read ({e}) or removed \
                         ({e2})",
                        marker.display()
                    ));
                }
            } else {
                tracing::warn!(
                    plugin_id = %id,
                    marker = %marker.display(),
                    error = %e,
                    "{id} is in its own folder, but the marker of its move ({}) cannot be read \
                     ({e}), so which old files of its are left in {} is not known. They are \
                     not used; remove them by hand, and the marker",
                    marker.display(),
                    layout.shared_config.display()
                );
                return Outcome::AlreadyThere;
            }
        }
    }

    if own.is_file() {
        point_record(managed, rec, &own);
        return Outcome::AlreadyThere;
    }
    if !shared.is_file() {
        return Outcome::NothingToMove;
    }

    let who = Who::of(rec);
    let plan = match plan_for(layout, &who, others, &shared, &own) {
        Ok(p) => p,
        Err(e) => return Outcome::Failed(e),
    };
    if let Some(taken) = plan.items.iter().find(|i| i.to.exists()) {
        return Outcome::Failed(format!(
            "{} is already there, and would be written over",
            taken.to.display()
        ));
    }

    // 1. The marker, before anything is copied.
    if let Err(e) = write_marker(&marker, &plan) {
        return Outcome::Failed(format!("could not write {} ({e})", marker.display()));
    }
    macro_rules! step {
        ($step:expr) => {
            match at(id, $step) {
                Interrupt::No => {}
                Interrupt::Stop => return Outcome::Stopped,
                Interrupt::Fail(why) => return fail_and_undo(&plan, &marker, why),
            }
        };
    }
    step!(Step::Marked);

    // 2. Everything but the settings, copied and compared.
    for item in &plan.items {
        if let Err(e) = copy_whole(&item.from, &item.to) {
            return fail_and_undo(
                &plan,
                &marker,
                format!(
                    "copying {} to {} failed ({e})",
                    item.from.display(),
                    item.to.display()
                ),
            );
        }
        step!(Step::Copied);
    }
    for item in &plan.items {
        if let Err(e) = same(&item.from, &item.to) {
            return fail_and_undo(
                &plan,
                &marker,
                format!(
                    "the copy of {} at {} does not match it ({e})",
                    item.from.display(),
                    item.to.display()
                ),
            );
        }
    }
    step!(Step::Verified);

    // 3. The settings: copied aside, compared, renamed into place.
    let aside = own.with_file_name(format!(".{id}.toml.moving"));
    let switched = (|| -> Result<(), String> {
        let parent = own.parent().ok_or("the settings file has no folder")?;
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not make {} ({e})", parent.display()))?;
        std::fs::copy(&shared, &aside).map_err(|e| {
            format!(
                "copying {} to {} failed ({e})",
                shared.display(),
                aside.display()
            )
        })?;
        same(&shared, &aside)
            .map_err(|e| format!("the copy of {} does not match it ({e})", shared.display()))?;
        sync(&aside).map_err(|e| format!("could not save {} ({e})", aside.display()))?;
        std::fs::rename(&aside, &own).map_err(|e| {
            format!(
                "could not put {} in place as {} ({e})",
                aside.display(),
                own.display()
            )
        })?;
        // The rename itself is kept only once its folder is saved. Failing
        // that is not failing the move: the file is in place.
        if let Err(e) = sync(parent) {
            tracing::warn!(
                plugin_id = %id,
                error = %e,
                "Moved {id}'s settings to {} but could not flush the folder to disk ({e}); \
                 after a power cut now, the move may be done again at the next start",
                own.display()
            );
        }
        Ok(())
    })();
    if let Err(why) = switched {
        let _ = std::fs::remove_file(&aside);
        return fail_and_undo(&plan, &marker, why);
    }
    match at(id, Step::Switched) {
        Interrupt::No => {}
        Interrupt::Stop => return Outcome::Stopped,
        // Past the switch nothing is undone: the plugin lives in its folder.
        Interrupt::Fail(why) => {
            tracing::warn!(
                plugin_id = %id,
                "{id} is in its own folder, but finishing the move failed ({why}); its old \
                 files are still in {} and are removed at the next start",
                layout.shared_config.display()
            );
            return Outcome::Moved;
        }
    }

    // 4 and 5. The record, then the old files.
    finish(managed, rec, &plan, &marker, at)
}

/// Point the record at the new settings file, remove the old files and the
/// marker. Past the switch, so nothing here un-moves the plugin: what cannot
/// be done now is said and left for the next start (the marker stays).
fn finish(
    managed: &ManagedPluginStore,
    rec: &ManagedRecord,
    plan: &Plan,
    marker: &Path,
    at: &dyn Fn(&str, Step) -> Interrupt,
) -> Outcome {
    let id = rec.id.as_str();
    point_record(managed, rec, &plan.settings.to);
    match at(id, Step::Recorded) {
        Interrupt::No => {}
        Interrupt::Stop => return Outcome::Stopped,
        Interrupt::Fail(_) => return Outcome::Moved,
    }
    let mut left = Vec::new();
    for old in plan
        .items
        .iter()
        .map(|i| &i.from)
        .chain([&plan.settings.from])
        .chain(&plan.discard)
    {
        if let Err(e) = remove_whole(old) {
            left.push(format!("{} ({e})", old.display()));
        }
    }
    if !left.is_empty() {
        tracing::warn!(
            plugin_id = %id,
            "{id} is in its own folder, but these old files of its could not be removed: {}. \
             They are not used; homeCore tries again at its next start",
            left.join(", ")
        );
        return Outcome::Moved;
    }
    match at(id, Step::Cleared) {
        Interrupt::No => {}
        Interrupt::Stop => return Outcome::Stopped,
        Interrupt::Fail(_) => return Outcome::Moved,
    }
    if let Err(e) = std::fs::remove_file(marker) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                plugin_id = %id,
                marker = %marker.display(),
                error = %e,
                "{id} is in its own folder and its old files are gone, but the marker of the \
                 move ({}) could not be removed ({e}); homeCore tries again at its next start",
                marker.display()
            );
        }
    }
    tracing::info!(
        plugin_id = %id,
        files = plan.items.len() + 1,
        "Moved {id}'s settings and {} other files and folders of its into its own folder {}",
        plan.items.len(),
        plan.settings
            .to
            .parent()
            .and_then(Path::parent)
            .unwrap_or(&plan.settings.to)
            .display()
    );
    Outcome::Moved
}

/// Save the new settings path on the record, if it is not there already.
fn point_record(managed: &ManagedPluginStore, rec: &ManagedRecord, own: &Path) {
    let path = own.to_string_lossy().into_owned();
    if rec.config == path {
        return;
    }
    if let Err(e) = managed.set_config(&rec.id, &path) {
        // The settings file being in the plugin's folder is what homeCore
        // goes by, so the plugin still starts with the right one.
        tracing::warn!(
            plugin_id = %rec.id,
            error = %e,
            "{} is in its own folder, but its installed record could not be pointed at {} \
             ({e}). homeCore reads its settings from there regardless, and saves the record \
             at its next start",
            rec.id,
            own.display()
        );
    }
}

fn fail_and_undo(plan: &Plan, marker: &Path, why: String) -> Outcome {
    match undo(plan, marker) {
        Ok(()) => Outcome::Failed(why),
        Err(e) => Outcome::Failed(format!(
            "{why}; and the copies already made could not all be removed ({e}), which the \
             next start does"
        )),
    }
}

/// Take away what a move copied before its switch, and its marker.
fn undo(plan: &Plan, marker: &Path) -> std::io::Result<()> {
    for item in &plan.items {
        remove_whole(&item.to)?;
    }
    if let Some(dir) = plan.settings.to.parent() {
        // A settings copy that never made it into place.
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().ends_with(".moving") {
                    std::fs::remove_file(entry.path())?;
                }
            }
        }
    }
    match std::fs::remove_file(marker) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn plan_for(
    layout: &Layout,
    who: &Who<'_>,
    others: &[Who<'_>],
    shared: &Path,
    own: &Path,
) -> Result<Plan, String> {
    let id = who.id;
    let data = plugin_data_dir(&layout.plugins_dir, id);
    let mut items = Vec::new();
    let mut discard = Vec::new();
    let junk = [format!(".{id}.toml.lock"), format!(".{id}.toml.tmp.")];
    for (dir, to, is_mine) in [
        (
            &layout.shared_config,
            data.join(CONFIG_DIR_NAME),
            &(|name: &str| is_beside(name, who, others)) as &dyn Fn(&str) -> bool,
        ),
        (&layout.shared_logs, data.join("logs"), &|name: &str| {
            is_log_of(name, who)
        }),
    ] {
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("could not list {} ({e})", dir.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|e| format!("could not list {} ({e})", dir.display()))?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let path = entry.path();
            if *dir == layout.shared_config && junk.iter().any(|j| name.starts_with(j.as_str())) {
                discard.push(path);
                continue;
            }
            if !is_mine(&name) {
                continue;
            }
            // Only plain files and folders are moved. A link could point
            // anywhere, and is left where it is.
            let kind = entry
                .file_type()
                .map_err(|e| format!("could not look at {} ({e})", path.display()))?;
            if !(kind.is_file() || kind.is_dir()) {
                tracing::warn!(
                    plugin_id = %id,
                    path = %path.display(),
                    "Left {} where it is while moving {id} into its own folder: it is a link \
                     or a special file, not a plain file or folder. If {id} needs it, move it \
                     to {} by hand",
                    path.display(),
                    to.display()
                );
                continue;
            }
            items.push(Item {
                from: path,
                to: to.join(&name),
            });
        }
    }
    items.sort_by(|a, b| a.from.cmp(&b.from));
    discard.sort();
    Ok(Plan {
        plugin_id: id.to_string(),
        settings: Item {
            from: shared.to_path_buf(),
            to: own.to_path_buf(),
        },
        items,
        discard,
    })
}

fn read_marker(path: &Path) -> Result<Option<Plan>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn write_marker(path: &Path, plan: &Plan) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(plan).map_err(std::io::Error::other)?;
    crate::config_writer::write_atomic(path, &bytes)
}

/// Flush a file or folder to disk.
fn sync(path: &Path) -> std::io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}

/// Copy a file, or a folder and all in it. Links inside a folder are not
/// followed and not copied.
fn copy_whole(from: &Path, to: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(from)?;
    if meta.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_whole(&entry.path(), &to.join(entry.file_name()))?;
        }
        std::fs::set_permissions(to, meta.permissions())?;
    } else if meta.is_file() {
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(from, to)?;
        sync(to)?;
    }
    Ok(())
}

/// Whether `copy` holds what `original` does: the same files with the same
/// bytes. The reason when it does not.
fn same(original: &Path, copy: &Path) -> Result<(), String> {
    use std::io::Read;
    let meta = std::fs::symlink_metadata(original).map_err(|e| e.to_string())?;
    if meta.is_dir() {
        for entry in std::fs::read_dir(original).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            same(&entry.path(), &copy.join(entry.file_name()))?;
        }
        return Ok(());
    }
    if !meta.is_file() {
        return Ok(());
    }
    let open = |p: &Path| {
        std::fs::File::open(p)
            .map(std::io::BufReader::new)
            .map_err(|e| format!("{}: {e}", p.display()))
    };
    let (mut a, mut b) = (open(original)?, open(copy)?);
    let (mut buf_a, mut buf_b) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let n = a.read(&mut buf_a).map_err(|e| e.to_string())?;
        let mut got = 0;
        while got < n {
            let m = b.read(&mut buf_b[got..n]).map_err(|e| e.to_string())?;
            if m == 0 {
                return Err(format!("{} is shorter", copy.display()));
            }
            got += m;
        }
        if n == 0 {
            return match b.read(&mut buf_b[..1]).map_err(|e| e.to_string())? {
                0 => Ok(()),
                _ => Err(format!("{} is longer", copy.display())),
            };
        }
        if buf_a[..n] != buf_b[..n] {
            return Err(format!("{} differs", copy.display()));
        }
    }
}

/// Remove a file, or a folder and all in it. One that is not there is done.
fn remove_whole(path: &Path) -> std::io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;

    /// The plugins of a house like the real one: (id, package, program).
    pub(crate) const HOUSE: &[(&str, &str, &str)] = &[
        ("plugin.caseta", "", "hc-caseta"),
        ("plugin.ecowitt", "", "hc-ecowitt"),
        ("plugin.espresense", "", "hc-espresense"),
        ("plugin.esphome", "", "hc-esphome"),
        ("plugin.hue", "", "hc-hue"),
        ("plugin.isy", "", "hc-isy"),
        ("plugin.lutron", "", "hc-lutron"),
        ("plugin.mysa", "", "hc-mysa"),
        ("plugin.nuheat", "", "hc-nuheat"),
        ("plugin.reolink", "", "hc-reolink"),
        ("plugin.roku", "", "hc-roku"),
        ("plugin.sonos", "", "hc-sonos"),
        ("plugin.thermostat", "", "hc-thermostat"),
        ("plugin.weather", "", "hc-weather"),
        ("plugin.wled", "", "hc-wled"),
        ("plugin.yolink", "", "hc-yolink"),
        ("plugin.zigbee", "", "hc-zigbee"),
        ("plugin.zigbee-2", "plugin.zigbee", "hc-zigbee"),
        ("plugin.zwave", "", "hc-zwave"),
        ("plugin.zwave-2", "plugin.zwave", "hc-zwave"),
    ];

    pub(crate) struct House {
        _dir: tempfile::TempDir,
        pub(crate) home: PathBuf,
        pub(crate) layout: Layout,
    }

    impl House {
        pub(crate) fn managed(&self) -> ManagedPluginStore {
            ManagedPluginStore::load(self.layout.shared_config.clone())
        }

        pub(crate) fn store(&self) -> PluginConfigStore {
            PluginConfigStore::for_home(&self.home)
        }

        /// Every file under the home folder, by path from it, with its bytes.
        pub(crate) fn files(&self) -> BTreeMap<String, Vec<u8>> {
            fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
                for entry in fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        walk(&path, root, out);
                    } else {
                        out.insert(
                            path.strip_prefix(root).unwrap().display().to_string(),
                            fs::read(&path).unwrap(),
                        );
                    }
                }
            }
            let mut out = BTreeMap::new();
            walk(&self.home, &self.home, &mut out);
            out
        }
    }

    fn put(path: PathBuf, bytes: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    /// A house on the old layout: twenty installed plugins with settings,
    /// device lists, their own files and folders, and logs in the shared
    /// folders; one plugin listed by hand; one placed on a plugin runtime;
    /// and files that are nobody's.
    pub(crate) fn old_house() -> House {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let layout = Layout::of_home(&home);
        let cfg = &layout.shared_config;
        let logs = &layout.shared_logs;
        let managed = ManagedPluginStore::load(cfg.clone());
        for (id, package, program) in HOUSE {
            let version = home.join("plugins").join(id).join("0.2.0");
            put(version.join(program), "program");
            put(version.join("ui").join("index.js"), "screen");
            put(
                cfg.join(format!("{id}.toml")),
                &format!("[homecore]\nplugin_id = \"{id}\"\npassword = \"pw-{id}\"\n"),
            );
            put(
                cfg.join(format!(".published-device-ids.{id}.json")),
                &format!("[\"{id}\"]"),
            );
            put(cfg.join(format!(".{id}.toml.lock")), "");
            managed
                .install(ManagedRecord {
                    id: id.to_string(),
                    package: package.to_string(),
                    name: id.to_string(),
                    source: "registry".into(),
                    publisher: "prod-1".into(),
                    version: "0.2.0".into(),
                    binary: version.join(program).display().to_string(),
                    config: cfg.join(format!("{id}.toml")).display().to_string(),
                    enabled: true,
                    ..ManagedRecord::default()
                })
                .unwrap();
            // Logs: the first copy's are named for the program, a second
            // copy's for the copy.
            let log = if package.is_empty() {
                program.to_string()
            } else {
                format!("hc-{}", id.trim_start_matches("plugin."))
            };
            put(logs.join(format!("{log}.log")), &format!("log of {id}"));
            put(
                logs.join(format!("{log}.2026-12-01.log.gz")),
                &format!("old log of {id}"),
            );
        }
        // What each keeps beside its settings.
        put(cfg.join(".caseta-memory.json"), "caseta");
        put(cfg.join(".cached-gateway-ip"), "10.0.0.9");
        put(cfg.join(".unpaired-since.json"), "{}");
        put(cfg.join(".espresense.json"), "rooms");
        put(cfg.join("reolink-files").join("porch.jpg"), "jpg");
        put(cfg.join(".roku-files").join("icons").join("12.png"), "png");
        put(cfg.join(".weather-files").join("radar").join("1.png"), "r");
        put(cfg.join(".weather-places.json"), "[]");
        put(cfg.join("backups").join("strip.json"), "wled");
        put(cfg.join(".yolink-state.json"), "{}");
        put(cfg.join(".zwave-code-names.json"), "first network");
        put(cfg.join(".zwave-code-names.zwave-2.json"), "second network");
        put(cfg.join(".sonos-speakers.plugin.sonos.json"), "[]");

        // Not installed plugins' and not moved: one listed by hand, one
        // placed on a runtime, and files that are nobody's.
        put(cfg.join("plugin.byhand.toml"), "by hand");
        put(cfg.join(".published-device-ids.plugin.byhand.json"), "[]");
        put(cfg.join("plugin.matter.toml"), "on a runtime");
        put(cfg.join("hc-captest.toml"), "left over");
        put(cfg.join("notes.txt"), "the operator's");
        put(logs.join("hc-byhand.log"), "by hand");
        put(logs.join("homecore.log"), "core");
        put(logs.join("hc-matter.log"), "someone else's");
        put(home.join("config").join("homecore.toml"), "# core\n");
        House {
            _dir: dir,
            home,
            layout,
        }
    }

    const NOT_MOVED_FILES: &[&str] = &[
        "config/plugins/plugin.byhand.toml",
        "config/plugins/.published-device-ids.plugin.byhand.json",
        "config/plugins/plugin.matter.toml",
        "config/plugins/hc-captest.toml",
        "config/plugins/notes.txt",
        "config/plugins/managed.toml",
        "config/logs/hc-byhand.log",
        "config/logs/homecore.log",
        "config/logs/hc-matter.log",
        "config/homecore.toml",
    ];

    /// Where a file of the old layout is in the new one.
    fn new_place(old: &str) -> String {
        if NOT_MOVED_FILES.contains(&old) || old.starts_with("plugins/") {
            return old.to_string();
        }
        let owner = |name: &str| -> String {
            let known = [
                (".caseta-memory.json", "plugin.caseta"),
                (".cached-gateway-ip", "plugin.ecowitt"),
                (".unpaired-since.json", "plugin.ecowitt"),
                (".espresense.json", "plugin.espresense"),
                ("reolink-files", "plugin.reolink"),
                (".roku-files", "plugin.roku"),
                (".weather-files", "plugin.weather"),
                (".weather-places.json", "plugin.weather"),
                ("backups", "plugin.wled"),
                (".yolink-state.json", "plugin.yolink"),
                (".zwave-code-names.json", "plugin.zwave"),
                (".zwave-code-names.zwave-2.json", "plugin.zwave-2"),
            ];
            let first = name.split('/').next().unwrap();
            if let Some((_, id)) = known.iter().find(|(k, _)| *k == first) {
                return id.to_string();
            }
            // Longest id first, so `plugin.zwave-2` is not taken for `plugin.zwave`.
            let mut ids: Vec<&str> = HOUSE.iter().map(|(id, _, _)| *id).collect();
            ids.sort_by_key(|id| std::cmp::Reverse(id.len()));
            for id in ids {
                let inst = id.trim_start_matches("plugin.");
                if name.contains(id) || name.starts_with(&format!("hc-{inst}.")) {
                    return id.to_string();
                }
            }
            panic!("whose is {name}?");
        };
        if let Some(name) = old.strip_prefix("config/plugins/") {
            return format!("plugins/{}/data/config/{name}", owner(name));
        }
        if let Some(name) = old.strip_prefix("config/logs/") {
            return format!("plugins/{}/data/logs/{name}", owner(name));
        }
        old.to_string()
    }

    /// What the house's files should be once every plugin is moved: each in
    /// its new place with the same bytes, locks gone.
    pub(crate) fn moved(before: &BTreeMap<String, Vec<u8>>) -> BTreeMap<String, Vec<u8>> {
        before
            .iter()
            .filter(|(name, _)| !name.ends_with(".toml.lock"))
            .map(|(name, bytes)| (new_place(name), bytes.clone()))
            .collect()
    }

    /// The files but `managed.toml`, whose content the move changes.
    pub(crate) fn but_records(mut files: BTreeMap<String, Vec<u8>>) -> BTreeMap<String, Vec<u8>> {
        files.remove("config/plugins/managed.toml");
        files
    }

    #[test]
    fn a_house_on_the_old_layout_is_moved_plugin_by_plugin() {
        let house = old_house();
        let before = house.files();
        assert!(needed(&house.layout, &house.managed()));

        let summary = migrate_all(&house.layout, &house.managed());
        assert_eq!(summary.moved.len(), HOUSE.len(), "{summary:?}");
        assert!(summary.failed.is_empty(), "{summary:?}");

        // Every file is in its plugin's folder, byte for byte; what is
        // nobody's, the hand-listed plugin's and the runtime's are untouched.
        assert_eq!(but_records(house.files()), but_records(moved(&before)));
        for kept in NOT_MOVED_FILES {
            assert!(house.home.join(kept).is_file(), "{kept} is gone");
        }
        // Records and lookups point at the new files.
        let store = house.store();
        for rec in house.managed().records() {
            let own = own_config_path(&house.layout.plugins_dir, &rec.id);
            assert_eq!(rec.config, own.display().to_string());
            assert_eq!(store.path_for(&rec.id), own);
            assert!(!marker_path(&house.layout, &rec.id).exists());
        }
        // Not installed plugins': still read from the shared folder.
        for id in ["plugin.byhand", "plugin.matter"] {
            assert_eq!(
                store.path_for(id),
                house.layout.shared_config.join(format!("{id}.toml"))
            );
        }
        // A second copy has its own folder, with its own files and none of
        // the first copy's.
        let second = plugin_data_dir(&house.layout.plugins_dir, "plugin.zwave-2");
        assert_eq!(
            fs::read_to_string(second.join("config/.zwave-code-names.zwave-2.json")).unwrap(),
            "second network"
        );
        assert!(!second.join("config/.zwave-code-names.json").exists());
        assert_eq!(
            fs::read_to_string(second.join("logs/hc-zwave-2.log")).unwrap(),
            "log of plugin.zwave-2"
        );
        let first = plugin_data_dir(&house.layout.plugins_dir, "plugin.zwave");
        assert_eq!(
            fs::read_to_string(first.join("logs/hc-zwave.log")).unwrap(),
            "log of plugin.zwave"
        );
        assert!(!first.join("logs/hc-zwave-2.log").exists());

        // Again: nothing to do, nothing changed.
        assert!(!needed(&house.layout, &house.managed()));
        let after = house.files();
        let again = migrate_all(&house.layout, &house.managed());
        assert_eq!(again.already_there.len(), HOUSE.len(), "{again:?}");
        assert!(again.moved.is_empty() && again.failed.is_empty());
        assert_eq!(house.files(), after);
    }

    /// homeCore killed at any step of any kind of plugin: the next start
    /// ends with the same house as an undisturbed move, and at every moment
    /// in between the plugin's settings are whole where homeCore looks.
    #[test]
    fn a_move_interrupted_at_any_step_is_finished_at_the_next_start() {
        for stop_at in [
            Step::Marked,
            Step::Copied,
            Step::Verified,
            Step::Switched,
            Step::Recorded,
            Step::Cleared,
        ] {
            for victim in ["plugin.weather", "plugin.zwave-2", "plugin.hue"] {
                let house = old_house();
                let before = house.files();
                let settings = before[&format!("config/plugins/{victim}.toml")].clone();
                let summary = migrate_all_with(&house.layout, &house.managed(), &|id, step| {
                    if id == victim && step == stop_at {
                        Interrupt::Stop
                    } else {
                        Interrupt::No
                    }
                });
                assert!(!summary.moved.contains(&victim.to_string()));
                // Stopped: the settings homeCore would start it with are whole.
                let store = house.store();
                assert_eq!(
                    fs::read(store.path_for(victim)).unwrap(),
                    settings,
                    "{victim} stopped at {stop_at:?}"
                );
                let switched = !matches!(stop_at, Step::Marked | Step::Copied | Step::Verified);
                assert_eq!(store.in_own_folder(victim), switched, "{stop_at:?}");
                assert!(needed(&house.layout, &house.managed()));

                let next = migrate_all(&house.layout, &house.managed());
                assert!(next.failed.is_empty(), "{stop_at:?}: {next:?}");
                assert!(
                    next.moved.contains(&victim.to_string()),
                    "{stop_at:?}: {next:?}"
                );
                assert_eq!(
                    but_records(house.files()),
                    but_records(moved(&before)),
                    "{victim} stopped at {stop_at:?}"
                );
                assert_eq!(
                    house.managed().record(victim).unwrap().config,
                    own_config_path(&house.layout.plugins_dir, victim)
                        .display()
                        .to_string()
                );
            }
        }
    }

    /// A step that fails before the switch leaves the plugin exactly as it
    /// was, on its old files, and the rest of the house moves. The next
    /// start moves it.
    #[test]
    fn a_failed_move_leaves_the_plugin_working_on_its_old_files() {
        for fail_at in [Step::Marked, Step::Copied, Step::Verified] {
            let house = old_house();
            let before = house.files();
            let victim = "plugin.reolink";
            let summary = migrate_all_with(&house.layout, &house.managed(), &|id, step| {
                if id == victim && step == fail_at {
                    Interrupt::Fail("the disk is full".into())
                } else {
                    Interrupt::No
                }
            });
            assert_eq!(summary.moved.len(), HOUSE.len() - 1, "{summary:?}");
            assert_eq!(
                summary.failed,
                vec![(victim.to_string(), "the disk is full".to_string())]
            );
            let now = house.files();
            // Its old files, all of them, untouched; nothing of it copied.
            for (name, bytes) in &before {
                if new_place(name).starts_with(&format!("plugins/{victim}/data/")) {
                    assert_eq!(now.get(name), Some(bytes), "{name} at {fail_at:?}");
                }
            }
            assert!(
                !now.keys()
                    .any(|n| n.starts_with(&format!("plugins/{victim}/data/"))),
                "{fail_at:?}: {:?}",
                now.keys()
                    .filter(|n| n.contains(victim))
                    .collect::<Vec<_>>()
            );
            let rec = house.managed().record(victim).unwrap();
            assert_eq!(
                rec.config,
                house
                    .layout
                    .shared_config
                    .join(format!("{victim}.toml"))
                    .display()
                    .to_string()
            );
            assert_eq!(house.store().path_for(victim), PathBuf::from(&rec.config));
            let notice = Summary::notice(&summary.failed[0].1);
            assert_eq!(notice.code, NOT_MOVED);
            assert!(notice.message.contains("the disk is full"));

            // The next start, with the cause gone.
            assert!(needed(&house.layout, &house.managed()));
            let next = migrate_all(&house.layout, &house.managed());
            assert_eq!(next.moved, vec![victim.to_string()], "{next:?}");
            assert_eq!(but_records(house.files()), but_records(moved(&before)));
        }
    }

    /// A real failure, not a pretended one: something is already where a
    /// file of the plugin's is to go. Nothing is written over and nothing of
    /// the plugin's is removed.
    #[test]
    fn a_file_already_in_the_way_fails_the_move_and_is_not_written_over() {
        let house = old_house();
        let before = house.files();
        let in_the_way =
            plugin_data_dir(&house.layout.plugins_dir, "plugin.yolink").join("logs/hc-yolink.log");
        put(in_the_way.clone(), "already here");
        let summary = migrate_all(&house.layout, &house.managed());
        assert_eq!(summary.failed.len(), 1, "{summary:?}");
        assert_eq!(summary.failed[0].0, "plugin.yolink");
        assert!(summary.failed[0].1.contains("hc-yolink.log"));
        assert_eq!(fs::read_to_string(&in_the_way).unwrap(), "already here");
        let now = house.files();
        for name in [
            "config/plugins/plugin.yolink.toml",
            "config/plugins/.yolink-state.json",
            "config/plugins/.published-device-ids.plugin.yolink.json",
            "config/logs/hc-yolink.log",
        ] {
            assert_eq!(now.get(name), before.get(name), "{name}");
        }
        assert!(!house.store().in_own_folder("plugin.yolink"));
    }

    /// After the switch a failure does not un-move the plugin: it lives in
    /// its folder, and the leftovers go at the next start.
    #[test]
    fn a_failure_after_the_switch_is_finished_at_the_next_start() {
        let house = old_house();
        let before = house.files();
        let summary = migrate_all_with(&house.layout, &house.managed(), &|id, step| {
            if id == "plugin.wled" && step == Step::Switched {
                Interrupt::Fail("stopped".into())
            } else {
                Interrupt::No
            }
        });
        assert!(summary.failed.is_empty(), "{summary:?}");
        assert!(house.store().in_own_folder("plugin.wled"));
        assert!(house
            .home
            .join("config/plugins/backups/strip.json")
            .exists());
        assert!(needed(&house.layout, &house.managed()));
        migrate_all(&house.layout, &house.managed());
        assert_eq!(but_records(house.files()), but_records(moved(&before)));
        assert!(!needed(&house.layout, &house.managed()));
    }

    /// Whose a file is: by the plugin's id in its name, by the names the
    /// official plugins use, and never another installed plugin's.
    #[test]
    fn files_are_told_apart_by_plugin() {
        let rec = |id: &str, package: &str, program: &str| ManagedRecord {
            id: id.into(),
            package: package.into(),
            binary: format!("/p/{id}/1/{program}"),
            ..ManagedRecord::default()
        };
        let zwave = rec("plugin.zwave", "", "hc-zwave");
        let zwave2 = rec("plugin.zwave-2", "plugin.zwave", "hc-zwave");
        let zwave_js = rec("plugin.zwave-js", "", "hc-zwave-js");
        let others = [Who::of(&zwave2), Who::of(&zwave_js)];
        let who = Who::of(&zwave);
        for mine in [
            ".published-device-ids.plugin.zwave.json",
            ".zwave-code-names.json",
            ".zwave-other.json",
        ] {
            assert!(is_beside(mine, &who, &others), "{mine}");
        }
        for not_mine in [
            "plugin.zwave.toml",
            "managed.toml",
            ".published-device-ids.plugin.zwave-2.json",
            ".published-device-ids.plugin.zwave-js.json",
            ".zwave-code-names.zwave-2.json",
            ".zwave-js-cache.json",
            ".published-device-ids.json",
            "plugin.hue.toml",
            "notes.txt",
        ] {
            assert!(!is_beside(not_mine, &who, &others), "{not_mine}");
        }
        let firsts = [Who::of(&zwave), Who::of(&zwave_js)];
        let copy = Who::of(&zwave2);
        assert!(is_beside(".zwave-code-names.zwave-2.json", &copy, &firsts));
        assert!(is_beside(
            ".published-device-ids.plugin.zwave-2.json",
            &copy,
            &firsts
        ));
        assert!(!is_beside(".zwave-code-names.json", &copy, &firsts));

        assert!(is_log_of("hc-zwave.log", &who));
        assert!(is_log_of("hc-zwave.2026-12-01.log.gz", &who));
        assert!(!is_log_of("hc-zwave-2.log", &who));
        assert!(!is_log_of("hc-zwave-js.log", &who));
        assert!(is_log_of("hc-zwave-2.log", &copy));
        assert!(!is_log_of("hc-zwave.log", &copy));
        assert!(!is_log_of("homecore.log", &who));
    }
}
