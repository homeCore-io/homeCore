//! The bookkeeping of one session with the bridge, kept pure so it is
//! tested without a socket: is the bridge still there, and which command did
//! the bridge just answer.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use serde_json::Value;

// ---------------------------------------------------------------------------
// Liveness
// ---------------------------------------------------------------------------

/// How often a keepalive (a bare CR/LF) is sent.
pub const KEEPALIVE_EVERY: Duration = Duration::from_secs(60);
/// How long the bridge has to answer one (`GNET>`).
pub const KEEPALIVE_REPLY: Duration = Duration::from_secs(10);
/// Hearing nothing at all for this long ends the session regardless.
pub const SILENCE: Duration = Duration::from_secs(150);

/// Whether the bridge is still there.
///
/// A bridge that loses power or drops off the network often leaves the TCP
/// connection half-open: no FIN, no RST, and reads that wait for ever. The
/// session used to sit there — "connected", every Pico press lost — until
/// something else broke it. Now a keepalive must be answered within
/// [`KEEPALIVE_REPLY`], and [`SILENCE`] ends it whatever else happens.
#[derive(Debug)]
pub struct Liveness {
    last_heard: Instant,
    keepalive_at: Option<Instant>,
    next_keepalive: Instant,
}

impl Liveness {
    pub fn new(now: Instant) -> Self {
        Self {
            last_heard: now,
            keepalive_at: None,
            next_keepalive: now + KEEPALIVE_EVERY,
        }
    }

    /// A line arrived: the bridge is there.
    pub fn heard(&mut self, now: Instant) {
        self.last_heard = now;
        self.keepalive_at = None;
    }

    /// Whether to send a keepalive now.
    pub fn keepalive_due(&self, now: Instant) -> bool {
        self.keepalive_at.is_none() && now >= self.next_keepalive
    }

    pub fn sent_keepalive(&mut self, now: Instant) {
        self.keepalive_at = Some(now);
        self.next_keepalive = now + KEEPALIVE_EVERY;
    }

    /// Why the session should end now, if it should.
    pub fn check(&self, now: Instant) -> Option<String> {
        if let Some(at) = self.keepalive_at {
            if now.duration_since(at) > KEEPALIVE_REPLY {
                return Some(format!(
                    "the bridge didn't answer a keepalive within {} s",
                    KEEPALIVE_REPLY.as_secs()
                ));
            }
        }
        if now.duration_since(self.last_heard) > SILENCE {
            return Some(format!(
                "heard nothing from the bridge for {} s",
                SILENCE.as_secs()
            ));
        }
        None
    }
}

/// The next wait between attempts: doubled, within `[base, max]`.
pub fn next_backoff(current: Duration, base: Duration, max: Duration) -> Duration {
    (current * 2).clamp(base, max.max(base))
}

// ---------------------------------------------------------------------------
// Commands in flight
// ---------------------------------------------------------------------------

/// How long a line may wait for the bridge's answer. The bridge says nothing
/// about a command that worked beyond its prompt, so one that has had no
/// `~ERROR` by then is taken to have worked.
pub const ANSWER_WITHIN: Duration = Duration::from_secs(3);

/// What was sent for one command (or query, or keepalive), and what came of
/// it.
#[derive(Debug, Clone, Default)]
pub struct Sent {
    /// The device it was for; `None` for the plugin's own lines.
    pub hc_id: Option<String>,
    /// What it asked, for `plugin_command_result` (`"on"`, `"activate"`).
    pub operation: String,
    /// The command's own id (`_hc.command_id`), named in its answer.
    pub command_id: Option<String>,
    /// A `?OUTPUT` for this integration ID: an error means the bridge has no
    /// such zone.
    pub query: Option<u32>,
    /// The state to put back if the bridge refuses it.
    pub restore: Option<Value>,
    /// What the bridge said against it.
    pub error: Option<String>,
    /// For a query: the zone's level arrived while it waited, so the zone
    /// is there — an error matched to the query is not believed.
    pub answered: bool,
    lines: usize,
}

impl Sent {
    pub fn command(hc_id: &str, operation: &str, restore: Option<Value>) -> Self {
        Self {
            hc_id: Some(hc_id.to_string()),
            operation: operation.to_string(),
            restore,
            ..Default::default()
        }
    }

    /// Naming the command it answers (its `_hc.command_id`, if any).
    pub fn naming(mut self, command_id: Option<String>) -> Self {
        self.command_id = command_id;
        self
    }

