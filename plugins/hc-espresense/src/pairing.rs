//! Whether every node holds every device config (an enrolled phone's key,
//! its name, its calibration), and what to do about a node that doesn't.
//!
//! A node takes the configs from the broker, retained, when it connects,
//! and each new one as it is sent. A node that misses one (seen with
//! ESPresense 5.0.1) never recognises that device: it hears it only as an
//! unknown Apple device until it reconnects. A node applies a config it gets
//! to the devices it already hears at once, so a config the node holds is a
//! config that works. Each node lists the configs it holds at
//! `GET /json/configs`; this compares that with the configs on the broker.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};
use serde_json::Value;

/// How often each online node is checked.
pub const EVERY_SECS: i64 = 300;
/// How long after it comes online, or a config is sent, a node is checked:
/// time to take the configs.
pub const SETTLE_SECS: i64 = 60;
/// How long after it is told to restart a node is checked again.
pub const AFTER_RESTART_SECS: i64 = 90;
/// A node is restarted for a missing config at most this often.
pub const RESTART_EVERY_MINS: i64 = 60;
/// Restarts for the same missing configs before it stops trying (and only
/// says so): a config a node can't hold would restart it every hour.
pub const MAX_RESTARTS: u32 = 3;

/// A config's 1 m signal in whole dBm, written as an integer or not.
fn calibration(config: &Value) -> Option<i64> {
    config
        .get("rssi@1m")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .map(|v| v.round() as i64)
}

/// The configs a node holds, from its `GET /json/configs`: id → its
/// calibration (`rssi@1m`), if it has one.
pub fn held(body: &Value) -> Result<BTreeMap<String, Option<i64>>, String> {
    let list = body
        .get("configs")
        .and_then(Value::as_array)
        .ok_or("The node's list of device configs has no configs")?;
    Ok(list
        .iter()
        .filter_map(|c| {
            let id = c.get("id")?.as_str()?;
            Some((id.to_string(), calibration(c)))
        })
        .collect())
}

/// The configs a node should hold and doesn't, or holds out of date (a
/// calibration it didn't take). `expected` is the configs on the broker.
pub fn missing(
    expected: &BTreeMap<String, Value>,
    held: &BTreeMap<String, Option<i64>>,
) -> BTreeSet<String> {
    expected
        .iter()
        .filter(|(id, config)| match held.get(*id) {
            None => true,
            Some(cal) => {
                let want = calibration(config);
                want.is_some() && want != *cal
            }
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// How far fixing a node has gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Stage {
    /// Nothing missing, or not checked yet.
    #[default]
    Fine,
    /// The missing configs were sent again.
    Resent,
    /// It was told to restart.
    Restarted,
    /// It was restarted and still misses them: reported.
    Reported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// All there: the node is fine (again).
    Fine,
    /// Send the missing configs again, for every node.
    Resend,
    /// Restart the node: it takes every config when it reconnects.
    Restart,
    /// Tell the person: resending and restarting didn't help.
    Report,
    /// Still missing, already reported: nothing more to do for now.
    Wait,
}

/// What to do about a node after checking it.
pub fn next(
    stage: Stage,
    missing: bool,
    restarted_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Step {
    if !missing {
        return Step::Fine;
    }
    let may_restart =
        restarted_at.is_none_or(|at| now - at >= Duration::minutes(RESTART_EVERY_MINS));
    match stage {
        Stage::Fine => Step::Resend,
        Stage::Resent if may_restart => Step::Restart,
        Stage::Resent | Stage::Restarted => Step::Report,
        // Reported a while ago: try again once a restart is allowed.
        Stage::Reported if may_restart => Step::Resend,
        Stage::Reported => Step::Wait,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_calibration_written_as_a_decimal_matches() {
        let expected: BTreeMap<String, Value> =
            [("irk:a".to_string(), json!({ "rssi@1m": -59.0 }))].into();
        let held = held(&json!({ "configs": [{ "id": "irk:a", "rssi@1m": -59 }] })).unwrap();
        assert!(missing(&expected, &held).is_empty());
    }
    use serde_json::json;

    fn expected() -> BTreeMap<String, Value> {
        [
            (
                "irk:aa".to_string(),
                json!({"id": "john_iphone", "name": "John iPhone", "rssi@1m": -60}),
            ),
            (
                "irk:bb".to_string(),
                json!({"id": "erin_iphone", "name": "Erin iPhone"}),
            ),
        ]
        .into()
    }

    #[test]
    fn a_nodes_list_is_read() {
        let body = json!({"room": "Office", "configs": [
            {"id": "irk:aa", "alias": "john_iphone", "name": "John iPhone", "rssi@1m": -60},
            {"id": "iBeacon:x", "alias": "node:office", "name": "Office"},
        ]});
        let h = held(&body).unwrap();
        assert_eq!(h.get("irk:aa"), Some(&Some(-60)));
        assert_eq!(h.get("iBeacon:x"), Some(&None));
        assert!(held(&json!({"room": "Office"})).is_err());
    }

    #[test]
    fn a_config_the_node_lacks_or_holds_out_of_date_is_missing() {
        let mut h: BTreeMap<String, Option<i64>> = [
            ("irk:aa".to_string(), Some(-60)),
            ("irk:bb".to_string(), None),
        ]
        .into();
        assert!(missing(&expected(), &h).is_empty());
        // An extra config on the node is no matter.
        h.insert("irk:cc".into(), None);
        assert!(missing(&expected(), &h).is_empty());
        // A calibration it didn't take.
        h.insert("irk:aa".into(), Some(-65));
        assert_eq!(missing(&expected(), &h), ["irk:aa".to_string()].into());
        // A device it never heard of.
        h.remove("irk:bb");
        assert_eq!(missing(&expected(), &h).len(), 2);
        // A calibration the node has but the broker's config doesn't name.
        let h2: BTreeMap<String, Option<i64>> = [
            ("irk:aa".to_string(), Some(-60)),
            ("irk:bb".to_string(), Some(-50)),
        ]
        .into();
        assert!(missing(&expected(), &h2).is_empty());
    }

    #[test]
    fn resend_then_restart_then_report() {
        let now = Utc::now();
        assert_eq!(next(Stage::Fine, false, None, now), Step::Fine);
        assert_eq!(next(Stage::Resent, false, None, now), Step::Fine);
        assert_eq!(next(Stage::Fine, true, None, now), Step::Resend);
        assert_eq!(next(Stage::Resent, true, None, now), Step::Restart);
        assert_eq!(next(Stage::Restarted, true, Some(now), now), Step::Report);
        assert_eq!(next(Stage::Reported, true, Some(now), now), Step::Wait);
        // Restarted recently for something else: no second restart yet.
        assert_eq!(
            next(Stage::Resent, true, Some(now - Duration::minutes(10)), now),
            Step::Report
        );
        // An hour on, it is tried again.
        assert_eq!(
            next(
                Stage::Reported,
                true,
                Some(now - Duration::minutes(61)),
                now
            ),
            Step::Resend
        );
    }
}
