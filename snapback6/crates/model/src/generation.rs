use crate::data::{Defect, Mutation, Part};
use crate::runs::selected;
use crate::search;
use crate::server::{Answer, Restore as Policy};
use crate::store::Commit;
use crate::world::{Event, World};

pub(crate) fn reading() {
    use Commit::Known;
    use Event::*;
    let initial = |defect| World::new(defect, Policy::KeepDecisions).with_deployment();
    let allow = |event: &Event| {
        matches!(
            event,
            Act(Mutation::Increment(Part::A), Known)
                | Offer(_)
                | DeliverSubmission(..)
                | LoseSubmission(..)
                | DeliverReply(_, _, Known)
                | LoseReply(..)
                | Deploy
        )
    };
    let depth = 10;
    let run = search::bounded_where(initial(Defect::None), depth, 200_000, allow);
    if let Some(failure) = run.search.failure {
        panic!(
            "Unseeded generation rule failed at depth {}, {} states\n{failure}",
            run.search.depth, run.search.states
        );
    }
    assert!(run.complete);
    println!(
        "Clean generation retry: depth {}, {} states",
        run.search.depth, run.search.states
    );

    for (defect, check) in [
        (Defect::HideGenerationMismatch, "Generation retry"),
        (Defect::FailGenerationMismatch, "Generation mismatch"),
        (Defect::DropMismatchedIntent, "Invariant 4"),
    ] {
        let seed = search::bounded_where(initial(defect), depth, 200_000, allow).search;
        let failure = seed.failure.expect("generation seed escaped");
        println!(
            "Seed {defect:?}: depth {}, {} states\n{failure}",
            seed.depth, seed.states
        );
        assert!(failure.reason.starts_with(check), "{failure}");
    }

    let mut world = initial(Defect::None);
    macro_rules! step {
        ($pattern:pat $(if $guard:expr)?) => {
            selected(&mut world, stringify!($pattern), |event| matches!(event, $pattern $(if $guard)?))
        };
    }
    step!(Act(Mutation::Increment(Part::A), Known));
    step!(Offer(_));
    step!(DeliverSubmission(..));
    step!(LoseReply(..));
    step!(Deploy);
    step!(Offer(_));
    step!(DeliverSubmission(..));
    step!(DeliverReply(_, reply, Known) if matches!(reply.answer, Answer::GenerationMismatch(_)));
    let original = world.history.decision(world.history.saved[&1]).unwrap();
    assert_eq!(world.app_generation_mismatches.get(&1), Some(&original));
    assert!(world.app_refused.is_empty());
    assert_eq!(world.server.truth()[0].counter, 11);
    assert_eq!(world.server.evaluations.get(&1), Some(&1));
}

#[cfg(test)]
mod tests {
    #[test]
    fn retry_presents_original_outcome_after_deploy() {
        super::reading();
    }
}
