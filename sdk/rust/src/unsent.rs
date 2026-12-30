//! Messages a failed connection took with it, sent again on the next one.
//!
//! When the connection fails, rumqttc moves what it had not finished into
//! `EventLoop::pending`: the publishes sent and not yet acknowledged, and
//! every request still in the client's queue. That is meant for a session the
//! broker resumes. A plugin's session is a new one each time, and on a new
//! session rumqttc empties `pending` as it connects, so all of it was lost
//! without a word: a device's state, a command's result, an alert. Through a
//! plugin runtime on another machine, every network hiccup cost some.
//!
//! [`Unsent`] takes the publishes out of `pending` when a poll fails, holds
//! them, and hands them back once the broker has accepted the next
//! connection. Call [`Unsent::after_poll`] after every poll of the event
//! loop, before anything else.
//!
//! - **Order is kept.** They go back through `pending`, which rumqttc sends
//!   before it reads the client's queue, so a held report is never sent after
//!   a newer one made since. One is handed back at a time, and only when
//!   rumqttc would otherwise read the queue: handed back all at once, more
//!   than rumqttc's in-flight window (100) would run it out of packet ids,
//!   and it keeps only one publish whose id is still taken.
//! - **A retained topic keeps its latest message only**: the older ones would
//!   be replaced the moment they arrived.
//! - **Nothing is retried for ever.** A publish larger than the limit the
//!   failure named is dropped (it is why the connection failed); one that
//!   was on the wire for [`MAX_SENDS`] connections that then failed is
//!   dropped as the likely cause; and no more than [`MAX_HELD`] are held.
//!   Each of these is logged.
//!
//! Subscribes stay where rumqttc put them: the plugin subscribes again on
//! every connect, and `sub_acks` counts the ones in `pending`.

use rumqttc::{ConnectionError, Event, EventLoop, Packet, Publish, QoS, Request};
use std::collections::{HashSet, VecDeque};
use tracing::{debug, error, info, warn};

/// How many failed connections a publish may be on the wire for before it is
/// given up: a message the broker hangs up on would otherwise cost every
/// connection from then on.
const MAX_SENDS: u8 = 3;

/// The most publishes held between connections. One failure leaves at most
/// rumqttc's in-flight window plus the client's queue (164 for a plugin);
/// more only pile up when connections keep failing before they are sent.
const MAX_HELD: usize = 1024;

#[derive(Debug)]
struct Held {
    publish: Publish,
    /// Connections this was on the wire for, unacknowledged, when they failed.
    sent: u8,
}

/// The publishes waiting for the next connection. One per event loop.
#[derive(Debug, Default)]
pub(crate) struct Unsent {
    /// To send, oldest first.
    waiting: VecDeque<Held>,
    /// Handed back to rumqttc on this connection. Looked up when it fails,
    /// to know how often each has been tried.
    handed_back: Vec<Held>,
    /// Whether the broker has accepted the connection the loop is on.
    connected: bool,
}

impl Unsent {
    /// How many publishes are held for a connection that is not there: what
    /// is lost if the plugin stops now. None once the broker has accepted
    /// the connection, since rumqttc then sends what is left here before
    /// anything from the client's queue, a goodbye and its DISCONNECT
    /// included.
    pub(crate) fn stranded(&self) -> usize {
        if self.connected {
            0
        } else {
            self.waiting.len()
        }
    }

    /// How many publishes are still to be handed back to rumqttc.
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Follow one poll of `eventloop`: take its unsent publishes when the
    /// poll failed, and hand one back when the connection is up and rumqttc
    /// is ready for it.
    pub(crate) fn after_poll(
        &mut self,
        plugin_id: &str,
        event: &Result<Event, ConnectionError>,
        eventloop: &mut EventLoop,
    ) {
        match event {
            Err(e) => {
                self.connected = false;
                self.take(plugin_id, &mut eventloop.pending, too_large_limit(e));
            }
            Ok(Event::Incoming(Packet::ConnAck(_))) => {
                self.connected = true;
                self.handed_back.clear();
                if !self.waiting.is_empty() {
                    info!(
                        plugin_id,
                        count = self.waiting.len(),
                        "Plugin {plugin_id} is connected again and sends the {} messages its last connection failed with, oldest first, before anything newer",
                        self.waiting.len()
                    );
                }
            }
            Ok(_) => {}
        }
        if self.connected {
            self.hand_back(
                &mut eventloop.pending,
                eventloop.state.inflight() >= eventloop.mqtt_options.inflight(),
                eventloop.state.collision.is_some(),
            );
        }
    }

