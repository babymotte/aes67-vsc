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

//! The rules BCP-008-01 and BCP-008-02 have for the statuses of a receiver or sender: when a change is
//! reported, what is counted, and what the messages say. They are the same for both, only some names
//! differ.

use crate::status::{Condition, Counter, CounterKind, Health, StreamStatus, Synchronization};
use nmos_rs::{
    bcp_008_01::v1_0::{
        self as bcp_008_01, INTERNAL_SYNCHRONIZATION_SOURCE, NcCounter, NcLinkStatus,
        NcOverallStatus, NcSynchronizationStatus,
        classes::{nc_receiver_monitor::properties as rx, nc_status_monitor::properties as status},
    },
    bcp_008_02::v1_0::{
        NcEssenceStatus, NcTransmissionStatus, SenderStatuses,
        classes::nc_sender_monitor::properties as tx,
    },
    ms_05_02::v1_0::NcPropertyId,
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MonitorKind {
    Receiver,
    Sender,
}

/// One of the domain specific statuses.
#[derive(Debug, Default)]
struct Domain {
    /// The condition as last observed, `None` for a neutral status.
    actual: Option<Condition>,
    /// Since when the actual condition has been at least healthy, and at least partially healthy.
    held_since: [Option<Instant>; 2],
    /// The status controllers see, `None` for a neutral one.
    reported: Option<Health>,
    message: Option<String>,
    /// The number of transitions to a less healthy status.
    transitions: u64,
}

/// The healthier levels a status can return to, in the order of [`Domain::held_since`].
const LEVELS: [Health; 2] = [Health::Healthy, Health::PartiallyHealthy];

impl Domain {
    fn health(&self) -> Option<Health> {
        self.actual.as_ref().map(|it| it.health)
    }

    /// Take over a new condition. While `held`, the status does not get less healthy.
    fn observe(&mut self, actual: Option<Condition>, now: Instant, held: bool, delay: Duration) {
        let changed = self.actual != actual;
        self.actual = actual;
        let health = self.health();
        for (since, level) in self.held_since.iter_mut().zip(LEVELS) {
            *since = match health {
                Some(health) if health <= level => since.or(Some(now)),
                _ => None,
            };
        }
        // a different reason for the same status
        if changed
            && health == self.reported
            && let Some(message) = self.actual.as_ref().and_then(|it| it.message.clone())
        {
            self.message = Some(message);
        }
        self.advance(now, held, delay);
    }

    /// Report what is due.
    fn advance(&mut self, now: Instant, held: bool, delay: Duration) {
        let Some(actual) = &self.actual else {
            if self.reported.take().is_some() {
                self.recovered();
            }
            return;
        };
        match self.reported {
            // from a neutral status: neither delayed nor counted
            None => {
                self.reported = Some(if held { Health::Healthy } else { actual.health });
                if self.reported > Some(Health::Healthy) {
                    self.message = actual.message.clone();
                }
            }
            Some(reported) if actual.health > reported => {
                if !held {
                    self.reported = Some(actual.health);
                    self.message = actual.message.clone();
                    self.transitions += 1;
                }
            }
            Some(reported) => {
                let maintained = LEVELS
                    .into_iter()
                    .zip(self.held_since)
                    .find(|(level, since)| {
                        *level < reported && since.is_some_and(|it| now >= it + delay)
                    })
                    .map(|(level, _)| level);
                match maintained {
                    Some(Health::Healthy) => {
                        self.reported = Some(Health::Healthy);
                        self.recovered();
                    }
                    Some(level) => {
                        self.reported = Some(level);
                        if actual.health == level {
                            self.message = actual.message.clone();
                        }
                    }
                    None => {}
                }
            }
        }
    }

    fn recovered(&mut self) {
        previously(&mut self.message);
    }

    /// When the status gets healthier if nothing changes.
    fn due(&self, delay: Duration) -> Option<Instant> {
        let reported = self.reported?;
        LEVELS
            .into_iter()
            .zip(self.held_since)
            .filter(|(level, _)| *level < reported)
            .filter_map(|(_, since)| since.map(|it| it + delay))
            .min()
    }

    /// Start over with the given status.
    fn set(&mut self, health: Option<Health>, now: Instant) {
        self.actual = health.map(|_| Condition::healthy());
        self.held_since = [health.map(|_| now); 2];
        self.reported = health;
        self.recovered();
    }
}

/// Keep the message of a problem that is over.
fn previously(message: &mut Option<String>) {
    const PREFIX: &str = "Previously: ";
    if let Some(message) = message
        && !message.starts_with(PREFIX)
    {
        message.insert_str(0, PREFIX);
    }
}

/// A counter that can be reset, unlike the backend's.
#[derive(Debug)]
struct Count {
    counter: Counter,
    /// The backend's value when it was last seen.
    seen: u64,
}

#[derive(Debug)]
pub(crate) struct Monitor {
    kind: MonitorKind,
    active: bool,
    delay: Duration,
    auto_reset: bool,
    /// Until when no status gets less healthy because the stream was just activated.
    held_until: Option<Instant>,
    link: Domain,
    transport: Domain,
    synchronization: Domain,
    content: Domain,
    source: Option<String>,
    /// The last source there was.
    last_source: Option<String>,
    overall: NcOverallStatus,
    overall_message: Option<String>,
    /// The problems the overall message was last made of.
    problems: Option<String>,
    counts: Vec<Count>,
}

impl Monitor {
    pub fn new(kind: MonitorKind, delay: Duration, auto_reset: bool) -> Self {
        Self {
            kind,
            active: false,
            delay,
            auto_reset,
            held_until: None,
            link: Domain {
                actual: Some(Condition::healthy()),
                reported: None,
                ..Domain::default()
            },
            transport: Domain::default(),
            synchronization: Domain::default(),
            content: Domain::default(),
            source: None,
            last_source: None,
            overall: NcOverallStatus::Inactive,
            overall_message: None,
            problems: None,
            counts: Vec::new(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn set_delay(&mut self, delay: Duration, now: Instant) {
        self.delay = delay;
        self.advance(now);
    }

    pub fn set_auto_reset(&mut self, auto_reset: bool) {
        self.auto_reset = auto_reset;
    }

    fn domains(&mut self) -> [&mut Domain; 4] {
        [
            &mut self.link,
            &mut self.transport,
            &mut self.synchronization,
            &mut self.content,
        ]
    }

    /// The stream was started, or connected to something else.
    pub fn activate(&mut self, now: Instant) {
        self.active = true;
        self.held_until = Some(now + self.delay);
        if self.auto_reset {
            self.reset();
        }
        self.transport.set(Some(Health::Healthy), now);
        self.content.set(Some(Health::Healthy), now);
        self.advance(now);
    }

    /// The stream was stopped. What happens to it from now on says nothing about its health.
    pub fn deactivate(&mut self, now: Instant) {
        self.active = false;
        self.held_until = None;
        self.transport.set(None, now);
        self.content.set(None, now);
        self.advance(now);
    }

    /// Reset all counters and messages.
    pub fn reset(&mut self) {
        for domain in self.domains() {
            domain.message = None;
            domain.transitions = 0;
        }
        for count in &mut self.counts {
            count.counter.value = 0;
        }
        self.overall_message = None;
    }

    pub fn observe(
        &mut self,
        status: &StreamStatus,
        synchronization: &Synchronization,
        now: Instant,
    ) {
        self.expire(now);
        let held = self.held_until.is_some();
        let delay = self.delay;
        self.link
            .observe(Some(status.link.clone()), now, held, delay);
        if self.active {
            for (domain, condition) in [
                (&mut self.transport, &status.transport),
                (&mut self.content, &status.content),
            ] {
                if let Some(condition) = condition {
                    domain.observe(Some(condition.clone()), now, held, delay);
                }
            }
        }
        self.observe_synchronization(synchronization, now, held);
        self.count(&status.counters);
        self.advance(now);
    }

    fn observe_synchronization(&mut self, current: &Synchronization, now: Instant, held: bool) {
        self.source = match (&current.condition, &current.source) {
            (None, None) => Some(INTERNAL_SYNCHRONIZATION_SOURCE.to_owned()),
            (_, source) => source.clone(),
        };
        if current.condition.is_none() {
            // the sources that follow are no change of the source
            self.last_source = None;
        } else if let Some(source) = &current.source
            && self.last_source.as_ref() != Some(source)
        {
            // every change of the source is reported, however short
            if let Some(last) = self.last_source.replace(source.clone()) {
                self.synchronization.observe(
                    Some(Condition::partially_healthy(format!(
                        "Source change from: {last}"
                    ))),
                    now,
                    held,
                    self.delay,
                );
            }
        }
        self.synchronization
            .observe(current.condition.clone(), now, held, self.delay);
    }

    fn count(&mut self, counters: &[Counter]) {
        let mut known = std::mem::take(&mut self.counts);
        self.counts = counters
            .iter()
            .map(|counter| {
                let previous = known
                    .iter()
                    .position(|it| {
                        it.counter.kind == counter.kind && it.counter.name == counter.name
                    })
                    .map(|i| known.swap_remove(i));
                let mut counter = counter.clone();
                let seen = counter.value;
                if let Some(previous) = previous {
                    // a smaller value: the stream was started again
                    let new = seen.checked_sub(previous.seen).unwrap_or(seen);
                    counter.value = previous.counter.value + new;
                }
                Count { counter, seen }
            })
            .collect();
    }

    fn expire(&mut self, now: Instant) {
        if self.held_until.is_some_and(|it| now >= it) {
            self.held_until = None;
        }
    }

    /// Report what is due by now.
    pub fn advance(&mut self, now: Instant) {
        self.expire(now);
        let held = self.held_until.is_some();
        let delay = self.delay;
        for domain in self.domains() {
            domain.advance(now, held, delay);
        }
        self.update_overall();
    }

    /// When [`advance`](Self::advance) has to be called next.
    pub fn due(&self) -> Option<Instant> {
        [
            &self.link,
            &self.transport,
            &self.synchronization,
            &self.content,
        ]
        .into_iter()
        .filter_map(|it| it.due(self.delay))
        .chain(self.held_until)
        .min()
    }

    fn update_overall(&mut self) {
        let overall = self.overall_status();
        let problems = self.problems();
        if problems != self.problems {
            if problems.is_some() {
                self.overall_message = problems.clone();
            }
            self.problems = problems;
        }
        if overall != self.overall {
            self.overall = overall;
            if matches!(
                overall,
                NcOverallStatus::Inactive | NcOverallStatus::Healthy
            ) {
                previously(&mut self.overall_message);
            }
        }
    }

    fn overall_status(&self) -> NcOverallStatus {
        match self.kind {
            MonitorKind::Receiver => bcp_008_01::ReceiverStatuses {
                link: link_status(self.link.reported),
                connection: connection_status(self.transport.reported),
                external_synchronization: synchronization_status(self.synchronization.reported),
                stream: stream_status(self.content.reported),
            }
            .overall(),
            MonitorKind::Sender => SenderStatuses {
                link: link_status(self.link.reported),
                transmission: transmission_status(self.transport.reported),
                external_synchronization: synchronization_status(self.synchronization.reported),
                essence: essence_status(self.content.reported),
            }
            .overall(),
        }
    }

    /// The messages of the least healthy statuses of an active stream.
    fn problems(&self) -> Option<String> {
        if !self.active {
            return None;
        }
        // without any link nothing else can work
        if self.link.reported == Some(Health::Unhealthy) {
            return self.link.message.clone();
        }
        let domains = [
            &self.link,
            &self.synchronization,
            &self.transport,
            &self.content,
        ];
        let worst = domains
            .iter()
            .filter_map(|it| it.reported)
            .max()
            .filter(|it| *it > Health::Healthy)?;
        let messages: Vec<&str> = domains
            .iter()
            .filter(|it| it.reported == Some(worst))
            .filter_map(|it| it.message.as_deref())
            .collect();
        (!messages.is_empty()).then(|| messages.join("; "))
    }

    pub fn counters(&self, kind: CounterKind) -> Vec<NcCounter> {
        self.counts
            .iter()
            .filter(|it| it.counter.kind == kind)
            .map(|it| NcCounter {
                name: it.counter.name.clone(),
                value: it.counter.value,
                description: Some(it.counter.description.clone()),
                extensions: Default::default(),
            })
            .collect()
    }

    /// The values of all properties that depend on the statuses.
    pub fn properties(&self) -> Vec<(NcPropertyId, Value)> {
        let (transport, content) = match self.kind {
            MonitorKind::Receiver => (
                json!(connection_status(self.transport.reported)),
                json!(stream_status(self.content.reported)),
            ),
            MonitorKind::Sender => (
                json!(transmission_status(self.transport.reported)),
                json!(essence_status(self.content.reported)),
            ),
        };
        let ids = match self.kind {
            MonitorKind::Receiver => [
                [
                    rx::LINK_STATUS,
                    rx::LINK_STATUS_MESSAGE,
                    rx::LINK_STATUS_TRANSITION_COUNTER,
                ],
                [
                    rx::CONNECTION_STATUS,
                    rx::CONNECTION_STATUS_MESSAGE,
                    rx::CONNECTION_STATUS_TRANSITION_COUNTER,
                ],
                [
                    rx::EXTERNAL_SYNCHRONIZATION_STATUS,
                    rx::EXTERNAL_SYNCHRONIZATION_STATUS_MESSAGE,
                    rx::EXTERNAL_SYNCHRONIZATION_STATUS_TRANSITION_COUNTER,
                ],
                [
                    rx::STREAM_STATUS,
                    rx::STREAM_STATUS_MESSAGE,
                    rx::STREAM_STATUS_TRANSITION_COUNTER,
                ],
            ],
            MonitorKind::Sender => [
                [
                    tx::LINK_STATUS,
                    tx::LINK_STATUS_MESSAGE,
                    tx::LINK_STATUS_TRANSITION_COUNTER,
                ],
                [
                    tx::TRANSMISSION_STATUS,
                    tx::TRANSMISSION_STATUS_MESSAGE,
                    tx::TRANSMISSION_STATUS_TRANSITION_COUNTER,
                ],
                [
                    tx::EXTERNAL_SYNCHRONIZATION_STATUS,
                    tx::EXTERNAL_SYNCHRONIZATION_STATUS_MESSAGE,
                    tx::EXTERNAL_SYNCHRONIZATION_STATUS_TRANSITION_COUNTER,
                ],
                [
                    tx::ESSENCE_STATUS,
                    tx::ESSENCE_STATUS_MESSAGE,
                    tx::ESSENCE_STATUS_TRANSITION_COUNTER,
                ],
            ],
        };
        let source = match self.kind {
            MonitorKind::Receiver => rx::SYNCHRONIZATION_SOURCE_ID,
            MonitorKind::Sender => tx::SYNCHRONIZATION_SOURCE_ID,
        };
        let mut properties = vec![
            (status::OVERALL_STATUS, json!(self.overall)),
            (status::OVERALL_STATUS_MESSAGE, json!(self.overall_message)),
            (source, json!(self.source)),
        ];
        let domains = [
            (&self.link, json!(link_status(self.link.reported))),
            (&self.transport, transport),
            (
                &self.synchronization,
                json!(synchronization_status(self.synchronization.reported)),
            ),
            (&self.content, content),
        ];
        for ([value_id, message_id, counter_id], (domain, value)) in ids.into_iter().zip(domains) {
            properties.push((value_id, value));
            properties.push((message_id, json!(domain.message)));
            properties.push((counter_id, json!(domain.transitions)));
        }
        properties
    }
}

/// The link status is never neutral.
fn link_status(health: Option<Health>) -> NcLinkStatus {
    match health {
        None | Some(Health::Healthy) => NcLinkStatus::AllUp,
        Some(Health::PartiallyHealthy) => NcLinkStatus::SomeDown,
        Some(Health::Unhealthy) => NcLinkStatus::AllDown,
    }
}

macro_rules! status_of {
    ($name:ident -> $status:ident($neutral:ident)) => {
        fn $name(health: Option<Health>) -> $status {
            match health {
                None => $status::$neutral,
                Some(Health::Healthy) => $status::Healthy,
                Some(Health::PartiallyHealthy) => $status::PartiallyHealthy,
                Some(Health::Unhealthy) => $status::Unhealthy,
            }
        }
    };
}

use bcp_008_01::{NcConnectionStatus, NcStreamStatus};
status_of!(connection_status -> NcConnectionStatus(Inactive));
status_of!(stream_status -> NcStreamStatus(Inactive));
status_of!(transmission_status -> NcTransmissionStatus(Inactive));
status_of!(essence_status -> NcEssenceStatus(Inactive));
status_of!(synchronization_status -> NcSynchronizationStatus(NotUsed));

#[cfg(test)]
mod test {
    use super::*;

    const DELAY: Duration = Duration::from_secs(3);

    struct Fixture {
        monitor: Monitor,
        status: StreamStatus,
        synchronization: Synchronization,
        start: Instant,
    }

    impl Fixture {
        /// An active receiver whose activation is long over.
        fn settled() -> Self {
            let mut it = Self::inactive();
            it.monitor.activate(it.start);
            it.start += Duration::from_secs(100);
            it.observe(0.0);
            it
        }

        fn inactive() -> Self {
            let mut it = Self {
                monitor: Monitor::new(MonitorKind::Receiver, DELAY, true),
                status: StreamStatus {
                    link: Condition::healthy(),
                    transport: Some(Condition::healthy()),
                    content: Some(Condition::healthy()),
                    counters: vec![],
                },
                synchronization: Synchronization {
                    condition: Some(Condition::healthy()),
                    source: Some("gm1 on eth0".to_owned()),
                },
                start: Instant::now(),
            };
            it.observe(0.0);
            it
        }

        fn at(&self, secs: f64) -> Instant {
            self.start + Duration::from_secs_f64(secs)
        }

        fn observe(&mut self, secs: f64) {
            let now = self.at(secs);
            self.monitor
                .observe(&self.status, &self.synchronization, now);
        }

        fn transport(&mut self, secs: f64, condition: Condition) {
            self.status.transport = Some(condition);
            self.observe(secs);
        }

        fn advance(&mut self, secs: f64) {
            self.monitor.advance(self.at(secs));
        }

        fn get(&self, id: NcPropertyId) -> Value {
            self.monitor
                .properties()
                .into_iter()
                .find(|(it, _)| *it == id)
                .unwrap()
                .1
        }

        /// Connection status, transition counter and message.
        fn connection(&self) -> (u64, u64, Value) {
            (
                self.get(rx::CONNECTION_STATUS).as_u64().unwrap(),
                self.get(rx::CONNECTION_STATUS_TRANSITION_COUNTER)
                    .as_u64()
                    .unwrap(),
                self.get(rx::CONNECTION_STATUS_MESSAGE),
            )
        }

        fn overall(&self) -> (u64, Value) {
            (
                self.get(status::OVERALL_STATUS).as_u64().unwrap(),
                self.get(status::OVERALL_STATUS_MESSAGE),
            )
        }
    }

    #[test]
    fn problems_after_an_activation_are_held_back() {
        let mut it = Fixture::inactive();
        assert_eq!(it.connection(), (0, 0, Value::Null));
        assert_eq!(it.overall(), (0, Value::Null));
        assert_eq!(it.get(rx::LINK_STATUS), 1);
        assert_eq!(it.get(rx::EXTERNAL_SYNCHRONIZATION_STATUS), 1);

        it.monitor.activate(it.start);
        assert_eq!(it.connection(), (1, 0, Value::Null));
        assert_eq!(it.overall(), (1, Value::Null));
        it.transport(0.1, Condition::unhealthy("no packets"));
        assert_eq!(it.connection(), (1, 0, Value::Null));
        assert_eq!(it.monitor.due(), Some(it.at(3.0)));
        it.advance(2.9);
        assert_eq!(it.connection(), (1, 0, Value::Null));
        it.advance(3.0);
        assert_eq!(it.connection(), (3, 1, json!("no packets")));
        assert_eq!(it.overall(), (3, json!("no packets")));
        assert_eq!(it.monitor.due(), None);
    }

    #[test]
    fn a_problem_that_is_over_in_time_is_never_reported() {
        let mut it = Fixture::inactive();
        it.monitor.activate(it.start);
        it.transport(0.1, Condition::unhealthy("no packets"));
        it.transport(1.0, Condition::healthy());
        it.advance(3.0);
        assert_eq!(it.connection(), (1, 0, Value::Null));
    }

    #[test]
    fn recovery_is_reported_once_it_lasts() {
        let mut it = Fixture::settled();
        it.transport(0.0, Condition::unhealthy("no packets"));
        assert_eq!(it.connection(), (3, 1, json!("no packets")));
        it.transport(1.0, Condition::healthy());
        assert_eq!(it.monitor.due(), Some(it.at(4.0)));
        // interrupted
        it.transport(3.0, Condition::unhealthy("no packets"));
        it.transport(3.1, Condition::healthy());
        it.advance(4.0);
        assert_eq!(it.connection(), (3, 1, json!("no packets")));
        it.advance(6.1);
        assert_eq!(it.connection(), (1, 1, json!("Previously: no packets")));
        assert_eq!(it.overall(), (1, json!("Previously: no packets")));
        // the next problem replaces the message
        it.transport(7.0, Condition::partially_healthy("one leg"));
        assert_eq!(it.connection(), (2, 2, json!("one leg")));
    }

    #[test]
    fn partial_recovery() {
        let mut it = Fixture::settled();
        it.transport(0.0, Condition::unhealthy("no packets"));
        it.transport(1.0, Condition::partially_healthy("one leg"));
        it.transport(2.0, Condition::healthy());
        // it has been at least partially healthy for 3 s, but not healthy
        it.advance(4.0);
        assert_eq!(it.connection().0, 2);
        it.advance(5.0);
        assert_eq!(it.connection().0, 1);
        assert_eq!(it.connection().1, 1);
    }

    #[test]
    fn deactivation_is_immediate_and_not_counted() {
        let mut it = Fixture::settled();
        it.transport(0.0, Condition::unhealthy("no packets"));
        it.monitor.deactivate(it.at(1.0));
        assert_eq!(it.connection(), (0, 1, json!("Previously: no packets")));
        assert_eq!(it.overall(), (0, json!("Previously: no packets")));
        // what is still observed of the stopped stream does not matter
        it.observe(1.1);
        assert_eq!(it.connection().0, 0);

        it.monitor.activate(it.at(2.0));
        assert_eq!(it.connection(), (1, 0, Value::Null));
        assert_eq!(it.overall(), (1, Value::Null));
    }

    #[test]
    fn counters_are_kept_without_auto_reset() {
        let mut it = Fixture::settled();
        it.monitor.set_auto_reset(false);
        it.transport(0.0, Condition::unhealthy("no packets"));
        it.monitor.activate(it.at(1.0));
        assert_eq!(it.connection(), (1, 1, json!("Previously: no packets")));
        it.monitor.reset();
        assert_eq!(it.connection(), (1, 0, Value::Null));
    }

    #[test]
    fn reset_messages_stay_reset_until_something_changes() {
        let mut it = Fixture::settled();
        it.transport(0.0, Condition::unhealthy("no packets"));
        it.monitor.reset();
        it.observe(1.0);
        assert_eq!(it.connection(), (3, 0, Value::Null));
        assert_eq!(it.overall(), (3, Value::Null));
        it.transport(2.0, Condition::unhealthy("late packets"));
        assert_eq!(it.connection(), (3, 0, json!("late packets")));
        assert_eq!(it.overall(), (3, json!("late packets")));
    }

    #[test]
    fn the_link_is_the_root_cause() {
        let mut it = Fixture::settled();
        it.status.link = Condition::unhealthy("eth0 is down");
        it.transport(0.0, Condition::unhealthy("no packets"));
        assert_eq!(it.get(rx::LINK_STATUS), 3);
        assert_eq!(it.overall(), (3, json!("eth0 is down")));
        // also of an inactive receiver, whose overall status is inactive nevertheless
        it.monitor.deactivate(it.at(1.0));
        assert_eq!(it.get(rx::LINK_STATUS), 3);
        assert_eq!(it.overall().0, 0);
    }

    #[test]
    fn source_changes_are_reported_temporarily() {
        let mut it = Fixture::settled();
        let sync = |it: &Fixture| {
            (
                it.get(rx::EXTERNAL_SYNCHRONIZATION_STATUS)
                    .as_u64()
                    .unwrap(),
                it.get(rx::EXTERNAL_SYNCHRONIZATION_STATUS_MESSAGE),
                it.get(rx::EXTERNAL_SYNCHRONIZATION_STATUS_TRANSITION_COUNTER),
                it.get(rx::SYNCHRONIZATION_SOURCE_ID),
            )
        };
        it.synchronization.source = Some("gm1 on eth1".to_owned());
        it.observe(0.0);
        let changed = json!("Source change from: gm1 on eth0");
        assert_eq!(sync(&it), (2, changed, json!(1), json!("gm1 on eth1")));
        it.advance(3.0);
        assert_eq!(sync(&it).0, 1);

        it.synchronization = Synchronization {
            condition: Some(Condition::unhealthy("no grandmaster")),
            source: None,
        };
        it.observe(4.0);
        assert_eq!(
            sync(&it),
            (3, json!("no grandmaster"), json!(2), Value::Null)
        );

        // no external synchronization, which is neutral
        it.synchronization = Synchronization::default();
        it.observe(5.0);
        assert_eq!(
            sync(&it),
            (
                0,
                json!("Previously: no grandmaster"),
                json!(2),
                json!("internal")
            )
        );
        it.synchronization.condition = Some(Condition::unhealthy("no grandmaster"));
        it.observe(6.0);
        assert_eq!(sync(&it).0, 3);
        assert_eq!(sync(&it).2, 2);
    }

    #[test]
    fn packet_counters_can_be_reset() {
        let mut it = Fixture::settled();
        let lost = |value| {
            vec![Counter {
                kind: CounterKind::Lost,
                name: "eth0".to_owned(),
                description: "lost".to_owned(),
                value,
            }]
        };
        let value = |it: &Fixture| it.monitor.counters(CounterKind::Lost)[0].value;
        it.status.counters = lost(5);
        it.observe(0.0);
        assert_eq!(value(&it), 5);
        it.monitor.reset();
        assert_eq!(value(&it), 0);
        it.status.counters = lost(7);
        it.observe(1.0);
        assert_eq!(value(&it), 2);
        // the backend starts over with every start of the stream
        it.status.counters = lost(3);
        it.observe(2.0);
        assert_eq!(value(&it), 5);
        assert!(it.monitor.counters(CounterKind::Late).is_empty());
    }

    #[test]
    fn without_a_delay_everything_is_immediate() {
        let mut it = Fixture::settled();
        it.monitor.set_delay(Duration::ZERO, it.at(0.0));
        it.transport(0.0, Condition::unhealthy("no packets"));
        assert_eq!(it.connection().0, 3);
        it.transport(0.1, Condition::healthy());
        assert_eq!(it.connection().0, 1);
        it.monitor.activate(it.at(1.0));
        it.transport(1.0, Condition::unhealthy("no packets"));
        assert_eq!(it.connection().0, 3);
    }
}
