use crate::data::{Defect, Part};
use crate::protocol::Form;
use crate::runs::selected;
use crate::search;
use crate::server::Restore as Policy;
use crate::store::Commit;
use crate::world::{Event, World};

pub(crate) fn forms(form: Form) {
    use Commit::Known;
    use Event::*;
    for (label, world, allow) in [
        (
            "delayed completion",
            World::new_form(form, Defect::None).with_delayed_completion(),
            (|event: &Event| {
                matches!(
                    event,
                    Start(Part::A, Known)
                        | Step(Part::A, _, _, Known)
                        | Tail(Part::A, Known)
                        | QueueCompletion(Part::A, _)
                        | DeliverCompletion(Part::A, _)
                        | Abandon(Part::A, _, Known)
                        | Reclaim(Part::A, _, Known)
                )
            }) as fn(&Event) -> bool,
        ),
        (
            "pin expiry",
            World::new_form(form, Defect::None).with_expiring_pins(),
            |event: &Event| {
                matches!(
                    event,
                    Start(Part::A, Known)
                        | Step(Part::A, _, _, Known)
                        | Tail(Part::A, Known)
                        | ExpirePin(Part::A, _)
                        | Abandon(Part::A, _, Known)
                        | Publish(Part::A, _, _, Known)
                )
            },
        ),
    ] {
        let result = search::bounded_where(world, 12, 220_000, allow);
        assert!(result.complete);
        if let Some(failure) = result.search.failure {
            panic!("{form:?} {label}\n{failure}");
        }
        println!(
            "{form:?} {label}: depth {}, {} states",
            result.search.depth, result.search.states
        );
    }
}

pub(crate) fn completion() {
    use Commit::Known;
    use Event::*;
    let initial =
        |defect| World::new_partitioned(defect, Policy::KeepDecisions).with_delayed_completion();
    let allow = |event: &Event| {
        matches!(
            event,
            Start(Part::A, Known)
                | Step(Part::A, _, _, Known)
                | QueueCompletion(Part::A, _)
                | DeliverCompletion(Part::A, _)
                | Abandon(Part::A, _, Known)
                | Reclaim(Part::A, _, Known)
        )
    };
    let depth = 12;
    let run = search::bounded_where(initial(Defect::None), depth, 200_000, allow);
    if let Some(failure) = run.search.failure {
        panic!(
            "Unseeded delayed completion failed at depth {}, {} states\n{failure}",
            run.search.depth, run.search.states
        );
    }
    assert!(run.complete);
    println!(
        "Clean delayed completion at the same cut: depth {}, {} states",
        run.search.depth, run.search.states
    );
    let seed = search::bounded_where(
        initial(Defect::IgnoreCompletionVersion),
        depth,
        200_000,
        allow,
    )
    .search;
    let failure = seed.failure.expect("delayed completion seed escaped");
    println!(
        "Seed ignore attempt version in completion: depth {}, {} states\n{failure}",
        seed.depth, seed.states
    );
    assert!(
        failure.reason.starts_with("Invariant 6: old completion"),
        "{failure}"
    );
}

pub(crate) fn expiry() {
    use Commit::Known;
    use Event::*;
    let initial = |defect| World::new(defect, Policy::KeepDecisions).with_expiring_pins();
    let allow = |event: &Event| {
        matches!(
            event,
            Start(Part::A, Known)
                | Step(Part::A, _, _, Known)
                | Tail(Part::A, Known)
                | ExpirePin(Part::A, _)
                | Abandon(Part::A, _, Known)
                | Publish(Part::A, _, _, Known)
        )
    };
    let depth = 12;
    let run = search::bounded_where(initial(Defect::None), depth, 200_000, allow);
    if let Some(failure) = run.search.failure {
        panic!(
            "Unseeded pin expiry failed at depth {}, {} states\n{failure}",
            run.search.depth, run.search.states
        );
    }
    assert!(run.complete);
    println!(
        "Clean expiring stream pin: depth {}, {} states",
        run.search.depth, run.search.states
    );
    let seed = search::bounded_where(initial(Defect::UseExpiredPin), depth, 200_000, allow).search;
    let failure = seed.failure.expect("expired pin seed escaped");
    println!(
        "Seed use expired pin: depth {}, {} states\n{failure}",
        seed.depth, seed.states
    );
    assert!(
        failure.reason.starts_with("Invariant 6: stream work"),
        "{failure}"
    );

    let mut world = initial(Defect::None);
    macro_rules! step {
        ($pattern:pat) => {
            selected(&mut world, stringify!($pattern), |event| {
                matches!(event, $pattern)
            })
        };
    }
    step!(Start(Part::A, Known));
    step!(Step(Part::A, 3, 1, Known));
    step!(Step(Part::A, 3, 2, Known));
    step!(Tail(Part::A, Known));
    step!(ExpirePin(Part::A, 3));
    step!(Abandon(Part::A, 3, Known));
    assert!(world.join_steps_left().is_none());
    assert_eq!(world.scheduled_repair(), Some(Part::A));
    step!(Start(Part::A, Known));
    step!(Step(Part::A, 4, 1, Known));
    step!(Step(Part::A, 4, 2, Known));
    step!(Tail(Part::A, Known));
    step!(Publish(Part::A, 4, _, Known));
    assert!(world.quiet());
}

#[cfg(test)]
mod tests {
    #[test]
    fn completion_is_bound_to_its_attempt() {
        super::completion();
    }

    #[test]
    fn expiry_releases_join_and_schedules_new_version() {
        super::expiry();
    }
}