    /// Take every publish out of `pending` (what rumqttc set aside when the
    /// connection failed) and hold it. `too_large` is the packet size limit,
    /// when exceeding it is why the connection failed.
    fn take(&mut self, plugin_id: &str, pending: &mut VecDeque<Request>, too_large: Option<usize>) {
        if !pending.iter().any(|r| matches!(r, Request::Publish(_))) {
            // Nothing new: a connection that could not be made, not one lost.
            return;
        }
        // Oldest first: what was on the wire, what was handed back and not
        // yet sent, what still waits here, what was in the client's queue.
        let mut on_wire = Vec::new();
        let mut handed = Vec::new();
        let mut queued = Vec::new();
        let mut kept = VecDeque::with_capacity(pending.len());
        for request in pending.drain(..) {
            let Request::Publish(publish) = request else {
                kept.push_back(request);
                continue;
            };
            let on_the_wire = publish.pkid != 0;
            let before = self
                .handed_back
                .iter()
                .position(|h| same_message(&h.publish, &publish))
                .map(|at| self.handed_back.swap_remove(at));
            let ours = before.is_some();
            let sent = before.map_or(0, |h| h.sent) + u8::from(on_the_wire);
            if let Some(max) = too_large.filter(|max| wire_size(&publish) > *max) {
                // `after_failure` has said the size and the limit; this says
                // which message it was.
                error!(
                    plugin_id,
                    topic = %publish.topic,
                    size = wire_size(&publish),
                    limit = max,
                    "Plugin {plugin_id} dropped its message on {}: at {} bytes it is larger than the {max} the connection allows, which is what ended the connection. It is not sent again; the plugin must send less on that topic",
                    publish.topic,
                    wire_size(&publish)
                );
                continue;
            }
            if sent >= MAX_SENDS {
                error!(
                    plugin_id,
                    topic = %publish.topic,
                    size = wire_size(&publish),
                    tries = sent,
                    "Plugin {plugin_id} dropped its message on {} ({} bytes): {sent} connections in a row failed with it sent and not acknowledged, so it is taken as what the broker hangs up on. It is not sent again; check the broker's log and its permissions for this plugin",
                    publish.topic,
                    wire_size(&publish)
                );
                continue;
            }
            let held = Held { publish, sent };
            if on_the_wire {
                on_wire.push(held);
            } else if ours {
                handed.push(held);
            } else {
                queued.push(held);
            }
        }
        *pending = kept;
        self.handed_back.clear();

        let taken = on_wire.len() + handed.len() + queued.len();
        let mut all: Vec<Held> = on_wire;
        all.extend(handed);
        all.extend(self.waiting.drain(..));
        all.extend(queued);

        // The latest message of each retained topic; the earlier ones go.
        let mut latest = HashSet::new();
        let before = all.len();
        let mut newest_first: Vec<Held> = all
            .into_iter()
            .rev()
            .filter(|h| !h.publish.retain || latest.insert(h.publish.topic.clone()))
            .collect();
        newest_first.reverse();
        let replaced = before - newest_first.len();
        self.waiting = newest_first.into();

        let dropped = self.trim();
        if dropped > 0 {
            error!(
                plugin_id,
                dropped,
                limit = MAX_HELD,
                "Plugin {plugin_id} dropped the {dropped} oldest messages it was holding for its next connection: more than {MAX_HELD} have piled up while its connections keep failing. Reports that are not kept by the broker went first; homeCore does not get them"
            );
        }
        warn!(
            plugin_id,
            taken,
            replaced,
            held = self.waiting.len(),
            "Plugin {plugin_id}'s connection failed with {taken} messages not sent or not acknowledged. {} are held and sent again, oldest first, when it has connected ({replaced} were replaced by a newer message on the same kept topic)",
            self.waiting.len()
        );
    }

    /// Bring `waiting` down to [`MAX_HELD`]: the oldest that the broker does
    /// not keep first, then the oldest. How many went.
    fn trim(&mut self) -> usize {
        let mut over = self.waiting.len().saturating_sub(MAX_HELD);
        let dropped = over;
        if over == 0 {
            return 0;
        }
        self.waiting.retain(|h| {
            if over > 0 && !h.publish.retain {
                over -= 1;
                return false;
            }
            true
        });
        self.waiting.drain(..over);
        dropped
    }

