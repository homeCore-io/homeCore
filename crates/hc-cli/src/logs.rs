//! `hc-cli logs`: core's and plugins' recent log lines, and `-f` to follow.
//!
//! Reads `GET /logs`, the REST tail of core's in-memory ring, so it works
//! over the admin socket as well as TCP. Following polls with `after_seq=`,
//! the sequence of the last line read (see `Follower`): a dropped connection
//! retries and carries on from there, with nothing skipped and nothing
//! printed twice. A homeCore too old to number its lines is followed by time
//! instead (`Cursor`). Lines older than the ring are in core's log files or
//! `docker logs`, not here.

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

/// The most lines one request of `--follow` asks for.
const FOLLOW_LIMIT: usize = 1000;

pub async fn run(client: &Client, output: &str, args: &LogsArgs) -> Result<()> {
    let style = Style::new(output);
    let mut follower = Follower::new(args.since);
    let limit = args.lines.min(1000);
    let first = fetch(client, args, follower.ask(), limit).await?;
    // The first answer is the newest lines: never "ask again at once".
    let taken = follower.take(first, usize::MAX);
    for line in &taken.print {
        style.print(line)?;
    }
    if !args.follow {
        return Ok(());
    }

    let mut delay = std::time::Duration::from_secs(1);
    let mut warned = false;
    let mut at_once = false;
    loop {
        if !at_once {
            tokio::time::sleep(delay).await;
        }
        match fetch(client, args, follower.ask(), FOLLOW_LIMIT).await {
            Ok(page) => {
                if warned {
                    eprintln!("hc-cli: reconnected");
                    warned = false;
                }
                delay = std::time::Duration::from_secs(1);
                let taken = follower.take(page, FOLLOW_LIMIT);
                if let Some(note) = &taken.note {
                    eprintln!("hc-cli: {note}");
                }
                for line in &taken.print {
                    style.print(line)?;
                }
                at_once = taken.again;
            }
            Err(e) if e.downcast_ref::<Unreachable>().is_some() => {
                if !warned {
                    eprintln!("hc-cli: lost homeCore ({e}); retrying");
                    warned = true;
                }
                delay = (delay * 2).min(std::time::Duration::from_secs(15));
                at_once = false;
            }
            Err(e) => return Err(e),
        }
    }
}

/// What one request asks for: lines after a time, after a sequence, or both.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Ask {
    since: Option<DateTime<Utc>>,
    after_seq: Option<u64>,
}

/// One answer of `GET /logs`.
#[derive(Debug, Default)]
struct Page {
    lines: Vec<Value>,
    /// The run of homeCore that answered, and where to ask from next. Both
    /// absent from a homeCore that does not number its lines.
    boot_id: Option<String>,
    next_after_seq: Option<u64>,
    /// Lines after the sequence asked for that had already left the ring.
    dropped: u64,
}

impl Page {
    fn from_answer(answer: &Value) -> Self {
        Self {
            lines: answer["lines"].as_array().cloned().unwrap_or_default(),
            boot_id: answer["boot_id"].as_str().map(str::to_string),
            next_after_seq: answer["next_after_seq"].as_u64(),
            dropped: answer["dropped"].as_u64().unwrap_or(0),
        }
    }
}

/// What to do with a [`Page`].
#[derive(Debug, Default)]
struct Taken {
    print: Vec<Value>,
    /// Something to tell the person, on stderr.
    note: Option<String>,
    /// Ask again without waiting: there is more to read, or this answer
    /// could not be used.
    again: bool,
}

/// Where `--follow` has read to.
///
/// It used to follow by time alone ([`Cursor`]): asking again from five
/// seconds behind the newest line seen and skipping the lines already
/// printed. A plugin's line that reached homeCore more than five seconds
/// late was never printed, and two equal lines with one timestamp were
/// printed once. homeCore now numbers the lines in the order they reach it,
/// so this asks for "lines after sequence N" and prints all it is given.
///
/// The numbers start again when homeCore restarts. Every answer names the
/// run it came from (`boot_id`); when that changes, the answer was to a
/// question about the old run's numbers and may have skipped the new run's
/// first lines, so it is thrown away and the new run is read from its start.
///
/// The time cursor is kept in step all along, for a homeCore that does not
/// number its lines (or stops, after a downgrade).
struct Follower {
    time: Cursor,
    seq: Option<SeqCursor>,
}

struct SeqCursor {
    boot_id: String,
    after: u64,
}

impl Follower {
    fn new(since: Option<DateTime<Utc>>) -> Self {
        Self {
            time: Cursor::new(since),
            seq: None,
        }
    }

    fn ask(&self) -> Ask {
        match &self.seq {
            // By sequence; `--since` still bounds what is wanted.
            Some(seq) => Ask {
                since: self.time.floor,
                after_seq: Some(seq.after),
            },
            None => Ask {
                since: self.time.since(),
                after_seq: None,
            },
        }
    }

