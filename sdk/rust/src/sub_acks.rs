//! Whether the broker accepted each subscription, by topic.
//!
//! A broker that checks topics (Mosquitto with homeCore's permissions) can
//! refuse a subscription. The refusal comes back in the SUBACK by packet id
//! only, and rumqttc keeps nothing that maps that id to topics, so a refused
//! subscription went unnoticed: the plugin simply never heard its commands.
//!
//! The ledger matches them up. Every subscribe goes through
//! [`Ledger::subscribe`], which records the topic and queues the request
//! under one lock, so the ledger's order is the request queue's order. Then,
//! from the event loop ([`Ledger::observe`]):
//!
//! - a SUBSCRIBE going out takes the next topic and is remembered by its
//!   packet id;
//! - its SUBACK says, per topic, accepted or refused;
//! - when the connection fails, rumqttc moves the requests it hadn't sent
//!   into `EventLoop::pending`. The subscribes among them are the oldest
//!   queued, so that many topics are set aside; on a new session rumqttc
//!   drops `pending` and they are dropped too (the plugin subscribes again
//!   on every connect), and on a resumed one they go out first, so they go
//!   back to the front.

use rumqttc::SubscribeReasonCode;
use rumqttc::{AsyncClient, ClientError, ConnectionError, Event, Outgoing, Packet, QoS, Request};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

#[derive(Debug, Default)]
struct Book {
    /// Topics whose SUBSCRIBE is queued, in queue order.
    queued: VecDeque<String>,
    /// Topics whose SUBSCRIBE rumqttc set aside when the connection failed.
    set_aside: VecDeque<String>,
    /// Subscribes `pending` held when last counted.
    counted: usize,
    /// SUBSCRIBEs sent and not yet answered, by packet id.
    sent: HashMap<u16, String>,
}

/// What a SUBACK said about a topic.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Accepted(String),
    Refused(String),
}

#[derive(Debug, Default)]
pub(crate) struct Ledger {
    book: Mutex<Book>,
    /// Held from recording a topic until its request is queued.
    send: tokio::sync::Mutex<()>,
}

impl Ledger {
    /// Subscribe, recording the topic so the broker's answer can be read.
    pub(crate) async fn subscribe(
        &self,
        client: &AsyncClient,
        topic: &str,
        qos: QoS,
    ) -> Result<(), ClientError> {
        let _turn = self.send.lock().await;
        self.book().queued.push_back(topic.to_string());
        let sent = client.subscribe(topic, qos).await;
        if sent.is_err() {
            // Never queued: nothing will go out for it.
            self.book().queued.pop_back();
        }
        sent
    }

    fn book(&self) -> std::sync::MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Follow one event of the plugin's event loop. `pending` is the event
    /// loop's `pending` queue as the event left it.
    pub(crate) fn observe(
        &self,
        event: &Result<Event, ConnectionError>,
        pending: &VecDeque<Request>,
    ) -> Vec<Answer> {
        let mut book = self.book();
        match event {
            Ok(Event::Incoming(Packet::ConnAck(ack))) => {
                let set_aside = std::mem::take(&mut book.set_aside);
                if ack.session_present {
                    // rumqttc sends what it set aside before anything new.
                    for topic in set_aside.into_iter().rev() {
                        book.queued.push_front(topic);
                    }
                }
                book.counted = count_subscribes(pending);
                Vec::new()
            }
            Ok(Event::Outgoing(Outgoing::Subscribe(pkid))) => {
                if let Some(topic) = book.queued.pop_front() {
                    book.sent.insert(*pkid, topic);
                }
                Vec::new()
            }
            Ok(Event::Incoming(Packet::SubAck(ack))) => {
                let Some(topic) = book.sent.remove(&ack.pkid) else {
                    return Vec::new();
                };
                // One topic per SUBSCRIBE, so one code.
                let refused = ack
                    .return_codes
                    .iter()
                    .any(|c| matches!(c, SubscribeReasonCode::Failure));
                vec![if refused {
                    Answer::Refused(topic)
                } else {
                    Answer::Accepted(topic)
                }]
            }
            Err(_) => {
                // Sent and unanswered: the answer won't come on this
                // connection, and the plugin subscribes again on the next.
                book.sent.clear();
                let now = count_subscribes(pending);
                let new = now.saturating_sub(book.counted);
                for _ in 0..new {
                    if let Some(topic) = book.queued.pop_front() {
                        book.set_aside.push_back(topic);
                    }
                }
                book.counted = now;
                Vec::new()
            }
            Ok(_) => Vec::new(),
        }
    }
}

