use crate::data::*;
use crate::invariants::checked_step;
use crate::search::{self, Model, Search};
use crate::server::Restore;
use crate::store::Commit;
use crate::world::{Event, World};

pub(crate) const FULL_DEPTH: usize = 6;
const FULL_STATES: usize = 4_100_000;
const A: Scope = Scope::One(Part::A);

pub(crate) fn clean() -> Search<Event> {
    let run = search::bounded(
        World::new(Defect::None, Restore::KeepDecisions),
        FULL_DEPTH,
        FULL_STATES,
    );
    assert!(
        run.complete,
        "the full regression search reached its state cap"
    );
    run.search
}

pub(crate) fn seed(defect: Defect) {
    let (depth, invariant) = match defect {
        Defect::Watermark | Defect::MissingDecided => (5, "Invariant 4"),
        Defect::RelaxedRefusal => (6, "Invariant 10"),
        Defect::ReuseVersion => (3, "Invariant 6"),
        Defect::LowerDecided => (10, "Invariant 8"),
        Defect::RestoreWithoutIncarnation => (6, "Invariant 3"),
        Defect::SkipRevalidation => (4, "Invariant 4"),
        Defect::RetireAny | Defect::TornDecided => (5, "Invariant 4"),
        Defect::DoubleIncrement => (1, "Invariant 4"),
        Defect::ReplyOnlyCompletion => (6, "Quiet network: saved id"),
        Defect::LocalWithoutIntent => (1, "Invariant 2"),
        Defect::RowWithoutCount => (1, "Invariant 11"),
        Defect::None
        | Defect::ThirdStale
        | Defect::SecondStale
        | Defect::WrongAckRetry
        | Defect::FourthMessage
        | Defect::HideBehind
        | Defect::MinAck
        | Defect::OutrunJoin
        | Defect::ForgetRepair
        | Defect::ForgetExposure
        | Defect::ReportBeforeCertification
        | Defect::HideGenerationMismatch
        | Defect::FailGenerationMismatch
        | Defect::DropMismatchedIntent
        | Defect::IgnoreCompletionVersion
        | Defect::UseExpiredPin
        | Defect::ForgetRestoredOutcomes
        | Defect::IgnoreSettlementDigest
        | Defect::IgnoreDependencies
        | Defect::BlockEligible
        | Defect::LateMembership
        | Defect::LaterRun
        | Defect::RestoreReservation
        | Defect::ApplyWrongJoinBase
        | Defect::RetirePredictedOnly
        | Defect::ReleaseUncertifiedAbandon => unreachable!(),
    };
    let run = search::explore_where(
        World::new_partitioned(defect, Restore::KeepDecisions),
        depth.max(FULL_DEPTH),
        |event| focused(defect, *event),
    );
    let failure = run.failure.expect("seeded defect escaped the explorer");
    println!(
        "{defect:?}, depth {}, {} states\n{failure}",
        run.depth, run.states
    );
    assert_eq!(failure.trace.len(), depth);
    assert!(failure.reason.starts_with(invariant), "{failure}");

    if depth > FULL_DEPTH {
        let control = search::explore_where(
            World::new_partitioned(Defect::None, Restore::KeepDecisions),
            depth,
            |event| focused(defect, *event),
        );
        println!(
            "Clean {defect:?} event subset: depth {}, {} states",
            control.depth, control.states
        );
        if let Some(failure) = control.failure {
            panic!("{failure}");
        }
    }
}

// These are subsets of the ordinary event generator. For the deeper seeds
// each retains a path attaining the causal lower bound in LANE-REPORT.md.
pub(crate) fn focused(defect: Defect, event: Event) -> bool {
    use Event::*;
    match defect {
        Defect::RelaxedRefusal => matches!(
            event,
            Act(Mutation::Capped { .. }, Commit::Known)
                | Other(Part::A)
                | Offer(_)
                | DeliverSubmission(..)
                | DeliverReply(_, _, Commit::Known)
                | PowerCut { .. }
        ),
        Defect::LowerDecided => matches!(
            event,
            Act(Mutation::Increment(Part::A), Commit::Known)
                | Offer(_)
                | DeliverSubmission(..)
                | SendSync(A | Scope::Both, false)
                | DeliverSync(_, Scope::Both, _, Commit::Known)
                | StartPinned(_, Part::A, _, Commit::Known)
                | Step(Part::A, _, _, Commit::Known)
                | Publish(Part::A, _, _, Commit::Known)
        ),
        Defect::RestoreWithoutIncarnation => matches!(
            event,
            Act(Mutation::Increment(Part::A), Commit::Known)
                | Offer(_)
                | DeliverSubmission(..)
                | Restore
        ),
        Defect::RetireAny | Defect::TornDecided | Defect::ReplyOnlyCompletion => {
            matches!(
                event,
                Act(Mutation::Increment(Part::A), Commit::Known)
                    | Offer(_)
                    | DeliverSubmission(..)
                    | LoseReply(..)
                    | SendSync(_, false)
                    | DeliverSync(_, _, _, Commit::Known)
            ) && match defect {
                Defect::RetireAny => !matches!(event, SendSync(A, _)),
                Defect::TornDecided => !matches!(event, SendSync(Scope::One(Part::B), _)),
                _ => true,
            }
        }
        _ => true,
    }
}