    /// Take the answer to [`Self::ask`]. `limit` is the most lines that
    /// request allowed.
    fn take(&mut self, page: Page, limit: usize) -> Taken {
        let (Some(boot_id), Some(next)) = (page.boot_id, page.next_after_seq) else {
            if self.seq.take().is_some() {
                // Asked by sequence and answered by a homeCore that has
                // none: it ignored the question. Ask again by time.
                return Taken {
                    note: Some(
                        "homeCore no longer numbers its log lines (an older version?); following by time"
                            .into(),
                    ),
                    again: true,
                    ..Taken::default()
                };
            }
            let print = page
                .lines
                .into_iter()
                .filter(|line| self.time.is_new(line))
                .collect();
            return Taken {
                print,
                ..Taken::default()
            };
        };

        if let Some(seq) = &self.seq {
            if seq.boot_id != boot_id || next < seq.after {
                // Another run of homeCore (or its numbers went back): its
                // lines 1..=after were not in this answer. Read it from the
                // start.
                self.seq = Some(SeqCursor { boot_id, after: 0 });
                return Taken {
                    note: Some("homeCore restarted; reading its log from the start".into()),
                    again: true,
                    ..Taken::default()
                };
            }
        }
        let note = (page.dropped > 0).then(|| {
            format!(
                "fell behind: {} lines left homeCore's memory before they were read (they are in its log files)",
                page.dropped
            )
        });
        let again = page.lines.len() >= limit;
        for line in &page.lines {
            // Kept in step, not asked: every line of this answer is new.
            self.time.is_new(line);
        }
        self.seq = Some(SeqCursor {
            boot_id,
            after: next,
        });
        Taken {
            print: page.lines,
            note,
            again,
        }
    }
}

/// How far behind the newest line seen `--follow` asks again. homeCore
/// returns lines in the order they reached it, and a plugin's lines carry the
/// time the plugin wrote them, so a line can arrive after a newer one.
const OVERLAP_SECS: i64 = 5;

/// Where `--follow` has read to, by time: for a homeCore that does not
/// number its lines (see [`Follower`]).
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

