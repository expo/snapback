use crate::search::{self, Model};
use crate::store::{Commit, Durability, Store};
use std::fmt;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Authority {
    epoch: u8,
    readable: bool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Seal {
    version: u8,
    cut: usize,
    epoch: u8,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Version {
    seal: Seal,
    row: i32,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Replacement {
    seal: Seal,
    staged: Option<i32>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Replica {
    authority: Authority,
    current: Version,
    attempt: Option<Replacement>,
}

impl Replica {
    fn publish(&mut self, completion: Version, defect: AccessDefect) -> Option<Seal> {
        let attempt = self.attempt?;
        let seal = completion.seal;
        // @ref LLP 3000.043#7-installing-what-the-server-sends — authorization is part of the publication seal.
        if (defect != AccessDefect::IgnoreAuthorityAtPublish
            && (!self.authority.readable || seal.epoch != self.authority.epoch))
            || attempt.seal != seal
            || attempt.staged != Some(completion.row)
        {
            return None;
        }
        self.current = completion;
        self.attempt = None;
        Some(seal)
    }

    fn read(&self, defect: AccessDefect) -> Option<i32> {
        (self.authority.readable || defect == AccessDefect::KeepVisible).then_some(self.current.row)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum AccessDefect {
    None,
    IgnoreAuthorityAtPublish,
    KeepVisible,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct AccessWorld {
    server_rows: [i32; 2],
    server_authority: Authority,
    delivered: Vec<Authority>,
    notices: Option<Authority>,
    completions: Option<Version>,
    publication: Option<Seal>,
    started: bool,
    replica: Store<Replica>,
    defect: AccessDefect,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AccessEvent {
    Start,
    Stage,
    Revoke,
    DeliverRevocation,
    DeliverCompletion,
}

impl AccessWorld {
    fn new(defect: AccessDefect) -> Self {
        let initial = Authority {
            epoch: 1,
            readable: true,
        };
        let image = Replica {
            authority: initial,
            current: Version {
                seal: Seal {
                    version: 1,
                    cut: 0,
                    epoch: 1,
                },
                row: 10,
            },
            attempt: None,
        };
        Self {
            server_rows: [10, 11],
            server_authority: initial,
            delivered: vec![initial],
            notices: None,
            completions: None,
            publication: None,
            started: false,
            replica: Store::new(image),
            defect,
        }
    }
}

impl Model for AccessWorld {
    type Event = AccessEvent;

    fn events(&self) -> Vec<AccessEvent> {
        let mut events = vec![];
        if !self.started {
            events.push(AccessEvent::Start);
        }
        if self
            .replica
            .current()
            .attempt
            .is_some_and(|a| a.staged.is_none())
        {
            events.push(AccessEvent::Stage);
        }
        if self.server_authority.readable && self.completions.is_some() {
            events.push(AccessEvent::Revoke);
        }
        if self.notices.is_some() {
            events.push(AccessEvent::DeliverRevocation);
        }
        if self.completions.is_some() {
            events.push(AccessEvent::DeliverCompletion);
        }
        events
    }

    fn apply(&mut self, event: &AccessEvent) {
        use AccessEvent::*;
        let mut image = *self.replica.current();
        let durability = match event {
            Start => {
                image.attempt = Some(Replacement {
                    seal: Seal {
                        version: 2,
                        cut: 1,
                        epoch: self.server_authority.epoch,
                    },
                    staged: None,
                });
                self.started = true;
                Durability::Strict
            }
            Stage => {
                let attempt = image.attempt.as_mut().unwrap();
                let seal = attempt.seal;
                let row = self.server_rows[seal.cut];
                attempt.staged = Some(row);
                self.completions = Some(Version { seal, row });
                Durability::Relaxed
            }
            Revoke => {
                self.server_authority = Authority {
                    epoch: 2,
                    readable: false,
                };
                self.notices = Some(self.server_authority);
                return;
            }
            DeliverRevocation => {
                let notice = self.notices.take().unwrap();
                self.delivered.push(notice);
                image.authority = notice;
                Durability::Strict
            }
            DeliverCompletion => {
                let completion = self.completions.take().unwrap();
                let Some(seal) = image.publish(completion, self.defect) else {
                    return;
                };
                self.publication = Some(seal);
                Durability::Strict
            }
        };
        self.replica.commit(image, durability, Commit::Known);
    }

    fn violation(&self, previous: Option<(&Self, &AccessEvent)>) -> Option<String> {
        let authority = self.delivered.last().unwrap();
        if let Some((before, _)) = previous
            && let Some(seal) = self.publication
            && before.publication != Some(seal)
            && (!authority.readable || authority.epoch != seal.epoch)
        {
            return Some(
                "Invariant 7: published a replacement after its read authority was revoked".into(),
            );
        }
        let observed_cut = self.publication.map_or(0, |seal| seal.cut);
        let expected = authority.readable.then_some(self.server_rows[observed_cut]);
        let visible = self.replica.current().read(self.defect);
        (visible != expected).then(|| {
            format!("Invariant 7: after the delivered authority at epoch {}, visible row is {visible:?}, expected {expected:?}", authority.epoch)
        })
    }

    fn summary(&self) -> String {
        format!(
            "server authority={:?}; delivered={:?}; publication={:?}; visible={:?}",
            self.server_authority,
            self.delivered,
            self.publication,
            self.replica.current().read(self.defect)
        )
    }
}

impl fmt::Display for AccessEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Start => "Allocate v2 under the initial read grant",
            Self::Stage => "Stage cut 1 in v2 and queue its completion",
            Self::Revoke => "Server revokes access and sends the new authority",
            Self::DeliverRevocation => "Install the read revocation",
            Self::DeliverCompletion => "Deliver the queued completion for v2",
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ExpiringRow {
    value: i32,
    ends: u8,
}

const ROW: ExpiringRow = ExpiringRow { value: 11, ends: 2 };

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum ExpiryDefect {
    None,
    IncludeEndpoint,
    UseCaptureClock,
    SendExpired,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct TimedPacket {
    captured_at: u8,
    row: Option<ExpiringRow>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ExpiryWorld {
    server_time: u8,
    reader_time: u8,
    issued: Option<TimedPacket>,
    observed_delivery: Option<u8>,
    cached: Option<TimedPacket>,
    defect: ExpiryDefect,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ExpiryEvent {
    TickServer,
    TickReader,
    Send,
    Deliver,
}

impl ExpiryWorld {
    fn new(defect: ExpiryDefect) -> Self {
        Self {
            server_time: 0,
            reader_time: 0,
            issued: None,
            observed_delivery: None,
            cached: None,
            defect,
        }
    }

    fn read(&self) -> Option<i32> {
        let cached = self.cached?;
        let row = cached.row?;
        let read_time = if self.defect == ExpiryDefect::UseCaptureClock {
            cached.captured_at
        } else {
            self.reader_time
        };
        let visible = if self.defect == ExpiryDefect::IncludeEndpoint {
            read_time <= row.ends
        } else {
            read_time < row.ends
        };
        visible.then_some(row.value)
    }
}

impl Model for ExpiryWorld {
    type Event = ExpiryEvent;

    fn events(&self) -> Vec<ExpiryEvent> {
        let mut events = vec![];
        if self.server_time < ROW.ends + 1 {
            events.push(ExpiryEvent::TickServer);
        }
        if self.reader_time < ROW.ends + 1 {
            events.push(ExpiryEvent::TickReader);
        }
        if self.issued.is_none() {
            events.push(ExpiryEvent::Send);
        } else if self.observed_delivery.is_none() {
            events.push(ExpiryEvent::Deliver);
        }
        events
    }

    fn apply(&mut self, event: &ExpiryEvent) {
        match event {
            ExpiryEvent::TickServer => self.server_time += 1,
            ExpiryEvent::TickReader => self.reader_time += 1,
            ExpiryEvent::Send => {
                self.issued = Some(TimedPacket {
                    captured_at: self.server_time,
                    row: (self.server_time < ROW.ends || self.defect == ExpiryDefect::SendExpired)
                        .then_some(ROW),
                });
            }
            ExpiryEvent::Deliver => {
                self.cached = self.issued;
                self.observed_delivery = self.issued.map(|p| p.captured_at);
            }
        }
    }

    fn violation(&self, _: Option<(&Self, &ExpiryEvent)>) -> Option<String> {
        // The independent fixture's lifetime table is [0, 2).
        let allowed = |instant| matches!(instant, 0 | 1);
        if let Some(sent) = self.issued
            && sent.row != allowed(sent.captured_at).then_some(ROW)
        {
            return Some("Invariant 7: server sent a row outside its visibility interval".into());
        }
        let expected = (allowed(self.reader_time) && self.observed_delivery.is_some_and(allowed))
            .then_some(ROW.value);
        let actual = self.read();
        (actual != expected).then(|| {
            format!(
                "Invariant 9: read at client instant {} shows {actual:?}, expected {expected:?}",
                self.reader_time
            )
        })
    }

    fn summary(&self) -> String {
        format!(
            "server time={}; reader time={}; sent={:?}; visible={:?}",
            self.server_time,
            self.reader_time,
            self.issued,
            self.read()
        )
    }
}

impl fmt::Display for ExpiryEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TickServer => "Advance the server clock by one",
            Self::TickReader => "Advance the reader clock by one",
            Self::Send => "Capture and send the confirmed image",
            Self::Deliver => "Install the captured image",
        })
    }
}

pub(crate) fn reading() {
    search::check_clean(
        "revocation during replacement",
        AccessWorld::new(AccessDefect::None),
        6,
    );
    search::check_seed(
        "publish after revocation",
        AccessWorld::new(AccessDefect::IgnoreAuthorityAtPublish),
        6,
        "Invariant 7: published",
    );
    search::check_seed(
        "keep old rows readable after revocation",
        AccessWorld::new(AccessDefect::KeepVisible),
        6,
        "Invariant 7: after",
    );

    search::check_clean(
        "expiry with separate clocks",
        ExpiryWorld::new(ExpiryDefect::None),
        8,
    );
    for (defect, check) in [
        (ExpiryDefect::IncludeEndpoint, "Invariant 9"),
        (ExpiryDefect::UseCaptureClock, "Invariant 9"),
        (ExpiryDefect::SendExpired, "Invariant 7"),
    ] {
        search::check_seed(&format!("{defect:?}"), ExpiryWorld::new(defect), 8, check);
    }
    use ExpiryEvent::*;
    let mut world = ExpiryWorld::new(ExpiryDefect::None);
    for event in [Send, Deliver, TickServer, TickServer] {
        assert!(world.events().contains(&event));
        world.apply(&event);
        assert!(world.violation(None).is_none());
    }
    assert_eq!(world.read(), Some(ROW.value));
    for event in [TickReader, TickReader] {
        world.apply(&event);
        assert!(world.violation(None).is_none());
    }
    assert_eq!(world.read(), None);
}

#[cfg(test)]
mod tests {
    #[test]
    fn staged_data_cannot_outrun_delivered_visibility_evidence() {
        super::reading();
    }
}
