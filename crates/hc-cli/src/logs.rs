//! `hc-cli logs`: core's and plugins' recent log lines, and `-f` to follow.
//!
//! Reads `GET /logs`, the REST tail of core's in-memory ring, so it works
//! over the admin socket as well as TCP. Following polls with `since=` a few
//! seconds behind the newest line seen and skips what it has printed (see
//! `Cursor`): a dropped connection retries and carries on from there, with
//! nothing skipped and nothing printed twice. Lines older than the ring
//! are in core's log files or `docker logs`, not here.

use anyhow::{bail, Result};
use chrono::{DateTime, Duration, Local, Utc};
use clap::Args;
use hc_cli::client::{ApiError, Client, Unreachable};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::Value;
use std::collections::HashMap;
use std::io::IsTerminal;

#[derive(Args, Debug)]
pub struct LogsArgs {
    /// Keep printing new lines as they come.
    #[arg(short, long)]
    follow: bool,

    /// How many recent lines to print first (at most 1000).
    #[arg(short = 'n', long = "lines", default_value_t = 100)]
    lines: usize,

    /// Lowest level to show: error, warn, info, debug or trace.
    #[arg(long, default_value = "info", value_parser = ["error", "warn", "info", "debug", "trace"])]
    level: String,

    /// Only this plugin's lines: `sonos`, `hc-sonos` or `plugin.sonos`.
    #[arg(long)]
    plugin: Option<String>,

    /// Only lines whose target starts with this, such as `hc_core::engine`.
    #[arg(long)]
    target: Option<String>,

    /// Only lines after this: `10m`, `2h`, `1d`, or a time like
    /// `2026-11-18T09:00:00Z`.
    #[arg(long, value_parser = parse_since)]
    since: Option<DateTime<Utc>>,
}

pub async fn run(client: &Client, output: &str, args: &LogsArgs) -> Result<()> {
    let style = Style::new(output);
    let first = fetch(client, args, args.since, args.lines.min(1000)).await?;
    let mut cursor = Cursor::new(args.since);
    for line in &first {
        if cursor.is_new(line) {
            style.print(line)?;
        }
    }
    if !args.follow {
        return Ok(());
    }

    let mut delay = std::time::Duration::from_secs(1);
    let mut warned = false;
    loop {
        tokio::time::sleep(delay).await;
        match fetch(client, args, cursor.since(), 1000).await {
            Ok(lines) => {
                if warned {
                    eprintln!("hc-cli: reconnected");
                    warned = false;
                }
                delay = std::time::Duration::from_secs(1);
                for line in &lines {
                    if cursor.is_new(line) {
                        style.print(line)?;
                    }
                }
            }
            Err(e) if e.downcast_ref::<Unreachable>().is_some() => {
                if !warned {
                    eprintln!("hc-cli: lost homeCore ({e}); retrying");
                    warned = true;
                }
                delay = (delay * 2).min(std::time::Duration::from_secs(15));
            }
            Err(e) => return Err(e),
        }
    }
}

/// How far behind the newest line seen `--follow` asks again. homeCore
/// returns lines in the order they reached it, and a plugin's lines carry the
/// time the plugin wrote them, so a line can arrive after a newer one.
const OVERLAP_SECS: i64 = 5;

/// Where `--follow` has read to.
///
/// The next request used to ask for lines after the *last* line's time. The
/// last line is not always the newest (see [`OVERLAP_SECS`]): after an older
/// one, every newer line already printed came back and was printed again; and
/// asking after the newest alone would never show a line that arrives late.
/// So each request reaches back a few seconds behind the newest line seen,
/// and the lines printed inside that reach are remembered and not repeated.
struct Cursor {
    /// The newest time seen: the `--since` given, until a line beats it.
    newest: Option<DateTime<Utc>>,
    /// The first request's `since`, which no later request may go behind.
    floor: Option<DateTime<Utc>>,
    /// Lines already printed that a later request may return again.
    printed: HashMap<String, Option<DateTime<Utc>>>,
}

impl Cursor {
    fn new(since: Option<DateTime<Utc>>) -> Self {
        Self {
            newest: since,
            floor: since,
            printed: HashMap::new(),
        }
    }

    /// The `since` for the next request: none until a first line or a
    /// `--since` gives a time.
    fn since(&self) -> Option<DateTime<Utc>> {
        let back = self.newest? - Duration::seconds(OVERLAP_SECS);
        Some(self.floor.map_or(back, |floor| back.max(floor)))
    }

