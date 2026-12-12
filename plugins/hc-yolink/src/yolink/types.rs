use serde::{Deserialize, Serialize};
use serde_json::Value;

// ---------------------------------------------------------------------------
// BDDP — Basic Downlink Data Packet (client → YoLink)
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct Bddp<'a> {
    /// Current Unix timestamp in milliseconds
    pub time: u64,
    /// JSON-RPC method name, e.g. "Outlet.setState"
    pub method: &'a str,
    /// Caller-supplied message ID for correlation (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msgid: Option<String>,
    /// Target device ID (required for device-specific methods)
    #[serde(rename = "targetDevice", skip_serializing_if = "Option::is_none")]
    pub target_device: Option<&'a str>,
    /// Per-device auth token obtained from the device list
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<&'a str>,
    /// Method-specific parameters
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

// ---------------------------------------------------------------------------
// BUDP — Basic Uplink Data Packet (YoLink → client)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct Budp {
    /// "000000" = success; any other value is an error
    pub code: String,
    /// Human-readable status description
    pub desc: Option<String>,
    /// Method-specific response payload
    pub data: Option<Value>,
}

/// A non-success BUDP, with the code kept intact.
///
/// This used to be flattened into an `anyhow!` string the moment it was
/// created, which meant every caller could only log it. The code is the useful
/// part — it is what separates "try again in a second" from "give up" from
/// "this device is dead".
#[derive(Debug, thiserror::Error)]
#[error("YoLink API error {code} — {}", self.words())]
pub struct ApiError {
    pub code: String,
    pub desc: String,
}

/// YoLink's error codes, from its docs (protocol/Code), in plain words.
pub const CODES: &[(&str, &str)] = &[
    ("000101", "can't connect to the hub"),
    ("000102", "the hub can't do this"),
    ("000103", "the access token is invalid"),
    ("000104", "the hub token is invalid"),
    ("000105", "redirect_uri can't be empty"),
    ("000106", "the Client ID is invalid"),
    ("000201", "the hub can't reach the device"),
    ("000202", "the device can't do this"),
    ("000203", "the hub can't reach the device"),
    ("010000", "YoLink's service is unavailable; try again later"),
    (
        "010001",
        "YoLink's internal connection is unavailable; try again later",
    ),
    ("010101", "the Client ID (CSID) is invalid"),
    ("010102", "the Secret Key is invalid"),
    ("010103", "the sign-in was not accepted"),
    ("010104", "the access token has expired"),
    ("010200", "the command's values are not valid"),
    ("010201", "the request had no time"),
    ("010202", "the request had no method"),
    ("010203", "this device doesn't support that command"),
    ("010204", "the request was not valid"),
    ("010300", "this call is restricted for the account"),
    ("010301", "too many requests to YoLink; try again later"),
    ("020100", "the device is bound to another YoLink account"),
    ("020101", "the device doesn't exist"),
    ("020102", "device mask error"),
    ("020103", "the device is not supported"),
    ("020104", "the device is busy; try again shortly"),
    ("020105", "the device can't be read"),
    ("020201", "no devices were found"),
    ("030101", "no data found"),
    ("999999", "an unknown YoLink error"),
];

impl ApiError {
    /// The code in YoLink's docs, in plain words.
    pub fn meaning(code: &str) -> Option<&'static str> {
        CODES.iter().find(|(c, _)| *c == code).map(|(_, w)| *w)
    }

    /// What went wrong: the docs' words for the code, else what YoLink said.
    pub fn words(&self) -> String {
        match (Self::meaning(&self.code), self.desc.trim()) {
            (Some(m), _) => m.to_string(),
            (None, "") => "no description".to_string(),
            (None, d) => d.to_string(),
        }
    }

    /// The kind of failure, for a command's result (`cmd/result`'s `code`).
    pub fn kind_of(code: &str) -> &'static str {
        match code {
            "000101" | "000201" | "000203" => "unreachable",
            "020104" | "010301" => "rate_limited",
            "000103" | "000104" | "000105" | "000106" | "010101" | "010102" | "010103"
            | "010104" | "401" => "auth_failed",
            "000102" | "000202" | "010203" | "020103" | "010300" => "unsupported",
            "010200" | "010201" | "010202" | "010204" | "020102" => "invalid_params",
            "010000" | "010001" => "unavailable",
            "020100" | "020101" | "020105" | "020201" | "030101" => "not_found",
            _ => "rejected",
        }
    }

    /// "Cannot connect to the device."
    ///
    /// The hub answered us perfectly well; it could not reach the device over
    /// LoRa. Usually that is the radio channel being busy — more devices, more
    /// contention — and a retry a moment later succeeds. Sometimes it is the
    /// device being genuinely dead: flat batteries look exactly the same from
    /// here.
    ///
    /// So it is neither "an error" nor "offline" on its own. It is a maybe, and
    /// only repetition tells the two apart. See
    /// `YolinkApi::get_device_state`.
    pub const DEVICE_UNREACHABLE: &'static str = "000201";

    /// "Device is busy, try again later" — in practice more than six requests
    /// to one device inside a minute. A rate limit: retried, but only after
    /// [`RATE_LIMIT_BACKOFF`] at least.
    pub const DEVICE_RATE_LIMITED: &'static str = "020104";

    /// The token the request carried is no good: invalid (`000103`, `000104`
    /// for a hub token), expired (`010104`) or not accepted (`010103`).
    /// Renewed once and the request sent again.
    pub const TOKEN_REFUSED: [&'static str; 4] = ["000103", "000104", "010103", "010104"];

    /// Account-level throttling: "access denied due to reaching limits".
    pub const ACCOUNT_RATE_LIMITED: &'static str = "010301";

    pub fn is_device_unreachable(&self) -> bool {
        self.code == Self::DEVICE_UNREACHABLE
    }

    pub fn is_token_refused(&self) -> bool {
        Self::TOKEN_REFUSED.contains(&self.code.as_str())
    }

    pub fn is_rate_limited(&self) -> bool {
        self.code == Self::DEVICE_RATE_LIMITED || self.code == Self::ACCOUNT_RATE_LIMITED
    }

    /// Worth trying again shortly: a busy radio or a throttle both clear on
    /// their own. A malformed request never will.
    pub fn is_transient(&self) -> bool {
        self.is_device_unreachable() || self.is_rate_limited()
    }
}