    /// Put the next held publish at the front of rumqttc's line, when rumqttc
    /// would otherwise read the client's queue: `pending` empty, room in
    /// flight and no packet id it is waiting to reuse. The same test rumqttc
    /// makes, so the queue is not read while anything older waits here.
    fn hand_back(&mut self, pending: &mut VecDeque<Request>, inflight_full: bool, collision: bool) {
        if !pending.is_empty() || inflight_full || collision {
            return;
        }
        let Some(mut held) = self.waiting.pop_front() else {
            return;
        };
        // A new session: a new packet id, and not a duplicate of anything
        // this broker session has seen.
        held.publish.pkid = 0;
        held.publish.dup = false;
        debug!(
            topic = %held.publish.topic,
            left = self.waiting.len(),
            "Sending a message the last connection failed with again"
        );
        pending.push_back(Request::Publish(held.publish.clone()));
        self.handed_back.push(held);
    }
}

/// The packet size limit, when a packet over it is why the poll failed.
fn too_large_limit(e: &ConnectionError) -> Option<usize> {
    match e {
        ConnectionError::MqttState(rumqttc::StateError::Deserialization(
            rumqttc::mqttbytes::Error::OutgoingPacketTooLarge { max, .. },
        )) => Some(*max),
        _ => None,
    }
}

/// The size of `publish` as a packet with its packet id, which is what
/// rumqttc holds against the limit. One still queued has no id yet.
fn wire_size(publish: &Publish) -> usize {
    let id_to_come = publish.qos != QoS::AtMostOnce && publish.pkid == 0;
    publish.size() + if id_to_come { 2 } else { 0 }
}

/// Whether `b` is `a` come back: the same message, whatever packet id and
/// duplicate flag it has picked up.
fn same_message(a: &Publish, b: &Publish) -> bool {
    a.topic == b.topic && a.retain == b.retain && a.qos == b.qos && a.payload == b.payload
}

#[cfg(test)]
mod tests {
    use super::*;

    fn publish(topic: &str, payload: &str, retain: bool, pkid: u16) -> Request {
        let mut p = Publish::new(topic, QoS::AtLeastOnce, payload);
        p.retain = retain;
        p.pkid = pkid;
        Request::Publish(p)
    }

    fn waiting(unsent: &Unsent) -> Vec<(String, String)> {
        unsent
            .waiting
            .iter()
            .map(|h| {
                (
                    h.publish.topic.clone(),
                    String::from_utf8_lossy(&h.publish.payload).into_owned(),
                )
            })
            .collect()
    }

    fn pair(topic: &str, payload: &str) -> (String, String) {
        (topic.to_string(), payload.to_string())
    }

