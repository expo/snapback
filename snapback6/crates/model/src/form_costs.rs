pub(crate) mod ordered;

use crate::client::Disk;
use crate::data::{ASSET_PENDING, ASSET_READY, Action, Defect, Inputs, Mutation, Part, Scope};
use crate::oracle::Observation;
use crate::protocol::{Form, Membership};
use crate::server::{Response, Server, Submission};
use crate::store::{Commit, Durability, Store};
use crate::turns::Clock;
use std::fmt;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Values {
    integers: usize,
    digests: usize,
    ids: usize,
}

impl Values {
    fn plus(self, next: Self) -> Self {
        Self {
            integers: self.integers + next.integers,
            digests: self.digests + next.digests,
            ids: self.ids + next.ids,
        }
    }
}

impl fmt::Display for Values {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({},{},{})", self.integers, self.digests, self.ids)
    }
}

fn response_values(response: &Response) -> Values {
    let mut values = Values::default();
    for membership in response.membership.iter().flatten() {
        match membership.as_ref() {
            // Incarnation, generation, physical cut, watermark.
            Membership::Set(members) => {
                values = values.plus(Values {
                    integers: 4,
                    digests: members.len(),
                    ids: members.len(),
                });
            }
            // Same four scalars, plus decided_through, the prefix chain, and the exceptions.
            Membership::Shared { exceptions, .. } => {
                return Values {
                    integers: 5 + exceptions.len(),
                    digests: 1 + exceptions.len(),
                    ids: 0,
                };
            }
        }
    }
    values
}

