//! A `tracing_subscriber::Layer` that forwards formatted log events into a
//! `tokio::sync::broadcast` channel and keeps a fixed-size ring buffer of
//! recent lines for late subscribers.

use hc_types::LogLine;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use tokio::sync::broadcast;
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

pub type LogRing = Arc<Mutex<VecDeque<LogLine>>>;
pub type LogSender = broadcast::Sender<LogLine>;

pub struct BroadcastLayer {
    tx: broadcast::Sender<LogLine>,
    ring: LogRing,
    capacity: usize,
}

impl BroadcastLayer {
    pub fn new(capacity: usize) -> (Self, broadcast::Sender<LogLine>, LogRing) {
        let (tx, _) = broadcast::channel(2048);
        let ring = Arc::new(Mutex::new(VecDeque::with_capacity(capacity)));
        // Counted from the first line, so sequences start at 1 with the
        // process.
        counters().push(Counter::new(&ring, &tx, 0));
        let layer = Self {
            tx: tx.clone(),
            ring: ring.clone(),
            capacity,
        };
        (layer, tx, ring)
    }
}

impl<S: Subscriber> Layer<S> for BroadcastLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        // Masked before anyone can read it: the stream, /logs, /diagnostics.
        let line = line_from_event(event).redacted();

        // Into the ring and out to live subscribers under one lock, so a
        // reader that takes the lock to subscribe and copy the ring
        // ([`subscribe_with_history`]) gets every line once: in its copy or
        // on its receiver, never both and never neither. Sending never
        // waits.
        //
        // A poisoned lock (a panic while logging) is taken anyway and its
        // mark cleared: the lines are whole, and a ring that stopped taking
        // lines while they were still sent would put the sequence numbers
        // ([`sequenced_snapshot`]) out of step with what it holds.
        let mut ring = self.ring.lock().unwrap_or_else(|e| {
            self.ring.clear_poison();
            e.into_inner()
        });
        if ring.len() >= self.capacity {
            ring.pop_front();
        }
        ring.push_back(line.clone());
        // No subscribers is the usual case, not a failure.
        let _ = self.tx.send(line);
    }
}

/// The last `history` lines kept, and a receiver for every line after them.
///
/// Taken together under the ring's lock, which the layer holds while it adds
/// a line and sends it. Copying the ring first and subscribing afterwards
/// lost every line logged in between: a log stream sent its history, which
/// can take a while on a slow connection, and only then began to listen.
pub fn subscribe_with_history(
    ring: &LogRing,
    tx: &LogSender,
    history: usize,
) -> (Vec<LogLine>, broadcast::Receiver<LogLine>) {
    // A poisoned lock still holds the lines: a panic while logging must not
    // cost the reader the log that says why.
    let ring = ring.lock().unwrap_or_else(|e| e.into_inner());
    let rx = tx.subscribe();
    let start = ring.len().saturating_sub(history);
    (ring.iter().skip(start).cloned().collect(), rx)
}

/// The ring's lines with their sequence numbers, as [`sequenced_snapshot`]
/// returns them.
#[derive(Debug, Clone)]
pub struct Sequenced {
    /// Names this run of the process. Sequences start again at 1 when
    /// homeCore restarts, so a reader holding a sequence from another run
    /// must start over.
    pub boot_id: String,
    /// The sequence of the newest line ever added: 0 before the first.
    pub latest_seq: u64,
    /// Each line the ring holds with its sequence, oldest first. Sequences
    /// are consecutive: the first is `latest_seq - lines.len() + 1`.
    pub lines: Vec<(u64, LogLine)>,
}

