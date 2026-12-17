//! A lock's codes and history.
//!
//! **Codes are write-only.** A code goes from the screen to the lock through
//! the `set_user_code` action and nowhere else: it is not published, not
//! logged, not kept, not returned, and an error about it never quotes it.
//! zwave-js reports every slot's code in the clear; those values are dropped
//! as frames are parsed ([`crate::types::NodeState::parse`]), so this plugin
//! never even holds them.
//!
//! **Who a code is for is kept here**, by slot, in a small file beside the
//! plugin's config (`.zwave-code-names.json`) — names, never codes. The lock
//! knows only numbers; the Codes tab, the history and the automation step
//! say "code 2 · Cleaner".
//!
//! **History** comes from what the lock reports when it is used. Notification
//! CC v2+ locks send Access Control *events* — "Keypad unlock operation" with
//! the user's slot — and older ones a v1 alarm (`alarmType` + `alarmLevel`),
//! decoded here for the common Kwikset/Yale/Schlage numbering. Each becomes
//! `last_lock_action`, `last_lock_method`, `last_lock_slot` and
//! `last_lock_event` (all four, with when) on the lock, so an automation can
//! start on "unlocked with code 2" and the History tab reads the lock's own
//! device history.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// What happened at the lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockEvent {
    /// `locked`, `unlocked`, `jammed`, `wrong_code`, `code_added`,
    /// `code_removed`, `codes_cleared`, `code_rejected`, `keypad_disabled`.
    pub action: &'static str,
    /// `keypad`, `manual`, `rf` (homeCore, or another controller), `auto`.
    pub method: Option<&'static str>,
    /// The user code slot, where the lock said which.
    pub slot: Option<u32>,
}

impl LockEvent {
    const fn new(action: &'static str, method: Option<&'static str>) -> Self {
        Self {
            action,
            method,
            slot: None,
        }
    }

    fn with_slot(mut self, slot: Option<u32>) -> Self {
        self.slot = slot.filter(|s| *s > 0);
        self
    }

    /// The partial state that says it, stamped `at`.
    pub fn patch(&self, at: &str) -> Value {
        json!({
            "last_lock_action": self.action,
            "last_lock_method": self.method,
            "last_lock_slot": self.slot,
            "last_lock_event": {
                "action": self.action,
                "method": self.method,
                "slot": self.slot,
                "at": at,
            },
        })
    }
}

/// Every `last_lock_action`, for the schema.
pub const ACTIONS: &[(&str, &str)] = &[
    ("locked", "Locked"),
    ("unlocked", "Unlocked"),
    ("jammed", "Jammed"),
    ("wrong_code", "Wrong code entered"),
    ("code_added", "Code added"),
    ("code_removed", "Code removed"),
    ("codes_cleared", "Every code removed"),
    ("code_rejected", "Code refused (a duplicate)"),
    ("keypad_disabled", "Keypad switched off for a while"),
];

/// Every `last_lock_method`, for the schema.
pub const METHODS: &[(&str, &str)] = &[
    ("keypad", "At the keypad"),
    ("manual", "By hand"),
    ("rf", "From homeCore or another controller"),
    ("auto", "By itself"),
];

fn slot_param(args: &Value) -> Option<u32> {
    let p = args.get("parameters")?;
    p.get("userId")
        .or_else(|| p.get("userID"))
        .and_then(Value::as_u64)
        .or_else(|| p.as_u64())
        .map(|n| n as u32)
}