pub(crate) fn required(
    world: &World,
    description: &str,
    matches: impl Fn(&Event) -> bool,
) -> Event {
    world
        .events()
        .into_iter()
        .find(matches)
        .unwrap_or_else(|| panic!("Expected {description}\n{}", world.summary()))
}

pub(crate) fn selected(
    world: &mut World,
    description: &str,
    matches: impl Fn(&Event) -> bool,
) -> Event {
    let event = required(world, description, matches);
    if let Err(reason) = checked_step(world, event) {
        panic!("{event}\n{}\n{reason}", world.summary());
    }
    event
}

pub(crate) fn restore_reading() {
    use Event::*;
    let mut world = World::new_partitioned(Defect::None, crate::server::Restore::Literal)
        .with_strict_evaluations();
    let mut trace = Vec::new();
    macro_rules! step {
        ($pattern:pat) => {{
            trace.push(selected(&mut world, stringify!($pattern), |e| {
                matches!(e, $pattern)
            }));
        }};
    }
    step!(Act(Mutation::Increment(Part::A), Commit::Known));
    step!(Offer(_));
    step!(DeliverSubmission(..));
    step!(Restore);
    for part in Part::BOTH {
        trace.push(selected(
            &mut world,
            "allocate replacement",
            |event| matches!(event, Start(p, Commit::Known) if *p == part),
        ));
        trace.push(selected(
            &mut world,
            "stage the counter",
            |event| matches!(event, Step(p, _, 1, Commit::Known) if *p == part),
        ));
        trace.push(selected(
            &mut world,
            "stage the count",
            |event| matches!(event, Step(p, _, 2, Commit::Known) if *p == part),
        ));
        trace.push(selected(
            &mut world,
            "publish replacement",
            |event| matches!(event, Publish(p, _, _, Commit::Known) if *p == part),
        ));
    }
    step!(Offer(_));
    let retry = required(&world, "deliver retry", |e| {
        matches!(e, DeliverSubmission(..))
    });
    let reason = checked_step(&mut world, retry).expect_err("literal rollback executed only once");
    trace.push(retry);
    let failure = search::Failure {
        trace,
        reason,
        end: world.summary(),
    };
    println!("Literal rollback with the incarnation changed\n{failure}");
    assert!(failure.reason.starts_with("Invariant 3"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_event_alphabet() {
        let result = clean();
        println!(
            "Clean full alphabet: depth {}, {} states",
            result.depth, result.states
        );
        assert_eq!(result.depth, FULL_DEPTH);
        if let Some(failure) = result.failure {
            panic!("{failure}");
        }
    }

    #[test]
    fn watermark() {
        seed(Defect::Watermark);
    }

    #[test]
    fn omitted_decision_prefix() {
        seed(Defect::MissingDecided);
    }

    #[test]
    fn relaxed_refusal() {
        seed(Defect::RelaxedRefusal);
    }

    #[test]
    fn reused_version() {
        seed(Defect::ReuseVersion);
    }

    #[test]
    fn regressing_version() {
        seed(Defect::LowerDecided);
    }

    #[test]
    fn restore_without_incarnation() {
        seed(Defect::RestoreWithoutIncarnation);
    }

    #[test]
    fn skipped_read_set_revalidation() {
        seed(Defect::SkipRevalidation);
    }

    #[test]
    fn independent_oracle_seeds() {
        for defect in &Defect::ALL[7..] {
            seed(*defect);
        }
    }

    #[test]
    fn incarnation_alone_cannot_prevent_reexecution() {
        restore_reading();
    }
}
