use crate::data::{Defect, Mutation, Part, Scope};
use crate::runs::selected;
use crate::search::{self, Model};
use crate::server::Restore as RestorePolicy;
use crate::store::{Commit, Recovery};
use crate::world::{Event, World};

const A: Scope = Scope::One(Part::A);
type EventFilter = fn(&Event) -> bool;

const CASES: [(Defect, usize, &str); 4] = [
    (Defect::ThirdStale, 8, "Invariant 4"),
    (Defect::SecondStale, 8, "Invariant 8"),
    (Defect::WrongAckRetry, 9, "Retry after acknowledgement"),
    (Defect::FourthMessage, 8, "Invariant 11"),
];

pub(crate) fn run() {
    for (defect, depth, invariant) in CASES {
        let initial = |defect| World::new_partitioned(defect, RestorePolicy::KeepDecisions);
        let allow = |event: &Event| focused(defect, *event);
        let seed = search::explore_where(initial(defect), depth, allow);
        let failure = seed.failure.expect("the focused seed must fail");
        println!(
            "{defect:?}: depth {}, {} states\n{failure}",
            seed.depth, seed.states
        );
        assert_eq!(failure.trace.len(), depth);
        assert!(failure.reason.starts_with(invariant), "{failure}");
        let clean = search::explore_where(initial(Defect::None), depth, allow);
        println!(
            "Clean {defect:?}: depth {}, {} states",
            clean.depth, clean.states
        );
        if let Some(failure) = clean.failure {
            panic!("Clean model failed\n{failure}");
        }
    }
    revalidation_across_reopen();
    weak_recovery();
}

fn focused(defect: Defect, event: Event) -> bool {
    use Commit::Known;
    use Event::*;
    match defect {
        Defect::ThirdStale => matches!(
            event,
            Act(Mutation::Increment(_) | Mutation::Dependent, Known)
                | Other(Part::A)
                | SendSync(A, false)
                | DeliverSync(_, A, _, Known)
                | Revalidate(_, Known)
        ),
        Defect::SecondStale => matches!(
            event,
            Other(Part::A) | SendSync(A, false) | DeliverSync(_, A, _, Known)
        ),
        Defect::WrongAckRetry => matches!(
            event,
            Act(Mutation::Increment(Part::A), Known)
                | Offer(_)
                | DeliverSubmission(..)
                | SendSync(Scope::Both, false)
                | DeliverSync(_, Scope::Both, _, Known)
                | Start(Part::A, Known)
        ),
        Defect::FourthMessage => matches!(
            event,
            Act(Mutation::Send(Part::A, _), Known)
                | Offer(_)
                | DeliverSubmission(..)
                | SendSync(Scope::Both, false)
                | DeliverSync(_, Scope::Both, _, Known)
        ),
        _ => unreachable!(),
    }
}

fn revalidation_across_reopen() {
    use Commit::Known;
    use Event::*;
    use Mutation::{Dependent, Increment};
    use Part::{A as Left, B};
    let mut world = World::new_partitioned(Defect::None, RestorePolicy::KeepDecisions);
    macro_rules! step {
        ($pattern:pat) => {
            selected(&mut world, stringify!($pattern), |event| {
                matches!(event, $pattern)
            })
        };
    }
    step!(Act(Increment(Left), Known));
    step!(Act(Dependent, Known));
    step!(Act(Increment(B), Known));
    assert_eq!(world.disk().visible(Defect::None)[1].counter, 13);
    step!(Other(Left));
    step!(SendSync(A, false));
    step!(DeliverSync(_, A, _, Known));
    assert_eq!(world.disk().visible(Defect::None)[1].counter, 20);
    step!(Revalidate(2, Known));
    assert_eq!(world.disk().visible(Defect::None)[1].counter, 13);
    step!(PowerCut { keep: 1, drop: 1 });
    step!(Reopen);
    assert_eq!(world.disk().visible(Defect::None)[1].counter, 20);
    step!(Revalidate(2, Known));
    step!(Kill);
    step!(Reopen);
    assert_eq!(world.disk().visible(Defect::None)[1].counter, 13);
    step!(Revalidate(3, Known));
    assert_eq!(world.disk().visible(Defect::None)[1].counter, 14);
    println!("Revalidation cursor and cached prefix agree after a cut and after a kill.");
}

fn weak_recovery() {
    use Commit::{Known, UnknownPresent};
    use Event::*;
    let witnesses: [(usize, &str, EventFilter); 3] = [
        (3, "Invariant 1", |event| {
            matches!(
                event,
                Act(Mutation::Increment(Part::A), UnknownPresent) | Reopen | PowerCut { .. }
            )
        }),
        (4, "Invariant 6", |event| {
            matches!(
                event,
                Start(Part::A, Known | UnknownPresent) | Reopen | PowerCut { .. }
            )
        }),
        (7, "Invariant 10", |event| {
            matches!(
                event,
                Act(Mutation::Capped { .. }, Known)
                    | Other(Part::A)
                    | Offer(_)
                    | DeliverSubmission(..)
                    | DeliverReply(_, _, UnknownPresent)
                    | Reopen
                    | PowerCut { .. }
            )
        }),
    ];
    for (depth, invariant, allow) in witnesses {
        let initial = || World::new_partitioned(Defect::None, RestorePolicy::KeepDecisions);
        let clean = search::explore_where(initial(), depth, allow);
        println!(
            "Durable reopen {invariant}: depth {}, {} states",
            clean.depth, clean.states
        );
        assert!(clean.failure.is_none());
        let weak =
            search::explore_where(initial().with_recovery(Recovery::MayVanish), depth, allow);
        let failure = weak
            .failure
            .expect("the weaker promise must break this check");
        println!(
            "Volatile recovery {invariant}: depth {}, {} states\n{failure}",
            weak.depth, weak.states
        );
        assert_eq!(failure.trace.len(), depth);
        assert!(failure.reason.starts_with(invariant), "{failure}");
    }
    let mut world = World::new_partitioned(Defect::None, RestorePolicy::KeepDecisions);
    for failure in [Commit::Busy, Commit::Full] {
        let before = world.disk().clone();
        selected(
            &mut world,
            "known admission failure",
            |e| matches!(e, Act(_, outcome) if *outcome == failure),
        );
        assert_eq!(world.disk(), &before);
        assert_eq!(world.app_not_saved.unwrap().1, failure);
        assert!(world.open);
        assert!(world.history.saved.is_empty());
    }
    assert!(world.violation(None).is_none());
}

#[cfg(test)]
mod tests {
    #[test]
    fn expanded_bounds_and_host_outcomes() {
        super::run();
    }
}