fn submission_values(submission: Submission) -> Values {
    let mut values = Values {
        // Incarnation, generation, operation discriminator, and body tag.
        integers: 4,
        digests: 1,
        // Installation, write id, partition, and pinned message id.
        ids: 4,
    };
    assert!(matches!(
        submission.action.mutation,
        Mutation::Send(..) | Mutation::Upload(..)
    ));
    if let Some(numbering) = submission.numbering {
        values.integers += 1 + usize::from(numbering.dependency.is_some());
        values.digests += 1;
    }
    values
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HistoryKind {
    One,
    Upload,
    Behind,
}

struct Measurement {
    responses: Vec<Values>,
    submissions: Vec<Values>,
    peak_outcomes: usize,
    peak_intents: usize,
    identity_receipts: usize,
    waits: Vec<usize>,
}

struct Experiment {
    form: Form,
    clock: Clock,
    store: Store<Disk>,
    observed: Observation,
    responses: Vec<Values>,
    submissions: Vec<Values>,
    peak_outcomes: usize,
    peak_intents: usize,
}

impl Experiment {
    fn new(form: Form, history: HistoryKind) -> Self {
        let server = Server::new().with_form(form);
        let mut disk = Disk::new(&server);
        if form.shared() {
            disk = disk.use_shared_cut();
        }
        if history == HistoryKind::Behind {
            disk.allocate(Part::B, server.cut(false), Defect::None);
        }
        Self {
            form,
            clock: Clock::new(server, Defect::None),
            store: Store::new(disk),
            observed: Observation::default(),
            responses: vec![],
            submissions: vec![],
            peak_outcomes: 0,
            peak_intents: 0,
        }
    }

    fn arrive(&mut self, id: u32, upload: bool) {
        let mut disk = self.store.current().clone();
        let tag = id as u8;
        let action = Action {
            number: disk.next_number,
            id,
            mutation: if upload {
                Mutation::Upload(Part::A, tag)
            } else {
                Mutation::Send(Part::A, tag)
            },
            pinned: Inputs {
                message_id: id,
                body_tag: tag,
                generation: Server::GENERATION,
            },
        };
        disk.admit(action, Defect::None);
        let submission = disk.packet(action);
        self.clock.history.saved.insert(id, action);
        self.store.commit(disk, Durability::Strict, Commit::Known);
        self.peak_intents = self.peak_intents.max(self.store.current().intents.len());
        self.submissions.push(submission_values(submission));
        self.clock.arrive(submission);
    }

    fn capture_install_and_certify(&mut self, scope: Scope) {
        self.peak_outcomes = self.peak_outcomes.max(self.clock.server.retained());
        let durable = self.store.durable();
        self.clock
            .server
            .acknowledge_exact(durable.epoch, &durable.exact_acks(Defect::None));
        let response =
            self.clock
                .server
                .sync(scope, durable.epoch, durable.ack(Defect::None), false);
        assert!(response.refusals.is_empty());
        self.responses.push(response_values(&response));

        let mut disk = self.store.current().clone();
        // These histories grant a 32-row change budget so the released prefix fits one response.
        let changed: usize = scope
            .parts()
            .iter()
            .map(|&part| {
                disk.active(part)
                    .rows
                    .changed_keys(response.images[part.index()].as_ref().unwrap())
            })
            .sum();
        assert!(changed <= 32);
        let installed = disk.install(&response, Defect::None);
        let read = self.clock.history.last();
        for (index, changed) in installed.into_iter().enumerate() {
            if changed {
                self.observed.images[index] = read;
            }
        }
        let expected = self
            .clock
            .history
            .view_form(self.form, &self.observed, disk.validation_cursor)
            .0;
        assert_eq!(disk.visible(Defect::None), expected);
        self.store.commit(disk, Durability::Relaxed, Commit::Known);
        self.store.maintenance_complete();
    }

    fn finish_upload(&mut self) {
        let before = self.clock.server.truth().clone();
        self.clock.finish_upload(3);
        assert_eq!(self.clock.turn - self.clock.arrivals[&3], 5);
        if self.form == Form::OPlus {
            let mut expected = before;
            let mark = expected[0].messages.get_mut(&3).unwrap();
            assert_eq!(*mark, ASSET_PENDING | 3);
            *mark = ASSET_READY | 3;
            assert_eq!(self.clock.server.truth(), &expected);
            assert_eq!(self.clock.decisions[&3], self.clock.arrivals[&3]);
        }
    }

    fn measure(mut self, kind: HistoryKind) -> Measurement {
        let last = if kind == HistoryKind::One { 1 } else { 10 };
        let scope = if kind == HistoryKind::Behind {
            Scope::One(Part::A)
        } else {
            Scope::Both
        };
        for id in 1..=last {
            self.arrive(id, kind == HistoryKind::Upload && id == 3);
            self.capture_install_and_certify(scope);
            if kind == HistoryKind::Upload && id == 7 {
                self.finish_upload();
                self.capture_install_and_certify(scope);
            }
        }
        if kind == HistoryKind::Behind {
            assert_eq!(self.store.current().cut(Part::B).head, 0);
            assert_eq!(self.store.current().cut(Part::A).head, 10);
        }
        Measurement {
            responses: self.responses,
            submissions: self.submissions,
            peak_outcomes: self.peak_outcomes,
            peak_intents: self.peak_intents,
            identity_receipts: self.clock.server.decisions(),
            waits: self
                .clock
                .arrivals
                .iter()
                .map(|(id, arrival)| self.clock.decisions[id] - arrival)
                .collect(),
        }
    }
}

pub(crate) fn reading() {
    for kind in [HistoryKind::One, HistoryKind::Upload, HistoryKind::Behind] {
        for form in Form::ALL {
            let result = Experiment::new(form, kind).measure(kind);
            let response_series = result
                .responses
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" ");
            let response_total = result
                .responses
                .iter()
                .copied()
                .fold(Values::default(), Values::plus);
            assert!(
                result
                    .submissions
                    .iter()
                    .all(|values| *values == result.submissions[0])
            );
            println!(
                "{kind:?} {form:?}: responses {response_series}; total {response_total}; submission {}; peak outcomes {}; peak intents {}; identity receipts {}; waits {:?}",
                result.submissions[0],
                result.peak_outcomes,
                result.peak_intents,
                result.identity_receipts,
                result.waits,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_and_behind_counts_distinguish_the_forms() {
        use HistoryKind::{Behind, Upload};
        let o = Experiment::new(Form::O, Upload).measure(Upload);
        let h = Experiment::new(Form::H, Upload).measure(Upload);
        let o_plus = Experiment::new(Form::OPlus, Upload).measure(Upload);
        assert_eq!(o.waits, [0, 0, 5, 4, 3, 2, 1, 0, 0, 0]);
        assert_eq!(h.waits, [0, 0, 5, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(o_plus.waits, [0; 10]);
        assert_eq!(
            h.responses[6],
            Values {
                integers: 9,
                digests: 5,
                ids: 0
            }
        );
        assert_eq!(
            Experiment::new(Form::O, Behind)
                .measure(Behind)
                .peak_intents,
            10
        );
        let s = Experiment::new(Form::S, Behind).measure(Behind);
        assert_eq!(s.peak_intents, 1);
        assert_eq!(
            s.responses[9],
            Values {
                integers: 4,
                digests: 10,
                ids: 10
            }
        );
    }
}
