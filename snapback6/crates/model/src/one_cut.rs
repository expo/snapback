use crate::data::*;
use crate::runs::{required, selected};
use crate::search::{self, Model};
use crate::server::Restore as RestorePolicy;
use crate::store::Commit;
use crate::world::{Event, World};

const A: Scope = Scope::One(Part::A);
const B: Scope = Scope::One(Part::B);
type EventFilter = fn(&Event) -> bool;

#[derive(Clone, Eq, Hash, PartialEq)]
struct HistoricalRead {
    world: World,
    check_behind: bool,
}

impl Model for HistoricalRead {
    type Event = Event;

    fn events(&self) -> Vec<Event> {
        self.world.events()
    }

    fn apply(&mut self, event: &Event) {
        self.world.apply(event);
    }

    fn violation(&self, previous: Option<(&Self, &Event)>) -> Option<String> {
        if let Some(reason) = self
            .world
            .violation(previous.map(|(state, e)| (&state.world, e)))
        {
            return Some(reason);
        }
        let read = self.world.disk().read(self.world.defect);
        if !self.world.open
            || !self.world.history.saved.is_empty()
            || (!self.check_behind && read.behind.contains(&true))
        {
            return None;
        }
        (!self.world.history.contains_rows(&read.rows))
            .then(|| "No single server cut gives this view".into())
    }

    fn summary(&self) -> String {
        format!(
            "{}\nbehind={:?}",
            self.world.summary(),
            self.world.disk().behind()
        )
    }
}

fn clean() -> World {
    World::new(Defect::None, RestorePolicy::KeepDecisions)
}

pub(crate) fn reading() {
    for (world, check_behind, first) in [
        (
            World::new_partitioned(Defect::None, RestorePolicy::KeepDecisions),
            true,
            Some(4),
        ),
        (clean(), true, Some(5)),
        (clean(), false, None),
    ] {
        let shared = world.disk().shared.is_some();
        let run = search::explore(
            HistoricalRead {
                world,
                check_behind,
            },
            5,
        );
        println!(
            "Shared cut {shared}, check behind {check_behind}: depth {}, {} states",
            run.depth, run.states
        );
        if let Some(failure) = &run.failure {
            println!("{failure}");
            assert_eq!(failure.reason, "No single server cut gives this view");
        }
        assert_eq!(run.failure.map(|f| f.trace.len()), first);
    }
    seeded_rules();
    replacement_and_costs();
    inline_peer_cost();
    abandoned_stays_behind();
    retention();
}

fn seeded_rules() {
    use Commit::Known;
    use Event::*;
    let cases: [(Defect, usize, &str, EventFilter); 4] = [
        (Defect::HideBehind, 1, "Attached read omitted", |_| true),
        (
            Defect::ForgetRepair,
            2,
            "Behind partition has no scheduled replacement",
            |e| matches!(e, Start(Part::A, Known) | Abandon(Part::A, _, Known)),
        ),
        (Defect::OutrunJoin, 7, "Ordinary install advanced", |e| {
            matches!(
                e,
                Start(Part::A, Known)
                    | Step(Part::A, .., Known)
                    | Tail(Part::A, Known)
                    | Other(Part::B)
                    | SendSync(B, false)
                    | DeliverSync(_, B, _, Known)
                    | Publish(Part::A, .., Known)
            )
        }),
        (Defect::MinAck, 8, "Acknowledgement fell behind", |e| {
            matches!(
                e,
                Start(Part::B, Known)
                    | Act(Mutation::Increment(Part::A), Known)
                    | Offer(_)
                    | DeliverSubmission(..)
                    | SendSync(A | Scope::Both, false)
                    | DeliverSync(_, A | Scope::Both, _, Known)
            )
        }),
    ];
    for (defect, depth, expected, allow) in cases {
        let control = search::explore_where(clean(), depth, allow);
        println!(
            "Clean {defect:?}: depth {}, {} states",
            control.depth, control.states
        );
        if let Some(failure) = control.failure {
            panic!("Clean model failed\n{failure}");
        }
        let seed = search::explore_where(
            World::new(defect, RestorePolicy::KeepDecisions),
            depth,
            allow,
        );
        let failure = seed.failure.expect("seed must fail");
        println!(
            "Seeded {defect:?}: depth {}, {} states\n{failure}",
            seed.depth, seed.states
        );
        assert_eq!(failure.trace.len(), depth);
        assert!(failure.reason.starts_with(expected), "{failure}");
    }
}

macro_rules! step {
    ($world:expr, $pattern:pat $(if $guard:expr)?) => {
        selected($world, stringify!($pattern), |e| matches!(e, $pattern $(if $guard)?))
    };
}

fn abandoned_stays_behind() {
    use Commit::Known;
    use Event::*;
    let mut world = clean();
    step!(&mut world, Start(Part::A, Known));
    step!(&mut world, Abandon(Part::A, _, Known));
    assert!(world.disk().read(Defect::None).behind[0]);
    assert!(world.disk().attempts[0].is_none());
    assert!(!world.quiet());
    assert_eq!(world.disk().next_repair(), Some(Part::A));
    assert!(
        !world
            .events()
            .iter()
            .any(|e| matches!(e, Act(..) | Start(Part::B, _)))
    );
    step!(&mut world, Start(Part::A, Known));
    assert!(world.disk().attempts[0].is_some());
}