/// The ring's lines, each with its sequence number: 1 for the first line
/// added, one more for each after it, in the order they reached the ring
/// (which is not always the order of their timestamps: a plugin's line
/// carries the time the plugin wrote it).
///
/// A reader following the log used to ask for lines after a time, a few
/// seconds back, and skip what it had seen: a line that reached homeCore
/// later than that was never shown, and two equal lines with one timestamp
/// were shown once. "Lines after sequence N" has neither problem.
///
/// The ring is a plain queue shared with the state bridge, which adds
/// plugins' lines to it, so the count is not kept in it. Every line added is
/// also sent on `tx` under the ring's lock, by the layer and by the bridge;
/// a receiver kept here per ring counts them (lines it was too slow for are
/// reported by number, so the count stays exact). The line at index `i` then
/// has sequence `count - len + i + 1`. `tx` must be the sender the ring's
/// lines are sent on.
pub fn sequenced_snapshot(ring: &LogRing, tx: &LogSender) -> Sequenced {
    // Counters first, then the ring: writers take only the ring's lock.
    let mut counters = counters();
    counters.retain(|c| c.ring.strong_count() > 0);
    // A poisoned lock still holds the lines.
    let lines = ring.lock().unwrap_or_else(|e| e.into_inner());
    let at = match counters
        .iter()
        .position(|c| std::ptr::eq(c.ring.as_ptr(), Arc::as_ptr(ring)))
    {
        Some(at) => at,
        None => {
            // A ring not made by [`BroadcastLayer::new`]: what it holds now
            // are its first lines.
            counters.push(Counter::new(ring, tx, lines.len() as u64));
            counters.len() - 1
        }
    };
    let counter = &mut counters[at];
    counter.catch_up();
    let latest_seq = counter.count;
    let first = latest_seq.saturating_sub(lines.len() as u64) + 1;
    Sequenced {
        boot_id: boot_id().to_string(),
        latest_seq,
        lines: lines
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, line)| (first + i as u64, line))
            .collect(),
    }
}

/// How many lines one ring has been given, counted off its broadcast.
struct Counter {
    ring: Weak<Mutex<VecDeque<LogLine>>>,
    rx: broadcast::Receiver<LogLine>,
    count: u64,
}

impl Counter {
    /// Call with the ring's lock held, or before the ring is shared.
    fn new(ring: &LogRing, tx: &LogSender, count: u64) -> Self {
        Self {
            ring: Arc::downgrade(ring),
            rx: tx.subscribe(),
            count,
        }
    }

    /// Count every line sent since the last call. Call with the ring's lock
    /// held, so no line is added meanwhile.
    fn catch_up(&mut self) {
        use broadcast::error::TryRecvError;
        loop {
            match self.rx.try_recv() {
                Ok(_) => self.count += 1,
                // More were sent than the channel keeps: it says how many
                // went by, and the rest are still to read.
                Err(TryRecvError::Lagged(missed)) => self.count += missed,
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
    }
}

fn counters() -> std::sync::MutexGuard<'static, Vec<Counter>> {
    static COUNTERS: Mutex<Vec<Counter>> = Mutex::new(Vec::new());
    // Only counts and receivers: whole after a panic elsewhere.
    COUNTERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// This run of the process, for [`Sequenced::boot_id`]: when it started, and
/// its process id.
fn boot_id() -> &'static str {
    static BOOT_ID: OnceLock<String> = OnceLock::new();
    BOOT_ID.get_or_init(|| {
        format!(
            "{:x}-{:x}",
            chrono::Utc::now().timestamp_micros(),
            std::process::id()
        )
    })
}

/// A tracing event as a [`LogLine`], stamped now.
pub(crate) fn line_from_event(event: &Event<'_>) -> LogLine {
    let meta = event.metadata();
    let mut visitor = FieldVisitor::default();
    event.record(&mut visitor);
    LogLine {
        timestamp: chrono::Utc::now(),
        level: meta.level().to_string(),
        target: meta.target().to_string(),
        message: visitor.message,
        fields: if visitor.fields.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::Value::Object(visitor.fields)
        },
    }
}

#[derive(Default)]
struct FieldVisitor {
    message: String,
    fields: serde_json::Map<String, serde_json::Value>,
}