    /// Everything handed back, in order, as if every publish were sent and
    /// acknowledged at once.
    fn drain(unsent: &mut Unsent) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut pending = VecDeque::new();
        loop {
            unsent.hand_back(&mut pending, false, false);
            match pending.pop_front() {
                Some(Request::Publish(p)) => {
                    assert_eq!(p.pkid, 0, "a new session gives a new packet id");
                    out.push((
                        p.topic.clone(),
                        String::from_utf8_lossy(&p.payload).into_owned(),
                    ));
                }
                Some(other) => panic!("only publishes are handed back, not {other:?}"),
                None => return out,
            }
        }
    }

    /// What rumqttc set aside when the connection failed was emptied on the
    /// next connect, so the publishes in it never reached homeCore. They are
    /// taken out, and the subscribes left for rumqttc and `sub_acks`.
    #[test]
    fn publishes_a_failed_connection_left_are_held_for_the_next_one() {
        let mut unsent = Unsent::default();
        let mut pending: VecDeque<Request> = VecDeque::from([
            publish("homecore/devices/hue/a/cmd/result", "done", false, 7),
            Request::Subscribe(rumqttc::Subscribe::new(
                "homecore/devices/hue/a/cmd",
                QoS::AtLeastOnce,
            )),
            publish("homecore/devices/hue/a/state", "{}", true, 0),
        ]);
        unsent.take("plugin.hue", &mut pending, None);
        assert_eq!(pending.len(), 1);
        assert!(matches!(pending[0], Request::Subscribe(_)));
        assert_eq!(
            drain(&mut unsent),
            vec![
                pair("homecore/devices/hue/a/cmd/result", "done"),
                pair("homecore/devices/hue/a/state", "{}"),
            ]
        );
    }

    #[test]
    fn a_kept_topic_is_sent_again_with_its_latest_message_only() {
        let mut unsent = Unsent::default();
        let mut pending = VecDeque::from([
            publish("homecore/devices/hue/a/state", "1", true, 3),
            publish("homecore/devices/hue/a/state/partial", "p1", false, 4),
            publish("homecore/devices/hue/b/state", "b", true, 0),
            publish("homecore/devices/hue/a/state", "2", true, 0),
            publish("homecore/devices/hue/a/state/partial", "p2", false, 0),
        ]);
        unsent.take("plugin.hue", &mut pending, None);
        // Both partials (the broker keeps neither), one state for `a`: the
        // latest, in its own place.
        assert_eq!(
            waiting(&unsent),
            vec![
                pair("homecore/devices/hue/a/state/partial", "p1"),
                pair("homecore/devices/hue/b/state", "b"),
                pair("homecore/devices/hue/a/state", "2"),
                pair("homecore/devices/hue/a/state/partial", "p2"),
            ]
        );
    }

    /// Nothing is handed back before the broker accepts the connection:
    /// rumqttc empties `pending` as a new session starts.
    #[test]
    fn held_publishes_wait_for_the_connack() {
        let mut opts = rumqttc::MqttOptions::new("plugin.unsent-test", "127.0.0.1", 1);
        opts.set_clean_session(true);
        let mut eventloop = EventLoop::new(opts, 8);
        let mut unsent = Unsent::default();
        eventloop
            .pending
            .push_back(publish("t/state", "1", true, 1));
        unsent.after_poll(
            "plugin.x",
            &Err(ConnectionError::RequestsDone),
            &mut eventloop,
        );
        assert!(eventloop.pending.is_empty());
        // A connection that cannot be made changes nothing.
        unsent.after_poll(
            "plugin.x",
            &Err(ConnectionError::RequestsDone),
            &mut eventloop,
        );
        assert!(eventloop.pending.is_empty());
        assert_eq!(unsent.waiting.len(), 1);

        let connack = Ok(Event::Incoming(Packet::ConnAck(rumqttc::ConnAck::new(
            rumqttc::ConnectReturnCode::Success,
            false,
        ))));
        unsent.after_poll("plugin.x", &connack, &mut eventloop);
        assert_eq!(eventloop.pending.len(), 1);
        assert!(unsent.waiting.is_empty());
    }

    /// One at a time, and none while rumqttc cannot take a request: more
    /// than its in-flight window at once runs it out of packet ids, and of
    /// two publishes whose id is still taken it keeps only the second.
    #[test]
    fn held_publishes_go_back_one_at_a_time_and_only_when_rumqttc_is_ready() {
        let mut unsent = Unsent::default();
        let mut pending: VecDeque<Request> = (0..3)
            .map(|n| publish(&format!("t/{n}"), "x", false, 0))
            .collect();
        unsent.take("plugin.x", &mut pending, None);

        unsent.hand_back(&mut pending, true, false);
        assert!(pending.is_empty(), "the in-flight window is full");
        unsent.hand_back(&mut pending, false, true);
        assert!(pending.is_empty(), "a packet id is waited for");

        unsent.hand_back(&mut pending, false, false);
        unsent.hand_back(&mut pending, false, false);
        assert_eq!(pending.len(), 1, "the first is still in line");
        pending.clear();
        unsent.hand_back(&mut pending, false, false);
        assert_eq!(pending.len(), 1);
        assert_eq!(unsent.waiting.len(), 1);
    }

    /// A second failure before everything was sent again: the order the
    /// plugin made them in is still the order they are sent in.
    #[test]
    fn a_second_failure_keeps_the_order() {
        let mut unsent = Unsent::default();
        let mut pending = VecDeque::from([
            publish("t/1", "x", false, 0),
            publish("t/2", "x", false, 0),
            publish("t/3", "x", false, 0),
        ]);
        unsent.take("plugin.x", &mut pending, None);
        // t/1 went out and was not acknowledged; t/2 was handed back and not
        // yet sent; t/3 still waits; t/4 is new in the client's queue.
        unsent.hand_back(&mut pending, false, false);
        pending.clear();
        unsent.hand_back(&mut pending, false, false);
        pending.push_back(publish("t/1", "x", false, 9));
        pending.push_back(publish("t/4", "x", false, 0));
        unsent.take("plugin.x", &mut pending, None);
        assert_eq!(
            waiting(&unsent),
            vec![
                pair("t/1", "x"),
                pair("t/2", "x"),
                pair("t/3", "x"),
                pair("t/4", "x"),
            ]
        );
    }

    /// A message the connection cannot carry is why it failed. Sent again,
    /// it would fail every connection from then on.
    #[test]
    fn the_publish_too_large_for_the_connection_is_dropped_not_sent_again() {
        let mut unsent = Unsent::default();
        let big = "x".repeat(2000);
        let mut pending = VecDeque::from([
            publish("t/small", "x", false, 0),
            publish("t/big", &big, false, 5),
        ]);
        let e = ConnectionError::MqttState(rumqttc::StateError::Deserialization(
            rumqttc::mqttbytes::Error::OutgoingPacketTooLarge {
                pkt_size: 2012,
                max: 1024,
            },
        ));
        unsent.take("plugin.x", &mut pending, too_large_limit(&e));
        assert_eq!(waiting(&unsent), vec![pair("t/small", "x")]);
    }

    /// A message the broker hangs up on (one it does not allow, say) is on
    /// the wire, unacknowledged, each time the connection fails. It is given
    /// up after three, not sent for ever.
    #[test]
    fn a_publish_that_keeps_failing_the_connection_is_given_up() {
        let mut unsent = Unsent::default();
        let mut pending = VecDeque::from([publish("t/poison", "x", false, 1)]);
        unsent.take("plugin.x", &mut pending, None);
        for round in 2..=MAX_SENDS {
            assert_eq!(unsent.waiting.len(), 1, "still held before round {round}");
            unsent.hand_back(&mut pending, false, false);
            // rumqttc sent it (a packet id) and the connection failed.
            let Some(Request::Publish(mut p)) = pending.pop_front() else {
                panic!("handed back");
            };
            p.pkid = 1;
            pending.push_back(Request::Publish(p));
            unsent.take("plugin.x", &mut pending, None);
        }
        assert!(unsent.waiting.is_empty());
        assert!(unsent.handed_back.is_empty());
    }

    /// One that was never on the wire is not counted against: a queue that
    /// fails to drain is the connection's doing, not the message's.
    #[test]
    fn a_publish_that_was_never_sent_is_kept_however_often_the_connection_fails() {
        let mut unsent = Unsent::default();
        let mut pending = VecDeque::from([publish("t/queued", "x", false, 0)]);
        for _ in 0..10 {
            unsent.take("plugin.x", &mut pending, None);
            unsent.hand_back(&mut pending, false, false);
        }
        unsent.take("plugin.x", &mut pending, None);
        assert_eq!(waiting(&unsent), vec![pair("t/queued", "x")]);
    }

    /// A plugin asked to stop while it held messages for a connection it did
    /// not have went without a word about them. The count is what its
    /// stopping says; with the connection up there is nothing to say, as
    /// they are sent ahead of the goodbye.
    #[test]
    fn what_is_held_with_no_connection_is_counted_as_stranded() {
        let mut opts = rumqttc::MqttOptions::new("plugin.unsent-test", "127.0.0.1", 1);
        opts.set_clean_session(true);
        let mut eventloop = EventLoop::new(opts, 8);
        let mut unsent = Unsent::default();
        assert_eq!(unsent.stranded(), 0);
        eventloop.pending.extend([
            publish("t/1", "x", false, 1),
            publish("t/2", "x", false, 0),
            publish("t/3", "x", false, 0),
        ]);
        unsent.after_poll(
            "plugin.x",
            &Err(ConnectionError::RequestsDone),
            &mut eventloop,
        );
        assert_eq!(unsent.stranded(), 3);

        let connack = Ok(Event::Incoming(Packet::ConnAck(rumqttc::ConnAck::new(
            rumqttc::ConnectReturnCode::Success,
            false,
        ))));
        unsent.after_poll("plugin.x", &connack, &mut eventloop);
        assert_eq!(unsent.stranded(), 0, "connected: they go before a goodbye");
        assert_eq!(unsent.waiting(), 2, "one is with rumqttc, two to follow");
    }

    #[test]
    fn no_more_than_the_limit_is_held_and_kept_topics_are_the_last_to_go() {
        let mut unsent = Unsent::default();
        let mut pending: VecDeque<Request> = (0..MAX_HELD + 10)
            .map(|n| publish(&format!("t/event/{n}"), "x", false, 0))
            .collect();
        pending.push_front(publish("t/state", "kept", true, 0));
        unsent.take("plugin.x", &mut pending, None);
        assert_eq!(unsent.waiting.len(), MAX_HELD);
        let held = waiting(&unsent);
        assert_eq!(held[0], pair("t/state", "kept"));
        assert_eq!(held[1], pair("t/event/11", "x"));
    }
}
