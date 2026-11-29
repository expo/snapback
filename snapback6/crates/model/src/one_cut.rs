use crate::data::*;
use crate::runs::focused;
use crate::search::{self, Model};
use crate::server::Restore;
use crate::world::{Event, World};

#[derive(Clone, Eq, Hash, PartialEq)]
struct Observation {
    world: World,
    history: Vec<[Rows; 2]>,
    allow_detached: bool,
}

impl Observation {
    fn new(world: World, allow_detached: bool) -> Self {
        Self {
            history: vec![world.server.truth().clone()],
            world,
            allow_detached,
        }
    }
}

impl Model for Observation {
    type Event = Event;

    fn events(&self) -> Vec<Event> {
        self.world.events()
    }

    fn apply(&mut self, event: &Event) {
        self.world.apply(event);
        let truth = self.world.server.truth();
        if !self.history.contains(truth) {
            self.history.push(truth.clone());
        }
    }

    fn violation(&self, previous: Option<(&Self, &Event)>) -> Option<String> {
        if let Some(reason) = self
            .world
            .violation(previous.map(|(state, e)| (&state.world, e)))
        {
            return Some(reason);
        }
        let disk = self.world.disk();
        if let Some(shared) = disk.shared {
            for part in Part::BOTH {
                if !shared.detached[part.index()] {
                    assert_eq!(disk.active(part).seal.unwrap().cut, shared.cut);
                }
            }
            if !self.allow_detached && shared.detached.contains(&true) {
                return None;
            }
        }
        if !self.world.open || !disk.intents.is_empty() {
            return None;
        }
        let view = disk.visible(self.world.defect);
        (!self.history.contains(&view)).then(|| "No single server cut gives this view".into())
    }

    fn summary(&self) -> String {
        let counters: Vec<_> = self
            .history
            .iter()
            .map(|rows| rows.each_ref().map(|row| row.counter))
            .collect();
        format!(
            "{}\nshared={:?}\nserver history (counter pairs)={counters:?}",
            self.world.summary(),
            self.world.disk().shared
        )
    }
}

fn world(defect: Defect, shared: bool) -> World {
    let world = World::new(defect, Restore::KeepDecisions);
    if shared {
        world.use_shared_cut()
    } else {
        world
    }
}

fn split_view(shared: bool, allow_detached: bool, minimum: Option<usize>) {
    let initial = Observation::new(world(Defect::None, shared), allow_detached);
    let run = search::explore(initial, 5);
    println!(
        "Shared cut={shared}, include detached={allow_detached}, depth {}, {} states",
        run.depth, run.states
    );
    if let Some(failure) = &run.failure {
        println!("{failure}");
        assert_eq!(failure.reason, "No single server cut gives this view");
    }
    assert_eq!(
        run.failure.as_ref().map(|failure| failure.trace.len()),
        minimum
    );
}

fn shared_seeds() {
    for (defect, depth, invariant) in [
        (Defect::Watermark, 5, Some("Invariant 5")),
        (Defect::MissingDecided, 5, Some("Invariant 5")),
        (Defect::RelaxedRefusal, 6, Some("Invariant 10")),
        (Defect::ReuseVersion, 3, Some("Invariant 6")),
        (Defect::LowerDecided, 10, None),
        (Defect::RestoreWithoutIncarnation, 6, Some("Invariant 3")),
        (Defect::SkipRevalidation, 4, Some("Invariant 4")),
    ] {
        let run =
            search::explore_where(world(defect, true), depth, |event| focused(defect, *event));
        println!(
            "Shared-cut {defect:?}, depth {}, {} states",
            run.depth, run.states
        );
        if let Some(failure) = &run.failure {
            println!("{failure}");
        }
        match (run.failure, invariant) {
            (Some(failure), Some(expected)) => assert!(failure.reason.starts_with(expected)),
            (None, None) => println!("The shared publish guard rejects the lower prefix"),
            _ => panic!("Unexpected result for {defect:?}"),
        }
    }
}