fn count_subscribes(pending: &VecDeque<Request>) -> usize {
    pending
        .iter()
        .filter(|r| matches!(r, Request::Subscribe(_)))
        .count()
}

#[cfg(test)]
// The helpers build rumqttc's own `poll` result, whose error is large.
#[allow(clippy::result_large_err)]
mod tests {
    use super::*;
    use rumqttc::{ConnAck, ConnectReturnCode, StateError, SubAck, Subscribe};

    fn connack(session_present: bool) -> Result<Event, ConnectionError> {
        Ok(Event::Incoming(Packet::ConnAck(ConnAck {
            session_present,
            code: ConnectReturnCode::Success,
        })))
    }
    fn out(pkid: u16) -> Result<Event, ConnectionError> {
        Ok(Event::Outgoing(Outgoing::Subscribe(pkid)))
    }
    fn suback(pkid: u16, ok: bool) -> Result<Event, ConnectionError> {
        let code = if ok {
            SubscribeReasonCode::Success(QoS::AtLeastOnce)
        } else {
            SubscribeReasonCode::Failure
        };
        Ok(Event::Incoming(Packet::SubAck(SubAck::new(
            pkid,
            vec![code],
        ))))
    }
    fn failed() -> Result<Event, ConnectionError> {
        Err(ConnectionError::MqttState(StateError::AwaitPingResp))
    }
    fn sub(topic: &str) -> Request {
        Request::Subscribe(Subscribe::new(topic, QoS::AtLeastOnce))
    }
    async fn queue(ledger: &Ledger, topics: &[&str]) -> flume::Receiver<Request> {
        let (tx, rx) = flume::unbounded();
        let client = AsyncClient::from_senders(tx);
        for t in topics {
            ledger
                .subscribe(&client, t, QoS::AtLeastOnce)
                .await
                .unwrap();
        }
        rx
    }

    #[tokio::test]
    async fn each_answer_names_its_topic() {
        let ledger = Ledger::default();
        let _rx = queue(&ledger, &["a/cmd", "b/cmd"]).await;
        let none = VecDeque::new();
        ledger.observe(&connack(false), &none);
        ledger.observe(&out(1), &none);
        ledger.observe(&out(2), &none);
        assert_eq!(
            ledger.observe(&suback(2, false), &none),
            [Answer::Refused("b/cmd".into())]
        );
        assert_eq!(
            ledger.observe(&suback(1, true), &none),
            [Answer::Accepted("a/cmd".into())]
        );
    }

    /// The connection drops with "a" sent, "b" and "c" unsent: rumqttc set
    /// "b" and "c" aside and, on a new session, drops them. "d" queued after
    /// the drop goes out on the new connection and is still told apart.
    #[tokio::test]
    async fn subscribes_dropped_with_the_connection_dont_shift_the_rest() {
        let ledger = Ledger::default();
        let _rx = queue(&ledger, &["a", "b", "c"]).await;
        let none = VecDeque::new();
        ledger.observe(&connack(false), &none);
        ledger.observe(&out(1), &none);
        let set_aside = VecDeque::from([sub("b"), sub("c")]);
        ledger.observe(&failed(), &set_aside);
        // A failed reconnect: nothing more set aside.
        ledger.observe(&failed(), &set_aside);
        let _rx2 = queue(&ledger, &["d"]).await;
        ledger.observe(&connack(false), &none);
        ledger.observe(&out(7), &none);
        assert_eq!(
            ledger.observe(&suback(7, false), &none),
            [Answer::Refused("d".into())]
        );
        // "a"'s answer never comes; a late one for its id is ignored.
        assert!(ledger.observe(&suback(1, true), &none).is_empty());
    }

    /// On a resumed session rumqttc sends what it set aside first.
    #[tokio::test]
    async fn a_resumed_session_sends_the_set_aside_first() {
        let ledger = Ledger::default();
        let _rx = queue(&ledger, &["a", "b"]).await;
        let none = VecDeque::new();
        ledger.observe(&connack(false), &none);
        let set_aside = VecDeque::from([sub("a"), sub("b")]);
        ledger.observe(&failed(), &set_aside);
        let _rx2 = queue(&ledger, &["c"]).await;
        ledger.observe(&connack(true), &set_aside);
        ledger.observe(&out(3), &none);
        ledger.observe(&out(4), &none);
        ledger.observe(&out(5), &none);
        assert_eq!(
            ledger.observe(&suback(3, false), &none),
            [Answer::Refused("a".into())]
        );
        assert_eq!(
            ledger.observe(&suback(5, false), &none),
            [Answer::Refused("c".into())]
        );
    }
}
