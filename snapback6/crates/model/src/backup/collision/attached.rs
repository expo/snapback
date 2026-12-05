use super::{Collision, Event, Packet, REUSED, Replica};
use crate::client::JoinRule;
use crate::data::{Defect, Part};
use crate::protocol::Form;
use crate::search::{Model, bounded};
use crate::server::Answer;
use crate::store::{Commit, Durability, Store};
use std::fmt;

const A: Part = Part::A;
const B: Part = Part::B;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Joined {
    collision: Collision,
    detached: [bool; 2],
    wrote_b: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JoinEvent {
    Backup(Event),
    Detach(usize),
    IncrementB,
}

impl fmt::Display for JoinEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Backup(event) => event.fmt(f),
            Self::Detach(slot) => write!(f, "Start a replacement of B on replica {slot}"),
            Self::IncrementB => f.write_str("Another writer increments B"),
        }
    }
}

impl Joined {
    fn new(defect: Defect) -> Self {
        let mut collision = Collision::new(Form::O2, defect, false);
        collision.compose_join = true;
        let replica = collision.replicas[0].as_mut().unwrap();
        let mut disk = replica.store.current().clone();
        disk.join_rule = JoinRule::AttachTail;
        replica.store = Store::new(disk);
        let mut world = Self {
            collision,
            detached: [false; 2],
            wrote_b: false,
        };
        world.apply(&JoinEvent::Detach(0));
        world
    }

    fn replica_checks(&self, slot: usize, replica: &Replica) -> Option<String> {
        let disk = replica.store.current();
        let observed = replica.observation.current();
        let mut history = self.collision.history.clone();
        history.saved.clone_from(&replica.saved);
        let (expected, pending) = history.view_form(Form::O2, observed, disk.validation_cursor);
        let actual = disk.read(self.collision.defect);
        if actual.rows != expected {
            return Some(format!(
                "Invariant 4: replica {slot} disagrees with replay of its saved actions"
            ));
        }
        for part in Part::BOTH {
            let index = part.index();
            let read = history.at(observed.images[index]);
            let cut = disk.cut(part);
            if disk.active(part).rows != read.rows[index]
                || (cut.incarnation, cut.head, cut.decided)
                    != (read.incarnation, read.head, read.decided)
            {
                return Some(format!(
                    "Invariant 6: replica {slot} has mismatched rows and cut for {part:?}"
                ));
            }
        }
        if actual.behind == [false; 2] {
            if observed.images[0] != observed.images[1] {
                return Some(format!(
                    "Invariant 6: replica {slot} attached two different captures"
                ));
            }
            if !pending && !history.contains_rows(&actual.rows) {
                return Some(format!(
                    "Settled read: replica {slot} shows a pair the server never held"
                ));
            }
        }
        None
    }
}

impl Model for Joined {
    type Event = JoinEvent;

    fn events(&self) -> Vec<JoinEvent> {
        let mut events: Vec<_> = self
            .collision
            .events()
            .into_iter()
            .map(JoinEvent::Backup)
            .collect();
        for (slot, replica) in self.collision.replicas.iter().enumerate() {
            if !self.detached[slot]
                && replica
                    .as_ref()
                    .is_some_and(|replica| !replica.store.current().behind()[B.index()])
            {
                events.push(JoinEvent::Detach(slot));
            }
        }
        if !self.wrote_b {
            events.push(JoinEvent::IncrementB);
        }
        events
    }

    fn apply(&mut self, event: &JoinEvent) {
        match *event {
            JoinEvent::Backup(event) => self.collision.apply(&event),
            JoinEvent::Detach(slot) => {
                let replica = self.collision.replicas[slot].as_mut().unwrap();
                let mut disk = replica.store.current().clone();
                disk.allocate(B, self.collision.server.cut(false), self.collision.defect);
                replica
                    .store
                    .commit(disk, Durability::Strict, Commit::Known);
                replica.observation.maintenance_complete();
                self.detached[slot] = true;
            }
            JoinEvent::IncrementB => {
                self.collision.server.remote_increment(B);
                self.collision.history.record(&self.collision.server, None);
                self.wrote_b = true;
            }
        }
    }

