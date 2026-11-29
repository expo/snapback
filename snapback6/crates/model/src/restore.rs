use crate::data::{Defect, Mutation, Outcome, Part, Scope};
use crate::runs::selected;
use crate::search::{self, Model};
use crate::server::Restore as Policy;
use crate::store::Commit;
use crate::world::{Event, World};

pub(crate) fn reading() {
    use Commit::Known;
    use Event::*;
    let initial = |defect| World::new_partitioned(defect, Policy::KeepExposed);
    let allow = |e: &Event| {
        matches!(
            e,
            Act(Mutation::Increment(Part::A), Known)
                | Offer(_)
                | DecideWithoutReply(..)
                | DeliverSubmission(..)
                | LoseReply(..)
                | SendSync(Scope::Both, false)
                | LoseSync(..)
                | Restore
        )
    };
    let clean = search::explore_where(initial(Defect::None), 8, allow);
    println!(
        "Keep exposed decisions: depth {}, {} clean states",
        clean.depth, clean.states
    );
    if let Some(failure) = clean.failure {
        panic!("Clean model failed\n{failure}");
    }
    let seed = search::explore_where(initial(Defect::ForgetExposure), 8, allow);
    let failure = seed
        .failure
        .expect("an exposed decision was improperly eligible for rollback");
    println!(
        "Forget exposure: depth {}, {} states\n{failure}",
        seed.depth, seed.states
    );
    assert_eq!(failure.trace.len(), 4);
    assert_eq!(failure.reason, "Restore removed an exposed decision");

    let mut world = initial(Defect::None);
    let mut trace = Vec::new();
    macro_rules! step {
        ($pattern:pat $(if $guard:expr)?) => {{
            trace.push(selected(&mut world, stringify!($pattern), |e| matches!(e, $pattern $(if $guard)?)));
        }};
    }
    step!(Act(Mutation::Increment(Part::A), Known));
    step!(Offer(_));
    step!(DecideWithoutReply(..));
    assert_eq!(world.server.truth()[0].counter, 11);
    assert_eq!(world.server.exposed(), 0);

    let mut sync_exposes = world.clone();
    selected(
        &mut sync_exposes,
        "send response containing the decision",
        |e| matches!(e, SendSync(Scope::Both, false)),
    );
    selected(&mut sync_exposes, "lose that response", |e| {
        matches!(e, LoseSync(..))
    });
    assert!(!sync_exposes.events().iter().any(|e| matches!(e, Restore)));

    step!(Restore);
    assert_eq!(world.server.truth()[0].counter, 10);
    assert!(world.server.effects().is_empty());
    for part in Part::BOTH {
        step!(Start(p, Known) if *p == part);
        step!(Step(p, _, 1, Known) if *p == part);
        step!(Step(p, _, 2, Known) if *p == part);
        step!(Publish(p, _, _, Known) if *p == part);
    }
    step!(Offer(_));
    step!(DeliverSubmission(..));
    step!(LoseReply(..));
    step!(SendSync(Scope::Both, false));
    step!(DeliverSync(_, Scope::Both, _, Known));
    assert!(!world.events().iter().any(|e| matches!(e, Restore)));
    assert!(world.quiet());
    assert_eq!(world.server.truth()[0].counter, 11);
    assert_eq!(world.server.effects().get(&1), Some(&1));
    assert_eq!(world.server.evaluations.get(&1), Some(&2));
    assert_eq!(
        world
            .history
            .decision(world.history.saved[&1])
            .unwrap()
            .outcome,
        Outcome::Accepted
    );
    let strict = world.with_strict_evaluations().violation(None).unwrap();
    assert!(strict.starts_with("Invariant 3 (strict evaluations)"));
    println!(
        "Silent commit, rollback, rejoin, retry and drain: {} events, {} checked states along the path; one surviving effect, two evaluations.",
        trace.len(),
        trace.len() + 1,
    );
}