fn replacement_and_costs() {
    use Commit::{Busy, Known};
    use Event::*;
    let mut world = clean();
    step!(&mut world, Other(Part::A));
    step!(&mut world, SendSync(Scope::Both, false));
    let ordinary = world.queued_payload_keys();
    let before = world.disk().confirmed();
    step!(&mut world, DeliverSync(_, Scope::Both, _, Known));
    let ordinary_changes: usize = Part::BOTH
        .into_iter()
        .map(|part| before[part.index()].changed_keys(&world.disk().active(part).rows))
        .sum();
    assert_eq!((ordinary, ordinary_changes), (4, 1));

    step!(&mut world, Start(Part::A, Known));
    step!(&mut world, Step(Part::A, _, 1, Known));
    step!(&mut world, Step(Part::A, _, 2, Known));
    for _ in 0..2 {
        step!(&mut world, Act(Mutation::Send(Part::B, _), Known));
        let number = world.disk().next_number - 1;
        step!(&mut world, Offer(packet) if packet.action.number == number);
        step!(&mut world, DeliverSubmission(..));
        step!(&mut world, DeliverReply(_, _, Known));
    }
    step!(&mut world, Other(Part::A));
    step!(&mut world, Tail(Part::A, Known));
    let pin = world.disk().attempts[0].unwrap().cut.head;
    let before = world.disk().current;
    assert_eq!(world.join_steps_left(), Some(6));
    let mut unavailable = world.clone();
    for _ in 0..3 {
        step!(&mut unavailable, Other(Part::B));
        step!(&mut unavailable, SendSync(B, false));
        step!(&mut unavailable, DeliverSync(_, B, _, Known));
        step!(&mut unavailable, Step(Part::A, _, 1, Busy));
        assert_eq!(unavailable.join_steps_left(), Some(6));
    }
    for left in (2..=6).rev() {
        step!(&mut world, Other(Part::B));
        step!(&mut world, SendSync(B, false));
        step!(&mut world, DeliverSync(_, B, _, Known));
        assert_eq!(world.join_steps_left(), Some(left));
        match left {
            6 => {
                step!(&mut world, Step(Part::A, _, 1, Known));
            }
            _ => {
                step!(&mut world, StagePeer(Part::B, _, _, Known));
            }
        }
        assert_eq!(world.disk().current, before);
    }
    assert_eq!(world.held_head(), Some(world.server.head()));
    assert_eq!(world.join_steps_left(), Some(1));
    step!(&mut world, Publish(Part::A, _, _, Known));
    assert_eq!(world.disk().behind(), [false; 2]);
    assert_eq!(world.disk().shared.unwrap().cut.head, pin);
    assert!(
        world
            .disk()
            .current
            .iter()
            .zip(before)
            .all(|(now, old)| *now != old)
    );
    assert_eq!(world.disk().active(Part::B).rows.count, 2);
    assert_eq!(world.disk().active(Part::B).rows.counter, 20);
    step!(&mut world, DeliverHeld(B, _, Known));
    assert_eq!(world.disk().shared.unwrap().cut.head, pin);
    step!(&mut world, SendSync(Scope::Both, false));
    step!(&mut world, DeliverSync(_, Scope::Both, _, Known));
    assert!(world.quiet());
    println!(
        "Ordinary one-counter edit: {ordinary} image keys, {ordinary_changes} changed row key, one header. Oversized peer join: one tail row and four peer rows staged, two pointers, two seals and one header in the publication, zero visible rows copied in the flip. Six successful local turns from final pin."
    );
}

fn inline_peer_cost() {
    use Commit::Known;
    use Event::*;
    let mut world = clean();
    step!(&mut world, Start(Part::A, Known));
    step!(&mut world, Step(Part::A, _, 1, Known));
    step!(&mut world, Step(Part::A, _, 2, Known));
    step!(&mut world, Other(Part::B));
    step!(&mut world, Tail(Part::A, Known));
    assert_eq!(world.join_steps_left(), Some(1));
    assert!(world.disk().join.unwrap().peer_version.is_none());
    let [a, b] = world.disk().current;
    let old = world.disk().active(Part::B).rows.clone();
    step!(&mut world, Publish(Part::A, _, _, Known));
    let [new_a, new_b] = world.disk().current;
    assert_ne!(new_a, a);
    assert_eq!(new_b, b);
    assert_eq!(old.changed_keys(&world.disk().active(Part::B).rows), 1);
    println!(
        "Inline peer join: one changed row key, one moved pointer, two seals and one header in the publication."
    );
}

fn retention() {
    use Commit::Known;
    use Event::*;
    for (defect, expected) in [(Defect::None, 2), (Defect::MinAck, 24)] {
        let mut world = World::new(defect, RestorePolicy::KeepDecisions).with_pending_limit(24);
        step!(&mut world, Start(Part::B, Known));
        let mut peak = 0;
        for _ in 0..24 {
            step!(&mut world, Act(Mutation::Increment(Part::A), Known));
            let number = world.disk().next_number - 1;
            step!(&mut world, Offer(packet) if packet.action.number == number);
            step!(&mut world, DeliverSubmission(..));
            peak = peak.max(world.server.retained());
            step!(&mut world, DeliverReply(_, _, Known));
            let send = required(&world, "sync attached A", |e| {
                matches!(e, SendSync(A, false))
            });
            if defect == Defect::MinAck {
                world.apply(&send);
            } else {
                crate::invariants::checked_step(&mut world, send).unwrap();
            }
            step!(&mut world, DeliverSync(_, A, _, Known));
            assert!(world.disk().behind()[1]);
        }
        assert_eq!(peak, expected);
        assert_eq!(world.disk().intents.len(), 24);
        println!(
            "Behind retention {defect:?}: {peak} server outcomes at peak, 24 client intents retained."
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn shared_header_and_join() {
        super::reading();
    }
}
