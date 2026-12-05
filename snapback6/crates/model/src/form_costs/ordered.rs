use super::{Values, response_values, submission_values};
use crate::data::{ASSET_PENDING, ASSET_READY, Defect, Mutation, Part, Scope, WriteId};
use crate::protocol::Form;
use crate::search::Model;
use crate::server::Response;
use crate::store::Commit;
use crate::world::{Event, World};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq)]
enum History {
    One,
    Upload,
    Behind,
    BehindWithTail,
    Lost,
}

struct Trial {
    world: World,
    turn: usize,
    sent: BTreeMap<WriteId, usize>,
    arrivals: BTreeMap<WriteId, usize>,
    decisions: BTreeMap<WriteId, usize>,
    responses: Vec<Values>,
    each_submission: Option<Values>,
    peak_outcomes: usize,
    peak_intents: usize,
    delivered_runs: Vec<Vec<WriteId>>,
    lost_runs: Vec<Vec<WriteId>>,
    behind_cuts: Vec<Option<u32>>,
}

fn image_values(response: &Response) -> Values {
    let named_bases =
        response.tails.iter().flatten().count() + response.segments.iter().flatten().count();
    // Each outcome adds its number and written-partition mask to the image.
    // A join record adds the old version id and the five fields of its cut.
    response_values(response).plus(Values {
        integers: 2 * response.written.len() + 5 * named_bases,
        digests: 0,
        ids: named_bases,
    })
}

impl Trial {
    fn new(history: History) -> Self {
        let budget = if history == History::BehindWithTail {
            2
        } else {
            32
        };
        let mut world = World::new_form(Form::O2, Defect::None)
            .with_pending_limit(12)
            .with_sync_budget(budget);
        if matches!(history, History::Behind | History::BehindWithTail) {
            world.apply(&Event::Start(Part::B, Commit::Known));
        }
        if history == History::BehindWithTail {
            world.apply(&Event::Other(Part::B));
        }
        Self {
            world,
            turn: 0,
            sent: BTreeMap::new(),
            arrivals: BTreeMap::new(),
            decisions: BTreeMap::new(),
            responses: vec![],
            each_submission: None,
            peak_outcomes: 0,
            peak_intents: 0,
            delivered_runs: vec![],
            lost_runs: vec![],
            behind_cuts: vec![],
        }
    }

    fn send(&mut self, id: WriteId, upload: bool, lost: bool) {
        use Commit::Known;
        use Event::*;

        let tag = id as u8;
        let action = if upload {
            Mutation::Upload(Part::A, tag)
        } else {
            Mutation::Send(Part::A, tag)
        };
        self.world.apply(&Act(action, Known));
        self.peak_intents = self.peak_intents.max(self.world.disk().intents.len());

        let run = self.world.disk().run(World::PENDING, Defect::None);
        assert!(!run.is_empty());
        let offer = OfferRun(run.len());
        assert!(
            self.world
                .events()
                .iter()
                .any(|event| matches!(event, OfferRun(n) if *n == run.len()))
        );
        self.world.apply(&offer);
        let ids: Vec<_> = run.iter().map(|submission| submission.action.id).collect();
        for submission in run {
            *self.sent.entry(submission.action.id).or_default() += 1;
            let values = submission_values(submission);
            assert_eq!(*self.each_submission.get_or_insert(values), values);
        }
        if lost {
            self.world.apply(&LoseRun(0));
            self.lost_runs.push(ids);
            return;
        }

        self.turn += 1;
        for &id in &ids {
            self.arrivals.entry(id).or_insert(self.turn);
        }
        self.delivered_runs.push(ids);
        let before = self.world.history.last();
        let old_owed = self.world.server.retained();
        self.world.apply(&DeliverRun(0));
        let mut decisions = 0;
        for read in before + 1..=self.world.history.last() {
            if let Some(decision) = self.world.history.at(read).decision {
                assert!(
                    self.decisions
                        .insert(decision.action.id, self.turn)
                        .is_none()
                );
                decisions += 1;
            }
        }
        self.peak_outcomes = self.peak_outcomes.max(old_owed + decisions);
        self.responses
            .push(image_values(&self.world.run_replies[0].response));
        self.world.apply(&DeliverRunReply(0, Known));
        self.certify();
    }