/// A Notification CC event (the zwave-js-server `notification` event's
/// `args`, CC 113) as a lock event, where it is one.
///
/// Access Control (type 6) events, by number: 1/2 manual lock/unlock, 3/4 RF,
/// 5/6 keypad (with the slot), 7/8/10 "not fully locked", 9 auto-lock, 11
/// jammed, 12 all codes deleted, 13 one deleted, 14 one added, 15 a duplicate
/// refused, 16 keypad disabled, 19 too many wrong codes, 20 RF with an invalid
/// code. Home Security (type 7) event 4 is "Tampering, invalid code".
pub fn from_notification(args: &Value) -> Option<LockEvent> {
    let kind = args.get("type").and_then(Value::as_u64)?;
    let event = args.get("event").and_then(Value::as_u64)?;
    let slot = slot_param(args);
    let e = match (kind, event) {
        (6, 1) => LockEvent::new("locked", Some("manual")),
        (6, 2) => LockEvent::new("unlocked", Some("manual")),
        (6, 3) => LockEvent::new("locked", Some("rf")),
        (6, 4) => LockEvent::new("unlocked", Some("rf")),
        (6, 5) => LockEvent::new("locked", Some("keypad")).with_slot(slot),
        (6, 6) => LockEvent::new("unlocked", Some("keypad")).with_slot(slot),
        (6, 7) => LockEvent::new("jammed", Some("manual")),
        (6, 8) => LockEvent::new("jammed", Some("rf")),
        (6, 9) => LockEvent::new("locked", Some("auto")),
        (6, 10) => LockEvent::new("jammed", Some("auto")),
        (6, 11) => LockEvent::new("jammed", None),
        (6, 12) => LockEvent::new("codes_cleared", None),
        (6, 13) => LockEvent::new("code_removed", None).with_slot(slot),
        (6, 14) => LockEvent::new("code_added", None).with_slot(slot),
        (6, 15) => LockEvent::new("code_rejected", None).with_slot(slot),
        (6, 16) => LockEvent::new("keypad_disabled", Some("keypad")),
        (6, 19) => LockEvent::new("wrong_code", Some("keypad")),
        (6, 20) => LockEvent::new("wrong_code", Some("rf")),
        (7, 4) => LockEvent::new("wrong_code", Some("keypad")),
        _ => return None,
    };
    Some(e)
}

/// A Notification v1 alarm (`alarmType`, `alarmLevel`) as a lock event.
///
/// v1 alarms are each manufacturer's own numbering; this is the set shared by
/// Kwikset, Yale and Schlage locks (and what Home Assistant decodes for them):
/// 9 jammed; 16/19 keypad unlock (level = slot); 18 keypad lock (level = slot,
/// 0 for the lock button); 21/22 manual lock/unlock; 24/25 RF lock/unlock; 26
/// auto-lock failed; 27 auto-locked; 32 all codes deleted; 33 one deleted
/// (level = slot); 112 one added (level = slot); 113 a duplicate; 161 too
/// many wrong codes. Anything else is left alone — not guessed at.
pub fn from_v1_alarm(alarm_type: u64, level: u64) -> Option<LockEvent> {
    let slot = u32::try_from(level).ok();
    let e = match alarm_type {
        9 => LockEvent::new("jammed", None),
        16 | 19 => LockEvent::new("unlocked", Some("keypad")).with_slot(slot),
        18 => LockEvent::new("locked", Some("keypad")).with_slot(slot),
        21 => LockEvent::new("locked", Some("manual")),
        22 => LockEvent::new("unlocked", Some("manual")),
        24 => LockEvent::new("locked", Some("rf")),
        25 => LockEvent::new("unlocked", Some("rf")),
        26 => LockEvent::new("jammed", Some("auto")),
        27 => LockEvent::new("locked", Some("auto")),
        32 => LockEvent::new("codes_cleared", None),
        33 => LockEvent::new("code_removed", None).with_slot(slot),
        112 => LockEvent::new("code_added", None).with_slot(slot),
        113 => LockEvent::new("code_rejected", None).with_slot(slot),
        161 => LockEvent::new("wrong_code", Some("keypad")),
        _ => return None,
    };
    Some(e)
}

