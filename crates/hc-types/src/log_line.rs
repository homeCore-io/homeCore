use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogLine {
    pub timestamp: DateTime<Utc>,
    pub level: String,
    pub target: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub fields: serde_json::Value,
}

impl LogLine {
    /// The plugin that emitted this line, if it arrived over
    /// `homecore/plugins/{id}/logs`. `None` for core's own logging.
    ///
    /// Carried in [`Self::fields`] rather than as a struct field on purpose.
    /// `LogLine` is constructed by the plugin SDK, which pins hc-types to
    /// core's main — so a new required field stops the SDK compiling and takes
    /// every plugin's next build with it. A key in the map that was already
    /// there costs nothing and breaks nobody.
    pub fn plugin_id(&self) -> Option<&str> {
        self.fields.get(PLUGIN_ID_FIELD)?.as_str()
    }

    /// Stamp the emitting plugin's id. Core does this from the MQTT topic; it
    /// is never trusted from the payload.
    pub fn with_plugin_id(mut self, id: &str) -> Self {
        if !self.fields.is_object() {
            self.fields = serde_json::json!({});
        }
        if let Some(map) = self.fields.as_object_mut() {
            map.insert(
                PLUGIN_ID_FIELD.to_string(),
                serde_json::Value::String(id.to_string()),
            );
        }
        self
    }

    /// The line with secrets masked, before anyone can read it (the log
    /// stream, `/logs`, `/diagnostics`, the file of warnings, the Assistant):
    ///
    /// - any field whose name looks secret ([`is_secret_name`]), however
    ///   deeply nested;
    /// - in the message and every string value, `Bearer <token>` and a
    ///   `name=value` whose name looks secret (`?api_key=…`, `token=…`).
    pub fn redacted(mut self) -> Self {
        self.message = redact_text(&self.message);
        redact_value(&mut self.fields);
        self
    }
}

/// Key under which core stamps the emitting plugin's id into `fields`.
pub const PLUGIN_ID_FIELD: &str = "plugin_id";

/// What a masked secret reads as.
pub const REDACTED: &str = "<redacted>";

/// Whether a field or parameter called `name` holds a secret: the plugin
/// SDK's list (`sdk/rust/src/mqtt_log_layer.rs`), matched the same way, as a
/// case-insensitive substring of the name.
pub fn is_secret_name(name: &str) -> bool {
    const SECRET: &[&str] = &[
        "password",
        "secret",
        "token",
        "key",
        "psk",
        "passcode",
        "credential",
        "auth",
        // OpenWeather's name for its API key.
        "appid",
    ];
    let lower = name.to_ascii_lowercase();
    SECRET.iter().any(|s| lower.contains(s))
}

fn redact_value(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_secret_name(k) && !v.is_null() {
                    *v = serde_json::Value::String(REDACTED.into());
                } else {
                    redact_value(v);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(redact_value),
        serde_json::Value::String(s) => {
            if let std::borrow::Cow::Owned(clean) = redact_text_cow(s) {
                *s = clean;
            }
        }
        _ => {}
    }
}

/// `text` with `Bearer <token>` and secret-looking `name=value` masked.
pub fn redact_text(text: &str) -> String {
    redact_text_cow(text).into_owned()
}

