use super::{A, B};
use crate::data::{Defect, Mutation, Scope};
use crate::protocol::Form;
use crate::runs::selected;
use crate::search::{Model, bounded, bounded_where};
use crate::store::{Commit, Recovery};
use crate::world::{Certify, Event, World};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Retirement(World);

impl Model for Retirement {
    type Event = Event;

    fn events(&self) -> Vec<Event> {
        use Commit::Known;
        use Event::*;
        let mut events = self.0.events();
        let can_admit =
            self.0.disk().next_number == 1 && events.iter().any(|e| matches!(e, Act(..)));
        events.retain(|event| {
            matches!(
                event,
                Start(B, Known)
                    | SendSync(_, false)
                    | DeliverSync(.., Known)
                    | LoseSync(..)
                    | Other(A)
                    | PowerCut { drop: 1.., .. }
                    | Reopen
            )
        });
        if can_admit {
            events.push(Act(Mutation::ConditionalPair, Known));
        }
        events
    }

    fn apply(&mut self, event: &Event) {
        self.0.apply(event);
    }

    fn violation(&self, previous: Option<(&Self, &Event)>) -> Option<String> {
        self.0
            .violation(previous.map(|(before, event)| (&before.0, event)))
    }

    fn summary(&self) -> String {
        self.0.summary()
    }
}

pub(crate) fn reading() {
    for defect in [Defect::None, Defect::RetirePredictedOnly] {
        let result = bounded(
            Retirement(World::new_form(Form::O2, defect).with_sync_budget(1)),
            9,
            150_000,
        );
        let search = result.search;
        println!(
            "D {defect:?}: depth {}, {} states{}",
            search.depth,
            search.states,
            if result.complete { "" } else { " (state cap)" }
        );
        if let Some(failure) = search.failure {
            println!("{failure}");
        } else {
            assert_eq!(defect, Defect::None, "D seed escaped");
        }
    }

    let mut world = World::new_form(Form::O2, Defect::None).with_sync_budget(1);
    for event in [
        Event::Other(A),
        Event::Start(B, Commit::Known),
        Event::Act(Mutation::ConditionalPair, Commit::Known),
        Event::SendSync(Scope::One(A), false),
    ] {
        world.apply(&event);
    }
    selected(&mut world, "install A at the decision cut", |e| {
        matches!(e, Event::DeliverSync(0, _, _, Commit::Known))
    });
    assert!(world.violation(None).is_none());
    let action = world.history.saved[&1];
    assert_eq!(world.history.admission_writes[&1], [true, false]);
    assert_eq!(world.history.execution_writes(action), Some([true, true]));
    let disk = world.disk();
    assert!(disk.intents.contains_key(&1));
    assert_eq!(disk.cut(A).decided, 1);
    assert_eq!(disk.cut(B).decided, 0);
    assert_eq!(disk.visible(Defect::None)[B.index()].counter, 21);
    assert_eq!(disk.ack(Defect::None), 0);
    println!(
        "D replay: at confirmed cuts A=2, B=0, intent #1 still overlays B and remains unacknowledged."
    );

    acknowledge_around_the_hole(world);
    for defect in [Defect::None, Defect::ReleaseUncertifiedAbandon] {
        let result = bounded_where(
            World::new_form(Form::O2, defect).with_recovery(Recovery::MayVanish),
            9,
            150_000,
            |event| {
                matches!(
                    event,
                    Event::Start(A, _)
                        | Event::Step(A, ..)
                        | Event::Abandon(A, ..)
                        | Event::PowerCut { .. }
                        | Event::Kill
                        | Event::Reopen
                        | Event::CertifyOpen(_)
                )
            },
        );
        let search = result.search;
        println!(
            "E abandon {defect:?}: depth {}, {} states",
            search.depth, search.states
        );
        assert!(result.complete);
        if let Some(failure) = search.failure {
            println!("{failure}");
        } else {
            assert_eq!(defect, Defect::None, "E seed escaped");
        }
    }
    abandon_branches();
}

fn acknowledge_around_the_hole(mut world: World) {
    use Commit::Known;
    use Event::*;
    let sync = SendSync(Scope::One(A), false);
    world.apply(&Act(Mutation::Increment(A), Known));
    world.apply(&sync);
    selected(&mut world, "install A and retire only #2", |e| {
        matches!(e, DeliverSync(0, .., Known))
    });
    assert_eq!(
        world.disk().intents.keys().copied().collect::<Vec<_>>(),
        vec![1]
    );
    world.store.maintenance_complete();
    world.observed.maintenance_complete();
    world.apply(&sync);
    assert!(world.server.retains_outcome(1));
    assert!(!world.server.retains_outcome(2));
    selected(&mut world, "attach B and retire #1", |e| {
        matches!(e, DeliverSync(0, .., Known))
    });
    assert_eq!(world.disk().behind(), [false, false]);
    assert!(world.disk().intents.is_empty());
    world.store.maintenance_complete();
    world.observed.maintenance_complete();
    world.apply(&SendSync(Scope::Both, false));
    assert_eq!(world.server.retained(), 0);
    assert!(world.violation(None).is_none());
    println!("D ACK: #2 retires and is acknowledged around #1; #1 retires when B attaches.");
}

fn abandon_branches() {
    use Commit::{Known, UnknownAbsent, UnknownPresent};
    use Event::*;
    for (result, keep, certify) in [
        (UnknownPresent, 0, Certify::Maintenance),
        (UnknownPresent, 1, Certify::StrictCommit),
        (UnknownAbsent, 0, Certify::StrictCommit),
    ] {
        let mut world = World::new_form(Form::O2, Defect::None).with_recovery(Recovery::MayVanish);
        selected(&mut world, "allocate v3", |e| matches!(e, Start(A, Known)));
        selected(
            &mut world,
            "abandon v3 with unknown outcome",
            |e| matches!(e, Abandon(A, 3, status) if *status == result),
        );
        assert!(world.pins[A.index()].is_some());
        selected(
            &mut world,
            "select recovered prefix",
            |e| matches!(e, PowerCut { keep: k, .. } if *k == keep),
        );
        selected(&mut world, "reopen", |e| matches!(e, Reopen));
        assert!(world.pins[A.index()].is_some());
        assert!(
            world
                .events()
                .iter()
                .all(|e| !matches!(e, Start(..) | Step(..)))
        );
        selected(
            &mut world,
            "certify recovered store",
            |e| matches!(e, CertifyOpen(mode) if *mode == certify),
        );
        if keep == 0 {
            selected(&mut world, "resume the original v3 pin", |e| {
                matches!(e, Step(A, 3, 1, Known))
            });
        } else {
            assert!(world.pins[A.index()].is_none());
            selected(&mut world, "allocate after durable abandonment", |e| {
                matches!(e, Start(A, Known))
            });
            assert_eq!(world.pins[A.index()].as_ref().unwrap().version, 4);
        }
        assert!(world.violation(None).is_none());
        println!(
            "E replay {result:?}, keep {keep}, {certify:?}: {}",
            if keep == 0 {
                "resume v3"
            } else {
                "allocate v4"
            }
        );
    }
}