/// Does this error mean "the hub could not reach that device"?
pub fn is_device_unreachable(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ApiError>()
        .is_some_and(ApiError::is_device_unreachable)
}

/// Is this worth retrying?
pub fn is_transient(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ApiError>()
        .is_some_and(ApiError::is_transient)
}

/// Is this a throttle (as opposed to a busy radio)?
pub fn is_rate_limited(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ApiError>()
        .is_some_and(ApiError::is_rate_limited)
}

/// The least a throttled request waits before it is sent again. YoLink counts
/// requests per device per minute, so a retry a second or two later is
/// throttled again and only adds to the count.
pub const RATE_LIMIT_BACKOFF: std::time::Duration = std::time::Duration::from_secs(10);

/// How long to wait before retry `attempt` (1, 2, …) after `err`: a busy radio
/// 1 s then 2 s; a throttle 10 s then 20 s.
pub fn retry_delay(err: &anyhow::Error, attempt: u32) -> std::time::Duration {
    let base = if is_rate_limited(err) {
        RATE_LIMIT_BACKOFF
    } else {
        std::time::Duration::from_secs(1)
    };
    base * (1 << attempt.saturating_sub(1).min(4))
}

impl Budp {
    /// Unwrap the response data, returning an [`ApiError`] if `code != "000000"`.
    pub fn into_data(self) -> anyhow::Result<Value> {
        if self.code != "000000" {
            return Err(ApiError {
                code: self.code,
                desc: self.desc.unwrap_or_default(),
            }
            .into());
        }
        Ok(self.data.unwrap_or(Value::Null))
    }
}

// ---------------------------------------------------------------------------
// DeviceInfo — entry in the device list response
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct DeviceInfo {
    #[serde(rename = "deviceId")]
    pub device_id: String,

    pub name: String,

    /// YoLink device type string, e.g. "Outlet", "DoorSensor", "THSensor"
    #[serde(rename = "type")]
    pub device_type: String,

    /// Per-device network token; required for all device-specific API calls
    pub token: String,

    /// Hub / gateway this device is paired to
    #[serde(rename = "parentDeviceId", default)]
    pub parent_device_id: Option<String>,

    /// YoLink's model number, e.g. `YS7804-UC`. Not in every listing.
    #[serde(rename = "modelName", default)]
    pub model_name: Option<String>,
}