pub(crate) fn multi_checkpoint() {
    use Commit::Known;
    use Event::*;
    let initial = |defect| World::new_partitioned(defect, Policy::KeepExposed).with_checkpoints(3);
    let allow = |e: &Event| {
        matches!(
            e,
            Act(Mutation::Increment(Part::A), Known)
                | Offer(_)
                | DecideWithoutReply(..)
                | DeliverSubmission(..)
                | LoseReply(..)
                | SendSync(Scope::Both, false)
                | LoseSync(..)
                | Other(Part::A)
                | RestoreOlder(_)
        )
    };
    let depth = 10;
    let run = search::bounded_where(initial(Defect::None), depth, 200_000, allow);
    if let Some(failure) = run.search.failure {
        panic!(
            "Unseeded multi-checkpoint restore failed at depth {}, {} states\n{failure}",
            run.search.depth, run.search.states
        );
    }
    assert!(run.complete);
    println!(
        "Clean restore across checkpoints: depth {}, {} states",
        run.search.depth, run.search.states
    );
    for (defect, check) in [
        (
            Defect::ForgetExposure,
            "Restore removed an exposed decision",
        ),
        (
            Defect::ForgetRestoredOutcomes,
            "Restore lost an exposed outcome still owed",
        ),
    ] {
        let seed = search::bounded_where(initial(defect), depth, 200_000, allow).search;
        let failure = seed.failure.expect("multi-checkpoint restore seed escaped");
        println!(
            "Seed {defect:?}: depth {}, {} states\n{failure}",
            seed.depth, seed.states
        );
        assert_eq!(failure.reason, check);
    }

    let mut world = initial(Defect::None);
    let mut trace = Vec::new();
    macro_rules! step {
        ($pattern:pat $(if $guard:expr)?) => {
            trace.push(selected(&mut world, stringify!($pattern), |e| matches!(e, $pattern $(if $guard)?)))
        };
    }
    step!(Act(Mutation::Increment(Part::A), Known));
    step!(Offer(packet) if packet.action.number == 1);
    step!(DeliverSubmission(_, 1));
    step!(LoseReply(_, 1));
    for number in [2, 3] {
        step!(Act(Mutation::Increment(Part::A), Known));
        step!(Offer(packet) if packet.action.number == number);
        step!(DecideWithoutReply(_, n) if *n == number);
    }
    assert_eq!(world.server.truth()[0].counter, 13);
    step!(RestoreOlder(2));
    assert_eq!(world.server.truth()[0].counter, 11);
    assert!(world.server.retained_decision(1).is_some());
    for part in Part::BOTH {
        step!(Start(p, Known) if *p == part);
        step!(Step(p, _, 1, Known) if *p == part);
        step!(Step(p, _, 2, Known) if *p == part);
        step!(Publish(p, _, _, Known) if *p == part);
    }
    for number in [2, 3] {
        step!(Offer(packet) if packet.action.number == number);
        step!(DeliverSubmission(_, n) if *n == number);
        step!(LoseReply(_, n) if *n == number);
    }
    step!(SendSync(Scope::Both, false));
    step!(DeliverSync(_, Scope::Both, _, Known));
    assert!(world.quiet());
    assert_eq!(world.server.truth()[0].counter, 13);
    for id in 1..=3 {
        assert_eq!(world.server.effects().get(&id), Some(&1));
        assert_eq!(
            world.server.evaluations.get(&id),
            Some(&if id == 1 { 1 } else { 2 })
        );
    }
    println!(
        "Restored D=3 to D=1, rejoined and retried in {} events ({} checked states along the path): one surviving effect per write.",
        trace.len(),
        trace.len() + 1
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn exposure_is_the_restore_floor() {
        super::reading();
    }

    #[test]
    fn checkpoints_keep_the_observed_prefix_and_the_outcomes_still_owed() {
        super::multi_checkpoint();
    }
}
