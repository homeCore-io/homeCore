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
//! A house that ran a homeCore from before this for a while afterwards has
//! settings in both places (that version copies them back into the shared
//! folder, and its plugins write there). The file written last is the one
//! in use: a newer shared file is taken in again with the plugin's other
//! files there (a marker with `refresh` makes that safe to interrupt too),
//! an older one is removed as a leftover. Either is said in the log.
//!
//! [`migrate_at_start`] is what a start calls: it makes a backup first,
//! once per move (the note [`BACKED_UP`] says it was made), then moves.
//!
//! TRANSITION(third-party-plugins): this whole module exists for houses
//! installed before core 0.3.25. To remove it once none are left:
//! - this file and `pub mod plugin_layout` in `lib.rs`, but for [`Who`],
//!   [`files_beside`], [`caches`] and the tables they read, which backups
//!   use for plugins declared by hand: those move to `backup.rs`;
//! - the block in `homecore/src/main.rs` that calls [`migrate_at_start`]
//!   (with its backup) and pushes [`Summary::notices`];
//! - `plugin-beside/` entries for installed plugins in `backup.rs` (those
//!   for plugins declared by hand stay);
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
pub(crate) const MARKER: &str = ".moving-in.json";

/// The note in the shared settings folder that the backup before the move
/// has been made, holding that backup's path. It stays until every plugin
/// is in its own folder, so a start that only tries again the ones that
/// failed makes no second backup.
pub const BACKED_UP: &str = ".plugin-folders-backup";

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

/// Which of those are caches, that the plugin fetches or makes again: no
/// backup carries them. For a plugin installed before packages named their
/// own (`cache` in `[package.metadata.homecore]`).
///
/// Weather: radar and cloud frames, fetched again on the next refresh.
/// Roku: channel icons, read from the player again. Not Reolink's snapshots
/// (a camera does not keep the picture it took then) and not WLED's
/// `backups` (the user's).
const KNOWN_CACHES: &[(&str, &[&str])] = &[
    ("plugin.roku", &[".roku-files"]),
    ("plugin.weather", &[".weather-files"]),
];

/// The names beside a plugin's settings that no backup carries: what its
/// package named as caches (`declared`, from its installed record), or for
/// one that named none, homeCore's own list for the official plugins. A
/// second copy of a package has the same names with its mark in them.
pub fn caches(declared: &[String], who: &Who) -> Vec<String> {
    let names: Vec<String> = if declared.is_empty() {
        KNOWN_CACHES
            .iter()
            .find(|(package, _)| *package == who.package)
            .map(|(_, names)| names.iter().map(|n| n.to_string()).collect())
            .unwrap_or_default()
    } else {
        declared.to_vec()
    };
    if who.is_copy() {
        names
            .iter()
            .map(|n| copy_name(n, who.instance()))
            .chain(names.iter().cloned())
            .collect()
    } else {
        names
    }
}

/// One plugin, as telling its files from another's needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Who {
    pub id: String,
    /// The package it runs: its own id, but for a second copy.
    pub package: String,
    /// Its program's file name (`hc-zwave`), which its logs are named for.
    pub program: Option<String>,
}

impl Who {
    /// An installed plugin.
    pub fn of(rec: &ManagedRecord) -> Self {
        Self {
            id: rec.id.clone(),
            package: rec.package().to_string(),
            program: program_name(&rec.binary),
        }
    }

    /// A plugin declared by hand in homecore.toml (or placed on a runtime):
    /// no installed record says what package it is, so its id does.
    pub fn by_hand(id: &str, binary: &str) -> Self {
        Self {
            id: id.to_string(),
            package: id.to_string(),
            program: program_name(binary),
        }
    }

    fn instance(&self) -> &str {
        hc_types::device_id::instance_of(&self.id)
    }

    fn is_copy(&self) -> bool {
        self.id != self.package
    }
}

fn program_name(binary: &str) -> Option<String> {
    Path::new(binary)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .map(str::to_string)
}

/// The files and folders in `dir` (where `who`'s settings are, with other
/// plugins') that are `who`'s, by name and sorted: what a move takes and
/// what a backup carries. Links and special files are not counted, nor
/// locks and files being written.
pub fn files_beside(dir: &Path, who: &Who, others: &[Who]) -> std::io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let kind = entry.file_type()?;
        if (kind.is_file() || kind.is_dir())
            && !is_junk(&name, &who.id)
            && is_beside(&name, who, others)
        {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// A lock or a half-written temporary file of a plugin's settings.
fn is_junk(name: &str, id: &str) -> bool {
    name.starts_with(&format!(".{id}.toml.lock")) || name.starts_with(&format!(".{id}.toml.tmp."))
}

/// Whether the file or folder `name`, beside the settings in the shared
/// folder, is `who`'s. `others` are the other installed plugins, whose own
/// files must not be taken for `who`'s.
fn is_beside(name: &str, who: &Who, others: &[Who]) -> bool {
    let id = who.id.as_str();
    if name == format!("{id}.toml")
        || name == "managed.toml"
        || name == crate::managed_plugins::CONTAINMENT_FILE
        || name == BACKED_UP
    {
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
            .any(|o| o.id.len() > id.len() && named_for(&o.id));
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
fn is_log_of(name: &str, who: &Who) -> bool {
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
    /// What happens when a file of the same name is already there.
    #[serde(default)]
    how: How,
    /// Something was already at `to` when the move was planned (a restored
    /// backup put it there): the two are merged, and undoing the move
    /// leaves `to` alone.
    #[serde(default)]
    merge: bool,
}

/// Which of two different files of the same name is in use, one in the
/// shared folder and one in the plugin's own. The other is never dropped,
/// but for a cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
enum How {
    /// The one written last; the other is kept beside it under a name that
    /// says where it came from.
    #[default]
    Newest,
    /// The plugin's own (a log it is writing); the shared one is kept
    /// beside it.
    KeepOwn,
    /// The one written last, and the other goes: the plugin fetches a cache
    /// again.
    Cache,
}

/// What merging a plugin's files from the shared folder into its own came to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Merged {
    /// Only the shared folder had it: copied in.
    added: usize,
    /// Both had it, the same: nothing to do.
    same: usize,
    /// Both had it, different, and the shared one is in use.
    shared_won: usize,
    /// Both had it, different, and the plugin's own is in use.
    own_won: usize,
}

impl Merged {
    fn conflicts(&self) -> usize {
        self.shared_won + self.own_won
    }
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
    /// The plugin is in its own folder already and these are files an older
    /// homeCore left in the shared one, newer than its own: each is put in
    /// place of the one in its folder.
    #[serde(default)]
    refresh: bool,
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
    /// It is in its own folder, and the settings and files an older homeCore
    /// wrote in the shared one since were newer: taken in again.
    TakenBack,
    /// It is in its own folder, and what was left of it in the shared one
    /// was older: removed.
    LeftoversRemoved,
    /// Not moved, and why. It still runs on its old files.
    Failed(String),
    /// It is in its own folder and runs from there, but what is left of it
    /// in the shared one could not be dealt with, and why.
    Unsettled(String),
    /// Stopped by a test, as if homeCore had been killed.
    Stopped,
}

/// How the whole move went.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    pub moved: Vec<String>,
    pub already_there: Vec<String>,
    pub nothing_to_move: Vec<String>,
    pub taken_back: Vec<String>,
    pub leftovers_removed: Vec<String>,
    /// Plugin id and why.
    pub failed: Vec<(String, String)>,
    /// Plugin id and why: in its own folder, with files of its left in the
    /// shared one.
    pub unsettled: Vec<(String, String)>,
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

    /// The notice for a plugin that is in its own folder with files of its
    /// still in the shared one.
    pub fn unsettled_notice(why: &str) -> hc_types::PluginNotice {
        hc_types::PluginNotice::warning(
            NOT_MOVED,
            format!(
                "This plugin runs from its own folder, but settings or files of its are also \
                 in the shared folder and could not be dealt with: {why}."
            ),
        )
        .with_remedy(
            "homeCore tries again each time it starts. Fix what is named above, then restart \
             homeCore."
                .to_string(),
        )
    }

    /// Every notice this move leaves, by plugin.
    pub fn notices(&self) -> Vec<(String, hc_types::PluginNotice)> {
        self.failed
            .iter()
            .map(|(id, why)| (id.clone(), Self::notice(why)))
            .chain(
                self.unsettled
                    .iter()
                    .map(|(id, why)| (id.clone(), Self::unsettled_notice(why))),
            )
            .collect()
    }
}

/// Whether any installed plugin still has its settings in the shared folder:
/// what a start checks before making a backup and moving them.
pub fn needed(layout: &Layout, managed: &ManagedPluginStore) -> bool {
    let store = layout.store();
    managed.records().iter().any(|rec| {
        // A settings file in the shared folder is one to move, or, with one
        // in the plugin's own folder too, what an older homeCore left.
        crate::plugin_config_store::slug(&rec.id) == rec.id
            && (store.shared_path_for(&rec.id).is_file() || marker_path(layout, &rec.id).is_file())
    })
}

/// What a start needs to make the backup before the move.
pub struct AtStart<'a> {
    /// The plugins declared by hand in homecore.toml: theirs is not moved,
    /// and not taken for an installed plugin's.
    pub by_hand: &'a [Who],
    /// Where the backup goes.
    pub backup_file: PathBuf,
    /// Makes it, and says how many bytes it came to.
    pub make_backup: &'a dyn Fn(&Path) -> Result<u64, String>,
    /// This start put a restored backup in place: no backup of that is made.
    pub just_restored: bool,
}