    /// Whether this line is still to print. Remembers it either way.
    fn is_new(&mut self, line: &Value) -> bool {
        let at = line_time(line);
        if at > self.newest {
            self.newest = at;
        }
        let new = self.printed.insert(line.to_string(), at).is_none();
        // Forget what no later request can return: it is behind the reach.
        if let Some(since) = self.since() {
            self.printed.retain(|_, at| at.is_none_or(|at| at > since));
        }
        new
    }
}

async fn fetch(
    client: &Client,
    args: &LogsArgs,
    since: Option<DateTime<Utc>>,
    limit: usize,
) -> Result<Vec<Value>> {
    let mut q = vec![format!("level={}", args.level), format!("limit={limit}")];
    if let Some(p) = &args.plugin {
        q.push(format!("plugin_id={}", enc(&plugin_id(p))));
    }
    if let Some(t) = &args.target {
        q.push(format!("target={}", enc(t)));
    }
    if let Some(s) = since {
        q.push(format!("since={}", enc(&s.to_rfc3339())));
    }
    let resp: Value = match client.get(&format!("/logs?{}", q.join("&"))).await {
        Ok(v) => v,
        Err(e) => {
            if let Some(api) = e.downcast_ref::<ApiError>() {
                if api.status == 503 {
                    bail!("this core has log streaming turned off ([logging] in its config)");
                }
            }
            // Keys count as admin when they carry `users:write`.
            if e.downcast_ref::<ApiError>()
                .is_some_and(|a| a.status == 403)
            {
                return Err(
                    e.context("reading logs needs an admin, or an API key with users:write")
                );
            }
            return Err(e);
        }
    };
    Ok(resp["lines"].as_array().cloned().unwrap_or_default())
}

/// `sonos`, `hc-sonos` and `plugin.sonos` all mean core's `plugin.sonos`.
fn plugin_id(given: &str) -> String {
    if given.starts_with("plugin.") {
        return given.to_string();
    }
    format!("plugin.{}", given.strip_prefix("hc-").unwrap_or(given))
}

fn parse_since(s: &str) -> Result<DateTime<Utc>, String> {
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Ok(t.with_timezone(&Utc));
    }
    // Split before the last character, not the last byte: `10µ` would panic.
    let at = s.char_indices().last().map_or(0, |(i, _)| i);
    let (num, unit) = s.split_at(at);
    let n: i64 = num
        .parse()
        .map_err(|_| format!("`{s}` is not like 10m, 2h, 1d or 2026-11-18T09:00:00Z"))?;
    let ago = match unit {
        "s" => Duration::try_seconds(n),
        "m" => Duration::try_minutes(n),
        "h" => Duration::try_hours(n),
        "d" => Duration::try_days(n),
        _ => return Err(format!("`{s}` needs a unit: s, m, h or d")),
    };
    // Out of range (`99999999999d`) is an error to say, not a panic.
    ago.and_then(|ago| Utc::now().checked_sub_signed(ago))
        .ok_or_else(|| format!("`{s}` is too far back"))
}

fn line_time(line: &Value) -> Option<DateTime<Utc>> {
    line["timestamp"]
        .as_str()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&Utc))
}

fn enc(s: &str) -> String {
    utf8_percent_encode(s, NON_ALPHANUMERIC).to_string()
}

/// How a line is printed: one JSON object per line, or a readable line,
/// colored by level when it goes to a terminal.
struct Style {
    json: bool,
    color: bool,
}

impl Style {
    fn new(output: &str) -> Self {
        Self {
            json: output == "json",
            color: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        }
    }

    fn print(&self, line: &Value) -> Result<()> {
        if self.json {
            println!("{}", serde_json::to_string(line)?);
        } else {
            println!("{}", human(line, self.color));
        }
        Ok(())
    }
}