/// A slot's state, from User Code `userIdStatus`: 0 available, 1 enabled,
/// 2 disabled, 3 messaging, 4 passage mode.
pub fn slot_status(user_id_status: Option<u64>) -> &'static str {
    match user_id_status {
        Some(0) => "available",
        Some(1 | 3 | 4) => "in_use",
        Some(2) => "disabled",
        _ => "unknown",
    }
}

/// Whether a code is one a lock takes: 4 to 10 digits.
pub fn valid_code(code: &str) -> bool {
    (4..=10).contains(&code.len()) && code.chars().all(|c| c.is_ascii_digit())
}

// ---------------------------------------------------------------------------
// Who each code is for
// ---------------------------------------------------------------------------

type Names = BTreeMap<u32, BTreeMap<u32, String>>;

/// Names by node and slot, kept on disk. Never codes.
///
/// Read once at startup (off the runtime: see `main`) and written on a
/// blocking thread each time a name changes, never on the runtime's own.
/// A file that can't be read is set aside, not overwritten, and said
/// ([`CodeNames::problem`]); a write that fails is said to whoever changed
/// the name.
pub struct CodeNames {
    path: Option<PathBuf>,
    names: Arc<Mutex<Names>>,
    /// One write at a time, each of the names as they are when it runs.
    writing: Arc<Mutex<()>>,
    /// Why the file could not be read at startup, if it could not.
    problem: Option<String>,
}

impl CodeNames {
    /// Load from `path` (missing is empty). Blocking: call it off the
    /// runtime.
    pub fn load(path: PathBuf) -> Self {
        let (names, problem) = match std::fs::read_to_string(&path) {
            Ok(text) => {
                match serde_json::from_str::<BTreeMap<String, BTreeMap<String, String>>>(&text) {
                    Ok(m) => (parse_names(m), None),
                    Err(e) => {
                        // Set aside, so the next save does not overwrite the
                        // names it still holds.
                        let aside = path.with_extension("json.unreadable");
                        let moved = std::fs::rename(&path, &aside);
                        let why = match moved {
                            Ok(()) => format!(
                            "{} could not be read ({e}); it was moved to {} and the code names \
                             start empty",
                            path.display(),
                            aside.display()
                        ),
                            Err(m) => format!(
                            "{} could not be read ({e}), nor moved aside ({m}); the code names \
                             start empty",
                            path.display()
                        ),
                        };
                        tracing::error!(
                            problem = %why,
                            "Could not load the lock code names (who each lock code is for): {why}. \
                             A notice asks for them to be named again on the Codes tab; the codes \
                             on the locks are unaffected"
                        );
                        (Names::new(), Some(why))
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Names::new(), None),
            Err(e) => {
                let why = format!(
                    "{} could not be read ({e}); the code names start empty",
                    path.display()
                );
                tracing::error!(
                    problem = %why,
                    "Could not load the lock code names (who each lock code is for): {why}. \
                     A notice asks for them to be named again on the Codes tab; the codes on \
                     the locks are unaffected"
                );
                (Names::new(), Some(why))
            }
        };
        Self {
            path: Some(path),
            names: Arc::new(Mutex::new(names)),
            writing: Arc::new(Mutex::new(())),
            problem,
        }
    }

    /// Why the names could not be read at startup, if they could not.
    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    /// Where the file for a config at `config_path` lives: one per copy of
    /// the plugin, since node numbers repeat on every network.
    pub fn path_for(config_path: &str, plugin_id: &str) -> PathBuf {
        let path = Path::new(config_path)
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(".zwave-code-names.json");
        plugin_sdk_rs::instance_file(&path, plugin_id, crate::config::PACKAGE)
    }

    pub fn of(&self, node: u32) -> BTreeMap<u32, String> {
        self.names
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&node)
            .cloned()
            .unwrap_or_default()
    }

    /// Name a slot (or clear its name), and keep it. `Err` with why if it
    /// could not be kept; the name holds until the plugin restarts.
    pub async fn set(&self, node: u32, slot: u32, name: Option<&str>) -> Result<(), String> {
        {
            let mut all = self.names.lock().unwrap_or_else(|e| e.into_inner());
            let slots = all.entry(node).or_default();
            match name.map(str::trim).filter(|n| !n.is_empty()) {
                Some(n) => {
                    slots.insert(slot, n.chars().take(60).collect());
                }
                None => {
                    slots.remove(&slot);
                }
            }
            if slots.is_empty() {
                all.remove(&node);
            }
        }
        self.save().await
    }

    /// Forget a node's names, and keep that.
    pub async fn forget_node(&self, node: u32) -> Result<(), String> {
        let removed = self
            .names
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&node)
            .is_some();
        if removed {
            self.save().await
        } else {
            Ok(())
        }
    }