async fn fetch(client: &Client, args: &LogsArgs, ask: Ask, limit: usize) -> Result<Page> {
    let mut q = vec![format!("level={}", args.level), format!("limit={limit}")];
    if let Some(p) = &args.plugin {
        q.push(format!("plugin_id={}", enc(&plugin_id(p))));
    }
    if let Some(t) = &args.target {
        q.push(format!("target={}", enc(t)));
    }
    if let Some(s) = ask.since {
        q.push(format!("since={}", enc(&s.to_rfc3339())));
    }
    // A homeCore that does not know it ignores it, and says so by leaving
    // `boot_id` out of its answer.
    if let Some(n) = ask.after_seq {
        q.push(format!("after_seq={n}"));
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
    Ok(Page::from_answer(&resp))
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

    fn numbered(boot: &str, next: u64, lines: &[(u64, &str, &str)]) -> Page {
        Page::from_answer(&json!({
            "boot_id": boot,
            "next_after_seq": next,
            "dropped": 0,
            "lines": lines
                .iter()
                .map(|(seq, time, message)| {
                    let mut l = at(time, message);
                    l["seq"] = json!(seq);
                    l
                })
                .collect::<Vec<_>>(),
        }))
    }

    fn messages(taken: &Taken) -> Vec<&str> {
        taken
            .print
            .iter()
            .map(|l| l["message"].as_str().unwrap())
            .collect()
    }

    /// Following by time asked again from five seconds behind the newest
    /// line: a plugin's line that reached homeCore a minute late was never
    /// printed, and two equal lines with one timestamp were printed once.
    /// By sequence, both print.
    #[test]
    fn following_by_sequence_prints_late_lines_and_equal_lines() {
        let mut f = Follower::new(None);
        assert_eq!(f.ask().after_seq, None);
        let first = numbered("a", 7, &[(7, "2026-11-18T09:05:00Z", "newest")]);
        assert_eq!(messages(&f.take(first, usize::MAX)), ["newest"]);
        // From here on, by sequence, with no time bound of its own.
        assert_eq!(
            f.ask(),
            Ask {
                since: None,
                after_seq: Some(7)
            }
        );

        let page = numbered(
            "a",
            10,
            &[
                (8, "2026-11-18T09:04:00Z", "a minute late"),
                (9, "2026-11-18T09:05:01Z", "same"),
                (10, "2026-11-18T09:05:01Z", "same"),
            ],
        );
        let taken = f.take(page, FOLLOW_LIMIT);
        assert_eq!(messages(&taken), ["a minute late", "same", "same"]);
        assert!(!taken.again && taken.note.is_none());
        assert_eq!(f.ask().after_seq, Some(10));

        // Nothing new moves nothing.
        let taken = f.take(numbered("a", 10, &[]), FOLLOW_LIMIT);
        assert!(taken.print.is_empty());
        assert_eq!(f.ask().after_seq, Some(10));
    }

    /// homeCore's numbers start again at 1 when it restarts. Asked for
    /// "after 500", the new run answers with nothing, or with only its lines
    /// past 500: its first lines must not be skipped.
    #[test]
    fn a_restart_is_noticed_and_the_new_run_is_read_from_its_start() {
        let mut f = Follower::new(None);
        f.take(
            numbered("a", 500, &[(500, "2026-11-18T09:00:00Z", "old run")]),
            usize::MAX,
        );
        // The new run has logged 600 lines already: it answers 501..=600.
        let skipping = numbered("b", 600, &[(501, "2026-11-18T09:01:00Z", "line 501")]);
        let taken = f.take(skipping, FOLLOW_LIMIT);
        assert!(taken.print.is_empty(), "an answer with a hole is not used");
        assert!(taken.again);
        assert!(taken.note.unwrap().contains("restarted"));
        assert_eq!(f.ask().after_seq, Some(0));
        // Asked from the start, the new run is read whole.
        let taken = f.take(
            numbered(
                "b",
                600,
                &[(1, "2026-11-18T09:00:30Z", "first of the new run")],
            ),
            FOLLOW_LIMIT,
        );
        assert_eq!(messages(&taken), ["first of the new run"]);
        assert_eq!(f.ask().after_seq, Some(600));

        // Numbers going back are a restart too, whatever the run is called.
        let taken = f.take(numbered("b", 3, &[]), FOLLOW_LIMIT);
        assert!(taken.again);
        assert_eq!(f.ask().after_seq, Some(0));
    }

    /// With more new lines than one request returns, the rest are asked for
    /// at once; lines that left homeCore's memory unread are said, not
    /// passed over in silence.
    #[test]
    fn a_full_answer_is_followed_at_once_and_lost_lines_are_said() {
        let mut f = Follower::new(None);
        f.take(numbered("a", 1, &[(1, "2026-11-18T09:00:00Z", "one")]), 10);
        let full = numbered(
            "a",
            3,
            &[
                (2, "2026-11-18T09:00:01Z", "two"),
                (3, "2026-11-18T09:00:02Z", "three"),
            ],
        );
        let taken = f.take(full, 2);
        assert!(taken.again);
        assert_eq!(f.ask().after_seq, Some(3));

        let mut behind = numbered("a", 9000, &[(8999, "2026-11-18T09:10:00Z", "x")]);
        behind.dropped = 40;
        let taken = f.take(behind, FOLLOW_LIMIT);
        assert!(taken.note.as_ref().unwrap().contains("40 lines"));
        assert_eq!(messages(&taken), ["x"]);
    }

    /// A homeCore that does not number its lines is followed by time, as
    /// before; one that stops numbering them (a downgrade, so a restart with
    /// an empty log) is asked again by time, from where the numbered lines
    /// ended.
    #[test]
    fn an_older_homecore_is_followed_by_time() {
        let unnumbered = |lines: &[Value]| Page::from_answer(&json!({ "lines": lines }));
        let mut f = Follower::new(None);
        let newer = at("2026-11-18T09:00:02Z", "newer");
        let taken = f.take(unnumbered(std::slice::from_ref(&newer)), usize::MAX);
        assert_eq!(messages(&taken), ["newer"]);
        let ask = f.ask();
        assert_eq!(ask.after_seq, None);
        assert_eq!(ask.since.unwrap().to_rfc3339(), "2026-11-18T08:59:57+00:00");
        // The overlap comes back and is not printed again.
        let taken = f.take(unnumbered(std::slice::from_ref(&newer)), FOLLOW_LIMIT);
        assert!(taken.print.is_empty() && !taken.again);

        // Numbered, then not.
        let mut f = Follower::new(None);
        f.take(
            numbered("a", 5, &[(5, "2026-11-18T09:00:02Z", "newer")]),
            usize::MAX,
        );
        let taken = f.take(unnumbered(std::slice::from_ref(&newer)), FOLLOW_LIMIT);
        assert!(taken.print.is_empty() && taken.again && taken.note.is_some());
        assert_eq!(f.ask().after_seq, None);
        // …from a few seconds behind the newest numbered line.
        assert_eq!(
            f.ask().since.unwrap().to_rfc3339(),
            "2026-11-18T08:59:57+00:00"
        );
    }

    /// `--since` still bounds a follow by sequence.
    #[test]
    fn following_by_sequence_keeps_the_since_given() {
        let since = parse_since("2026-11-18T09:00:00Z").unwrap();
        let mut f = Follower::new(Some(since));
        assert_eq!(f.ask().since, Some(since));
        f.take(numbered("a", 4, &[]), usize::MAX);
        assert_eq!(
            f.ask(),
            Ask {
                since: Some(since),
                after_seq: Some(4)
            }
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
