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

#[cfg(test)]
mod tests {
    #[test]
    fn exposure_is_the_restore_floor() {
        super::reading();
    }
}