impl tracing::field::Visit for FieldVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields.insert(
                field.name().to_string(),
                serde_json::Value::String(value.to_string()),
            );
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let s = format!("{value:?}");
        if field.name() == "message" {
            self.message = s;
        } else {
            self.fields
                .insert(field.name().to_string(), serde_json::Value::String(s));
        }
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.fields
            .insert(field.name().to_string(), serde_json::Value::Bool(value));
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.fields.insert(
            field.name().to_string(),
            serde_json::Value::Number(value.into()),
        );
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.fields.insert(
            field.name().to_string(),
            serde_json::Value::Number(value.into()),
        );
    }

    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        if let Some(n) = serde_json::Number::from_f64(value) {
            self.fields
                .insert(field.name().to_string(), serde_json::Value::Number(n));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    /// A log stream copied the ring, sent that history, and only then
    /// subscribed: a line logged in between was in neither. Taken together,
    /// every line is in the history or on the receiver, once.
    #[test]
    fn history_and_the_live_tail_meet_with_no_line_lost_or_doubled() {
        let (layer, tx, ring) = BroadcastLayer::new(100);
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("one");
            tracing::info!("two");
            let (history, mut rx) = subscribe_with_history(&ring, &tx, 10);
            // Logged while the history is still on its way out.
            tracing::info!("three");

            let said: Vec<_> = history.iter().map(|l| l.message.as_str()).collect();
            assert_eq!(said, ["one", "two"]);
            assert_eq!(rx.try_recv().unwrap().message, "three");
            assert!(rx.try_recv().is_err(), "nothing from the history again");

            // Only as much history as asked for.
            let (history, _rx) = subscribe_with_history(&ring, &tx, 1);
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].message, "three");
        });
    }

    fn plain(message: &str) -> LogLine {
        LogLine {
            timestamp: chrono::Utc::now(),
            level: "INFO".into(),
            target: "t".into(),
            message: message.into(),
            fields: serde_json::Value::Null,
        }
    }

    /// Lines had no number, only a time, and a reader could not ask for
    /// "everything after the last one I have". Each line has a sequence, one
    /// more than the line before it, and keeps it when older lines leave the
    /// ring.
    #[test]
    fn every_line_has_the_next_sequence_and_keeps_it_as_the_ring_turns() {
        let (layer, tx, ring) = BroadcastLayer::new(3);
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            assert_eq!(sequenced_snapshot(&ring, &tx).latest_seq, 0);
            tracing::info!("one");
            tracing::info!("two");
            let got = sequenced_snapshot(&ring, &tx);
            assert_eq!(got.latest_seq, 2);
            let said: Vec<_> = got
                .lines
                .iter()
                .map(|(seq, l)| (*seq, l.message.as_str()))
                .collect();
            assert_eq!(said, [(1, "one"), (2, "two")]);

            // Two equal lines are two lines.
            tracing::info!("two");
            tracing::info!("four");
            let got = sequenced_snapshot(&ring, &tx);
            let said: Vec<_> = got
                .lines
                .iter()
                .map(|(seq, l)| (*seq, l.message.as_str()))
                .collect();
            assert_eq!(said, [(2, "two"), (3, "two"), (4, "four")]);
            assert_eq!(got.boot_id, sequenced_snapshot(&ring, &tx).boot_id);
            assert!(!got.boot_id.is_empty());
        });
    }

    /// The count is read off the broadcast, which keeps 2048 lines: more than
    /// that between two reads must still be counted, each once.
    #[test]
    fn sequences_stay_exact_when_more_lines_pass_than_the_broadcast_keeps() {
        let (layer, tx, ring) = BroadcastLayer::new(10);
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..5000 {
                tracing::info!("tick");
            }
            tracing::info!("last");
            let got = sequenced_snapshot(&ring, &tx);
            assert_eq!(got.latest_seq, 5001);
            assert_eq!(got.lines.len(), 10);
            assert_eq!(got.lines[0].0, 4992);
            let (seq, line) = got.lines.last().unwrap();
            assert_eq!((*seq, line.message.as_str()), (5001, "last"));
        });
    }

    /// The state bridge adds plugins' lines itself: into the queue and onto
    /// the broadcast under the ring's lock. They are counted like core's own.
    /// So are the lines of a ring first read with lines already in it.
    #[test]
    fn lines_added_by_hand_under_the_lock_are_sequenced_too() {
        let (tx, _) = broadcast::channel(16);
        let ring: LogRing = Arc::new(Mutex::new(VecDeque::new()));
        let add = |message: &str| {
            let mut r = ring.lock().unwrap();
            r.push_back(plain(message));
            let _ = tx.send(plain(message));
        };
        add("before anyone read");
        assert_eq!(sequenced_snapshot(&ring, &tx).latest_seq, 1);
        add("from a plugin");
        add("from a plugin");
        let got = sequenced_snapshot(&ring, &tx);
        let seqs: Vec<u64> = got.lines.iter().map(|(seq, _)| *seq).collect();
        assert_eq!(seqs, [1, 2, 3]);

        // Another ring has its own count.
        let (tx2, _) = broadcast::channel(16);
        let ring2: LogRing = Arc::new(Mutex::new(VecDeque::new()));
        assert_eq!(sequenced_snapshot(&ring2, &tx2).latest_seq, 0);
    }
}
