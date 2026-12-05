use crate::client::JoinRule;
use crate::data::{Defect, Part, Scope};
use crate::protocol::Form;
use crate::runs::selected;
use crate::search::{Model, bounded};
use crate::store::Commit;
use crate::world::{Event, World};

const A: Part = Part::A;
const B: Part = Part::B;
const PEER: Scope = Scope::One(B);

fn initial(rule: JoinRule) -> World {
    World::new_form(Form::O, Defect::None).with_join_rule(rule)
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct JoinAlphabet {
    world: World,
    began: bool,
    changed: [bool; 2],
}

impl JoinAlphabet {
    fn new(rule: JoinRule) -> Self {
        Self {
            world: initial(rule),
            began: false,
            changed: [false; 2],
        }
    }
}

impl Model for JoinAlphabet {
    type Event = Event;

    fn events(&self) -> Vec<Event> {
        use Commit::{Busy, Full, Known};
        use Event::*;
        self.world
            .events()
            .into_iter()
            .filter(|event| match *event {
                Start(A, Known) => !self.began || self.world.disk().behind()[A.index()],
                Step(A, .., Known | Busy | Full)
                | StagePeer(B, .., Known | Busy | Full)
                | Tail(A, Known)
                | Publish(A, .., Known | Busy | Full)
                | Abandon(A, .., Known)
                | Reopen
                | DeliverSync(.., Known)
                | DeliverHeld(.., Known)
                | LoseSync(..) => true,
                PowerCut { .. } | Kill => self.world.open && self.world.disk().behind()[A.index()],
                SendSync(_, false) => self.world.responses.len() < 2,
                Other(part) => !self.changed[part.index()],
                _ => false,
            })
            .collect()
    }

    fn apply(&mut self, event: &Event) {
        self.world.apply(event);
        match *event {
            Event::Start(A, _) => self.began = true,
            Event::Other(part) => self.changed[part.index()] = true,
            _ => {}
        }
    }

    fn violation(&self, previous: Option<(&Self, &Event)>) -> Option<String> {
        if let Some(fault) = self
            .world
            .violation(previous.map(|(prior, event)| (&prior.world, event)))
        {
            return Some(fault);
        }
        if let Some(fault) = self.world.atomic_membership() {
            return Some(fault);
        }
        if self.world.disk().join_rule == JoinRule::ServerDecides {
            if self.world.held_sync.is_some() || self.world.disk().join.is_some() {
                return Some(
                    "Server-decided join held an ordinary response or reserved a header".into(),
                );
            }
        } else if let Some((prior, Event::Reopen)) = previous
            && prior.world.join_steps_left().is_some_and(|left| left > 1)
            && (self.world.disk().join.is_some() || self.world.scheduled_repair() != Some(A))
        {
            return Some(
                "Incomplete join survived reopen or was left without a fresh attempt".into(),
            );
        }
        None
    }

    fn summary(&self) -> String {
        self.world.summary()
    }
}

macro_rules! step {
    ($world:expr, $pattern:pat) => {
        selected($world, stringify!($pattern), |event| {
            matches!(event, $pattern)
        });
    };
}

fn capture_peer(world: &mut World) {
    use Commit::Known;
    use Event::*;
    step!(world, SendSync(PEER, false));
    step!(world, DeliverSync(_, PEER, _, Known));
}

fn open_reservation() -> World {
    use Commit::Known;
    use Event::*;
    let mut world = initial(JoinRule::ReleaseAtReopen);
    step!(&mut world, Start(A, Known));
    step!(&mut world, Other(A));
    step!(&mut world, Step(A, _, 1, Known));
    step!(&mut world, Step(A, _, 2, Known));
    step!(&mut world, Tail(A, Known));
    assert_eq!(world.join_steps_left(), Some(2));
    world
}

fn release_witnesses() {
    use Commit::{Busy, Known};
    use Event::*;
    let before = open_reservation();
    for blocked in [1, 8, 64] {
        let mut world = before.clone();
        for _ in 0..blocked {
            step!(&mut world, Other(B));
            capture_peer(&mut world);
            step!(&mut world, Step(A, _, 1, Busy));
            assert_eq!(world.disk().cut(B).head, 0);
            assert_eq!(world.held_head(), Some(world.server.head()));
        }

        let same = world.clone();
        capture_peer(&mut world);
        step!(&mut world, Step(A, _, 1, Busy));
        assert_eq!(world, same);

        step!(&mut world, Step(A, _, 1, Known));
        step!(&mut world, PowerCut { keep: 0, drop: 1 });
        step!(&mut world, Reopen);
        assert!(world.disk().join.is_none());
        assert_eq!(world.scheduled_repair(), Some(A));
        step!(&mut world, DeliverHeld(PEER, _, Known));
        assert_eq!(world.disk().cut(B).head, world.server.head());
        assert!(world.disk().behind()[A.index()]);
        println!(
            "Release: {blocked} advancing peer responses held before a cut, plus an exact capture/deliver/Busy repeat. Reopen abandons A and releases B at head {}.",
            world.disk().cut(B).head
        );
    }
}

fn repeated_releases() {
    use Commit::Known;
    use Event::*;
    let mut world = initial(JoinRule::ReleaseAtReopen);
    for cycle in 1..=8 {
        step!(&mut world, Start(A, Known));
        step!(&mut world, Step(A, _, 1, Known));
        step!(&mut world, Step(A, _, 2, Known));
        step!(&mut world, Other(A));
        step!(&mut world, Tail(A, Known));
        step!(&mut world, Other(B));
        capture_peer(&mut world);
        step!(&mut world, Step(A, _, 1, Known));
        step!(&mut world, PowerCut { keep: 0, drop: 1 });
        step!(&mut world, Reopen);
        assert!(world.disk().join.is_none());
        assert_eq!(world.scheduled_repair(), Some(A));
        assert_eq!(world.disk().cut(B).head, 0);
        assert_eq!(world.held_head(), Some(cycle * 2));
    }
    println!(
        "Release: eight successful stage/cut/reopen cycles. Starting each next repair before delivering the held reply leaves B at head 0 with head 16 held."
    );
}

fn moving_head() {
    use Commit::Known;
    use Event::*;
    let mut world = initial(JoinRule::ServerDecides);
    for attempt in 1..=64 {
        step!(&mut world, Start(A, Known));
        step!(&mut world, Step(A, _, 1, Known));
        step!(&mut world, Step(A, _, 2, Known));
        step!(&mut world, Other(B));
        capture_peer(&mut world);
        step!(&mut world, Tail(A, Known));
        step!(&mut world, Other(B));
        capture_peer(&mut world);
        step!(&mut world, Publish(A, .., Known));
        capture_peer(&mut world);
        assert_eq!(world.disk().cut(A).head, 2 * attempt - 1);
        assert_eq!(world.disk().cut(B).head, 2 * attempt);
        assert_eq!(world.scheduled_repair(), Some(A));
        assert!(world.held_sync.is_none());
        assert_eq!(world.disk().behind(), [true, false]);
    }
    println!(
        "Server-decided: 64 cut-free attempts each pin a tail and receive three immediate peer responses. A reaches 127, B reaches 128, and the one-cut gap remains."
    );
}

fn quiescent(rule: JoinRule) {
    use Commit::Known;
    use Event::*;
    let mut world = initial(rule);
    step!(&mut world, Start(A, Known));
    step!(&mut world, Step(A, _, 1, Known));
    step!(&mut world, Step(A, _, 2, Known));
    if rule == JoinRule::ReleaseAtReopen {
        step!(&mut world, Tail(A, Known));
        step!(&mut world, Publish(A, .., Known));
        println!(
            "Release: quiescent join in five successful events from allocation through publication."
        );
    } else {
        step!(&mut world, Publish(A, .., Known));
        assert_eq!(world.disk().behind(), [true, false]);
        let version = world.disk().current[A.index()];
        capture_peer(&mut world);
        assert_eq!(world.disk().current[A.index()], version);
        assert!(world.held_sync.is_none());
        println!(
            "Server-decided: quiescent join in six successful events through the first eligible ordinary response, with no row copy on attach."
        );
    }
    assert!(world.quiet());
}

fn two_behind() {
    use Commit::Known;
    use Event::*;
    let mut world = initial(JoinRule::ServerDecides);
    step!(&mut world, Start(A, Known));
    step!(&mut world, Start(B, Known));
    assert_eq!(world.disk().behind(), [true, true]);
    for index in [1, 2] {
        selected(
            &mut world,
            "stage A",
            |event| matches!(event, Step(A, _, row, Known) if *row == index),
        );
        selected(
            &mut world,
            "stage B",
            |event| matches!(event, Step(B, _, row, Known) if *row == index),
        );
    }
    step!(&mut world, Publish(A, .., Known));
    step!(&mut world, Publish(B, .., Known));
    step!(&mut world, Other(B));
    step!(&mut world, SendSync(Scope::Both, false));
    step!(&mut world, DeliverSync(_, Scope::Both, _, Known));
    assert_eq!(world.disk().behind(), [true, true]);
    assert_eq!(world.disk().shared.unwrap().cut.head, 0);
    assert_eq!(world.scheduled_repair(), Some(A));
    step!(&mut world, Start(A, Known));
    step!(&mut world, Step(A, _, 1, Known));
    step!(&mut world, Step(A, _, 2, Known));
    step!(&mut world, Publish(A, .., Known));
    step!(&mut world, SendSync(Scope::Both, false));
    step!(&mut world, DeliverSync(_, Scope::Both, _, Known));
    assert_eq!(world.disk().behind(), [false, true]);
    assert_eq!(world.disk().cut(A).head, 1);
    assert_eq!(world.scheduled_repair(), Some(B));
    println!(
        "Server-decided: a no-attached response can advertise a newer head and schedule another catch-up without advancing the installed header."
    );
}

fn captured_before_readiness() {
    use Commit::Known;
    use Event::*;
    let mut world = initial(JoinRule::ServerDecides);
    step!(&mut world, Start(A, Known));
    step!(&mut world, SendSync(PEER, false));
    step!(&mut world, Step(A, _, 1, Known));
    step!(&mut world, Step(A, _, 2, Known));
    step!(&mut world, Publish(A, .., Known));
    step!(&mut world, DeliverSync(_, PEER, _, Known));
    assert_eq!(world.disk().behind(), [true, false]);
    capture_peer(&mut world);
    assert!(world.quiet());
}

pub(crate) fn reading() {
    for rule in [JoinRule::ReleaseAtReopen, JoinRule::ServerDecides] {
        let result = bounded(JoinAlphabet::new(rule), 11, 400_000);
        let search = result.search;
        println!(
            "{rule:?}: checked through depth {}, {} states{}",
            search.depth,
            search.states,
            if result.complete { "" } else { " (state cap)" },
        );
        if let Some(failure) = search.failure {
            println!("{failure}");
        }
        quiescent(rule);
    }
    release_witnesses();
    repeated_releases();
    moving_head();
    two_behind();
    captured_before_readiness();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_join_rules_preserve_the_shared_read_in_the_join_alphabet() {
        for rule in [JoinRule::ReleaseAtReopen, JoinRule::ServerDecides] {
            let result = bounded(JoinAlphabet::new(rule), 11, 400_000);
            assert!(result.complete);
            if let Some(failure) = result.search.failure {
                panic!("{rule:?}\n{failure}");
            }
        }
    }

    #[test]
    fn released_reservation_and_reservation_free_progress() {
        quiescent(JoinRule::ReleaseAtReopen);
        quiescent(JoinRule::ServerDecides);
        release_witnesses();
        repeated_releases();
        moving_head();
        two_behind();
        captured_before_readiness();
    }
}