/// What a start has to do about plugins' files, by how many plugins.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pending {
    /// Still in the shared folder: to be moved into their own.
    pub moving: usize,
    /// In their own folder, with newer settings in the shared one (an older
    /// homeCore ran since): to be taken in again.
    pub taking_back: usize,
    /// In their own folder, with an older copy left in the shared one: to
    /// be cleared away. Nothing in use changes.
    pub leftovers: usize,
}

/// What [`migrate_all`] would find to do now.
pub fn pending(layout: &Layout, managed: &ManagedPluginStore) -> Pending {
    let mut todo = Pending::default();
    for rec in managed.records() {
        let id = rec.id.as_str();
        if crate::plugin_config_store::slug(id) != id {
            continue;
        }
        let own = own_config_path(&layout.plugins_dir, id);
        let shared = layout.shared_config.join(format!("{id}.toml"));
        match read_marker(&marker_path(layout, id)) {
            Ok(Some(plan)) if plan.refresh => todo.taking_back += 1,
            Ok(Some(_)) => todo.moving += 1,
            _ if !shared.is_file() => {}
            _ if !own.is_file() => todo.moving += 1,
            _ => match (written(&shared), written(&own)) {
                (Ok(theirs), Ok(ours)) if theirs > ours => todo.taking_back += 1,
                _ => todo.leftovers += 1,
            },
        }
    }
    todo
}

/// What a start does about the layout: a backup first when files in use
/// are about to change (once per move, not once per start), then
/// [`migrate_all`].
pub fn migrate_at_start(
    layout: &Layout,
    managed: &ManagedPluginStore,
    start: AtStart<'_>,
) -> Summary {
    let note = layout.shared_config.join(BACKED_UP);
    let todo = pending(layout, managed);
    if !needed(layout, managed) {
        tracing::debug!(
            "Every installed plugin keeps its files in its own folder under {}; nothing to move",
            layout.plugins_dir.display()
        );
        forget_backup(&note);
        return Summary::default();
    }
    let plugins = |n: usize| if n == 1 { "plugin" } else { "plugins" };
    let moving = format!(
        "moving {} installed {}' files into their own folders",
        todo.moving,
        plugins(todo.moving)
    );
    let taking = format!(
        "taking the settings and files of {} {} back into their own folders from the shared \
         one, where an older homeCore wrote them",
        todo.taking_back,
        plugins(todo.taking_back)
    );
    let what = match (todo.moving, todo.taking_back) {
        (0, 0) => None,
        (_, 0) => Some(moving),
        (0, _) => Some(taking),
        _ => Some(format!("{moving}, and {taking}")),
    };
    let made = std::fs::read_to_string(&note);
    match (what, made) {
        // Only older leftovers to clear: nothing in use changes.
        (None, _) => tracing::info!(
            plugins = todo.leftovers,
            "Older copies of {} {}' settings are left in {} and are cleared away now. Nothing \
             in use changes (a file only the shared folder has is kept), so no backup is made \
             first",
            todo.leftovers,
            plugins(todo.leftovers),
            layout.shared_config.display()
        ),
        (Some(what), _) if start.just_restored => tracing::info!(
            "No backup is made before {what}: this start put a restored backup in place, and \
             that backup is the way back"
        ),
        (Some(what), Ok(made)) => tracing::info!(
            backup = %made.trim(),
            "Still {what}, after an earlier start. The backup made before that began ({}) \
             stands; no other is made",
            made.trim()
        ),
        (Some(what), Err(e)) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    file = %note.display(),
                    error = %e,
                    "Could not read {} ({e}), which says whether the backup before changing \
                     plugins' files was made. One is made now",
                    note.display()
                );
            }
            let about = bytes_to_move(layout, managed, start.by_hand);
            tracing::info!(
                file = %start.backup_file.display(),
                plugin_bytes = about,
                "Making a backup of the house's settings at {} before {what}: the settings, \
                 the state, and about {} of plugins' files (no history, no caches). homeCore \
                 goes on starting when it is done",
                start.backup_file.display(),
                human(about)
            );
            let began = std::time::Instant::now();
            match (start.make_backup)(&start.backup_file) {
                Ok(bytes) => {
                    tracing::info!(
                        file = %start.backup_file.display(),
                        bytes,
                        seconds = began.elapsed().as_secs_f64(),
                        "Made the backup before {what}: {}, {}, in {:.1} s",
                        start.backup_file.display(),
                        human(bytes),
                        began.elapsed().as_secs_f64()
                    );
                    let said = crate::config_writer::write_atomic(
                        &note,
                        start.backup_file.to_string_lossy().as_bytes(),
                    );
                    if let Err(e) = said {
                        tracing::warn!(
                            file = %note.display(),
                            error = %e,
                            "Could not write {} ({e}), which keeps a later start from making \
                             this backup again. If plugins' files are still to be changed \
                             then, another backup is made",
                            note.display()
                        );
                    }
                }
                Err(e) => tracing::warn!(
                    file = %start.backup_file.display(),
                    error = %e,
                    "Could not make a backup at {} before {what} ({e}). It goes ahead: every \
                     file is copied and checked before the old one is removed",
                    start.backup_file.display()
                ),
            }
        }
    }
    let summary = migrate_all_with(layout, managed, start.by_hand, &|_, _| Interrupt::No);
    if summary.failed.is_empty() && summary.unsettled.is_empty() && !needed(layout, managed) {
        forget_backup(&note);
    }
    summary
}

/// The move is over: the note that its backup was made goes.
fn forget_backup(note: &Path) {
    match std::fs::remove_file(note) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(
            file = %note.display(),
            error = %e,
            "Could not remove {} ({e}). It is not used again; remove it by hand",
            note.display()
        ),
    }
}

fn human(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 30 => format!("{:.1} GB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1u64 << 20) as f64),
        b if b >= 1 << 10 => format!("{:.0} kB", b as f64 / 1024.0),
        b => format!("{b} bytes"),
    }
}

/// Roughly how much of the plugins' files the backup before the move takes
/// in: the settings and other files of each plugin still in the shared
/// folder, without its caches. An estimate for a log line: what cannot be
/// read counts as nothing here, and fails where it is copied.
pub fn bytes_to_move(layout: &Layout, managed: &ManagedPluginStore, by_hand: &[Who]) -> u64 {
    fn size(path: &Path) -> u64 {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return 0;
        };
        if meta.is_file() {
            return meta.len();
        }
        if !meta.is_dir() {
            return 0;
        }
        std::fs::read_dir(path)
            .map(|entries| entries.flatten().map(|e| size(&e.path())).sum())
            .unwrap_or(0)
    }
    let records = managed.records();
    let mut total = 0;
    for rec in &records {
        let shared = layout.shared_config.join(format!("{}.toml", rec.id));
        if !shared.is_file() {
            continue;
        }
        let who = Who::of(rec);
        let others = others_of(&records, &rec.id, by_hand);
        let skip = caches(&rec.cache, &who);
        total += size(&shared);
        for name in files_beside(&layout.shared_config, &who, &others).unwrap_or_default() {
            if !skip.contains(&name) {
                total += size(&layout.shared_config.join(&name));
            }
        }
    }
    total
}