fn redact_text_cow(text: &str) -> std::borrow::Cow<'_, str> {
    let lower = text.to_ascii_lowercase();
    if !lower.contains("bearer ") && !text.contains('=') {
        return std::borrow::Cow::Borrowed(text);
    }
    // Where each masked value starts and ends, in byte offsets.
    let ends_value = |c: char| c.is_whitespace() || "&\"',;)]}<>".contains(c);
    let value_end = |from: usize| {
        text[from..]
            .char_indices()
            .find(|(_, c)| ends_value(*c))
            .map_or(text.len(), |(i, _)| from + i)
    };
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut at = 0;
    while let Some(i) = lower[at..].find("bearer ") {
        let start = at + i + "bearer ".len();
        let end = value_end(start);
        if end > start {
            spans.push((start, end));
        }
        at = end.max(start);
    }
    for (i, _) in text.match_indices('=') {
        let name_start = text[..i]
            .char_indices()
            .rev()
            .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_' || *c == '-'))
            .map_or(0, |(j, c)| j + c.len_utf8());
        let name = &text[name_start..i];
        let end = value_end(i + 1);
        if !name.is_empty() && is_secret_name(name) && end > i + 1 {
            spans.push((i + 1, end));
        }
    }
    if spans.is_empty() {
        return std::borrow::Cow::Borrowed(text);
    }
    spans.sort_unstable();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (start, end) in spans {
        if start < last {
            continue;
        }
        out.push_str(&text[last..start]);
        out.push_str(REDACTED);
        last = end;
    }
    out.push_str(&text[last..]);
    std::borrow::Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line() -> LogLine {
        LogLine {
            timestamp: Utc::now(),
            level: "INFO".into(),
            target: "hc_caseta::lip".into(),
            message: "connected".into(),
            fields: serde_json::Value::Null,
        }
    }

    #[test]
    fn a_plugin_id_rides_in_fields_and_round_trips() {
        let l = line().with_plugin_id("plugin.caseta");
        assert_eq!(l.plugin_id(), Some("plugin.caseta"));

        let json = serde_json::to_string(&l).unwrap();
        let back: LogLine = serde_json::from_str(&json).unwrap();
        assert_eq!(back.plugin_id(), Some("plugin.caseta"));
    }

    #[test]
    fn secrets_are_masked_wherever_they_sit() {
        let l = LogLine {
            message: "GET https://api.example/v1?appid=abc123&units=metric failed; \
                      sent Authorization: Bearer eyJhbGciOi.x.y to the hub"
                .into(),
            fields: serde_json::json!({
                "plugin_id": "plugin.weather",
                "error": "401 for /login?password=hunter2",
                "config": {"api_key": "k-1", "nested": [{"token": "t-2"}], "host": "10.0.0.5"},
                "secret": null,
            }),
            ..line()
        }
        .redacted();
        assert_eq!(
            l.message,
            "GET https://api.example/v1?appid=<redacted>&units=metric failed; \
             sent Authorization: Bearer <redacted> to the hub"
        );
        assert_eq!(l.fields["error"], "401 for /login?password=<redacted>");
        assert_eq!(l.fields["config"]["api_key"], REDACTED);
        assert_eq!(l.fields["config"]["nested"][0]["token"], REDACTED);
        assert_eq!(l.fields["config"]["host"], "10.0.0.5");
        assert_eq!(l.fields["plugin_id"], "plugin.weather");
        assert!(l.fields["secret"].is_null(), "nothing there to hide");

        // Text with nothing secret is left alone, multibyte and all.
        let plain = "21.5°C at node_id=7, ok";
        assert_eq!(redact_text(plain), plain);
    }

    #[test]
    fn core_lines_have_no_plugin_and_a_null_fields_map_is_fine() {
        assert_eq!(line().plugin_id(), None);
        // `fields` is Null for most lines; stamping must not panic on it.
        let l = line().with_plugin_id("plugin.hue");
        assert!(l.fields.is_object());
    }

    #[test]
    fn the_struct_stays_constructible_with_exactly_these_fields() {
        // The plugin SDK builds a LogLine literal and pins hc-types to core's
        // main. Adding a required field here stops the SDK compiling and takes
        // every plugin's next build with it — which is why the plugin id lives
        // in `fields` and not in a new column. This test is the reminder: if it
        // needs editing to add a field, that field is a breaking change.
        let _exhaustive = LogLine {
            timestamp: Utc::now(),
            level: String::new(),
            target: String::new(),
            message: String::new(),
            fields: serde_json::Value::Null,
        };
    }
}
