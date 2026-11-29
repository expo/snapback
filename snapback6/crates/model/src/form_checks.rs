use crate::backup::collision;
use crate::bounds;
use crate::data::{Defect, DependencyKey, Mutation, Number, Outcome, Part, Rows};
use crate::host_reads;
use crate::oracle::replay_outcome;
use crate::protocol::Form;
use crate::search::{Model, bounded};
use crate::store::{Commit, Recovery};
use crate::world::{Event, World};
use crate::{delta, stream, turns, visibility};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Alphabet {
    Full,
    WeakPin,
    Join,
    Pair,
    FanIn,
    Atomic,
    OriginalSettledRead,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Probe {
    world: World,
    alphabet: Alphabet,
}

impl Probe {
    fn new(form: Form, alphabet: Alphabet, defect: Defect) -> Self {
        let world = World::new_form(form, defect);
        let world = match alphabet {
            Alphabet::Full => world.with_expiring_pins().with_delayed_completion(),
            Alphabet::WeakPin => world.with_recovery(Recovery::MayVanish),
            _ => world,
        };
        Self { world, alphabet }
    }

    fn next_save(&self, ordinal: Number) -> Option<Mutation> {
        match (self.alphabet, ordinal) {
            (Alphabet::Pair | Alphabet::FanIn, 1) => Some(Mutation::Send(Part::A, 1)),
            (Alphabet::Pair, 2) => Some(Mutation::Edit(Part::A, 1, 2)),
            (Alphabet::FanIn, 2) => Some(Mutation::Send(Part::B, 2)),
            (Alphabet::FanIn, 3) => Some(Mutation::EditFrom(Part::B, 2, 1)),
            (Alphabet::Atomic, 1) => Some(Mutation::Increment(Part::A)),
            (Alphabet::Atomic, 2) => Some(Mutation::Increment(Part::B)),
            _ => None,
        }
    }

    fn own_order(&self) -> Option<String> {
        let history = &self.world.history;
        let first = (1..=history.last()).find(|&at| history.at(at).decision.is_some())?;
        let relevant: Vec<_> = history
            .saved
            .values()
            .flat_map(|action| {
                let (writes, reads) = action.mutation.keys(action.id);
                writes.into_iter().chain(reads).flatten()
            })
            .collect();
        if (first..=history.last()).any(|at| {
            let after = history.at(at);
            let before = history.at(at - 1);
            after.decision.is_none()
                && relevant
                    .iter()
                    .any(|&key| key_changed(key, &before.rows, &after.rows))
        }) {
            return None;
        }
        let mut rows = history.at(first - 1).rows.clone();
        let mut saved: Vec<_> = history.saved.values().copied().collect();
        saved.sort_by_key(|a| a.number);
        let all_accepted = saved
            .into_iter()
            .all(|action| replay_outcome(&mut rows, action));
        (all_accepted
            && history
                .decisions_through(history.last())
                .any(|d| d.outcome == Outcome::Refused))
        .then(|| {
            "Own order: a server decision refused an action that accepts in the saved-order replay"
                .into()
        })
    }
}

fn key_changed(key: DependencyKey, before: &[Rows; 2], after: &[Rows; 2]) -> bool {
    match key {
        DependencyKey::Counter(part) => before[part.index()].counter != after[part.index()].counter,
        DependencyKey::Message(part, id) => {
            before[part.index()].messages.get(&id) != after[part.index()].messages.get(&id)
        }
    }
}

impl Model for Probe {
    type Event = Event;

    fn events(&self) -> Vec<Event> {
        use Commit::Known;
        use Event::*;
        let mut events = self.world.events();
        match self.alphabet {
            Alphabet::Full | Alphabet::WeakPin => {
                if events.iter().any(|event| matches!(event, Act(..))) {
                    events.extend(Commit::ALL.map(|result| Act(Mutation::Pair, result)));
                }
            }
            Alphabet::Join => events.retain(|event| {
                matches!(
                    event,
                    Start(Part::A, Known)
                        | Step(Part::A, .., Known)
                        | StagePeer(Part::B, .., Known)
                        | Tail(Part::A, Known)
                        | Publish(Part::A, .., Known)
                        | Abandon(Part::A, .., Known)
                        | Other(_)
                        | SendSync(_, false)
                        | DeliverSync(.., Known)
                        | DeliverHeld(.., Known)
                        | PowerCut { drop: 1.., .. }
                        | Reopen
                )
            }),
            Alphabet::Pair | Alphabet::FanIn => {
                events.retain(|event| {
                    matches!(
                        event,
                        Offer(_)
                            | DeliverSubmission(..)
                            | LoseSubmission(..)
                            | LoseReply(..)
                            | OfferRun(_)
                            | DeliverRun(_)
                            | LoseRun(_)
                            | DuplicateRun(_)
                            | DeliverRunReply(..)
                            | LoseRunReply(_)
                    )
                });
                if let Some(mutation) = self.next_save(self.world.disk().next_number) {
                    events.push(Act(mutation, Known));
                }
            }
            Alphabet::Atomic => {
                let last = self.world.disk().next_number > 2;
                events.retain(|event| match event {
                    Offer(packet) => last && packet.action.id == 2,
                    DeliverSubmission(..) | LoseReply(..) | FinishMembership | Reopen => true,
                    SendSync(_, false) => self.world.responses.is_empty(),
                    DeliverSync(.., Known) => true,
                    PowerCut { drop: 1.., .. } => true,
                    _ => false,
                });
                if self.world.open
                    && let Some(mutation) = self.next_save(self.world.disk().next_number)
                {
                    events.push(Act(mutation, Known));
                }
            }
            Alphabet::OriginalSettledRead => events.retain(|event| {
                matches!(
                    event,
                    Start(Part::A, Known) | Other(_) | SendSync(_, false) | DeliverSync(.., Known)
                )
            }),
        }
        events
    }

    fn apply(&mut self, event: &Event) {
        self.world.apply(event);
    }

    fn violation(&self, previous: Option<(&Self, &Event)>) -> Option<String> {
        let prior = previous.map(|(before, event)| (&before.world, event));
        match self.alphabet {
            Alphabet::Pair | Alphabet::FanIn => self.own_order(),
            Alphabet::Atomic => {
                if self.world.defect == Defect::LateMembership
                    && !matches!(prior, Some((before, Event::PowerCut { .. })) if !before.has_deferred_membership())
                {
                    return None;
                }
                self.world.atomic_membership()
            }
            Alphabet::Full | Alphabet::WeakPin | Alphabet::Join | Alphabet::OriginalSettledRead => {
                self.world
                    .violation(prior)
                    .or_else(|| self.world.atomic_membership())
                    .or_else(|| {
                        if self.alphabet != Alphabet::OriginalSettledRead || !self.world.open {
                            return None;
                        }
                        let read = self.world.disk().read(self.world.defect);
                        (!self.world.history.contains_rows(&read.rows))
                            .then(|| "Settled read: server never held these rows together".into())
                    })
            }
        }
    }

    fn summary(&self) -> String {
        let world = &self.world;
        let history = world
            .history
            .decisions_through(world.history.last())
            .collect::<Vec<_>>();
        let disk = world.disk();
        format!(
            "{}\nDecisions: {:?}. Installed heads {:?}.",
            world.summary(),
            history
                .iter()
                .map(|d| (d.action.id, d.action.mutation, d.outcome))
                .collect::<Vec<_>>(),
            Part::BOTH.map(|part| disk.cut(part).head)
        )
    }
}

fn probe(form: Form, alphabet: Alphabet, defect: Defect, depth: usize, limit: usize) {
    let result = bounded(Probe::new(form, alphabet, defect), depth, limit);
    let search = result.search;
    let label = format!("{form:?} {alphabet:?} {defect:?}");
    println!(
        "{label}: depth {}, {} states{}",
        search.depth,
        search.states,
        if result.complete { "" } else { " (state cap)" }
    );
    if let Some(failure) = search.failure {
        println!("{failure}");
    } else if defect != Defect::None {
        panic!("The seed escaped {label}");
    }
}

pub(crate) fn reading() {
    visibility::reading();
    delta::reading();
    for form in Form::ALL {
        core(form);
        own_order(form);
        turns::reading(form);
        collision::reading(form);
        if matches!(form, Form::S | Form::H) {
            probe(form, Alphabet::Atomic, Defect::None, 10, 220_000);
            probe(form, Alphabet::Atomic, Defect::LateMembership, 10, 220_000);
        }
    }
}

pub(crate) fn ordered_repairs() {
    probe(
        Form::O2,
        Alphabet::WeakPin,
        Defect::ReleaseUncertifiedAbandon,
        6,
        220_000,
    );
    probe(Form::O2, Alphabet::WeakPin, Defect::None, 6, 1_350_000);
    probe(Form::O2, Alphabet::Full, Defect::None, 5, 1_000_000);
    probe(Form::O2, Alphabet::Join, Defect::None, 9, 450_000);
    probe(
        Form::O2,
        Alphabet::OriginalSettledRead,
        Defect::None,
        8,
        220_000,
    );
    host_reads::forms(Form::O2);
    bounds::form_recovery(Form::O2);
    stream::forms(Form::O2);
    visibility::reading();
    delta::reading();
}

pub(crate) fn core(form: Form) {
    probe(form, Alphabet::Full, Defect::None, 5, 1_800_000);
    probe(form, Alphabet::WeakPin, Defect::None, 6, 220_000);
    probe(
        form,
        Alphabet::Join,
        Defect::None,
        if form.shared() { 9 } else { 7 },
        400_000,
    );
    probe(
        form,
        Alphabet::OriginalSettledRead,
        Defect::None,
        8,
        220_000,
    );
    host_reads::forms(form);
    bounds::form_recovery(form);
    stream::forms(form);
}

pub(crate) fn own_order(form: Form) {
    for (alphabet, depth) in [(Alphabet::Pair, 10), (Alphabet::FanIn, 11)] {
        probe(form, alphabet, Defect::None, depth, 220_000);
    }
    if !matches!(form, Form::S | Form::O2) {
        probe(form, Alphabet::Pair, Defect::IgnoreDependencies, 8, 220_000);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_exception_dependency_does_not_order_both_inputs() {
        for (form, failure_at) in [
            (Form::O, None),
            (Form::OPlus, None),
            (Form::S, Some(5)),
            (Form::H, Some(7)),
        ] {
            let result = bounded(Probe::new(form, Alphabet::FanIn, Defect::None), 11, 220_000);
            assert!(result.complete);
            assert_eq!(
                result.search.failure.map(|failure| failure.trace.len()),
                failure_at
            );
        }
    }

    #[test]
    fn power_cut_can_split_the_seeded_membership_from_the_image() {
        for form in [Form::S, Form::H] {
            let clean = bounded(
                Probe::new(form, Alphabet::Atomic, Defect::None),
                10,
                220_000,
            );
            let seeded = bounded(
                Probe::new(form, Alphabet::Atomic, Defect::LateMembership),
                10,
                220_000,
            );
            assert!(clean.complete && clean.search.failure.is_none());
            let failure = seeded.search.failure.unwrap();
            assert_eq!(failure.trace.len(), 8);
            assert!(matches!(
                failure.trace.last(),
                Some(Event::PowerCut { keep: 1, drop: 1 })
            ));
        }
    }
}