    fn finish_upload(&mut self) {
        use Commit::Known;
        use Event::*;

        self.turn += 1;
        assert_eq!(self.turn - self.arrivals[&3], 5);
        let mut expected = self.world.server.truth().clone();
        let body = expected[Part::A.index()].messages.get_mut(&3).unwrap();
        assert_eq!(*body, ASSET_PENDING | 3);
        *body = ASSET_READY | 3;
        self.world.apply(&FinishUpload(3));
        assert_eq!(self.world.server.truth(), &expected);

        self.peak_outcomes = self.peak_outcomes.max(self.world.server.retained());
        self.world.apply(&SendSync(Scope::Both, false));
        let event = self
            .world
            .events()
            .into_iter()
            .find(|event| matches!(event, DeliverSync(0, _, _, Known)))
            .unwrap();
        self.responses.push(image_values(
            &self.world.arrived_response(&event).unwrap().response,
        ));
        self.world.apply(&event);
        self.certify();
    }

    fn certify(&mut self) {
        self.world.store.maintenance_complete();
        self.world.observed.maintenance_complete();
        if let Some(failure) = self.world.violation(None) {
            panic!("{failure}\n{}", self.world.summary());
        }
        let disk = self.world.disk();
        self.behind_cuts
            .push(disk.behind()[Part::B.index()].then(|| disk.cut(Part::B).head));
    }

    fn run(history: History) -> Self {
        let mut trial = Self::new(history);
        let sends = if history == History::One { 1 } else { 10 };
        for id in 1..=sends {
            trial.send(
                id,
                history == History::Upload && id == 3,
                history == History::Lost && matches!(id, 3 | 4),
            );
            if history == History::Upload && id == 7 {
                trial.finish_upload();
            }
        }
        assert_eq!(trial.world.server.decisions(), sends as usize);
        trial
    }

    fn waits(&self) -> Vec<usize> {
        self.arrivals
            .iter()
            .map(|(id, turn)| self.decisions[id] - turn)
            .collect()
    }

    fn repeats(&self) -> usize {
        self.sent.values().map(|count| count - 1).sum()
    }

    fn print(&self, history: History) {
        let series = self
            .responses
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        let total = self
            .responses
            .iter()
            .copied()
            .fold(Values::default(), Values::plus);
        println!(
            "{history:?} O2: responses {series}; total {total}; submission {}; peak outcomes {}; peak intents {}; identity receipts {}; waits {:?}",
            self.each_submission.unwrap(),
            self.peak_outcomes,
            self.peak_intents,
            self.world.server.decisions(),
            self.waits(),
        );
        if matches!(history, History::Behind | History::BehindWithTail) {
            println!(
                "B's cut while behind after each response: {:?}",
                self.behind_cuts
            );
        }
        if history == History::Lost {
            println!(
                "Lost: {:?}. Delivered: {:?}. Carriages: {:?}. Repeated entries: {}.",
                self.lost_runs,
                self.delivered_runs,
                self.sent,
                self.repeats(),
            );
        }
    }
}

pub(crate) fn reading() {
    for history in [
        History::One,
        History::Upload,
        History::Behind,
        History::BehindWithTail,
        History::Lost,
    ] {
        Trial::run(history).print(history);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_requests_resend_every_unseen_predecessor() {
        let trial = Trial::run(History::Lost);
        assert_eq!(trial.lost_runs, [vec![3], vec![3, 4]]);
        assert_eq!(trial.delivered_runs[2], [3, 4, 5]);
        assert_eq!(trial.waits(), [0; 10]);
        assert_eq!(trial.repeats(), 3);
    }

    #[test]
    fn behind_cut_does_not_retain_intents_on_a() {
        let trial = Trial::run(History::BehindWithTail);
        assert_eq!(trial.behind_cuts, [Some(0); 10]);
        assert_eq!(trial.peak_intents, 1);
    }
}
