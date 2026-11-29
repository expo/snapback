pub(crate) mod alternatives;

use crate::data::{Defect, Part, VersionId};
use crate::runs::selected;
use crate::search::{self, Model};
use crate::server::Restore as RestorePolicy;
use crate::store::Commit;
use crate::world::{Event, World};
use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum Repair {
    Stage(VersionId, usize),
    StagePeer(VersionId, usize),
    Publish(VersionId),
}

impl Repair {
    fn from_event(event: Event) -> Option<Self> {
        match event {
            Event::Step(_, id, cursor, _) => Some(Self::Stage(id, cursor)),
            Event::StagePeer(_, id, cursor, _) => Some(Self::StagePeer(id, cursor)),
            Event::Publish(_, id, _, _) => Some(Self::Publish(id)),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Loop {
    reserved: Arc<World>,
    attempted: BTreeSet<Repair>,
    succeeded: BTreeSet<Repair>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct JoinWorld {
    core: World,
    current_loop: Option<Loop>,
    starts: bool,
    changed_a: bool,
    joined: bool,
    require_fair_retries: bool,
    allow_lost_progress: bool,
}

impl JoinWorld {
    fn new(require_fair_retries: bool, allow_lost_progress: bool) -> Self {
        Self {
            core: World::new(Defect::None, RestorePolicy::KeepDecisions),
            current_loop: None,
            starts: false,
            changed_a: false,
            joined: false,
            require_fair_retries,
            allow_lost_progress,
        }
    }
}

impl Model for JoinWorld {
    type Event = Event;

    fn events(&self) -> Vec<Event> {
        use Commit::{Busy, Full, Known};
        use Event::*;
        if self.joined {
            return vec![];
        }
        self.core
            .events()
            .into_iter()
            .filter(|event| {
                if self.current_loop.is_none() {
                    match *event {
                        Start(Part::A, Known) => !self.starts,
                        Other(Part::A) => self.starts && !self.changed_a,
                        Step(Part::A, .., Known) | Tail(Part::A, Known) => true,
                        _ => false,
                    }
                } else {
                    match *event {
                        PowerCut { keep: 0, drop } => self.allow_lost_progress && drop > 0,
                        Reopen => self.allow_lost_progress,
                        Step(.., Known | Busy | Full)
                        | StagePeer(.., Known | Busy | Full)
                        | Publish(.., Known | Busy | Full) => true,
                        _ => false,
                    }
                }
            })
            .collect()
    }

    fn apply(&mut self, event: &Event) {
        self.core.apply(event);
        match *event {
            Event::Start(..) => self.starts = true,
            Event::Other(..) => self.changed_a = true,
            Event::Tail(..) => {
                self.current_loop = Some(Loop {
                    reserved: Arc::new(self.core.clone()),
                    attempted: BTreeSet::new(),
                    succeeded: BTreeSet::new(),
                });
            }
            _ => {
                if let Some(probe) = &mut self.current_loop
                    && let Some(repair) = Repair::from_event(*event)
                {
                    probe.attempted.insert(repair);
                    if event.outcome().known() {
                        probe.succeeded.insert(repair);
                        if matches!(repair, Repair::Publish(_)) {
                            self.joined = true;
                        }
                    }
                }
            }
        }
    }

    fn violation(&self, previous: Option<(&Self, &Event)>) -> Option<String> {
        if let Some((before, event)) = previous
            && let Some(failure) = self.core.violation(Some((&before.core, event)))
        {
            return Some(failure);
        }
        let repeat = self.current_loop.as_ref()?;
        // Each retried operation must succeed at least once per repeated loop.
        // The whole reserved state, including its pin, is identical at the boundary.
        (self.core == *repeat.reserved
            && !self.joined
            && !repeat.attempted.is_empty()
            && (!self.require_fair_retries || repeat.attempted == repeat.succeeded))
            .then(|| {
                if self.require_fair_retries {
                    "Join liveness: fair retries with a retained pin can lose every successful stage"
                } else {
                    "Join liveness: an indefinitely retried repair never succeeds"
                }
                .into()
            })
    }

    fn summary(&self) -> String {
        self.current_loop.as_ref().map_or_else(
            || self.core.summary(),
            |repeat| format!(
                "Retained final pin returns to the same reserved state. Attempted {:?}; successful {:?}.",
                repeat.attempted, repeat.succeeded
            ),
        )
    }
}

pub(crate) fn reading() {
    search::check_clean(
        "fair retries with surviving progress",
        JoinWorld::new(true, false),
        12,
    );
    search::check_seed(
        "remove the fair retry premise",
        JoinWorld::new(false, true),
        12,
        "Join liveness: an indefinitely",
    );
    arbitrary_finite_delay();
    let stop = search::bounded(JoinWorld::new(true, true), 12, 200_000).search;
    let failure = stop.failure.expect("the fair power-cut loop escaped");
    assert!(
        failure.reason.starts_with("Join liveness: fair retries"),
        "{failure}"
    );
    println!(
        "Unseeded stop finding: depth {}, {} states\n{failure}",
        stop.depth, stop.states
    );
}

fn arbitrary_finite_delay() {
    use Commit::{Busy, Known};
    use Event::*;
    let mut initial = World::new(Defect::None, RestorePolicy::KeepDecisions);
    selected(&mut initial, "start a replacement", |e| {
        matches!(e, Start(Part::A, Known))
    });
    for cursor in [1, 2] {
        selected(
            &mut initial,
            "stage base row",
            |e| matches!(e, Step(Part::A, _, c, Known) if *c == cursor),
        );
    }
    selected(&mut initial, "take the final pin", |e| {
        matches!(e, Tail(Part::A, Known))
    });
    for busy_turns in [0, 8, 64] {
        let mut world = initial.clone();
        for _ in 0..busy_turns {
            selected(&mut world, "retry a busy publication", |e| {
                matches!(e, Publish(Part::A, _, _, Busy))
            });
            assert_eq!(world, initial);
        }
        selected(
            &mut world,
            "publish after arbitrarily many Busy turns",
            |e| matches!(e, Publish(Part::A, _, _, Known)),
        );
        assert!(world.quiet());
        println!(
            "Under fair retries, {busy_turns} failed publication turns can precede the single successful turn."
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn fair_retry_still_permits_repeated_loss_of_relaxed_progress() {
        super::reading();
    }
}
