/*
 *  Copyright (C) 2026 Michael Bachmann
 *
 *  This program is free software: you can redistribute it and/or modify
 *  it under the terms of the GNU Affero General Public License as published by
 *  the Free Software Foundation, either version 3 of the License, or
 *  (at your option) any later version.
 *
 *  This program is distributed in the hope that it will be useful,
 *  but WITHOUT ANY WARRANTY; without even the implied warranty of
 *  MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 *  GNU Affero General Public License for more details.
 *
 *  You should have received a copy of the GNU Affero General Public License
 *  along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

//! How the streams of the virtual sound card are doing, for NMOS controllers (BCP-008-01 and
//! BCP-008-02).
//!
//! The health of a stream is worked out from the statistics the virtual sound card publishes in
//! worterbuch, the links of the network interfaces and the status of the media clock.

use aes67_rs::{formats::SessionId, legs::Leg, nic::link_up};
use aes67_rs_nmos::{
    NodeDescription,
    status::{Condition, Counter, CounterKind, StreamStatus, StreamStatuses, Synchronization},
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use tokio::{select, sync::watch};
use tosub::Subsystem;
use tracing::warn;
use worterbuch_client::{PStateEvent, Value, Worterbuch, topic};

/// How often links are checked.
const CHECK_INTERVAL: Duration = Duration::from_millis(500);
/// Statistics arriving within this time are evaluated together.
const DEBOUNCE: Duration = Duration::from_millis(50);
/// How long a problem that is only visible as a growing counter is considered to last. Counters are
/// published once per second at most.
const PROBLEM_DURATION: Duration = Duration::from_secs(2);
/// A sender that has nothing to send for this long gets no audio.
const NO_AUDIO_TIMEOUT: Duration = Duration::from_millis(2500);
/// A receiver may be muted for this long without a problem, e.g. when its stream stops, which mutes it
/// before the missing packets are noticed.
const MUTED_TIMEOUT: Duration = Duration::from_secs(1);

/// Keep `tx` up to date with the state of the streams in the description.
pub(crate) async fn run(
    subsys: Subsystem,
    app_id: String,
    wb: Worterbuch,
    mut description: watch::Receiver<Option<NodeDescription>>,
    tx: watch::Sender<StreamStatuses>,
) {
    let (mut subscriptions, mut ids) = (Vec::new(), Vec::new());
    for topic in ["rx", "tx", "clock"] {
        let pattern = topic!(app_id, topic, "#");
        match wb
            .psubscribe_generic(pattern, false, false, false, None)
            .await
        {
            Ok((rx, id)) => {
                subscriptions.push(rx);
                ids.push(id);
            }
            Err(e) => {
                warn!("Could not follow the statistics, NMOS monitors will not work: {e}");
                break;
            }
        }
    }
    let mut stats = Stats::new(&app_id);
    let mut tracker = Tracker::default();
    let mut check = tokio::time::interval(CHECK_INTERVAL);
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let current = description.borrow_and_update().clone();
        if let Some(description) = current {
            let statuses = tracker.statuses(&description, &stats, link_up, Instant::now());
            tx.send_if_modified(|current| {
                let changed = *current != statuses;
                if changed {
                    *current = statuses;
                }
                changed
            });
        }

        let [rx, tx, clock] = &mut subscriptions[..] else {
            break;
        };
        let event = select! {
            event = rx.recv() => event,
            event = tx.recv() => event,
            event = clock.recv() => event,
            changed = description.changed() => {
                if changed.is_err() {
                    break;
                }
                continue;
            },
            _ = check.tick() => continue,
            _ = subsys.shutdown_requested() => break,
        };
        let Some(event) = event else {
            break;
        };
        stats.process(event);
        tokio::time::sleep(DEBOUNCE).await;
        for subscription in &mut subscriptions {
            while let Ok(event) = subscription.try_recv() {
                stats.process(event);
            }
        }
    }

    // an event for a dropped subscription would end the connection, which others share
    for id in ids {
        wb.unsubscribe_async(id).await.ok();
    }
}

/// The published statistics, by their keys without the application's id.
struct Stats {
    prefix: String,
    values: HashMap<String, Value>,
}

impl Stats {
    fn new(app_id: &str) -> Self {
        Self {
            prefix: topic!(app_id, ""),
            values: HashMap::new(),
        }
    }

    fn process(&mut self, event: PStateEvent) {
        match event {
            PStateEvent::KeyValuePairs(kvps) => {
                for kvp in kvps {
                    if let Some(key) = kvp.key.strip_prefix(&self.prefix) {
                        self.values.insert(key.to_owned(), kvp.value);
                    }
                }
            }
            PStateEvent::Deleted(kvps) => {
                for kvp in kvps {
                    if let Some(key) = kvp.key.strip_prefix(&self.prefix) {
                        self.values.remove(key);
                    }
                }
            }
        }
    }

    fn bool(&self, key: &str) -> Option<bool> {
        self.values.get(key)?.as_bool()
    }

    fn str(&self, key: &str) -> Option<&str> {
        self.values.get(key)?.as_str()
    }

    fn f64(&self, key: &str) -> Option<f64> {
        self.values.get(key)?.as_f64()
    }

    /// A counter, 0 if it isn't published.
    fn count(&self, key: &str) -> u64 {
        self.values.get(key).and_then(Value::as_u64).unwrap_or(0)
    }
}

/// Remembers what cannot be seen from the current statistics alone: when they changed.
#[derive(Default)]
struct Tracker {
    /// The last value of each counter, and when it last grew.
    counters: HashMap<String, (u64, Option<Instant>)>,
    /// Since when something has been the case.
    since: HashMap<String, Instant>,
}

/// A leg of a stream and the network interface it uses.
type StreamLeg<'a> = (Leg, &'a str);

impl Tracker {
    fn statuses(
        &mut self,
        description: &NodeDescription,
        stats: &Stats,
        link_up: impl Fn(&str) -> Option<bool>,
        now: Instant,
    ) -> StreamStatuses {
        let legs: Vec<StreamLeg> = description
            .legs
            .iter()
            .enumerate()
            .map(|(i, leg)| (crate::nmos::leg(i), leg.interface.as_str()))
            .collect();
        let down: Vec<&str> = legs
            .iter()
            .map(|(_, nic)| *nic)
            .filter(|nic| link_up(nic) != Some(true))
            .collect();
        let receivers = description
            .receivers
            .iter()
            .map(|it| {
                let legs = used(&legs, it.sources.iter().map(Option::is_some));
                let link = link(&legs, &down);
                let status = self.receiver(it.key, it.running, &legs, link, stats, now);
                (it.key, status)
            })
            .collect();
        let senders = description
            .senders
            .iter()
            .map(|it| {
                let legs = used(&legs, it.destinations.iter().map(Option::is_some));
                let link = link(&legs, &down);
                let status = self.sender(it.key, it.running, &legs, link, stats, now);
                (it.key, status)
            })
            .collect();
        StreamStatuses {
            senders,
            receivers,
            synchronization: synchronization(stats),
        }
    }

    /// Whether a counter has grown recently.
    fn growing(&mut self, stats: &Stats, key: &str, now: Instant) -> bool {
        let value = stats.count(key);
        let (last, grown) = self.counters.entry(key.to_owned()).or_default();
        // a counter that went back started over with its stream
        if value > *last || value < *last && value > 0 {
            *grown = Some(now);
        } else if value < *last {
            *grown = None;
        }
        *last = value;
        grown.is_some_and(|it| now.duration_since(it) < PROBLEM_DURATION)
    }

    /// For how long `is` has been the case.
    fn lasting(&mut self, key: String, is: bool, now: Instant) -> Duration {
        if !is {
            self.since.remove(&key);
            return Duration::ZERO;
        }
        now.duration_since(*self.since.entry(key).or_insert(now))
    }

    fn receiver(
        &mut self,
        id: SessionId,
        running: bool,
        legs: &[StreamLeg],
        link: Condition,
        stats: &Stats,
        now: Instant,
    ) -> StreamStatus {
        let base = format!("rx/{id}/stats");
        let lost_key = |leg: Option<Leg>| counter_key(&base, leg, "lostPackets");
        let late_key = |leg: Option<Leg>| counter_key(&base, leg, "latePackets");

        let mut counters = Vec::new();
        for (kind, key, name, description) in [
            (
                CounterKind::Lost,
                &lost_key as &dyn Fn(Option<Leg>) -> String,
                "Lost packets",
                "Packets that never arrived",
            ),
            (
                CounterKind::Late,
                &late_key,
                "Late packets",
                "Packets that arrived too late for playout",
            ),
        ] {
            let redundant = legs.len() > 1;
            counters.push(Counter {
                kind,
                name: name.to_owned(),
                description: if redundant {
                    format!("{description} on any interface")
                } else {
                    description.to_owned()
                },
                value: stats.count(&key(None)),
            });
            // only counted for redundant streams
            for (leg, nic) in legs.iter().filter(|_| redundant) {
                counters.push(Counter {
                    kind,
                    name: format!("{name} on {nic}"),
                    description: format!("{description} on {nic}"),
                    value: stats.count(&key(Some(*leg))),
                });
            }
        }

        let muted = stats.bool(&format!("{base}/muted"));
        // of a receiver that is just being started or stopped nothing is known
        let known = running && muted.is_some();
        let up = |leg: Leg| stats.bool(&format!("{base}/legs/{leg}/up")) == Some(true);
        let receiving = legs.iter().any(|(leg, _)| up(*leg));
        let muted = self.lasting(
            format!("{base}/muted"),
            known && receiving && muted == Some(true),
            now,
        ) > MUTED_TIMEOUT;
        let lost = self.growing(stats, &lost_key(None), now);
        let late = self.growing(stats, &late_key(None), now);
        let invalid = self.growing(stats, &format!("{base}/invalidPackets/count"), now);
        let mut leg_problems = Vec::new();
        for (leg, nic) in legs {
            let lost = self.growing(stats, &lost_key(Some(*leg)), now);
            let late = self.growing(stats, &late_key(Some(*leg)), now);
            if !up(*leg) {
                leg_problems.push(format!("No packets are received on {nic}"));
            } else {
                if lost {
                    leg_problems.push(format!("Packets are lost on {nic}"));
                }
                if late {
                    leg_problems.push(format!("Packets arrive too late on {nic}"));
                }
            }
        }

        let transport = if !receiving {
            Condition::unhealthy("No packets are received")
        } else if lost || late {
            let mut problems = Vec::new();
            if lost {
                problems.push("Packets are lost".to_owned());
            }
            if late {
                problems.push("Packets arrive too late for playout".to_owned());
            }
            Condition::unhealthy(problems.join("; "))
        } else if !leg_problems.is_empty() {
            Condition::partially_healthy(leg_problems.join("; "))
        } else {
            Condition::healthy()
        };

        let early = stats
            .f64(&format!("{base}/delay/millis"))
            .is_some_and(|it| it < 0.0);
        let content = if !receiving {
            if invalid {
                Condition::unhealthy("The received packets are invalid")
            } else {
                // there is nothing to judge
                Condition::healthy()
            }
        } else if muted {
            Condition::unhealthy("Packets are received, but no audio is played out")
        } else if invalid {
            Condition::partially_healthy("Some of the received packets are invalid")
        } else if early {
            Condition::partially_healthy(
                "Packets arrive before their timestamps, the sender's clock is not synchronized",
            )
        } else {
            Condition::healthy()
        };

        StreamStatus {
            link,
            transport: known.then_some(transport),
            content: known.then_some(content),
            counters,
        }
    }

    fn sender(
        &mut self,
        id: SessionId,
        running: bool,
        legs: &[StreamLeg],
        link: Condition,
        stats: &Stats,
        now: Instant,
    ) -> StreamStatus {
        let base = format!("tx/{id}/stats");
        let discarded_key = counter_key(&base, None, "discardedPackets");
        let up = |leg: Leg| stats.bool(&format!("{base}/legs/{leg}/up"));
        let known = running && legs.iter().any(|(leg, _)| up(*leg).is_some());

        let mut counters = Vec::new();
        let mut handled = stats.count(&discarded_key);
        let mut failing = Vec::new();
        for (leg, nic) in legs {
            let dropped_key = counter_key(&base, Some(*leg), "droppedPackets");
            let failed_key = counter_key(&base, Some(*leg), "failedPackets");
            let dropped = self.growing(stats, &dropped_key, now);
            let failed = self.growing(stats, &failed_key, now);
            if up(*leg) == Some(false) || dropped || failed {
                failing.push(*nic);
            }
            handled += stats.count(&format!("{base}/legs/{leg}/sentPackets"))
                + stats.count(&dropped_key)
                + stats.count(&failed_key);
            for (key, name, description) in [
                (
                    &dropped_key,
                    "Dropped packets",
                    "Packets that did not reach the network (send buffer full, no link)",
                ),
                (
                    &failed_key,
                    "Failed packets",
                    "Packets the network stack rejected",
                ),
            ] {
                counters.push(Counter {
                    kind: CounterKind::TransmissionError,
                    name: format!("{name} on {nic}"),
                    description: description.to_owned(),
                    value: stats.count(key),
                });
            }
        }
        counters.push(Counter {
            kind: CounterKind::TransmissionError,
            name: "Discarded packets".to_owned(),
            description: "Packets too far ahead of the media clock, e.g. after a clock step"
                .to_owned(),
            value: stats.count(&discarded_key),
        });

        let transport = if self.growing(stats, &discarded_key, now) {
            Condition::unhealthy("Packets are discarded, they are too far ahead of the media clock")
        } else if failing.is_empty() {
            Condition::healthy()
        } else {
            let message = format!("Packets cannot be sent on {}", failing.join(", "));
            if failing.len() == legs.len() {
                Condition::unhealthy(message)
            } else {
                Condition::partially_healthy(message)
            }
        };

        let handled_key = format!("{base}/handled");
        let idle = self.counters.get(&handled_key).map(|(last, _)| *last) == Some(handled);
        self.counters.insert(handled_key.clone(), (handled, None));
        let gaps = self.growing(stats, &counter_key(&base, None, "gaps"), now);
        let rejected = self.growing(stats, &counter_key(&base, None, "rejectedPeriods"), now);
        let content = if self.lasting(handled_key, known && idle, now) > NO_AUDIO_TIMEOUT {
            Condition::unhealthy("There is no audio to send")
        } else if gaps || rejected {
            Condition::partially_healthy("The audio is interrupted")
        } else {
            Condition::healthy()
        };

        StreamStatus {
            link,
            transport: known.then_some(transport),
            content: known.then_some(content),
            counters,
        }
    }
}

/// The key of a counter of the whole stream, or of one leg.
fn counter_key(base: &str, leg: Option<Leg>, name: &str) -> String {
    match leg {
        Some(leg) => format!("{base}/legs/{leg}/{name}/count"),
        None => format!("{base}/{name}/count"),
    }
}

/// The legs a stream uses. A stream that isn't configured completely may use any.
fn used<'a>(legs: &[StreamLeg<'a>], uses: impl Iterator<Item = bool>) -> Vec<StreamLeg<'a>> {
    let used: Vec<StreamLeg> = legs
        .iter()
        .zip(uses)
        .filter(|(_, uses)| *uses)
        .map(|(leg, _)| *leg)
        .collect();
    if used.is_empty() { legs.to_vec() } else { used }
}

fn link(legs: &[StreamLeg], down: &[&str]) -> Condition {
    let down: Vec<&str> = legs
        .iter()
        .map(|(_, nic)| *nic)
        .filter(|nic| down.contains(nic))
        .collect();
    let message = match &down[..] {
        [] if legs.is_empty() => {
            return Condition::unhealthy("No network interface is configured");
        }
        [] => return Condition::healthy(),
        [nic] => format!("{nic} is down"),
        nics => format!("{} are down", nics.join(", ")),
    };
    if down.len() == legs.len() {
        Condition::unhealthy(message)
    } else {
        Condition::partially_healthy(message)
    }
}

/// What a PHC is synchronized to.
enum PtpSource {
    Grandmaster(String),
    /// It is a master itself.
    Itself(Option<String>),
    /// Synchronized or not, the PTP daemon doesn't tell.
    Unknown(String),
    None(String),
}

/// The state of the PTP port published under `base`.
fn ptp_source(stats: &Stats, base: &str) -> PtpSource {
    if stats.bool(&format!("{base}/available")) != Some(true) {
        let reason = stats
            .str(&format!("{base}/unavailableReason"))
            .unwrap_or("not queried yet");
        return PtpSource::Unknown(reason.to_owned());
    }
    if let Some(grandmaster) = stats.str(&format!("{base}/grandmaster")) {
        return PtpSource::Grandmaster(grandmaster.to_owned());
    }
    match stats.str(&format!("{base}/portState")) {
        Some("Master" | "GrandMaster") => PtpSource::Itself(
            stats
                .str(&format!("{base}/clockIdentity"))
                .map(str::to_owned),
        ),
        Some(state) => PtpSource::None(format!("PTP port is {state}")),
        None => PtpSource::None("no grandmaster present".to_owned()),
    }
}

/// What the media clock follows. The system clock may well be synchronized, but the virtual sound card
/// neither knows nor cares.
fn synchronization(stats: &Stats) -> Synchronization {
    match stats.str("clock/mode") {
        Some("phc") => phc_synchronization(stats),
        Some("statime") => match ptp_source(stats, "clock/ptp") {
            PtpSource::Grandmaster(grandmaster) => Synchronization {
                condition: Some(Condition::healthy()),
                source: Some(grandmaster),
            },
            PtpSource::Itself(clock) => Synchronization {
                condition: None,
                source: clock,
            },
            PtpSource::Unknown(reason) | PtpSource::None(reason) => Synchronization {
                condition: Some(Condition::unhealthy(format!("Not synchronized: {reason}"))),
                source: None,
            },
        },
        _ => Synchronization::default(),
    }
}

fn phc_synchronization(stats: &Stats) -> Synchronization {
    let legs: Vec<(Leg, &str, PtpSource)> = [Leg::Primary, Leg::Secondary]
        .into_iter()
        .filter_map(|leg| {
            let base = format!("clock/legs/{leg}");
            let interface = stats.str(&format!("{base}/interface"))?;
            let source = if stats.bool(&format!("{base}/usable")) == Some(true) {
                ptp_source(stats, &format!("{base}/ptp"))
            } else {
                let reason = stats
                    .str(&format!("{base}/unusableReason"))
                    .unwrap_or("unusable");
                PtpSource::None(reason.to_owned())
            };
            Some((leg, interface, source))
        })
        .collect();
    let problem = |(_, interface, source): &(Leg, &str, PtpSource)| match source {
        PtpSource::Grandmaster(_) => None,
        PtpSource::Itself(_) => Some(format!("{interface} receives no synchronization")),
        PtpSource::Unknown(reason) => Some(format!(
            "The PTP daemon does not tell whether {interface} is synchronized: {reason}"
        )),
        PtpSource::None(reason) => Some(format!("{interface} is not synchronized: {reason}")),
    };
    let problems: Vec<String> = legs.iter().filter_map(problem).collect();
    let followed = stats
        .str("clock/followedLeg")
        .and_then(|followed| legs.iter().find(|(leg, ..)| leg.to_string() == followed));

    match followed {
        Some((_, interface, PtpSource::Grandmaster(grandmaster))) => Synchronization {
            condition: Some(if problems.is_empty() {
                Condition::healthy()
            } else {
                Condition::partially_healthy(problems.join("; "))
            }),
            source: Some(format!("{grandmaster} on {interface}")),
        },
        Some((_, _, PtpSource::Itself(clock))) => Synchronization {
            condition: None,
            source: clock.clone(),
        },
        Some((_, _, PtpSource::Unknown(_))) => Synchronization {
            condition: Some(Condition::partially_healthy(problems.join("; "))),
            source: None,
        },
        Some((_, _, PtpSource::None(_))) | None => Synchronization {
            condition: Some(Condition::unhealthy(if problems.is_empty() {
                "No clock can be followed".to_owned()
            } else {
                problems.join("; ")
            })),
            source: None,
        },
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use aes67_rs_nmos::status::Health;
    use serde_json::json;
    use worterbuch_client::KeyValuePair;

    const LEGS: [StreamLeg; 2] = [(Leg::Primary, "eth0"), (Leg::Secondary, "eth1")];

    /// The leaves of `value`, as the monitoring publishes them.
    fn publish(stats: &mut Stats, key: &str, value: Value) {
        match value {
            Value::Object(fields) => {
                for (name, value) in fields {
                    publish(stats, &format!("{key}/{name}"), value);
                }
            }
            value => stats.process(PStateEvent::KeyValuePairs(vec![KeyValuePair {
                key: format!("app/{key}"),
                value,
            }])),
        }
    }

    fn healthy_receiver() -> Stats {
        let mut stats = Stats::new("app");
        publish(
            &mut stats,
            "rx/1/stats",
            json!({
                "muted": false,
                "delay": { "millis": 1.2 },
                "lostPackets": { "count": 0 },
                "legs": { "primary": { "up": true }, "secondary": { "up": true } },
            }),
        );
        stats
    }

    struct Fixture {
        tracker: Tracker,
        stats: Stats,
        start: Instant,
    }

    impl Fixture {
        fn new(stats: Stats) -> Self {
            Self {
                tracker: Tracker::default(),
                stats,
                start: Instant::now(),
            }
        }

        fn publish(&mut self, key: &str, value: Value) {
            publish(&mut self.stats, key, value);
        }

        /// The connection and stream status of the receiver.
        fn receiver(&mut self, secs: f64, legs: &[StreamLeg]) -> (Condition, Condition) {
            let now = self.start + Duration::from_secs_f64(secs);
            let link = Condition::healthy();
            let status = self.tracker.receiver(1, true, legs, link, &self.stats, now);
            (status.transport.unwrap(), status.content.unwrap())
        }

        /// The transmission and essence status of the sender.
        fn sender(&mut self, secs: f64, legs: &[StreamLeg]) -> (Condition, Condition) {
            let now = self.start + Duration::from_secs_f64(secs);
            let link = Condition::healthy();
            let status = self.tracker.sender(1, true, legs, link, &self.stats, now);
            (status.transport.unwrap(), status.content.unwrap())
        }
    }

    #[test]
    fn links() {
        assert_eq!(link(&LEGS, &[]), Condition::healthy());
        assert_eq!(
            link(&LEGS, &["eth1"]),
            Condition::partially_healthy("eth1 is down")
        );
        assert_eq!(
            link(&LEGS, &["eth0", "eth1"]),
            Condition::unhealthy("eth0, eth1 are down")
        );
        // interfaces the stream doesn't use don't matter
        assert_eq!(link(&LEGS[..1], &["eth1"]), Condition::healthy());
        assert_eq!(link(&[], &[]).health, Health::Unhealthy);
        assert_eq!(used(&LEGS, [true, false].into_iter()), LEGS[..1]);
        assert_eq!(used(&LEGS, [false, false].into_iter()), LEGS);
    }

    #[test]
    fn receiver_connection() {
        let mut it = Fixture::new(healthy_receiver());
        let healthy = (Condition::healthy(), Condition::healthy());
        assert_eq!(it.receiver(0.0, &LEGS), healthy);

        // covered by the other leg
        it.publish("rx/1/stats/legs/secondary/lostPackets/count", json!(3));
        assert_eq!(
            it.receiver(1.0, &LEGS).0,
            Condition::partially_healthy("Packets are lost on eth1")
        );
        assert_eq!(it.receiver(2.9, &LEGS).0.health, Health::PartiallyHealthy);
        assert_eq!(it.receiver(3.1, &LEGS), healthy);

        it.publish("rx/1/stats/lostPackets/count", json!(1));
        assert_eq!(
            it.receiver(4.0, &LEGS).0,
            Condition::unhealthy("Packets are lost")
        );
        it.publish("rx/1/stats/legs/secondary/up", json!(false));
        assert_eq!(
            it.receiver(7.0, &LEGS).0,
            Condition::partially_healthy("No packets are received on eth1")
        );
        // not redundant
        assert_eq!(it.receiver(7.0, &LEGS[..1]), healthy);
        it.publish("rx/1/stats/legs/primary/up", json!(false));
        assert_eq!(
            it.receiver(8.0, &LEGS).0,
            Condition::unhealthy("No packets are received")
        );
        // started again, the counters start over
        it.publish("rx/1/stats/lostPackets/count", json!(0));
        it.publish("rx/1/stats/legs/primary/up", json!(true));
        assert_eq!(it.receiver(8.1, &LEGS[..1]), healthy);
    }

    #[test]
    fn receiver_stream() {
        let mut it = Fixture::new(healthy_receiver());
        it.publish("rx/1/stats/muted", json!(true));
        assert_eq!(it.receiver(0.0, &LEGS).1, Condition::healthy());
        assert_eq!(it.receiver(1.1, &LEGS).1.health, Health::Unhealthy);
        it.publish("rx/1/stats/muted", json!(false));
        it.publish("rx/1/stats/delay/millis", json!(-0.5));
        assert_eq!(it.receiver(2.0, &LEGS).1.health, Health::PartiallyHealthy);

        // nothing but garbage arrives
        it.publish("rx/1/stats/legs/primary/up", json!(false));
        it.publish("rx/1/stats/invalidPackets/count", json!(100));
        assert_eq!(
            it.receiver(3.0, &LEGS[..1]),
            (
                Condition::unhealthy("No packets are received"),
                Condition::unhealthy("The received packets are invalid")
            )
        );
    }

    #[test]
    fn stopped_streams_have_counters_only() {
        let mut tracker = Tracker::default();
        let stats = Stats::new("app");
        let now = Instant::now();
        for running in [false, true] {
            let link = Condition::healthy();
            let status = tracker.receiver(1, running, &LEGS, link.clone(), &stats, now);
            assert_eq!((status.transport, status.content), (None, None));
            // the stream and each leg, lost and late
            assert_eq!(status.counters.len(), 6);
            let status = tracker.sender(1, running, &LEGS[..1], link, &stats, now);
            assert_eq!((status.transport, status.content), (None, None));
            assert_eq!(status.counters.len(), 3);
        }
    }

    #[test]
    fn sender_statuses() {
        let mut stats = Stats::new("app");
        publish(
            &mut stats,
            "tx/1/stats",
            json!({
                "legs": {
                    "primary": { "up": true, "sentPackets": 1000 },
                    "secondary": { "up": true, "sentPackets": 1000 },
                },
            }),
        );
        let mut it = Fixture::new(stats);
        let healthy = (Condition::healthy(), Condition::healthy());
        assert_eq!(it.sender(0.0, &LEGS), healthy);
        it.publish("tx/1/stats/legs/primary/sentPackets", json!(2000));
        assert_eq!(it.sender(1.0, &LEGS), healthy);
        assert_eq!(it.sender(1.5, &LEGS), healthy);
        assert_eq!(
            it.sender(4.1, &LEGS).1,
            Condition::unhealthy("There is no audio to send")
        );
        // packets that cannot be sent are audio, too
        it.publish("tx/1/stats/legs/secondary/droppedPackets/count", json!(10));
        assert_eq!(
            it.sender(5.0, &LEGS),
            (
                Condition::partially_healthy("Packets cannot be sent on eth1"),
                Condition::healthy()
            )
        );
        it.publish("tx/1/stats/legs/primary/up", json!(false));
        it.publish("tx/1/stats/gaps/count", json!(1));
        assert_eq!(
            it.sender(5.5, &LEGS),
            (
                Condition::unhealthy("Packets cannot be sent on eth0, eth1"),
                Condition::partially_healthy("The audio is interrupted")
            )
        );
    }

    fn phc(followed: Option<&str>, legs: Value) -> Synchronization {
        let mut stats = Stats::new("app");
        publish(
            &mut stats,
            "clock",
            json!({ "mode": "phc", "followedLeg": followed, "legs": legs }),
        );
        synchronization(&stats)
    }

    fn slave(interface: &str) -> Value {
        json!({
            "interface": interface,
            "usable": true,
            "ptp": { "available": true, "grandmaster": "gm", "portState": "Slave" },
        })
    }

    #[test]
    fn phc_synchronization() {
        let one = phc(Some("primary"), json!({ "primary": slave("eth0") }));
        assert_eq!(one.condition, Some(Condition::healthy()));
        assert_eq!(one.source.as_deref(), Some("gm on eth0"));

        let unusable = json!({
            "interface": "eth1",
            "usable": false,
            "unusableReason": "link is down",
            "ptp": { "available": true, "grandmaster": "gm", "portState": "Slave" },
        });
        let failed_over = phc(
            Some("secondary"),
            json!({ "primary": unusable, "secondary": slave("eth0") }),
        );
        assert_eq!(
            failed_over.condition,
            Some(Condition::partially_healthy(
                "eth1 is not synchronized: link is down"
            ))
        );
        assert_eq!(failed_over.source.as_deref(), Some("gm on eth0"));

        let none = phc(None, json!({ "primary": unusable }));
        assert_eq!(none.condition.unwrap().health, Health::Unhealthy);
        assert_eq!(none.source, None);

        let master = phc(
            Some("primary"),
            json!({ "primary": {
                "interface": "eth0",
                "usable": true,
                "ptp": { "available": true, "portState": "Master", "clockIdentity": "own" },
            }}),
        );
        assert_eq!(
            (master.condition, master.source),
            (None, Some("own".to_owned()))
        );

        let unmonitored = phc(
            Some("primary"),
            json!({ "primary": {
                "interface": "eth0",
                "usable": true,
                "ptp": { "available": false, "unavailableReason": "no socket" },
            }}),
        );
        assert_eq!(
            unmonitored.condition.unwrap().health,
            Health::PartiallyHealthy
        );
    }

    #[test]
    fn system_clock_uses_no_external_synchronization() {
        let mut stats = Stats::new("app");
        assert_eq!(synchronization(&stats), Synchronization::default());
        publish(&mut stats, "clock/mode", json!("system"));
        assert_eq!(synchronization(&stats), Synchronization::default());
    }
}