/// Every plugin but `id`: the other installed ones, and those declared by
/// hand that are not installed too.
fn others_of(records: &[ManagedRecord], id: &str, by_hand: &[Who]) -> Vec<Who> {
    records
        .iter()
        .filter(|r| r.id != id)
        .map(Who::of)
        .chain(
            by_hand
                .iter()
                .filter(|h| h.id != id && !records.iter().any(|r| r.id == h.id))
                .cloned(),
        )
        .collect()
}

/// Move every installed plugin still on the old layout into its own folder,
/// and say how it went in one log line.
pub fn migrate_all(layout: &Layout, managed: &ManagedPluginStore) -> Summary {
    migrate_all_with(layout, managed, &[], &|_, _| Interrupt::No)
}

/// [`migrate_all`], with each step of each plugin offered to `at` first.
pub fn migrate_all_with(
    layout: &Layout,
    managed: &ManagedPluginStore,
    by_hand: &[Who],
    at: &dyn Fn(&str, Step) -> Interrupt,
) -> Summary {
    let records = managed.records();
    let mut summary = Summary::default();
    for rec in &records {
        let others = others_of(&records, &rec.id, by_hand);
        match migrate_one(layout, managed, rec, &others, at) {
            Outcome::Moved => summary.moved.push(rec.id.clone()),
            Outcome::TakenBack => summary.taken_back.push(rec.id.clone()),
            Outcome::LeftoversRemoved => summary.leftovers_removed.push(rec.id.clone()),
            Outcome::Unsettled(why) => {
                tracing::error!(
                    plugin_id = %rec.id,
                    "{} runs from its own folder {}, but settings or files of its are also in \
                     {} and could not be dealt with: {why}. homeCore tries again at its next \
                     start",
                    rec.id,
                    plugin_data_dir(&layout.plugins_dir, &rec.id).display(),
                    layout.shared_config.display()
                );
                summary.unsettled.push((rec.id.clone(), why));
            }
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
    if !summary.moved.is_empty()
        || !summary.failed.is_empty()
        || !summary.taken_back.is_empty()
        || !summary.leftovers_removed.is_empty()
    {
        tracing::info!(
            moved = summary.moved.len(),
            already_there = summary.already_there.len(),
            taken_back = summary.taken_back.len(),
            leftovers_removed = summary.leftovers_removed.len(),
            failed = summary.failed.len(),
            "Each installed plugin now keeps its settings, files and logs in its own folder \
             under {}: {} moved, {} already there, {} with newer files taken in from the \
             shared folder, {} with old leftovers removed there, {} failed{}",
            layout.plugins_dir.display(),
            summary.moved.len(),
            summary.already_there.len(),
            summary.taken_back.len(),
            summary.leftovers_removed.len(),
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
pub fn migrate_plugin(
    layout: &Layout,
    managed: &ManagedPluginStore,
    by_hand: &[Who],
    id: &str,
) -> Outcome {
    let records = managed.records();
    let Some(rec) = records.iter().find(|r| r.id == id) else {
        return Outcome::NothingToMove;
    };
    let others = others_of(&records, id, by_hand);
    migrate_one(layout, managed, rec, &others, &|_, _| Interrupt::No)
}

fn marker_path(layout: &Layout, id: &str) -> PathBuf {
    plugin_data_dir(&layout.plugins_dir, id).join(MARKER)
}

fn migrate_one(
    layout: &Layout,
    managed: &ManagedPluginStore,
    rec: &ManagedRecord,
    others: &[Who],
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

    // Something that is not a folder where its folder goes: said as what it
    // is, before anything trips over it.
    if let Some(why) = in_the_way(layout, id) {
        return if shared.is_file() {
            Outcome::Failed(why)
        } else {
            Outcome::NothingToMove
        };
    }

    // A move a start before this one began.
    match read_marker(&marker) {
        Ok(Some(plan)) if plan.refresh => {
            // Newer files from the shared folder were being taken in.
            return take_back(layout, &plan, &marker, at);
        }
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

    let who = Who::of(rec);
    let skip = caches(&rec.cache, &who);
    if own.is_file() {
        point_record(managed, rec, &own);
        if shared.is_file() {
            // In its own folder, with settings in the shared one too: an
            // older homeCore ran on this house meanwhile, or left them.
            return settle_both(layout, &who, others, &skip, &shared, &own, &marker, at);
        }
        return Outcome::AlreadyThere;
    }
    if !shared.is_file() {
        return Outcome::NothingToMove;
    }

    let mut plan = match plan_for(layout, &who, others, &skip, &shared, &own) {
        Ok(p) => p,
        Err(e) => return Outcome::Failed(e),
    };
    // Something already where a file of its goes: a backup made on the new
    // layout was restored onto this house, which put the plugin's data in
    // its folder and left its settings here. The two are merged, file by
    // file. (This used to fail the move, at every start.)
    for item in &mut plan.items {
        item.merge = std::fs::symlink_metadata(&item.to).is_ok();
    }
    let mut merged = Merged::default();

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
        let copied = if item.merge {
            merge(id, &item.from, &item.to, item.how, &mut merged)
        } else {
            copy_whole(&item.from, &item.to).map_err(|e| {
                format!(
                    "copying {} to {} failed ({e})",
                    item.from.display(),
                    item.to.display()
                )
            })
        };
        if let Err(why) = copied {
            return fail_and_undo(&plan, &marker, why);
        }
        step!(Step::Copied);
    }
    if merged != Merged::default() {
        tracing::info!(
            plugin_id = %id,
            added = merged.added,
            same = merged.same,
            conflicts = merged.conflicts(),
            "{id}'s folder {} already held files of its (a restored backup put them there). \
             Merged with those in {}: {} only there were added, {} were the same, {} differed \
             (the one written last is in use and the other is kept beside it)",
            plugin_data_dir(&layout.plugins_dir, id).display(),
            layout.shared_config.display(),
            merged.added,
            merged.same,
            merged.conflicts()
        );
    }
    // A merged item was compared file by file as it went.
    for item in plan.items.iter().filter(|i| !i.merge) {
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

/// What is in the way of a plugin's folder: a file (or a link to one)
/// where the folder or one of its parts goes. `None` when nothing is.
fn in_the_way(layout: &Layout, id: &str) -> Option<String> {
    let data = plugin_data_dir(&layout.plugins_dir, id);
    [
        layout.plugins_dir.join(id),
        data.clone(),
        data.join(CONFIG_DIR_NAME),
        data.join("logs"),
    ]
    .iter()
    .find(|p| std::fs::symlink_metadata(p).is_ok() && !p.is_dir())
    .map(|p| {
        format!(
            "{} is a file, not a folder, and is in the way of {id}'s own folder. Move it \
             somewhere else or delete it, then restart homeCore",
            p.display()
        )
    })
}

/// When a file was last written.
fn written(path: &Path) -> std::io::Result<std::time::SystemTime> {
    std::fs::metadata(path)?.modified()
}

/// A plugin with settings in its own folder and in the shared one. The one
/// written last is the one in use: a newer shared file means an older
/// homeCore ran here since (it copies the settings back and its plugins
/// write there), so it is taken in again. An older one is what such a run,
/// or an unfinished clean-up, left. Either way the plugin's other files
/// there are merged into its folder, file by file, before they go.
#[allow(clippy::too_many_arguments)]
fn settle_both(
    layout: &Layout,
    who: &Who,
    others: &[Who],
    skip: &[String],
    shared: &Path,
    own: &Path,
    marker: &Path,
    at: &dyn Fn(&str, Step) -> Interrupt,
) -> Outcome {
    let id = who.id.as_str();
    let newer = match (written(shared), written(own)) {
        (Ok(theirs), Ok(ours)) => theirs > ours,
        (Err(e), _) | (_, Err(e)) => {
            return Outcome::Unsettled(format!(
                "when {} and {} were last written cannot be read ({e}), so which of the two \
                 is current is not known. {id} goes on with the one in its own folder; remove \
                 the one that is not wanted",
                shared.display(),
                own.display()
            ))
        }
    };
    let mut plan = match plan_for(layout, who, others, skip, shared, own) {
        Ok(p) => p,
        Err(e) => return Outcome::Unsettled(e),
    };
    plan.refresh = newer;
    if newer {
        // The settings are replaced: marked, so a start stopped halfway is
        // done again.
        if let Err(e) = write_marker(marker, &plan) {
            return Outcome::Unsettled(format!("could not write {} ({e})", marker.display()));
        }
        match at(id, Step::Marked) {
            Interrupt::No => {}
            Interrupt::Stop => return Outcome::Stopped,
            Interrupt::Fail(why) => return Outcome::Unsettled(why),
        }
    }
    take_back(layout, &plan, marker, at)
}

/// Put `from` in place of `to`, whole or not at all: copied beside it under
/// another name, compared, then swapped in. `from` stays.
fn replace(from: &Path, to: &Path) -> Result<(), String> {
    let name = to
        .file_name()
        .ok_or_else(|| format!("{} has no name", to.display()))?
        .to_string_lossy();
    let aside = to.with_file_name(format!(".{name}.moving"));
    let said = |what: &str, e: String| format!("{what} {} failed ({e})", aside.display());
    remove_whole(&aside).map_err(|e| said("clearing", e.to_string()))?;
    copy_whole(from, &aside).map_err(|e| {
        format!(
            "copying {} to {} failed ({e})",
            from.display(),
            aside.display()
        )
    })?;
    same(from, &aside).map_err(|e| {
        format!(
            "the copy of {} at {} does not match it ({e})",
            from.display(),
            aside.display()
        )
    })?;
    remove_whole(to).map_err(|e| format!("could not remove {} ({e})", to.display()))?;
    std::fs::rename(&aside, to).map_err(|e| {
        format!(
            "could not put {} in place as {} ({e})",
            aside.display(),
            to.display()
        )
    })
}

/// What the loser of two different files of one name is kept as.
const FROM_SHARED: &str = "from-shared-folder";
const REPLACED: &str = "replaced-by-shared-folder";

/// A name beside `at` to keep a file under: `<name>.<mark>`, or with a
/// number when that is taken. `None` when `content` is already kept under
/// one of those names (this was done at an earlier start).
fn kept_name(at: &Path, mark: &str, content: Option<&Path>) -> Option<PathBuf> {
    let name = at.file_name()?.to_string_lossy().into_owned();
    for n in 1.. {
        let candidate = at.with_file_name(match n {
            1 => format!("{name}.{mark}"),
            n => format!("{name}.{mark}-{n}"),
        });
        if std::fs::symlink_metadata(&candidate).is_err() {
            return Some(candidate);
        }
        if content.is_some_and(|c| same(c, &candidate).is_ok() && same(&candidate, c).is_ok()) {
            return None;
        }
    }
    None
}

/// Merge `from` (a file or folder of a plugin's in a shared folder) into
/// `to` (the same in its own folder), copying only: `from` stays, for the
/// caller to remove once all is in. A file only `from` has is copied. Two
/// folders are merged file by file. Two files that are the same are left.
/// Two that differ are settled by `how`, and the one not in use is kept
/// beside the other (but in a cache), with a warning. Done twice, it comes
/// to the same.
fn merge(id: &str, from: &Path, to: &Path, how: How, n: &mut Merged) -> Result<(), String> {
    let look = |p: &Path| match std::fs::symlink_metadata(p) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not look at {} ({e})", p.display())),
    };
    let Some(theirs) = look(from)? else {
        return Ok(());
    };
    // Links and special files are not copied, as in a first move.
    if !(theirs.is_file() || theirs.is_dir()) {
        return Ok(());
    }
    let Some(ours) = look(to)? else {
        n.added += 1;
        return replace(from, to);
    };
    if theirs.is_dir() && ours.is_dir() {
        let entries = std::fs::read_dir(from)
            .map_err(|e| format!("could not list {} ({e})", from.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("could not list {} ({e})", from.display()))?;
            merge(id, &entry.path(), &to.join(entry.file_name()), how, n)?;
        }
        return Ok(());
    }
    if theirs.is_file() && ours.is_file() && same(from, to).is_ok() {
        n.same += 1;
        return Ok(());
    }
    // Different. Which was written last?
    let when = |m: &std::fs::Metadata, p: &Path| {
        m.modified()
            .map_err(|e| format!("when {} was last written cannot be read ({e})", p.display()))
    };
    let shared_newer = how != How::KeepOwn && when(&theirs, from)? > when(&ours, to)?;
    if how == How::Cache {
        if shared_newer {
            n.shared_won += 1;
            return replace(from, to);
        }
        n.own_won += 1;
        return Ok(());
    }
    if shared_newer {
        n.shared_won += 1;
        // The plugin's own copy steps aside, then the shared one comes in.
        // Stopped between the two, the next start finds nothing at `to` and
        // copies the shared one in.
        let Some(kept) = kept_name(to, REPLACED, None) else {
            return Err(format!("no free name to keep {} under", to.display()));
        };
        std::fs::rename(to, &kept).map_err(|e| {
            format!(
                "could not keep {} as {} ({e})",
                to.display(),
                kept.display()
            )
        })?;
        replace(from, to)?;
        tracing::warn!(
            plugin_id = %id,
            file = %to.display(),
            kept = %kept.display(),
            "{id} had two different copies of {}: its own, and one in the shared folder ({}) \
             that was written later. The later one is now in use, and its own earlier copy is \
             kept as {}; delete that once it is not wanted",
            to.display(),
            from.display(),
            kept.display()
        );
    } else {
        n.own_won += 1;
        if let Some(kept) = kept_name(to, FROM_SHARED, Some(from)) {
            replace(from, &kept)?;
            tracing::warn!(
                plugin_id = %id,
                file = %to.display(),
                kept = %kept.display(),
                "{id} had two different copies of {}: its own, and one in the shared folder \
                 ({}) that {}. Its own stays in use, and the shared one is kept as {}; delete \
                 that once it is not wanted",
                to.display(),
                from.display(),
                if how == How::KeepOwn {
                    "is a log from before it had its own folder"
                } else {
                    "was not written later"
                },
                kept.display()
            );
        }
    }
    Ok(())
}

/// Take what a plugin that is in its own folder still has in the shared
/// ones: its other files are merged into its folder, and with `refresh`
/// (the shared settings were written last) the settings replace its own.
/// Then the shared copies go. With `refresh` a marker is written; stopped
/// anywhere, the next start does it again from the top, which comes to the
/// same.
fn take_back(
    layout: &Layout,
    plan: &Plan,
    marker: &Path,
    at: &dyn Fn(&str, Step) -> Interrupt,
) -> Outcome {
    let id = plan.plugin_id.as_str();
    let held = |why: String| {
        Outcome::Unsettled(if plan.refresh {
            format!(
                "{why}. {id} goes on with the settings in its own folder, so what was changed \
                 while an older homeCore ran is not in use yet"
            )
        } else {
            why
        })
    };
    macro_rules! step {
        ($step:expr) => {
            match at(id, $step) {
                Interrupt::No => {}
                Interrupt::Stop => return Outcome::Stopped,
                Interrupt::Fail(why) => return held(why),
            }
        };
    }
    // Once the old files start to go, everything is in: an item whose
    // original is gone was done by an earlier start.
    let mut merged = Merged::default();
    for item in &plan.items {
        if let Err(e) = merge(id, &item.from, &item.to, item.how, &mut merged) {
            return held(e);
        }
        step!(Step::Copied);
    }
    if plan.refresh && plan.settings.from.is_file() {
        if let Err(e) = replace(&plan.settings.from, &plan.settings.to) {
            return held(e);
        }
    }
    step!(Step::Switched);
    for old in plan
        .items
        .iter()
        .map(|i| &i.from)
        .chain([&plan.settings.from])
        .chain(&plan.discard)
    {
        if let Err(e) = remove_whole(old) {
            return held(format!(
                "its files are in its own folder, but {} could not be removed ({e})",
                old.display()
            ));
        }
    }
    step!(Step::Cleared);
    if let Err(e) = std::fs::remove_file(marker) {
        if e.kind() != std::io::ErrorKind::NotFound {
            return held(format!(
                "its files are in its own folder, but the marker {} could not be removed ({e})",
                marker.display()
            ));
        }
    }
    let own = plugin_data_dir(&layout.plugins_dir, id);
    if plan.refresh {
        tracing::warn!(
            plugin_id = %id,
            added = merged.added,
            same = merged.same,
            conflicts = merged.conflicts(),
            "{id} had settings in {} written after those in its own folder: an older homeCore \
             ran on this house since it was moved, and it and its plugins write there. Those \
             settings are in use again, in its folder {}. Its other files there were merged \
             into its folder ({} added, {} the same, {} that differed: the one written last \
             is in use and the other kept beside it), and the shared copies are removed",
            layout.shared_config.display(),
            own.display(),
            merged.added,
            merged.same,
            merged.conflicts()
        );
        Outcome::TakenBack
    } else {
        tracing::info!(
            plugin_id = %id,
            added = merged.added,
            same = merged.same,
            conflicts = merged.conflicts(),
            "{id} keeps its settings in its own folder {}, written last. The older copy in {} \
             was a leftover and is removed. Its other files there were merged into its folder \
             first ({} added, {} the same, {} that differed: the one written last is in use \
             and the other kept beside it)",
            own.display(),
            layout.shared_config.display(),
            merged.added,
            merged.same,
            merged.conflicts()
        );
        Outcome::LeftoversRemoved
    }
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
    ensure_logs_dir(plan.settings.to.parent().and_then(Path::parent), id);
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

/// A plugin's logs folder is there before it runs: one that is contained
/// cannot make it. Said, not failed, when it cannot be made.
pub fn ensure_logs_dir(data_dir: Option<&Path>, id: &str) {
    let Some(logs) = data_dir.map(|d| d.join("logs")) else {
        return;
    };
    if let Err(e) = std::fs::create_dir_all(&logs) {
        tracing::warn!(
            plugin_id = %id,
            path = %logs.display(),
            error = %e,
            "Could not make {id}'s logs folder {} ({e}). It starts all the same, and writes \
             no log file until the folder is there",
            logs.display()
        );
    }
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
    // What was there before the move stays: only what it copied goes.
    for item in plan.items.iter().filter(|i| !i.merge) {
        remove_whole(&item.to)?;
    }
    if let Some(dir) = plan.settings.to.parent() {
        // A settings copy that never made it into place.
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().ends_with(".moving") {
                    remove_whole(&entry.path())?;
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
    who: &Who,
    others: &[Who],
    // Its caches, by name.
    skip: &[String],
    shared: &Path,
    own: &Path,
) -> Result<Plan, String> {
    let id = who.id.as_str();
    let data = plugin_data_dir(&layout.plugins_dir, id);
    let mut items = Vec::new();
    let mut discard = Vec::new();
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
            let logs = *dir == layout.shared_logs;
            if !logs && is_junk(&name, id) {
                discard.push(path);
                continue;
            }
            if !is_mine(&name) {
                continue;
            }
            // A log another plugin writes to as well (one declared by hand
            // that runs the same program) stays where both find it.
            if let Some(other) = others.iter().find(|o| logs && is_log_of(&name, o)) {
                tracing::info!(
                    plugin_id = %id,
                    path = %path.display(),
                    "Left the log {} where it is while moving {id} into its own folder: {} \
                     runs the same program and writes to it too. {id} starts a log of its own \
                     in {}",
                    path.display(),
                    other.id,
                    to.display()
                );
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
                to: to.join(&name),
                from: path,
                how: if logs {
                    How::KeepOwn
                } else if skip.contains(&name) {
                    How::Cache
                } else {
                    How::Newest
                },
                merge: false,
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
            how: How::Newest,
            merge: false,
        },
        items,
        discard,
        refresh: false,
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
        "config/plugins/containment.json",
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
                let summary =
                    migrate_all_with(&house.layout, &house.managed(), &[], &|id, step| {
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
            let summary = migrate_all_with(&house.layout, &house.managed(), &[], &|id, step| {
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

    /// Something is already where a file of the plugin's is to go (a backup
    /// made on the new layout was restored onto a house still on the old
    /// one). The move used to refuse, at every start, for good. Now the two
    /// are merged: the same file is one file, of two that differ the one
    /// written last is in use and the other is kept beside it, and files
    /// only one side has are all kept.
    #[test]
    fn files_already_in_the_plugin_s_folder_are_merged_with_the_move() {
        let house = old_house();
        let cfg = house.layout.shared_config.clone();
        let own = plugin_data_dir(&house.layout.plugins_dir, "plugin.wled");
        // The same in both places.
        put(
            own.join("config/.published-device-ids.plugin.wled.json"),
            "[\"plugin.wled\"]",
        );
        // A folder on both sides: one file the same, one only there, one
        // only here, one newer there, one newer here.
        put(own.join("config/backups/strip.json"), "wled");
        put(own.join("config/backups/only-own.json"), "own");
        put(cfg.join("backups/only-shared.json"), "shared");
        put(own.join("config/backups/shared-newer.json"), "own, older");
        put(cfg.join("backups/shared-newer.json"), "shared, newer");
        written_at(&own.join("config/backups/shared-newer.json"), -3600);
        put(own.join("config/backups/own-newer.json"), "own, newer");
        put(cfg.join("backups/own-newer.json"), "shared, older");
        written_at(&cfg.join("backups/own-newer.json"), -3600);
        // A log it already has there.
        put(own.join("logs/hc-wled.log"), "already here");

        let summary = migrate_all(&house.layout, &house.managed());
        assert!(summary.failed.is_empty(), "{summary:?}");
        assert_eq!(summary.moved.len(), HOUSE.len(), "{summary:?}");
        let read = |p: &str| fs::read_to_string(own.join(p)).unwrap();
        assert!(read("config/plugin.wled.toml").contains("pw-plugin.wled"));
        assert_eq!(
            read("config/.published-device-ids.plugin.wled.json"),
            "[\"plugin.wled\"]"
        );
        assert_eq!(read("config/backups/strip.json"), "wled");
        assert_eq!(read("config/backups/only-own.json"), "own");
        assert_eq!(read("config/backups/only-shared.json"), "shared");
        assert_eq!(read("config/backups/shared-newer.json"), "shared, newer");
        assert_eq!(
            read("config/backups/shared-newer.json.replaced-by-shared-folder"),
            "own, older"
        );
        assert_eq!(read("config/backups/own-newer.json"), "own, newer");
        assert_eq!(
            read("config/backups/own-newer.json.from-shared-folder"),
            "shared, older"
        );
        assert_eq!(read("logs/hc-wled.log"), "already here");
        assert_eq!(
            read("logs/hc-wled.log.from-shared-folder"),
            "log of plugin.wled"
        );
        // Nothing but those, and nothing left in the shared folders.
        let mut names: Vec<String> = fs::read_dir(own.join("config/backups"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "only-own.json",
                "only-shared.json",
                "own-newer.json",
                "own-newer.json.from-shared-folder",
                "shared-newer.json",
                "shared-newer.json.replaced-by-shared-folder",
                "strip.json",
            ]
        );
        assert!(!cfg.join("backups").exists());
        assert!(!cfg.join("plugin.wled.toml").exists());
        assert!(!needed(&house.layout, &house.managed()));
        assert!(own.join("logs").is_dir());
    }

    /// That merge stopped or failed at any step: what was in the plugin's
    /// folder before is never removed by undoing the move, and the next
    /// start ends with the same files, each kept copy once.
    #[test]
    fn a_merging_move_stopped_anywhere_ends_the_same() {
        for (stop_at, how) in [
            (Step::Marked, Interrupt::Stop),
            (Step::Copied, Interrupt::Stop),
            (Step::Copied, Interrupt::Fail("the disk is full".into())),
            (Step::Verified, Interrupt::Fail("the disk is full".into())),
            (Step::Switched, Interrupt::Stop),
            (Step::Cleared, Interrupt::Stop),
        ] {
            let house = old_house();
            let cfg = house.layout.shared_config.clone();
            let own = plugin_data_dir(&house.layout.plugins_dir, "plugin.wled");
            put(own.join("config/backups/only-own.json"), "own");
            put(own.join("config/backups/strip.json"), "own, newer");
            written_at(&cfg.join("backups/strip.json"), -3600);
            let first = migrate_all_with(&house.layout, &house.managed(), &[], &|id, step| {
                if id == "plugin.wled" && step == stop_at {
                    how.clone()
                } else {
                    Interrupt::No
                }
            });
            let what = format!("{stop_at:?} {how:?}");
            assert!(!first.moved.contains(&"plugin.wled".to_string()), "{what}");
            let read = |p: &str| fs::read_to_string(own.join(p)).unwrap();
            assert_eq!(read("config/backups/only-own.json"), "own", "{what}");
            assert_eq!(read("config/backups/strip.json"), "own, newer", "{what}");

            let next = migrate_all(&house.layout, &house.managed());
            assert!(next.failed.is_empty(), "{what}: {next:?}");
            assert!(next.moved.contains(&"plugin.wled".to_string()), "{what}");
            let mut names: Vec<String> = fs::read_dir(own.join("config/backups"))
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            assert_eq!(
                names,
                [
                    "only-own.json",
                    "strip.json",
                    "strip.json.from-shared-folder"
                ],
                "{what}"
            );
            assert_eq!(read("config/backups/strip.json"), "own, newer", "{what}");
            assert_eq!(
                read("config/backups/strip.json.from-shared-folder"),
                "wled",
                "{what}"
            );
            assert!(!cfg.join("backups").exists(), "{what}");
        }
    }

    /// After the switch a failure does not un-move the plugin: it lives in
    /// its folder, and the leftovers go at the next start.
    #[test]
    fn a_failure_after_the_switch_is_finished_at_the_next_start() {
        let house = old_house();
        let before = house.files();
        let summary = migrate_all_with(&house.layout, &house.managed(), &[], &|id, step| {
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

    /// Set when a file was last written, `secs` from now (before, if negative).
    fn written_at(path: &Path, secs: i64) {
        let now = std::time::SystemTime::now();
        let when = if secs >= 0 {
            now + std::time::Duration::from_secs(secs as u64)
        } else {
            now - std::time::Duration::from_secs(secs.unsigned_abs())
        };
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    /// A moved house on which an older homeCore then ran: it copied the
    /// weather plugin's settings back into the shared folder, someone
    /// changed them there, and the plugin wrote its device list, a file of
    /// its own and its log there.
    fn after_an_older_homecore(house: &House) -> PathBuf {
        let cfg = &house.layout.shared_config;
        put(cfg.join("plugin.weather.toml"), "changed under 0.3.24");
        written_at(&cfg.join("plugin.weather.toml"), 60);
        put(
            cfg.join(".published-device-ids.plugin.weather.json"),
            "[\"new device\"]",
        );
        put(cfg.join(".weather-places.json"), "[\"new place\"]");
        put(cfg.join(".plugin.weather.toml.lock"), "");
        put(
            house.layout.shared_logs.join("hc-weather.log"),
            "log under 0.3.24",
        );
        plugin_data_dir(&house.layout.plugins_dir, "plugin.weather")
    }

    fn taken_back(house: &House, own: &Path) {
        let read = |p: PathBuf| fs::read_to_string(p).unwrap();
        assert_eq!(
            read(own.join("config/plugin.weather.toml")),
            "changed under 0.3.24"
        );
        assert_eq!(
            read(own.join("config/.published-device-ids.plugin.weather.json")),
            "[\"new device\"]"
        );
        assert_eq!(
            read(own.join("config/.weather-places.json")),
            "[\"new place\"]"
        );
        // What only its folder had stays.
        assert_eq!(read(own.join("config/.weather-files/radar/1.png")), "r");
        // Both logs are kept.
        assert_eq!(
            read(own.join("logs/hc-weather.log")),
            "log of plugin.weather"
        );
        assert_eq!(
            read(own.join("logs/hc-weather.log.from-shared-folder")),
            "log under 0.3.24"
        );
        // Nothing of it is left in the shared folders.
        let now = house.files();
        let left: Vec<&String> = now
            .keys()
            .filter(|n| n.starts_with("config/") && n.contains("weather"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        assert!(!now
            .keys()
            .any(|n| n.ends_with(".moving") || n.ends_with(MARKER)));
        assert!(!needed(&house.layout, &house.managed()));
    }

    /// Settings in the shared folder written after those in the plugin's own
    /// folder (an older homeCore ran meanwhile) are taken in again with the
    /// plugin's other files there, and the shared copies go. It used to keep
    /// the stale file in its folder and leave the rest lying, unsaid.
    #[test]
    fn settings_changed_under_an_older_homecore_are_taken_in_again() {
        let house = old_house();
        migrate_all(&house.layout, &house.managed());
        let own = after_an_older_homecore(&house);
        assert!(needed(&house.layout, &house.managed()));
        let summary = migrate_all(&house.layout, &house.managed());
        assert_eq!(summary.taken_back, vec!["plugin.weather".to_string()]);
        assert!(summary.failed.is_empty() && summary.unsettled.is_empty());
        assert_eq!(summary.already_there.len(), HOUSE.len() - 1);
        taken_back(&house, &own);
        // Every other plugin is as it was.
        assert_eq!(
            fs::read_to_string(
                house
                    .home
                    .join("plugins/plugin.hue/data/config/plugin.hue.toml")
            )
            .unwrap(),
            "[homecore]\nplugin_id = \"plugin.hue\"\npassword = \"pw-plugin.hue\"\n"
        );
    }

    /// Stopped at any point of that, the next start ends the same way; one
    /// step failing leaves the plugin on its own settings and says so.
    #[test]
    fn taking_newer_files_in_survives_a_stop_at_any_step() {
        for stop_at in [Step::Marked, Step::Copied, Step::Switched, Step::Cleared] {
            let house = old_house();
            migrate_all(&house.layout, &house.managed());
            let own = after_an_older_homecore(&house);
            let stopped = migrate_all_with(&house.layout, &house.managed(), &[], &|id, step| {
                if id == "plugin.weather" && step == stop_at {
                    Interrupt::Stop
                } else {
                    Interrupt::No
                }
            });
            assert!(stopped.taken_back.is_empty(), "{stop_at:?}");
            assert!(needed(&house.layout, &house.managed()), "{stop_at:?}");
            let next = migrate_all(&house.layout, &house.managed());
            assert_eq!(
                next.taken_back,
                vec!["plugin.weather".to_string()],
                "{stop_at:?}"
            );
            taken_back(&house, &own);
        }
        let house = old_house();
        migrate_all(&house.layout, &house.managed());
        let own = after_an_older_homecore(&house);
        let failed = migrate_all_with(&house.layout, &house.managed(), &[], &|id, step| {
            if id == "plugin.weather" && step == Step::Copied {
                Interrupt::Fail("the disk is full".into())
            } else {
                Interrupt::No
            }
        });
        assert_eq!(failed.unsettled.len(), 1, "{failed:?}");
        assert!(failed.unsettled[0].1.contains("the disk is full"));
        let (id, notice) = &failed.notices()[0];
        assert_eq!(
            (id.as_str(), notice.code.as_str()),
            ("plugin.weather", NOT_MOVED)
        );
        assert!(notice.message.contains("runs from its own folder"));
        let next = migrate_all(&house.layout, &house.managed());
        assert_eq!(next.taken_back, vec!["plugin.weather".to_string()]);
        taken_back(&house, &own);
    }

    /// Settings in the shared folder that are older than the plugin's own
    /// are leftovers: removed, with the copies of files its folder has. A
    /// file only the shared folder has is moved in, not removed.
    #[test]
    fn older_leftovers_in_the_shared_folder_are_removed() {
        let house = old_house();
        migrate_all(&house.layout, &house.managed());
        let cfg = &house.layout.shared_config;
        let own = plugin_data_dir(&house.layout.plugins_dir, "plugin.weather");
        put(cfg.join("plugin.weather.toml"), "an old copy");
        written_at(&cfg.join("plugin.weather.toml"), -3600);
        put(
            cfg.join(".published-device-ids.plugin.weather.json"),
            "stale",
        );
        written_at(
            &cfg.join(".published-device-ids.plugin.weather.json"),
            -3600,
        );
        fs::remove_file(own.join("config/.weather-places.json")).unwrap();
        put(cfg.join(".weather-places.json"), "the only copy");
        assert!(needed(&house.layout, &house.managed()));

        let summary = migrate_all(&house.layout, &house.managed());
        assert_eq!(
            summary.leftovers_removed,
            vec!["plugin.weather".to_string()]
        );
        assert!(summary.taken_back.is_empty() && summary.unsettled.is_empty());
        let read = |p: PathBuf| fs::read_to_string(p).unwrap();
        assert!(read(own.join("config/plugin.weather.toml")).contains("pw-plugin.weather"));
        assert_eq!(
            read(own.join("config/.published-device-ids.plugin.weather.json")),
            "[\"plugin.weather\"]"
        );
        assert_eq!(
            read(own.join("config/.weather-places.json")),
            "the only copy"
        );
        // The stale copy is not in use, and not dropped either.
        assert_eq!(
            read(own.join("config/.published-device-ids.plugin.weather.json.from-shared-folder")),
            "stale"
        );
        for gone in [
            "plugin.weather.toml",
            ".published-device-ids.plugin.weather.json",
            ".weather-places.json",
        ] {
            assert!(!cfg.join(gone).exists(), "{gone}");
        }
        assert!(!needed(&house.layout, &house.managed()));
    }

    /// A file where the plugin's folder (or a part of it) goes is named as
    /// that, with what to do. It used to be reported as a marker that
    /// "cannot be read (Not a directory)".
    #[test]
    fn a_file_where_the_plugin_s_folder_goes_is_named_as_what_it_is() {
        for part in ["data", "data/config", "data/logs"] {
            let house = old_house();
            let before = house.files();
            let obstacle = house.home.join("plugins/plugin.weather").join(part);
            put(obstacle.clone(), "not a folder");
            let summary = migrate_all(&house.layout, &house.managed());
            assert_eq!(summary.moved.len(), HOUSE.len() - 1, "{part}: {summary:?}");
            let (id, why) = &summary.failed[0];
            assert_eq!(id, "plugin.weather");
            assert!(
                why.contains(&obstacle.display().to_string())
                    && why.contains("is a file, not a folder")
                    && why.contains("Move it somewhere else or delete it"),
                "{part}: {why}"
            );
            assert!(!why.contains("marker"), "{part}: {why}");
            // Nothing of it was touched, and with the file gone it moves.
            assert_eq!(fs::read_to_string(&obstacle).unwrap(), "not a folder");
            assert_eq!(
                house.files().get("config/plugins/plugin.weather.toml"),
                before.get("config/plugins/plugin.weather.toml")
            );
            fs::remove_file(&obstacle).unwrap();
            let next = migrate_all(&house.layout, &house.managed());
            assert_eq!(next.moved, vec!["plugin.weather".to_string()], "{part}");
        }
    }

    /// The backup before the move is made once for the move, not once for
    /// every start that still has a plugin to move.
    #[test]
    fn the_backup_before_the_move_is_made_once() {
        let house = old_house();
        let obstacle = house.home.join("plugins/plugin.weather/data");
        put(obstacle.clone(), "not a folder");
        let made = std::cell::RefCell::new(Vec::<PathBuf>::new());
        let make = |file: &Path| -> Result<u64, String> {
            made.borrow_mut().push(file.to_path_buf());
            Ok(1234)
        };
        let start = |n: u32| {
            migrate_at_start(
                &house.layout,
                &house.managed(),
                AtStart {
                    by_hand: &[],
                    backup_file: house.home.join(format!("backups/before-{n}.zip")),
                    make_backup: &make,
                    just_restored: false,
                },
            )
        };
        let note = house.layout.shared_config.join(BACKED_UP);

        // The first start: a backup, then the move, one plugin failing.
        let first = start(1);
        assert_eq!(first.failed.len(), 1, "{first:?}");
        assert_eq!(made.borrow().len(), 1);
        assert!(fs::read_to_string(&note)
            .unwrap()
            .ends_with("backups/before-1.zip"));
        // Starts that only try that plugin again make no other.
        for n in 2..4 {
            assert_eq!(start(n).failed.len(), 1);
            assert_eq!(made.borrow().len(), 1, "start {n} made another backup");
        }
        // The obstacle gone: moved, still no other backup, and the note goes.
        fs::remove_file(&obstacle).unwrap();
        let done = start(4);
        assert_eq!(done.moved, vec!["plugin.weather".to_string()]);
        assert_eq!(made.borrow().len(), 1);
        assert!(!note.exists());
        // Nothing to move: nothing made, nothing moved.
        assert_eq!(start(5), Summary::default());
        assert_eq!(made.borrow().len(), 1);
        // The note is no plugin's file and no plugin's settings.
        assert!(!is_beside(BACKED_UP, &Who::by_hand("plugin.x", ""), &[]));

        // A backup that fails is said and tried again at the next start;
        // the move goes ahead.
        let house = old_house();
        let tries = std::cell::Cell::new(0);
        let fail = |_: &Path| -> Result<u64, String> {
            tries.set(tries.get() + 1);
            Err("the disk is full".into())
        };
        let obstacle = house.home.join("plugins/plugin.hue/data");
        put(obstacle, "not a folder");
        for _ in 0..2 {
            let summary = migrate_at_start(
                &house.layout,
                &house.managed(),
                AtStart {
                    by_hand: &[],
                    backup_file: house.home.join("backups/before.zip"),
                    make_backup: &fail,
                    just_restored: false,
                },
            );
            assert_eq!(summary.failed.len(), 1);
        }
        assert_eq!(tries.get(), 2);
    }

    /// What the line before the backup says it is about to copy counts the
    /// plugins' files still in the shared folder, without their caches.
    #[test]
    fn the_size_said_before_the_backup_leaves_caches_out() {
        let house = old_house();
        let cfg = &house.layout.shared_config;
        let before = bytes_to_move(&house.layout, &house.managed(), &[]);
        assert!(before > 0);
        put(
            cfg.join(".weather-files/radar/big.png"),
            &"x".repeat(100_000),
        );
        put(cfg.join(".roku-files/icons/big.png"), &"x".repeat(100_000));
        assert_eq!(bytes_to_move(&house.layout, &house.managed(), &[]), before);
        put(cfg.join("backups/strip-2.json"), &"x".repeat(1000));
        put(cfg.join("reolink-files/snap/a.jpg"), &"x".repeat(500));
        assert_eq!(
            bytes_to_move(&house.layout, &house.managed(), &[]),
            before + 1500
        );
        migrate_all(&house.layout, &house.managed());
        assert_eq!(bytes_to_move(&house.layout, &house.managed(), &[]), 0);
        assert_eq!(human(1500), "1 kB");
        assert_eq!(human(400 << 20), "400.0 MB");
    }

    /// What a plugin's caches are: what its package named, or for one that
    /// named none, homeCore's list for the official plugins. A second copy
    /// has them under its own names.
    #[test]
    fn caches_come_from_the_package_or_the_built_in_list() {
        let who = |id: &str, package: &str| Who {
            id: id.into(),
            package: package.into(),
            program: None,
        };
        let weather = who("plugin.weather", "plugin.weather");
        assert_eq!(caches(&[], &weather), vec![".weather-files"]);
        assert_eq!(
            caches(&[], &who("plugin.roku", "plugin.roku")),
            vec![".roku-files"]
        );
        // The user's own, and what cannot be fetched again, are no caches.
        for kept in ["plugin.wled", "plugin.reolink", "plugin.shelly"] {
            assert!(caches(&[], &who(kept, kept)).is_empty(), "{kept}");
        }
        assert_eq!(
            caches(&["thumbs".into(), "tiles.db".into()], &weather),
            vec!["thumbs", "tiles.db"]
        );
        let copy = who("plugin.weather-2", "plugin.weather");
        assert!(caches(&[], &copy).contains(&".weather-files.weather-2".to_string()));
        assert!(caches(&["tiles.db".into()], &copy).contains(&"tiles.weather-2.db".to_string()));
    }

    /// A log that a plugin declared by hand writes to as well (it runs the
    /// same program) stays in the shared folder: the installed plugin used
    /// to take it into its own.
    #[test]
    fn a_log_shared_with_a_plugin_declared_by_hand_stays() {
        let house = old_house();
        let by_hand = [Who::by_hand("plugin.byhand", "/opt/builds/hc-weather")];
        let summary = migrate_all_with(&house.layout, &house.managed(), &by_hand, &|_, _| {
            Interrupt::No
        });
        assert_eq!(summary.moved.len(), HOUSE.len(), "{summary:?}");
        let own = plugin_data_dir(&house.layout.plugins_dir, "plugin.weather");
        for log in ["hc-weather.log", "hc-weather.2026-12-01.log.gz"] {
            assert!(
                house.layout.shared_logs.join(log).is_file(),
                "{log} was taken"
            );
            assert!(!own.join("logs").join(log).exists(), "{log}");
        }
        // Its settings and files moved all the same; so did every other
        // plugin's logs, and the hand-declared plugin's own stay.
        assert!(own.join("config/plugin.weather.toml").is_file());
        assert!(own.join("config/.weather-places.json").is_file());
        assert!(house
            .home
            .join("plugins/plugin.hue/data/logs/hc-hue.log")
            .is_file());
        assert!(house.layout.shared_logs.join("hc-byhand.log").is_file());
        assert!(house
            .layout
            .shared_config
            .join(".published-device-ids.plugin.byhand.json")
            .is_file());
        assert!(!needed(&house.layout, &house.managed()));
    }

    /// After a downgrade, a folder the plugin keeps (WLED's `backups`) is
    /// merged file by file, not replaced whole: writing one file under the
    /// older homeCore used to cost every older file in the plugin's folder.
    /// The same when only older leftovers are cleared. A cache folder gets
    /// the newer files and keeps no second copies.
    #[test]
    fn folders_are_merged_file_by_file_when_taken_back() {
        for shared_settings_newer in [true, false] {
            let house = old_house();
            migrate_all(&house.layout, &house.managed());
            let cfg = house.layout.shared_config.clone();
            for (id, folder) in [
                ("plugin.wled", "backups"),
                ("plugin.weather", ".weather-files"),
            ] {
                let own = plugin_data_dir(&house.layout.plugins_dir, id).join("config");
                put(own.join(folder).join("a.txt"), "a");
                put(own.join(folder).join("b.txt"), "b, own and older");
                written_at(&own.join(folder).join("b.txt"), -3600);
                put(own.join(folder).join("deep/d.txt"), "d");
                put(cfg.join(folder).join("b.txt"), "b, shared and newer");
                put(cfg.join(folder).join("c.txt"), "c");
                put(cfg.join(folder).join("deep/e.txt"), "e");
                put(cfg.join(format!("{id}.toml")), "written under 0.3.24");
                written_at(
                    &cfg.join(format!("{id}.toml")),
                    if shared_settings_newer { 60 } else { -3600 },
                );
            }
            let summary = migrate_all(&house.layout, &house.managed());
            assert!(summary.unsettled.is_empty(), "{summary:?}");
            let settled = if shared_settings_newer {
                &summary.taken_back
            } else {
                &summary.leftovers_removed
            };
            assert_eq!(settled.len(), 2, "{summary:?}");

            let list = |dir: PathBuf| {
                let mut names: Vec<String> = fs::read_dir(dir)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect();
                names.sort();
                names
            };
            let wled = plugin_data_dir(&house.layout.plugins_dir, "plugin.wled").join("config");
            assert_eq!(
                list(wled.join("backups")),
                [
                    "a.txt",
                    "b.txt",
                    "b.txt.replaced-by-shared-folder",
                    "c.txt",
                    "deep",
                    "strip.json"
                ]
            );
            let read = |p: PathBuf| fs::read_to_string(p).unwrap();
            assert_eq!(read(wled.join("backups/a.txt")), "a");
            assert_eq!(read(wled.join("backups/b.txt")), "b, shared and newer");
            assert_eq!(
                read(wled.join("backups/b.txt.replaced-by-shared-folder")),
                "b, own and older"
            );
            assert_eq!(read(wled.join("backups/strip.json")), "wled");
            assert_eq!(list(wled.join("backups/deep")), ["d.txt", "e.txt"]);
            assert_eq!(
                read(wled.join("plugin.wled.toml")) == "written under 0.3.24",
                shared_settings_newer
            );
            // A cache: every file, the newer of two, no second copy.
            let weather =
                plugin_data_dir(&house.layout.plugins_dir, "plugin.weather").join("config");
            assert_eq!(
                list(weather.join(".weather-files")),
                ["a.txt", "b.txt", "c.txt", "deep", "radar"]
            );
            assert_eq!(
                read(weather.join(".weather-files/b.txt")),
                "b, shared and newer"
            );
            assert!(!cfg.join("backups").exists() && !cfg.join(".weather-files").exists());
            assert!(!needed(&house.layout, &house.managed()));
        }
    }

    /// A backup is made before a start changes files in use, and worded for
    /// what it is about to do; none when only older leftovers are cleared,
    /// and none at the start that put a restored backup in place.
    #[test]
    fn a_backup_is_made_only_when_files_in_use_are_about_to_change() {
        let made = std::cell::Cell::new(0);
        let make = |_: &Path| -> Result<u64, String> {
            made.set(made.get() + 1);
            Ok(1)
        };
        let start = |house: &House, just_restored: bool| {
            migrate_at_start(
                &house.layout,
                &house.managed(),
                AtStart {
                    by_hand: &[],
                    backup_file: house.home.join("backups/before.zip"),
                    make_backup: &make,
                    just_restored,
                },
            )
        };
        let house = old_house();
        assert_eq!(
            pending(&house.layout, &house.managed()),
            Pending {
                moving: HOUSE.len(),
                ..Pending::default()
            }
        );
        // The start after a restore: moved, without a backup of the backup.
        let summary = start(&house, true);
        assert_eq!(summary.moved.len(), HOUSE.len());
        assert_eq!(made.get(), 0);

        // Older leftovers only: cleared, no backup.
        let cfg = house.layout.shared_config.clone();
        put(cfg.join("plugin.hue.toml"), "an old copy");
        written_at(&cfg.join("plugin.hue.toml"), -3600);
        assert_eq!(
            pending(&house.layout, &house.managed()),
            Pending {
                leftovers: 1,
                ..Pending::default()
            }
        );
        let summary = start(&house, false);
        assert_eq!(summary.leftovers_removed, vec!["plugin.hue".to_string()]);
        assert_eq!(made.get(), 0);
        assert!(!cfg.join(BACKED_UP).exists());

        // Newer settings from an older homeCore: files in use change, so a
        // backup first, once.
        after_an_older_homecore(&house);
        assert_eq!(
            pending(&house.layout, &house.managed()),
            Pending {
                taking_back: 1,
                ..Pending::default()
            }
        );
        let summary = start(&house, false);
        assert_eq!(summary.taken_back, vec!["plugin.weather".to_string()]);
        assert_eq!(made.get(), 1);
        assert!(!cfg.join(BACKED_UP).exists());
        // Nothing left: nothing made.
        assert_eq!(start(&house, false), Summary::default());
        assert_eq!(made.get(), 1);
    }
}