    /// Write the names as they are now, on a blocking thread.
    async fn save(&self) -> Result<(), String> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        let shown = path.display().to_string();
        let (names, writing) = (self.names.clone(), self.writing.clone());
        let r = tokio::task::spawn_blocking(move || {
            let _one_at_a_time = writing.lock().unwrap_or_else(|e| e.into_inner());
            // The names as they are when this write runs: of two quick
            // changes, the last write has both.
            let doc: BTreeMap<String, BTreeMap<String, String>> = names
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|(n, slots)| {
                    (
                        n.to_string(),
                        slots
                            .iter()
                            .map(|(s, name)| (s.to_string(), name.clone()))
                            .collect(),
                    )
                })
                .collect();
            let text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
            std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r);
        if let Err(e) = &r {
            tracing::warn!(
                error = %e,
                path = %shown,
                "Could not save the lock code names to {}: {e}. The change is kept in memory but lost on restart; the change is reported failed to whoever made it",
                shown
            );
        }
        r.map_err(|e| format!("the code names could not be kept ({e})"))
    }
}

fn parse_names(m: BTreeMap<String, BTreeMap<String, String>>) -> Names {
    m.into_iter()
        .filter_map(|(node, slots)| {
            let node: u32 = node.parse().ok()?;
            let slots = slots
                .into_iter()
                .filter_map(|(slot, name)| Some((slot.parse().ok()?, name)))
                .collect();
            Some((node, slots))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keypad_unlock_says_which_code() {
        let e = from_notification(&json!({
            "type": 6, "event": 6, "label": "Access Control",
            "eventLabel": "Keypad unlock operation", "parameters": { "userId": 2 }
        }))
        .unwrap();
        assert_eq!(
            e,
            LockEvent {
                action: "unlocked",
                method: Some("keypad"),
                slot: Some(2)
            }
        );
        let p = e.patch("2026-10-20T14:14:00Z");
        assert_eq!(p["last_lock_action"], "unlocked");
        assert_eq!(p["last_lock_method"], "keypad");
        assert_eq!(p["last_lock_slot"], 2);
        assert_eq!(p["last_lock_event"]["at"], "2026-10-20T14:14:00Z");
    }

    #[test]
    fn access_control_events() {
        let ev = |t, e| {
            from_notification(&json!({ "type": t, "event": e })).map(|x| (x.action, x.method))
        };
        assert_eq!(ev(6, 1), Some(("locked", Some("manual"))));
        assert_eq!(ev(6, 2), Some(("unlocked", Some("manual"))));
        assert_eq!(ev(6, 3), Some(("locked", Some("rf"))));
        assert_eq!(ev(6, 9), Some(("locked", Some("auto"))));
        assert_eq!(ev(6, 11), Some(("jammed", None)));
        assert_eq!(ev(7, 4), Some(("wrong_code", Some("keypad"))));
        // A door opening is a state, not a lock event.
        assert_eq!(ev(6, 22), None);
        assert_eq!(ev(7, 8), None);
        assert!(from_notification(&json!({ "event": 6 })).is_none());
    }

    #[test]
    fn v1_alarms_for_older_locks() {
        let a = |t, l| from_v1_alarm(t, l);
        assert_eq!(
            a(19, 3),
            Some(LockEvent {
                action: "unlocked",
                method: Some("keypad"),
                slot: Some(3)
            })
        );
        assert_eq!(a(21, 1).unwrap().action, "locked");
        assert_eq!(a(21, 1).unwrap().method, Some("manual"));
        assert_eq!(a(22, 1).unwrap().action, "unlocked");
        assert_eq!(a(24, 0).unwrap().method, Some("rf"));
        assert_eq!(a(27, 1).unwrap().method, Some("auto"));
        assert_eq!(a(9, 0).unwrap().action, "jammed");
        assert_eq!(a(161, 0).unwrap().action, "wrong_code");
        // The lock button: no slot.
        assert_eq!(a(18, 0).unwrap().slot, None);
        // Battery warnings and unknown numbers are not lock events.
        assert_eq!(a(167, 0), None);
        assert_eq!(a(200, 1), None);
    }

    #[test]
    fn slot_states() {
        assert_eq!(slot_status(Some(0)), "available");
        assert_eq!(slot_status(Some(1)), "in_use");
        assert_eq!(slot_status(Some(2)), "disabled");
        assert_eq!(slot_status(None), "unknown");
    }

    #[test]
    fn codes_are_digits_four_to_ten() {
        assert!(valid_code("1234"));
        assert!(valid_code("1234567890"));
        assert!(!valid_code("123"));
        assert!(!valid_code("12345678901"));
        assert!(!valid_code("12a4"));
        assert!(!valid_code(""));
    }

    fn temp_dir(what: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hc-zwave-{what}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn names_are_kept_by_slot_and_never_a_code() {
        let dir = temp_dir("names");
        let path = dir.join(".zwave-code-names.json");
        let n = CodeNames::load(path.clone());
        assert!(n.problem().is_none(), "a missing file is no problem");
        n.set(5, 2, Some("Cleaner")).await.unwrap();
        n.set(5, 1, Some("Family")).await.unwrap();
        n.set(5, 3, Some("  ")).await.unwrap();
        assert_eq!(n.of(5).len(), 2);
        let again = CodeNames::load(path.clone());
        assert_eq!(again.of(5).get(&2).map(String::as_str), Some("Cleaner"));
        again.set(5, 2, None).await.unwrap();
        assert_eq!(CodeNames::load(path.clone()).of(5).len(), 1);
        again.forget_node(5).await.unwrap();
        assert!(CodeNames::load(path).of(5).is_empty());
        // Cleanup of the test's own directory; a leftover is harmless.
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A names file that doesn't parse was read as empty and then
    /// overwritten by the next save — every name gone, with no word. It is
    /// set aside and said.
    #[tokio::test]
    async fn an_unreadable_names_file_is_set_aside_and_said() {
        let dir = temp_dir("names-bad");
        let path = dir.join(".zwave-code-names.json");
        std::fs::write(&path, "{ not json").unwrap();
        let n = CodeNames::load(path.clone());
        assert!(n.problem().is_some_and(|p| p.contains("moved")));
        assert_eq!(
            std::fs::read_to_string(path.with_extension("json.unreadable")).unwrap(),
            "{ not json"
        );
        n.set(5, 1, Some("Family")).await.unwrap();
        assert_eq!(CodeNames::load(path).of(5).len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A name that can't be written says so, instead of looking kept.
    #[tokio::test]
    async fn a_name_that_cannot_be_kept_says_so() {
        let dir = temp_dir("names-ro");
        // The file's place is a directory: the rename into it fails.
        let path = dir.join(".zwave-code-names.json");
        std::fs::create_dir_all(path.join("x")).unwrap();
        let n = CodeNames {
            path: Some(path),
            names: Arc::default(),
            writing: Arc::default(),
            problem: None,
        };
        let e = n.set(5, 1, Some("Family")).await.unwrap_err();
        assert!(e.contains("could not be kept"), "{e}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