pub(crate) fn reading() {
    split_view(false, true, Some(4));
    split_view(true, true, Some(5));
    split_view(true, false, None);
    shared_seeds();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Disk;
    use crate::runs::selected;
    use crate::store::Commit;
    use Event::*;

    macro_rules! step {
        ($world:expr, $pattern:pat $(if $guard:expr)?) => {
            selected($world, stringify!($pattern), |event| {
                matches!(event, $pattern $(if $guard)?)
            })
        };
    }

    #[test]
    fn single_cut_reading() {
        reading();
    }

    #[test]
    fn oversized_response_stages_both_without_changing_visible_versions() {
        let mut world = world(Defect::None, true);
        for part in Part::BOTH {
            step!(&mut world, Act(Mutation::Send(p, _), Commit::Known) if *p == part);
            step!(&mut world, Offer(packet) if packet.action.mutation.target() == part);
            step!(&mut world, DeliverSubmission(..));
        }
        assert_eq!(Disk::SYNC_KEYS, 2);
        let old = world.disk().current;
        step!(&mut world, SendSync(Scope::Both, false));
        step!(
            &mut world,
            DeliverSync(0, Scope::Both, _, Commit::UnknownPresent)
        );
        assert!(!world.open);
        assert_eq!(world.disk().current, old);
        assert!(world.disk().attempts.iter().all(Option::is_some));
        step!(&mut world, Reopen);
        step!(&mut world, Step(Part::A, _, 1, Commit::Known));
        step!(&mut world, PowerCut { keep: 0, drop: 1 });
        assert_eq!(world.disk().attempts[0].unwrap().cursor, 0);
        step!(&mut world, Reopen);

        for part in Part::BOTH {
            for cursor in 1..=3 {
                step!(&mut world, Step(p, _, row, Commit::Known) if *p == part && *row == cursor);
            }
            step!(&mut world, Publish(p, _, _, Commit::Known) if *p == part);
        }
        for _ in Part::BOTH {
            step!(&mut world, DeliverReply(0, _, Commit::Known));
        }
        let disk = world.disk();
        assert!(world.quiet());
        assert!(disk.intents.is_empty());
        assert_eq!(disk.shared.unwrap().detached, [false; 2]);
        assert_eq!(disk.confirmed(), *world.server.truth());
    }

    #[test]
    fn publication_advances_the_attached_peer_in_the_same_batch() {
        let mut world = world(Defect::None, true);
        step!(&mut world, Start(Part::A, Commit::Known));
        step!(&mut world, Other(Part::A));
        step!(&mut world, Other(Part::B));
        step!(&mut world, Step(Part::A, _, 1, Commit::Known));
        step!(&mut world, Step(Part::A, _, 2, Commit::Known));
        step!(&mut world, Tail(Part::A, Commit::Known));
        step!(&mut world, Step(Part::A, _, 1, Commit::Known));
        let before = world.disk().current;
        step!(&mut world, Publish(Part::A, _, _, Commit::Known));
        let after = world.disk();
        assert_ne!(before[0], after.current[0]);
        assert_eq!(before[1], after.current[1]);
        assert_eq!(after.cut(Part::A), after.cut(Part::B));
        assert_eq!(after.confirmed(), *world.server.truth());
    }

    #[test]
    fn stale_replacement_must_catch_up_before_it_joins() {
        let mut world = world(Defect::None, true);
        step!(&mut world, Start(Part::A, Commit::Known));
        step!(&mut world, Other(Part::A));
        step!(&mut world, Other(Part::B));
        step!(&mut world, SendSync(Scope::Both, false));
        step!(&mut world, DeliverSync(0, Scope::Both, _, Commit::Known));
        assert_eq!(world.disk().shared.unwrap().detached, [true, false]);
        step!(&mut world, Step(Part::A, _, 1, Commit::Known));
        step!(&mut world, Step(Part::A, _, 2, Commit::Known));
        let old = world.disk().clone();
        step!(&mut world, Publish(Part::A, _, _, Commit::Known));
        assert_eq!(world.disk(), &old);
        step!(&mut world, Tail(Part::A, Commit::Known));
        step!(&mut world, Step(Part::A, _, 1, Commit::Known));
        step!(&mut world, Publish(Part::A, _, _, Commit::Known));
        assert_eq!(world.disk().shared.unwrap().detached, [false; 2]);
        assert!(world.quiet());
    }

    #[test]
    fn publication_that_cannot_fit_the_peer_waits_for_peer_staging() {
        let mut world = world(Defect::None, true);
        step!(&mut world, Start(Part::A, Commit::Known));
        for number in 1..=2 {
            step!(&mut world, Act(Mutation::Send(Part::B, _), Commit::Known));
            step!(&mut world, Offer(packet) if packet.action.number == number);
            step!(&mut world, DeliverSubmission(0, n) if *n == number);
        }
        step!(&mut world, Step(Part::A, _, 1, Commit::Known));
        step!(&mut world, Step(Part::A, _, 2, Commit::Known));
        step!(&mut world, Tail(Part::A, Commit::Known));
        let old = world.disk().clone();
        step!(&mut world, Publish(Part::A, _, _, Commit::Known));
        assert_eq!(world.disk(), &old);
        step!(&mut world, Start(Part::B, Commit::Known));
        for cursor in 1..=4 {
            step!(&mut world, Step(Part::B, _, row, Commit::Known) if *row == cursor);
        }
        step!(&mut world, Publish(Part::A, _, _, Commit::Known));
        step!(&mut world, Publish(Part::B, _, _, Commit::Known));
        for _ in Part::BOTH {
            step!(&mut world, DeliverReply(0, _, Commit::Known));
        }
        assert!(world.quiet());
        assert_eq!(world.disk().shared.unwrap().detached, [false; 2]);
        assert!(world.disk().intents.is_empty());
        assert_eq!(world.disk().confirmed(), *world.server.truth());
    }
}