    pub fn query(integration_id: u32) -> Self {
        Self {
            query: Some(integration_id),
            operation: "query".into(),
            ..Default::default()
        }
    }

    pub fn keepalive() -> Self {
        Self {
            operation: "keepalive".into(),
            ..Default::default()
        }
    }
}

/// A line the bridge has not answered for this long never will be: it is
/// dropped from the order, and errors are not matched to anything until the
/// lines waiting have all been answered.
pub const GIVE_UP_AFTER: Duration = Duration::from_secs(30);

/// One thing sent, and whether it has been reported already.
#[derive(Debug)]
struct Entry {
    sent: Sent,
    /// Taken as done by silence ([`ANSWER_WITHIN`]): reported, but its lines
    /// still hold their place in the order.
    settled: bool,
}

/// What the bridge's prompt finished.
#[derive(Debug)]
pub enum Answered {
    /// Something waiting for its answer: settle it now.
    Done(Sent),
    /// Something already taken as done by silence that the bridge has since
    /// refused: the refusal is told late.
    Late(Sent),
}

/// Lines sent and not yet answered, oldest first.
///
/// The bridge answers every line it is sent in order — `GNET>` when done,
/// `~ERROR,N` first when it refused it — and never names the command it is
/// answering. So the answer belongs to the oldest line still waiting: an
/// `~ERROR` marks that line's command failed, and the prompt after it
/// finishes the line. A command of several lines (a scene's press and
/// release) is done when its last line is.
///
/// **The order is what makes this right, so it is never given up lightly.**
/// A line not answered within [`ANSWER_WITHIN`] used to be dropped from the
/// queue as done; when its prompt or `~ERROR` came after all, it was taken
/// as the *next* line's — an error blamed on the wrong command, or on a
/// startup query, which marked a zone that exists offline. Now such a line
/// is reported done but keeps its place, so a late answer lands on it. Only
/// a line unanswered for [`GIVE_UP_AFTER`] leaves the order, and then
/// nothing is blamed for an error until every line waiting has been
/// answered and the order is known again.
#[derive(Debug, Default)]
pub struct InFlight {
    lines: VecDeque<(u64, Instant)>,
    sent: HashMap<u64, Entry>,
    next: u64,
    /// Lines were given up on: an answer may belong to one of them.
    unsure: bool,
}

impl InFlight {
    /// Note `lines` lines sent for `what`.
    pub fn push(&mut self, mut what: Sent, lines: usize, now: Instant) {
        let id = self.next;
        self.next += 1;
        what.lines = lines.max(1);
        for _ in 0..what.lines {
            self.lines.push_back((id, now));
        }
        self.sent.insert(
            id,
            Entry {
                sent: what,
                settled: false,
            },
        );
    }

    /// `~ERROR` — against the oldest line waiting. `None` when it cannot be
    /// matched: nothing was waiting, or the order is not known.
    pub fn error(&mut self, words: &str) -> Option<()> {
        if self.unsure {
            return None;
        }
        let (id, _) = self.lines.front()?;
        let e = self.sent.get_mut(id)?;
        e.sent.error.get_or_insert_with(|| words.to_string());
        Some(())
    }

    /// `~OUTPUT,id,…` arrived: a query for that zone waiting has its answer,
    /// so the zone exists whatever error may later be matched to the query.
    pub fn heard_level(&mut self, integration_id: u32) {
        for e in self.sent.values_mut() {
            if e.sent.query == Some(integration_id) {
                e.sent.answered = true;
            }
        }
    }

    /// `GNET>` — the oldest line is answered. Its command, once all of its
    /// lines are.
    pub fn prompt(&mut self) -> Option<Answered> {
        let (id, _) = self.lines.pop_front()?;
        let done = self.finish_line(id);
        if self.lines.is_empty() {
            self.unsure = false;
        }
        let e = done?;
        if !e.settled {
            Some(Answered::Done(e.sent))
        } else if e.sent.error.is_some() {
            Some(Answered::Late(e.sent))
        } else {
            None
        }
    }