fn human(line: &Value, color: bool) -> String {
    let time = line_time(line)
        .map(|t| {
            t.with_timezone(&Local)
                .format("%m-%d %H:%M:%S%.3f")
                .to_string()
        })
        .unwrap_or_default();
    let level = line["level"].as_str().unwrap_or("").to_uppercase();
    let source = line["fields"]["plugin_id"]
        .as_str()
        .or_else(|| line["target"].as_str())
        .unwrap_or("");
    let message = line["message"].as_str().unwrap_or("");
    let fields: Vec<String> = line["fields"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter(|(k, _)| k.as_str() != "plugin_id")
                .map(|(k, v)| match v {
                    Value::String(s) => format!("{k}={s}"),
                    other => format!("{k}={other}"),
                })
                .collect()
        })
        .unwrap_or_default();
    let tail = if fields.is_empty() {
        String::new()
    } else {
        format!(" {}", fields.join(" "))
    };
    if !color {
        return format!("{time} {level:<5} {source}: {message}{tail}");
    }
    let tint = match level.as_str() {
        "ERROR" => "31",
        "WARN" => "33",
        "INFO" => "32",
        "DEBUG" => "34",
        _ => "90",
    };
    format!(
        "\x1b[90m{time}\x1b[0m \x1b[{tint}m{level:<5}\x1b[0m \x1b[36m{source}\x1b[0m: {message}\x1b[90m{tail}\x1b[0m"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plugin_names_all_mean_the_same_id() {
        assert_eq!(plugin_id("sonos"), "plugin.sonos");
        assert_eq!(plugin_id("hc-sonos"), "plugin.sonos");
        assert_eq!(plugin_id("plugin.sonos"), "plugin.sonos");
    }

    #[test]
    fn since_takes_durations_and_times() {
        let ten = parse_since("10m").unwrap();
        let delta = Utc::now() - ten;
        assert!(delta >= Duration::minutes(10) && delta < Duration::minutes(11));
        assert_eq!(
            parse_since("2026-11-18T09:00:00Z").unwrap().to_rfc3339(),
            "2026-11-18T09:00:00+00:00"
        );
        assert!(parse_since("10").is_err());
        assert!(parse_since("tomorrow").is_err());
        // Neither panics: a unit that isn't one byte, a count out of range.
        assert!(parse_since("10µ").is_err());
        assert!(parse_since("99999999999999d").is_err());
        assert!(parse_since("").is_err());
    }

    fn at(time: &str, message: &str) -> Value {
        json!({"timestamp": time, "level": "info", "target": "t", "message": message, "fields": {}})
    }

    /// A plugin's line that reaches homeCore after a newer one is last in the
    /// answer. Its time was taken as where to read from next, so the newer
    /// line came back with every request and was printed again each time.
    #[test]
    fn following_does_not_repeat_lines_after_one_that_arrived_late() {
        let mut cursor = Cursor::new(None);
        let newer = at("2026-11-18T09:00:02Z", "newer");
        let late = at("2026-11-18T09:00:01Z", "late");
        assert!(cursor.is_new(&newer));
        assert!(cursor.is_new(&late));
        // The next request reaches back from the newest line, not the last.
        assert_eq!(
            cursor.since().unwrap().to_rfc3339(),
            "2026-11-18T08:59:57+00:00"
        );
        // …so both come back, and neither prints twice.
        assert!(!cursor.is_new(&newer));
        assert!(!cursor.is_new(&late));
    }

    /// Asking only for lines after the newest would lose one that arrives
    /// late with an earlier time.
    #[test]
    fn following_shows_a_line_that_arrives_late() {
        let mut cursor = Cursor::new(None);
        assert!(cursor.is_new(&at("2026-11-18T09:00:10Z", "newest")));
        let late = at("2026-11-18T09:00:08Z", "late");
        assert!(line_time(&late).unwrap() > cursor.since().unwrap());
        assert!(cursor.is_new(&late));
        assert!(!cursor.is_new(&late));
    }

    #[test]
    fn following_never_reads_from_before_the_since_given() {
        let since = parse_since("2026-11-18T09:00:00Z").unwrap();
        let mut cursor = Cursor::new(Some(since));
        assert_eq!(cursor.since(), Some(since));
        assert!(cursor.is_new(&at("2026-11-18T09:00:01Z", "first")));
        assert_eq!(cursor.since(), Some(since));
        assert!(cursor.is_new(&at("2026-11-18T09:01:00Z", "later")));
        assert_eq!(
            cursor.since().unwrap().to_rfc3339(),
            "2026-11-18T09:00:55+00:00"
        );
    }

    /// What is remembered stays small: only the lines a later request can
    /// still return.
    #[test]
    fn following_forgets_lines_behind_its_reach() {
        let mut cursor = Cursor::new(None);
        for second in 0..60 {
            let time = format!("2026-11-18T09:00:{second:02}Z");
            assert!(cursor.is_new(&at(&time, "tick")));
        }
        assert!(
            cursor.printed.len() <= OVERLAP_SECS as usize,
            "{}",
            cursor.printed.len()
        );
    }

    #[test]
    fn a_plugin_line_names_its_plugin() {
        let line = json!({
            "timestamp": "2026-11-18T09:00:00Z",
            "level": "warn",
            "target": "hc_sonos::upnp",
            "message": "speaker slow to answer",
            "fields": {"plugin_id": "plugin.sonos", "host": "kitchen"}
        });
        let out = human(&line, false);
        assert!(
            out.contains("WARN  plugin.sonos: speaker slow to answer host=kitchen"),
            "{out}"
        );
    }
}
