pub(crate) mod settlement;

use crate::client::Disk;
use crate::data::{Defect, Mutation, Part, Scope};
use crate::protocol::Form;
use crate::runs::selected;
use crate::search::{Model, bounded};
use crate::store::Commit;
use crate::world::{Event, World};
use crate::{backup::collision, form_checks};
use std::sync::Arc;

const A: Part = Part::A;
const B: Part = Part::B;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Alphabet {
    Independence,
    Join,
    WritingJoin,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Probe {
    world: World,
    alphabet: Alphabet,
    started: bool,
    changed_a: bool,
    peer_at_capture: i32,
}

impl Probe {
    fn new(alphabet: Alphabet, defect: Defect) -> Self {
        let mut world = World::new_form(Form::O2, defect);
        if alphabet == Alphabet::Independence {
            world.apply(&Event::Act(Mutation::Upload(A, 1), Commit::Known));
            world.apply(&Event::Act(Mutation::Increment(B), Commit::Known));
        }
        Self {
            world,
            alphabet,
            started: false,
            changed_a: false,
            peer_at_capture: 20,
        }
    }

    fn independent_arrival(&self, previous: Option<(&Self, &Event)>) -> Option<String> {
        let (before, Event::DeliverRun(index)) = previous? else {
            return None;
        };
        let run = &before.world.runs[*index].run;
        let at = before.world.history.last();
        let reply = self
            .world
            .run_replies
            .last()
            .unwrap()
            .run_reply
            .as_ref()
            .unwrap();
        if reply.gap && (!reply.replies.is_empty() || self.world.history.last() != at) {
            return Some("A: a run refused as a gap changed the decision history".into());
        }
        for submission in run {
            let action = submission.action;
            let independent = before.world.history.saved.values().all(|earlier| {
                earlier.number >= action.number
                    || before
                        .world
                        .history
                        .decision_at(*earlier, at, Form::O2)
                        .is_some()
                    || !action
                        .mutation
                        .conflicts_with(action.id, earlier.mutation, earlier.id)
            });
            if independent
                && self
                    .world
                    .history
                    .decision_at(action, self.world.history.last(), Form::O2)
                    .is_none()
            {
                return Some(format!(
                    "A: eligible action #{} arrived without a decision in its arrival turn (gap = {})",
                    action.number, reply.gap
                ));
            }
        }
        None
    }

    fn fit(&self, before: &Self, event: &Event) -> Option<String> {
        let packet = before.world.arrived_response(event)?;
        let index = A.index();
        let base = packet.request_bases[index]?;
        let observation = before.world.observed.current();
        let local = before.world.history.at(observation.images[index]);
        let target = self.world.history.at(packet.read);
        if observation.versions[index] != base.version
            || (local.incarnation, local.head, local.decided)
                != (base.cut.incarnation, base.cut.head, base.cut.decided)
            || !before.world.disk().behind()[index]
        {
            return None;
        }
        let peer_changes: usize = Part::BOTH
            .into_iter()
            .filter_map(|part| {
                let i = part.index();
                packet.peer_reads[i]
                    .map(|at| self.world.history.at(at).rows[i].changed_keys(&target.rows[i]))
            })
            .sum();
        let tail = local.rows[index].changed_keys(&target.rows[index]);
        (peer_changes + tail <= packet.budget
            && self.world.disk().behind()[index])
            .then(|| format!(
                "C: a {tail}-key tail from cut {} to {} fit with {peer_changes} peer keys in budget {}, but A stayed behind",
                local.head, target.head, packet.budget
            ))
    }
}

impl Model for Probe {
    type Event = Event;

    fn events(&self) -> Vec<Event> {
        use Commit::{Busy, Full, Known};
        use Event::*;
        self.world
            .events()
            .into_iter()
            .filter(|event| {
                if self.alphabet == Alphabet::Independence {
                    return matches!(
                        event,
                        OfferRun(..)
                            | DeliverRun(..)
                            | LoseRun(..)
                            | DuplicateRun(..)
                            | LoseRunReply(..)
                            | DeliverRunReply(_, Known)
                            | FinishUpload(..)
                    );
                }
                match *event {
                    Start(A, Known) => !self.started || self.world.disk().behind()[A.index()],
                    Step(A, .., Known | Busy | Full)
                    | StagePeer(B, .., Known | Busy | Full)
                    | Tail(A, Known)
                    | Publish(A, .., Known | Busy | Full)
                    | Abandon(A, .., Known)
                    | Reopen
                    | DeliverSync(.., Known)
                    | DeliverHeld(.., Known)
                    | LoseSync(..) => true,
                    PowerCut { .. } | Kill => {
                        self.world.open && self.world.disk().behind()[A.index()]
                    }
                    SendSync(_, false) => {
                        self.world.responses.len() < 2
                            && (self.alphabet != Alphabet::WritingJoin
                                || self.world.server.truth()[B.index()].counter
                                    > self.peer_at_capture)
                    }
                    Other(A) => !self.changed_a,
                    Other(B) => {
                        self.world.server.truth()[B.index()].counter == self.peer_at_capture
                            && (self.alphabet == Alphabet::WritingJoin
                                || self.peer_at_capture == 20)
                    }
                    _ => false,
                }
            })
            .collect()
    }

    fn apply(&mut self, event: &Event) {
        self.world.apply(event);
        match *event {
            Event::Start(A, _) => self.started = true,
            Event::Other(A) => self.changed_a = true,
            Event::SendSync(..) => {
                self.peer_at_capture = self.world.server.truth()[B.index()].counter
            }
            _ => {}
        }
    }

    fn violation(&self, previous: Option<(&Self, &Event)>) -> Option<String> {
        if let Some(fault) = self
            .world
            .violation(previous.map(|(prior, event)| (&prior.world, event)))
            .or_else(|| self.world.atomic_membership())
        {
            return Some(fault);
        }
        match self.alphabet {
            Alphabet::Independence => self.independent_arrival(previous),
            Alphabet::Join | Alphabet::WritingJoin => {
                if let Some((before, event)) = previous
                    && before.world.arrived_response(event).is_some()
                    && self.world.held_sync.is_some()
                {
                    return Some("B: a join held an arrived ordinary response".into());
                }
                if self.alphabet == Alphabet::WritingJoin
                    && let Some((before, event)) = previous
                {
                    return self.fit(before, event);
                }
                None
            }
        }
    }

    fn summary(&self) -> String {
        self.world.summary()
    }
}

fn oversize_join() {
    use Commit::Known;
    use Event::*;
    let mut world = World::new_form(Form::O2, Defect::None);
    selected(&mut world, "detach A", |e| matches!(e, Start(A, Known)));
    selected(&mut world, "finish initial abandon", |e| {
        matches!(e, Abandon(A, _, Known))
    });
    let mut heads = vec![];
    for body in 1..=8 {
        world.apply(&Other(A));
        world.server.remote_message(A, 90, body);
        world.history.record(&world.server, None);
        world.apply(&Other(B));
        let at = world.disk().cut(A).head;
        let captured = world.capture_sync(Scope::One(B), false, Disk::SYNC_KEYS);
        assert!(captured.response.tails[A.index()].is_none());
        assert!(captured.response.segments[A.index()].is_some());
        world.apply_sync(Arc::new(captured), Known);
        assert_eq!(world.disk().cut(A).head, at);
        assert_eq!(world.disk().cut(B).head, world.server.head());
        for _ in 0..world.server.truth()[A.index()].row_count() {
            selected(&mut world, "stage the pinned segment", |e| {
                matches!(e, Step(A, .., Known))
            });
        }
        selected(&mut world, "certify the behind segment", |e| {
            matches!(e, Publish(A, .., Known))
        });
        assert_eq!(world.disk().behind(), [true, false]);
        assert!(world.disk().cut(A).head > at);
        assert_eq!(world.disk().cut(A).head, world.server.head());
        assert!(world.violation(None).is_none());
        heads.push(world.disk().cut(A).head);
    }
    world.apply(&Other(B));
    let captured = world.capture_sync(Scope::One(B), false, Disk::SYNC_KEYS);
    world.apply_sync(Arc::new(captured), Known);
    assert_eq!(world.disk().behind(), [false, false]);
    assert!(world.violation(None).is_none());
    println!(
        "C oversize: eight responses, installed behind cuts {heads:?}; next peer-only write attaches at cut {}",
        world.server.head()
    );
}

pub(crate) fn part1() {
    for (label, alphabet, defect, depth) in [
        ("A", Alphabet::Independence, Defect::None, 8),
        ("A seed", Alphabet::Independence, Defect::LaterRun, 8),
        ("B", Alphabet::Join, Defect::None, 11),
        ("B seed", Alphabet::Join, Defect::RestoreReservation, 11),
        ("C", Alphabet::WritingJoin, Defect::None, 11),
        (
            "C seed",
            Alphabet::WritingJoin,
            Defect::ApplyWrongJoinBase,
            11,
        ),
    ] {
        let result = bounded(Probe::new(alphabet, defect), depth, 300_000);
        let search = result.search;
        println!(
            "{label}: depth {}, {} states{}",
            search.depth,
            search.states,
            if result.complete { "" } else { " (state cap)" }
        );
        if let Some(failure) = search.failure {
            println!("{failure}");
        } else if defect != Defect::None {
            panic!("{label} escaped");
        }
    }
    form_checks::own_order(Form::O2);
    collision::reading(Form::O2);
    oversize_join();
}