// ---------------------------------------------------------------------------
// YolinkReport — parsed real-time event from the MQTT broker
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct YolinkReport {
    /// YoLink device ID
    pub device_id: String,
    /// Event type: "StatusChange", "Alert", "Report", etc.
    pub event: String,
    /// When the hub sent it (ms since the epoch), if it said.
    pub time: Option<i64>,
    /// Raw event payload (device-type-specific)
    pub data: Value,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreachable_code_is_recognised_through_anyhow() {
        let budp = Budp {
            code: "000201".into(),
            desc: Some("Cannot connect to the device".into()),
            data: None,
        };
        let err = budp.into_data().unwrap_err();
        assert!(is_device_unreachable(&err));
        // The message the operator sees: the code and the docs' words.
        assert_eq!(
            err.to_string(),
            "YoLink API error 000201 — the hub can't reach the device"
        );
    }

    #[test]
    fn every_documented_code_has_words_and_a_kind() {
        for (code, words) in CODES {
            assert_eq!(ApiError::meaning(code), Some(*words));
        }
        assert_eq!(ApiError::kind_of("010104"), "auth_failed");
        assert_eq!(ApiError::kind_of("010203"), "unsupported");
        assert_eq!(ApiError::kind_of("010200"), "invalid_params");
        assert_eq!(ApiError::kind_of("010000"), "unavailable");
        assert_eq!(ApiError::kind_of("020101"), "not_found");
        assert_eq!(ApiError::kind_of("123456"), "rejected");
        // An unknown code keeps YoLink's own words.
        let e = ApiError {
            code: "123456".into(),
            desc: "Something new".into(),
        };
        assert_eq!(e.to_string(), "YoLink API error 123456 — Something new");
    }

    #[test]
    fn other_error_codes_are_not_unreachable() {
        let budp = Budp {
            code: "010203".into(),
            desc: Some("Invalid data packet".into()),
            data: None,
        };
        assert!(!is_device_unreachable(&budp.into_data().unwrap_err()));
    }

    /// A busy radio and a throttle both clear on their own, so both get retried.
    #[test]
    fn transient_codes_are_retryable() {
        for code in [
            ApiError::DEVICE_UNREACHABLE,
            ApiError::DEVICE_RATE_LIMITED,
            ApiError::ACCOUNT_RATE_LIMITED,
        ] {
            let err = Budp {
                code: code.into(),
                desc: None,
                data: None,
            }
            .into_data()
            .unwrap_err();
            assert!(is_transient(&err), "{code} should be retryable");
        }
    }

    /// A malformed request will never succeed, so retrying it just wastes the
    /// radio the other devices are waiting on.
    #[test]
    fn malformed_request_is_not_retryable() {
        let err = Budp {
            code: "010203".into(),
            desc: Some("Invalid data packet".into()),
            data: None,
        }
        .into_data()
        .unwrap_err();
        assert!(!is_transient(&err));
    }

    /// The rate limits are a different thing from an unreachable device, and
    /// must not be mistaken for one — that would publish a throttled device as
    /// offline.
    #[test]
    fn rate_limits_are_not_unreachable() {
        for code in [
            ApiError::DEVICE_RATE_LIMITED,
            ApiError::ACCOUNT_RATE_LIMITED,
        ] {
            let err = Budp {
                code: code.into(),
                desc: None,
                data: None,
            }
            .into_data()
            .unwrap_err();
            assert!(!is_device_unreachable(&err), "{code} is not unreachable");
        }
    }

    #[test]
    fn token_codes_are_recognised() {
        for code in ["000103", "010104", "010103"] {
            let e = ApiError {
                code: code.into(),
                desc: String::new(),
            };
            assert!(e.is_token_refused(), "{code}");
            assert!(!e.is_transient(), "{code} is renewed, not retried blindly");
        }
    }

    /// 020104 waits at least ten seconds; the comment and the code agree.
    #[test]
    fn a_throttle_backs_off_ten_seconds_or_more() {
        let busy = Budp {
            code: "020104".into(),
            desc: Some("Device is busy, try again later.".into()),
            data: None,
        }
        .into_data()
        .unwrap_err();
        assert!(retry_delay(&busy, 1) >= std::time::Duration::from_secs(10));
        assert!(retry_delay(&busy, 2) >= std::time::Duration::from_secs(20));
        let radio = Budp {
            code: "000201".into(),
            desc: None,
            data: None,
        }
        .into_data()
        .unwrap_err();
        assert_eq!(retry_delay(&radio, 1), std::time::Duration::from_secs(1));
        assert_eq!(retry_delay(&radio, 2), std::time::Duration::from_secs(2));
    }

    /// The device list's model and hub, as the hub lists them.
    #[test]
    fn device_list_entry_parses_model_and_hub() {
        let d: DeviceInfo = serde_json::from_value(serde_json::json!({
            "deviceId": "aa00000000000001", "deviceUUID": "x", "token": "t",
            "name": "Garage Freezer Temperature", "type": "THSensor",
            "modelName": "YS8004-UC", "parentDeviceId": "aa000000000000ff"
        }))
        .unwrap();
        assert_eq!(d.model_name.as_deref(), Some("YS8004-UC"));
        assert_eq!(d.parent_device_id.as_deref(), Some("aa000000000000ff"));
        let bare: DeviceInfo = serde_json::from_value(serde_json::json!({
            "deviceId": "a", "token": "t", "name": "n", "type": "Outlet"
        }))
        .unwrap();
        assert!(bare.model_name.is_none());
    }

    #[test]
    fn success_still_unwraps_data() {
        let budp = Budp {
            code: "000000".into(),
            desc: Some("Success".into()),
            data: Some(serde_json::json!({ "state": "open" })),
        };
        assert_eq!(budp.into_data().unwrap()["state"], "open");
    }
}