    fn violation(&self, previous: Option<(&Self, &JoinEvent)>) -> Option<String> {
        if let Some(failure) = self.collision.violation(None) {
            return Some(failure);
        }
        if self
            .collision
            .history
            .decisions_through(self.collision.history.last())
            .count()
            > 1
        {
            return Some("Invariant 3: reused id is in two server decisions".into());
        }
        if let Some((before, JoinEvent::Backup(Event::Receive(index)))) = previous
            && let Packet::Sync(slot, response, _) = &before.collision.packets[*index]
            && let Some(replica) = &self.collision.replicas[*slot]
        {
            let old = before.collision.replicas[*slot].as_ref().unwrap();
            let part = B.index();
            if old.store.current().behind()[part] && !replica.store.current().behind()[part] {
                let observed = old.observation.current();
                let cut = before.collision.history.at(observed.images[part]);
                if response.tails[part].as_ref().is_none_or(|tail| {
                    (
                        tail.base.version,
                        tail.base.cut.incarnation,
                        tail.base.cut.head,
                        tail.base.cut.decided,
                    ) != (
                        observed.versions[part],
                        cut.incarnation,
                        cut.head,
                        cut.decided,
                    )
                }) {
                    return Some(
                        "Invariant 6: queued response attached B from a different base".into(),
                    );
                }
            }
        }
        for (slot, replica) in self.collision.replicas.iter().enumerate() {
            if let Some(replica) = replica
                && let Some(failure) = self.replica_checks(slot, replica)
            {
                return Some(failure);
            }
        }
        None
    }

    fn summary(&self) -> String {
        format!(
            "{} B behind by replica: {:?}.",
            self.collision.summary(),
            self.collision.replicas.each_ref().map(|replica| {
                replica
                    .as_ref()
                    .map(|r| r.store.current().behind()[B.index()])
            }),
        )
    }
}

fn directed() {
    use Event::*;
    use JoinEvent::*;
    let mut world = Joined::new(Defect::None);
    for event in [
        Backup(Snapshot),
        Backup(Boot {
            keep_original: true,
        }),
        Backup(Admit(0, A)),
        Backup(Admit(1, A)),
        IncrementB,
        Backup(Offer(0, 1)),
        Backup(Submit(0)),
        Backup(SendSync(1)),
        Backup(Receive(1)),
        Backup(Receive(0)),
        Backup(Barrier(0)),
        Backup(Sync(0)),
    ] {
        assert!(world.events().contains(&event));
        let before = world.clone();
        world.apply(&event);
        assert!(world.violation(Some((&before, &event))).is_none());
    }
    assert_eq!(world.collision.server.retained(), 0);
    let original = world.collision.replicas[0]
        .as_ref()
        .unwrap()
        .store
        .current();
    let copy = world.collision.replicas[1]
        .as_ref()
        .unwrap()
        .store
        .current();
    assert_eq!(original.behind(), [false, false]);
    assert_eq!(original.cut(B).head, 2);
    assert_eq!(original.confirmed()[B.index()].counter, 21);
    assert_eq!(copy.behind(), [false, true]);
    assert_eq!(copy.cut(B).head, 0);
    assert_eq!(copy.intents[&1].action.id, REUSED);
    let same = original.packet(original.ledger.as_ref().unwrap().saved[&1].action);
    let mut wrong_chain = same;
    wrong_chain.numbering.as_mut().unwrap().chain ^= 1;
    for (submission, answer) in [(same, Answer::Decided), (wrong_chain, Answer::Mismatch)] {
        let reply = world
            .collision
            .server
            .submit_run(&[submission], Defect::None, |_, _| {
                panic!("an old run decided again");
            });
        assert_eq!(reply.replies[0].answer, answer);
    }
    println!(
        "Composition replay: original joins B at cut 2. Copy rejects the other chain, stays behind at 0, and keeps its reused-id action."
    );
}

pub(crate) fn reading() {
    for (defect, depth) in [(Defect::None, 10), (Defect::IgnoreSettlementDigest, 9)] {
        let result = bounded(Joined::new(defect), depth, 850_000);
        let search = result.search;
        println!(
            "Copy + join {defect:?}: depth {}, {} states{}",
            search.depth,
            search.states,
            if result.complete { "" } else { " (state cap)" }
        );
        if let Some(failure) = search.failure {
            println!("{failure}");
        } else if defect != Defect::None {
            panic!("Composed identity seed escaped");
        }
    }
    directed();
}

#[cfg(test)]
mod tests {
    #[test]
    fn attachment_requires_the_request_base_and_matching_chain() {
        super::directed();
    }
}
