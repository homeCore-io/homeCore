//! Names the household gives a keypad's buttons.
//!
//! The engraving is the installer's: kept in the plugin's settings
//! (`button_names` on a device row) and filled in by DbXML discovery. A
//! household often calls a button something else, "Movie" where the keypad
//! says "Scene 3", and should not need the settings page to say so.
//! `set_button_name` keeps the name in the plugin's learned state, which
//! homeCore stores and hands back on every start. One key per button, so
//! naming one button never overwrites another.

use std::collections::{BTreeMap, HashMap};

use serde_json::{json, Map, Value};

/// Button number → the household's name for it.
pub type Labels = BTreeMap<u32, String>;

const PREFIX: &str = "button_name:";

/// Longest name kept. A keypad button is a few words at most; this keeps a
/// pasted paragraph out of every picker.
pub const MAX_LEN: usize = 64;

/// The learned-state key for one button, by the device's local id (its
/// integration ID): `button_name:12:3`. The local id rather than the device
/// id, because the learned state is this instance's own already.
pub fn key(local_id: &str, button: u32) -> String {
    format!("{PREFIX}{local_id}:{button}")
}

/// Every device's names, by local id, from the learned-state document.
pub fn from_doc(doc: &Value) -> HashMap<String, Labels> {
    let mut out: HashMap<String, Labels> = HashMap::new();
    let Some(obj) = doc.as_object() else {
        return out;
    };
    for (k, v) in obj {
        let Some(rest) = k.strip_prefix(PREFIX) else {
            continue;
        };
        let Some((local_id, button)) = rest.rsplit_once(':') else {
            continue;
        };
        let (Ok(button), Some(name)) = (button.parse::<u32>(), v.as_str().and_then(clean)) else {
            continue;
        };
        out.entry(local_id.to_string())
            .or_default()
            .insert(button, name);
    }
    out
}

/// The learned-state change that names one button, or clears its name
/// (`None`) so it reads as its engraving again.
pub fn delta(local_id: &str, button: u32, name: Option<&str>) -> Value {
    let mut m = Map::new();
    m.insert(
        key(local_id, button),
        name.map_or(Value::Null, |n| json!(n)),
    );
    Value::Object(m)
}

/// TRANSITION(plugin-identity): names kept under a device's old id
/// (`button_name:lutron_12:3`, from before ids carried their instance) moved
/// to its local id (`button_name:12:3`): the learned-state change that does
/// it, `None` when there is nothing to move. A name already kept under the
/// new key wins over the old one. Any device's, configured now or not, so a
/// keypad left out of the settings for a while keeps its names. Goes with the
/// transition layer.
pub fn migrate_old_keys(doc: &Value) -> Option<Value> {
    let obj = doc.as_object()?;
    let mut change = Map::new();
    for (k, v) in obj {
        let Some((old_id, button)) = k.strip_prefix(PREFIX).and_then(|r| r.rsplit_once(':')) else {
            continue;
        };
        // Exactly the old formula, `lutron_{integration_id}`.
        let Some(integration_id) = old_id
            .strip_prefix("lutron_")
            .and_then(|n| n.parse::<u32>().ok())
            .filter(|n| format!("lutron_{n}") == old_id)
        else {
            continue;
        };
        let new = format!("{PREFIX}{integration_id}:{button}");
        if !obj.contains_key(&new) {
            change.insert(new, v.clone());
        }
        change.insert(k.clone(), Value::Null);
    }
    (!change.is_empty()).then_some(Value::Object(change))
}

/// TRANSITION(plugin-identity): `doc` with a learned-state change merged as
/// core merges it (shallow, `null` deletes), so the moved names are used at
/// once rather than after core sends the document back.
pub fn merged(doc: &Value, change: &Value) -> Value {
    let mut out = doc.as_object().cloned().unwrap_or_default();
    for (k, v) in change.as_object().into_iter().flatten() {
        if v.is_null() {
            out.remove(k);
        } else {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

/// A name as kept: trimmed and capped, `None` when nothing is left.
pub fn clean(name: &str) -> Option<String> {
    let t = name.trim();
    if t.is_empty() {
        return None;
    }
    Some(
        t.chars()
            .take(MAX_LEN)
            .collect::<String>()
            .trim_end()
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_each_devices_names_and_ignores_the_rest() {
        let doc = json!({
            "button_name:12:1": "Movie",
            "button_name:12:2": "  Dinner ",
            "button_name:40:3": "Porch",
            "button_name:12:x": "bad number",
            "button_name:12:4": "   ",
            "button_name:12:5": 7,
            "something_else": "kept by someone else",
        });
        let all = from_doc(&doc);
        assert_eq!(all.len(), 2);
        let k = &all["12"];
        assert_eq!(k.len(), 2);
        assert_eq!(k[&1], "Movie");
        assert_eq!(k[&2], "Dinner");
        assert_eq!(all["40"][&3], "Porch");
    }

    #[test]
    fn a_delta_sets_or_clears_one_button() {
        assert_eq!(
            delta("12", 3, Some("Movie")),
            json!({ "button_name:12:3": "Movie" })
        );
        assert_eq!(delta("12", 3, None), json!({ "button_name:12:3": null }));
    }

    /// TRANSITION(plugin-identity): names kept under the old ids move to the
    /// local ids, once; a name already under the new key is not overwritten,
    /// and nothing that isn't an old device id is touched.
    #[test]
    fn names_under_old_ids_move_to_local_ids() {
        let doc = json!({
            "button_name:lutron_72:3": "Movie",
            "button_name:lutron_72:4": "Dinner",
            "button_name:lutron_73:1": "Old name",
            "button_name:73:1": "Newer name",
            "button_name:lutron_tc_1_3:1": "not a device id",
            "button_name:lutron_072:1": "not the formula",
            "button_name:40:3": "Porch",
            "something_else": "kept by someone else",
        });
        let change = migrate_old_keys(&doc).expect("old keys to move");
        assert_eq!(
            change,
            json!({
                "button_name:72:3": "Movie",
                "button_name:72:4": "Dinner",
                "button_name:lutron_72:3": null,
                "button_name:lutron_72:4": null,
                "button_name:lutron_73:1": null,
            })
        );
        let after = merged(&doc, &change);
        let all = from_doc(&after);
        assert_eq!(all["72"][&3], "Movie");
        assert_eq!(all["72"][&4], "Dinner");
        assert_eq!(all["73"][&1], "Newer name", "the newer name wins");
        assert_eq!(all["40"][&3], "Porch");
        assert_eq!(after["something_else"], "kept by someone else");
        assert!(after.get("button_name:lutron_72:3").is_none());
        // Done once: nothing left to move.
        let left = migrate_old_keys(&after);
        assert_eq!(left, None);
    }

    #[test]
    fn names_are_trimmed_and_capped() {
        assert_eq!(clean("  Movie  ").as_deref(), Some("Movie"));
        assert_eq!(clean(""), None);
        assert_eq!(clean(" \t "), None);
        let long = "x".repeat(MAX_LEN + 10);
        assert_eq!(clean(&long).unwrap().chars().count(), MAX_LEN);
    }

    #[test]
    fn an_empty_or_odd_document_names_nothing() {
        assert!(from_doc(&json!(null)).is_empty());
        assert!(from_doc(&json!([])).is_empty());
        assert!(from_doc(&json!({})).is_empty());
    }
}