    /// Lines past [`ANSWER_WITHIN`]: their commands are answered by silence
    /// (returned, once each), though the lines keep their place. Lines past
    /// [`GIVE_UP_AFTER`] are dropped.
    pub fn expire(&mut self, now: Instant) -> Vec<Sent> {
        let mut done = vec![];
        for &(id, at) in &self.lines {
            if now.duration_since(at) <= ANSWER_WITHIN {
                break;
            }
            if let Some(e) = self.sent.get_mut(&id) {
                if !e.settled {
                    e.settled = true;
                    done.push(e.sent.clone());
                }
            }
        }
        while let Some(&(id, at)) = self.lines.front() {
            if now.duration_since(at) <= GIVE_UP_AFTER {
                break;
            }
            self.lines.pop_front();
            self.finish_line(id);
            self.unsure = true;
        }
        if self.lines.is_empty() {
            self.unsure = false;
        }
        done
    }

    /// Whether errors cannot be matched just now.
    pub fn is_unsure(&self) -> bool {
        self.unsure
    }

    /// Everything still waiting and not yet reported, when the session ends.
    pub fn drain(&mut self) -> Vec<Sent> {
        self.lines.clear();
        self.unsure = false;
        let mut out: Vec<(u64, Entry)> = self.sent.drain().filter(|(_, e)| !e.settled).collect();
        out.sort_by_key(|(id, _)| *id);
        out.into_iter().map(|(_, e)| e.sent).collect()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    fn finish_line(&mut self, id: u64) -> Option<Entry> {
        let e = self.sent.get_mut(&id)?;
        e.sent.lines -= 1;
        if e.sent.lines == 0 {
            self.sent.remove(&id)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_keepalive_unanswered_ends_the_session() {
        let t0 = Instant::now();
        let mut l = Liveness::new(t0);
        assert!(!l.keepalive_due(t0));
        let t1 = t0 + KEEPALIVE_EVERY;
        assert!(l.keepalive_due(t1));
        l.sent_keepalive(t1);
        assert!(!l.keepalive_due(t1), "one at a time");
        assert!(l.check(t1 + Duration::from_secs(5)).is_none());
        let why = l.check(t1 + Duration::from_secs(11)).expect("dead");
        assert!(why.contains("keepalive"), "{why}");
    }

    #[test]
    fn an_answer_keeps_it_alive() {
        let t0 = Instant::now();
        let mut l = Liveness::new(t0);
        let t1 = t0 + KEEPALIVE_EVERY;
        l.sent_keepalive(t1);
        l.heard(t1 + Duration::from_millis(30));
        assert!(l.check(t1 + Duration::from_secs(30)).is_none());
    }

    /// Half-open: nothing is ever heard. Found within the keepalive period
    /// plus its reply window — well inside three minutes.
    #[test]
    fn half_open_silence_is_found_within_three_minutes() {
        let t0 = Instant::now();
        let mut l = Liveness::new(t0);
        let mut t = t0;
        let found = loop {
            t += Duration::from_secs(1);
            if l.keepalive_due(t) {
                l.sent_keepalive(t);
            }
            if l.check(t).is_some() {
                break t.duration_since(t0);
            } else if t.duration_since(t0) > Duration::from_secs(600) {
                panic!("never found")
            }
        };
        assert!(found <= KEEPALIVE_EVERY + KEEPALIVE_REPLY + Duration::from_secs(1));
        assert!(found < Duration::from_secs(180));
    }

    #[test]
    fn silence_alone_ends_it_too() {
        let t0 = Instant::now();
        let l = Liveness::new(t0);
        assert!(l.check(t0 + SILENCE + Duration::from_secs(1)).is_some());
    }

    #[test]
    fn backoff_doubles_within_bounds() {
        let (b, m) = (Duration::from_secs(5), Duration::from_secs(60));
        assert_eq!(next_backoff(b, b, m), Duration::from_secs(10));
        assert_eq!(next_backoff(Duration::from_secs(40), b, m), m);
        assert_eq!(next_backoff(Duration::ZERO, b, m), b);
    }

    /// `#OUTPUT,99,1,100` → `~ERROR,2`, `GNET>`: that command failed.
    #[test]
    fn an_error_belongs_to_the_oldest_line_waiting() {
        let now = Instant::now();
        let mut f = InFlight::default();
        f.push(Sent::command("caseta.99", "on", None), 1, now);
        f.push(Sent::command("caseta.2", "on", None), 1, now);
        f.error("the bridge doesn't know that integration ID");
        let Some(Answered::Done(first)) = f.prompt() else {
            panic!("answered")
        };
        assert_eq!(first.hc_id.as_deref(), Some("caseta.99"));
        assert!(first.error.is_some());
        let Some(Answered::Done(second)) = f.prompt() else {
            panic!("answered")
        };
        assert!(second.error.is_none());
        assert!(f.prompt().is_none());
        assert!(f.error("x").is_none(), "an error with nothing waiting");
    }

    /// **The late error that blamed the next command.** A line taken as
    /// done by silence used to leave the queue; its `~ERROR`, arriving after
    /// all, landed on whatever was sent next — a startup query, say, and a
    /// zone that exists was marked offline. The line keeps its place now.
    #[test]
    fn a_late_error_lands_on_its_own_command_not_the_next() {
        let t0 = Instant::now();
        let mut f = InFlight::default();
        f.push(Sent::command("caseta.99", "on", None), 1, t0);
        let gone = f.expire(t0 + Duration::from_secs(4));
        assert_eq!(gone.len(), 1, "reported done by silence");
        assert!(f.expire(t0 + Duration::from_secs(5)).is_empty(), "once");
        f.push(Sent::query(2), 1, t0 + Duration::from_secs(5));

        f.error("the bridge doesn't know that integration ID")
            .unwrap();
        let Some(Answered::Late(late)) = f.prompt() else {
            panic!("the refusal is told late, against its own command")
        };
        assert_eq!(late.hc_id.as_deref(), Some("caseta.99"));
        let Some(Answered::Done(q)) = f.prompt() else {
            panic!("the query is answered")
        };
        assert_eq!(q.query, Some(2));
        assert!(q.error.is_none(), "the query is not blamed");
    }

    /// A line taken as done whose prompt comes late, with no error, says
    /// nothing more.
    #[test]
    fn a_late_prompt_without_an_error_says_nothing() {
        let t0 = Instant::now();
        let mut f = InFlight::default();
        f.push(Sent::keepalive(), 1, t0);
        f.expire(t0 + Duration::from_secs(4));
        assert!(f.prompt().is_none());
        assert!(f.is_empty());
    }

    /// Lines never answered are given up on; until everything waiting has
    /// been answered, no error is matched to anything.
    #[test]
    fn after_giving_up_on_a_line_no_error_is_guessed_at() {
        let t0 = Instant::now();
        let mut f = InFlight::default();
        f.push(Sent::command("caseta.2", "on", None), 1, t0);
        let t1 = t0 + GIVE_UP_AFTER + Duration::from_secs(1);
        f.push(Sent::command("caseta.3", "on", None), 1, t1);
        f.expire(t1);
        assert!(f.is_unsure());
        assert!(f.error("refused").is_none(), "not matched");
        let Some(Answered::Done(s)) = f.prompt() else {
            panic!("answered")
        };
        assert!(s.error.is_none());
        assert!(!f.is_unsure(), "known again once nothing waits");
    }

    /// The zone's own level arriving answers its query by integration ID.
    #[test]
    fn a_query_answered_by_its_level_is_marked() {
        let t0 = Instant::now();
        let mut f = InFlight::default();
        f.push(Sent::query(7), 1, t0);
        f.heard_level(7);
        f.error("the bridge doesn't know that integration ID");
        let Some(Answered::Done(q)) = f.prompt() else {
            panic!("answered")
        };
        assert!(q.answered && q.error.is_some());
    }

    /// A scene is two lines; it is done, and failed, as a whole.
    #[test]
    fn a_command_of_two_lines_is_done_with_its_last() {
        let now = Instant::now();
        let mut f = InFlight::default();
        f.push(Sent::command("caseta.scene_1_9", "activate", None), 2, now);
        f.error("refused");
        assert!(f.prompt().is_none(), "one line still to go");
        let Some(Answered::Done(s)) = f.prompt() else {
            panic!("done")
        };
        assert_eq!(s.error.as_deref(), Some("refused"));
    }

    /// The bridge answers success with silence and a prompt; with no prompt
    /// at all the line is taken as done after a while.
    #[test]
    fn unanswered_lines_expire_as_done() {
        let now = Instant::now();
        let mut f = InFlight::default();
        f.push(Sent::keepalive(), 1, now);
        f.push(
            Sent::command("caseta.2", "on", None),
            1,
            now + Duration::from_secs(2),
        );
        let gone = f.expire(now + Duration::from_secs(4));
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].operation, "keepalive");
        assert!(!f.is_empty());
        assert_eq!(f.drain().len(), 1);
        assert!(f.is_empty());
    }
}
