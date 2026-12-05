use crate::data::{Defect, Mutation, Part, Scope};
use crate::protocol::Form;
use crate::runs::selected;
use crate::search::{self, Model};
use crate::server::Restore as RestorePolicy;
use crate::store::{Commit, Recovery};
use crate::world::{Certify, Event, World};

const A: Scope = Scope::One(Part::A);
type EventFilter = fn(&Event) -> bool;
type RecoveryCase = (usize, usize, &'static str, EventFilter);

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

fn weak_cases() -> [RecoveryCase; 3] {
    use Commit::{Known, UnknownAbsent, UnknownPresent};
    use Event::*;
    [
        (8, 3, "Invariant 1", |event| {
            matches!(
                event,
                Act(
                    Mutation::Increment(Part::A),
                    Known | UnknownPresent | UnknownAbsent
                ) | Reopen
                    | CertifyOpen(_)
                    | PowerCut { .. }
            )
        }),
        (8, 5, "Invariant 6", |event| {
            matches!(
                event,
                Start(Part::A, Known | UnknownPresent | UnknownAbsent)
                    | Reopen
                    | CertifyOpen(_)
                    | PowerCut { .. }
            )
        }),
        (10, 7, "Invariant 10", |event| {
            matches!(
                event,
                Act(Mutation::Capped { .. }, Known)
                    | Other(Part::A)
                    | Offer(_)
                    | DeliverSubmission(..)
                    | DeliverReply(_, _, Known | UnknownPresent | UnknownAbsent)
                    | Reopen
                    | CertifyOpen(_)
                    | PowerCut { .. }
            )
        }),
    ]
}

pub(crate) fn form_recovery(form: Form) {
    for (depth, _, invariant, allow) in weak_cases() {
        let world = World::new_form(form, Defect::None).with_recovery(Recovery::MayVanish);
        let result = search::bounded_where(world, depth, 220_000, |event| {
            allow(event)
                || form == Form::O2
                    && invariant == "Invariant 10"
                    && matches!(
                        event,
                        Event::OfferRun(1)
                            | Event::DeliverRun(..)
                            | Event::DeliverRunReply(
                                _,
                                Commit::Known | Commit::UnknownPresent | Commit::UnknownAbsent
                            )
                    )
        });
        assert!(result.complete);
        if let Some(failure) = result.search.failure {
            panic!("{form:?} weak host {invariant}\n{failure}");
        }
        println!(
            "{form:?} weak host {invariant}: depth {}, {} states",
            result.search.depth, result.search.states
        );
    }
}

fn weak_recovery() {
    for (depth, first_failure, invariant, allow) in weak_cases() {
        let initial = |defect| {
            World::new_partitioned(defect, RestorePolicy::KeepDecisions)
                .with_recovery(Recovery::MayVanish)
        };
        let clean = search::explore_where(initial(Defect::None), depth, allow);
        if let Some(failure) = clean.failure {
            panic!("Clean open certification failed\n{failure}");
        }
        println!(
            "Clean weak host {invariant}: depth {}, {} states",
            clean.depth, clean.states
        );
        let seed = search::explore_where(initial(Defect::ReportBeforeCertification), depth, allow);
        let failure = seed
            .failure
            .expect("reporting an uncertified discovery must break this check");
        println!(
            "Report before certification {invariant}: depth {}, {} states\n{failure}",
            seed.depth, seed.states
        );
        assert_eq!(failure.trace.len(), first_failure);
        assert!(failure.reason.starts_with(invariant), "{failure}");
    }
    let mut world = World::new_partitioned(Defect::None, RestorePolicy::KeepDecisions);
    for failure in [Commit::Busy, Commit::Full] {
        let before = world.disk().clone();
        selected(
            &mut world,
            "known admission failure",
            |e| matches!(e, Event::Act(_, outcome) if *outcome == failure),
        );
        assert_eq!(world.disk(), &before);
        assert_eq!(world.app_not_saved.unwrap().1, failure);
        assert!(world.open);
        assert!(world.history.saved.is_empty());
    }
    assert!(world.violation(None).is_none());
    confirmed_before_certification();
}

fn confirmed_before_certification() {
    use Commit::Known;
    use Event::*;
    let mut world = World::new_partitioned(Defect::None, RestorePolicy::KeepDecisions)
        .with_recovery(Recovery::MayVanish);
    selected(&mut world, "another write", |e| matches!(e, Other(Part::A)));
    selected(&mut world, "capture its rows", |e| {
        matches!(e, SendSync(A, false))
    });
    selected(&mut world, "install rows relaxed", |e| {
        matches!(e, DeliverSync(_, A, _, Known))
    });
    selected(&mut world, "kill the process only", |e| matches!(e, Kill));
    selected(&mut world, "reopen without a barrier", |e| {
        matches!(e, Reopen)
    });
    assert!(world.awaiting_certification);
    assert_eq!(world.disk().confirmed()[0].counter, 11);
    for method in [Certify::Maintenance, Certify::StrictCommit] {
        let mut certified = world.clone();
        selected(
            &mut certified,
            "certify open",
            |e| matches!(e, CertifyOpen(used) if *used == method),
        );
        assert!(!certified.awaiting_certification);
        selected(&mut certified, "cut after certifying", |e| {
            matches!(e, PowerCut { keep: 0, .. })
        });
        assert_eq!(certified.disk().confirmed()[0].counter, 11);
    }
    selected(&mut world, "cut before certifying", |e| {
        matches!(e, PowerCut { keep: 0, .. })
    });
    selected(&mut world, "reopen the surviving cut", |e| {
        matches!(e, Reopen)
    });
    assert!(world.awaiting_certification);
    assert_eq!(world.disk().confirmed()[0].counter, 10);
    println!(
        "Confirmed read before certification returns the relaxed A=11 and can reopen as A=10 after a cut."
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn expanded_bounds_and_host_outcomes() {
        super::run();
    }
}
