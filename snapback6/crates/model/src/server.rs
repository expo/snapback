use crate::data::*;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Restore {
    KeepDecisions,
    KeepExposed,
    Literal,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Submission {
    pub(crate) incarnation: u32,
    pub(crate) action: Action,
    pub(crate) digest: u64,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Answer {
    Outcome(Decision),
    GenerationMismatch(Decision),
    Decided,
    Gap,
    Incarnation,
    Mismatch,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Reply {
    pub(crate) incarnation: u32,
    pub(crate) number: Number,
    pub(crate) answer: Answer,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Response {
    pub(crate) scope: Scope,
    pub(crate) cut: Cut,
    pub(crate) images: [Option<Rows>; 2],
    pub(crate) refusals: Vec<Decision>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct State {
    rows: [Rows; 2],
    head: u32,
    decided: Number,
    ack: Number,
    outcomes: BTreeMap<Number, Decision>,
    effects: BTreeMap<WriteId, u32>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Server {
    pub(crate) incarnation: u32,
    pub(crate) generation: u32,
    live: Arc<State>,
    checkpoints: Arc<Vec<Arc<State>>>,
    checkpoint_limit: usize,
    pub(crate) evaluations: BTreeMap<WriteId, u32>,
    exposed: Number,
}

impl Server {
    pub(crate) const GENERATION: u32 = 1;

    pub(crate) fn new() -> Self {
        Self {
            incarnation: 1,
            generation: Self::GENERATION,
            live: Arc::new(State {
                rows: Rows::initial(),
                head: 0,
                decided: 0,
                ack: 0,
                outcomes: BTreeMap::new(),
                effects: BTreeMap::new(),
            }),
            checkpoints: Arc::default(),
            checkpoint_limit: 1,
            evaluations: BTreeMap::new(),
            exposed: 0,
        }
    }

    pub(crate) fn truth(&self) -> &[Rows; 2] {
        &self.live.rows
    }

    pub(crate) fn head(&self) -> u32 {
        self.live.head
    }

    pub(crate) fn decided(&self) -> Number {
        self.live.decided
    }

    pub(crate) fn refusal_evidence(&self) -> Vec<Decision> {
        self.live
            .outcomes
            .values()
            .copied()
            .filter(|decision| decision.outcome == Outcome::Refused)
            .collect()
    }

    pub(crate) fn ack(&self) -> Number {
        self.live.ack
    }

    pub(crate) fn retained(&self) -> usize {
        self.live.outcomes.len()
    }

    pub(crate) fn retained_decision(&self, number: Number) -> Option<Decision> {
        self.live.outcomes.get(&number).copied()
    }

    pub(crate) fn with_checkpoints(mut self, limit: usize) -> Self {
        assert!(limit > 0);
        self.checkpoint_limit = limit;
        self
    }

    pub(crate) fn checkpoint_depth(&self) -> usize {
        self.checkpoints.len()
    }

    fn checkpoint(&mut self) {
        let checkpoints = Arc::make_mut(&mut self.checkpoints);
        if checkpoints.len() == self.checkpoint_limit {
            checkpoints.remove(0);
        }
        checkpoints.push(self.live.clone());
    }

    pub(crate) fn effects(&self) -> &BTreeMap<WriteId, u32> {
        &self.live.effects
    }

    pub(crate) fn expose(&mut self, through: Number) {
        assert!(through <= self.live.decided);
        self.exposed = self.exposed.max(through);
    }

    pub(crate) fn exposed(&self) -> Number {
        self.exposed
    }

    pub(crate) fn submit(&mut self, submission: Submission, defect: Defect) -> Reply {
        let action = submission.action;
        // @ref LLP 3000.043#4-the-wire-a-response-says-what-it-includes — a restored process must fence packets before evaluating them.
        let answer = if submission.incarnation != self.incarnation {
            Answer::Incarnation
        } else if action.number <= self.live.ack {
            if defect == Defect::WrongAckRetry {
                Answer::Gap
            } else {
                Answer::Decided
            }
        } else if let Some(decision) = self.live.outcomes.get(&action.number) {
            if submission.digest != decision.digest {
                Answer::Mismatch
            } else if decision.action.pinned.generation != self.generation
                && defect != Defect::HideGenerationMismatch
            {
                Answer::GenerationMismatch(*decision)
            } else {
                Answer::Outcome(*decision)
            }
        } else if action.number != self.live.decided + 1 {
            Answer::Gap
        } else {
            self.checkpoint();
            let live = Arc::make_mut(&mut self.live);
            let outcome = if action.pinned.generation != self.generation {
                Outcome::Refused
            } else {
                let evaluation = evaluate(&live.rows, action);
                *self.evaluations.entry(action.id).or_default() += 1;
                if let Some(delta) = evaluation.delta {
                    delta.apply(&mut live.rows[action.mutation.target().index()]);
                }
                if evaluation.refused {
                    Outcome::Refused
                } else {
                    Outcome::Accepted
                }
            };

            if outcome == Outcome::Accepted {
                *live.effects.entry(action.id).or_default() += 1;
            }
            live.head += 1;
            live.decided = action.number;
            let decision = Decision {
                action,
                digest: submission.digest,
                outcome,
                sequence: live.head,
            };
            live.outcomes.insert(action.number, decision);
            Answer::Outcome(decision)
        };
        Reply {
            incarnation: self.incarnation,
            number: action.number,
            answer,
        }
    }

    pub(crate) fn sync(&mut self, scope: Scope, epoch: u32, ack: Number, lag: bool) -> Response {
        if epoch == self.incarnation && ack > self.live.ack && ack <= self.live.decided {
            let live = Arc::make_mut(&mut self.live);
            live.ack = ack;
            live.outcomes.retain(|&number, _| number > ack);
        }
        let cut = self.cut(lag);
        let mut images = [None, None];
        for &part in scope.parts() {
            images[part.index()] = Some(self.live.rows[part.index()].clone());
        }
        Response {
            scope,
            cut,
            images,
            refusals: self.refusal_evidence(),
        }
    }

    pub(crate) fn finish_read(&self, response: &mut Response, defect: Defect) {
        if defect == Defect::TornDecided && response.cut.incarnation == self.incarnation {
            response.cut.decided = self.decided();
            response.refusals = self.refusal_evidence();
        }
    }

    pub(crate) fn cut(&self, lag: bool) -> Cut {
        let head = self.live.head;
        Cut {
            incarnation: self.incarnation,
            generation: self.generation,
            head,
            watermark: if lag { head.saturating_sub(1) } else { head },
            decided: self.live.decided,
        }
    }

    pub(crate) fn image(&self, part: Part) -> Image {
        Image {
            cut: self.cut(false),
            rows: self.live.rows[part.index()].clone(),
        }
    }

    pub(crate) fn remote_increment(&mut self, part: Part) {
        self.checkpoint();
        let live = Arc::make_mut(&mut self.live);
        live.rows[part.index()].counter += 1;
        live.head += 1;
    }

    pub(crate) fn can_restore(&self, distance: usize, policy: Restore, defect: Defect) -> bool {
        let Some(previous) = self
            .checkpoints
            .len()
            .checked_sub(distance)
            .and_then(|index| self.checkpoints.get(index))
        else {
            return false;
        };
        match (policy, defect) {
            (_, Defect::RestoreWithoutIncarnation) | (Restore::Literal, _) => true,
            (Restore::KeepExposed, Defect::ForgetExposure) => true,
            (Restore::KeepExposed, _) => previous.decided >= self.exposed,
            (Restore::KeepDecisions, _) => previous.decided == self.live.decided,
        }
    }

    pub(crate) fn restore(&mut self, distance: usize, policy: Restore, defect: Defect) {
        let index = self.checkpoints.len() - distance;
        let mut previous = self.checkpoints[index].clone();
        Arc::make_mut(&mut self.checkpoints).truncate(index);
        if defect != Defect::RestoreWithoutIncarnation
            && (previous.decided == self.live.decided
                || policy == Restore::KeepExposed && previous.decided >= self.exposed)
        {
            // The exposed prefix, its effects and its owed outcomes survive together.
            let state = Arc::make_mut(&mut previous);
            state.ack = self.live.ack;
            state.outcomes = if defect == Defect::ForgetRestoredOutcomes {
                BTreeMap::new()
            } else {
                self.live
                    .outcomes
                    .range(..=state.decided)
                    .map(|(&number, &decision)| (number, decision))
                    .collect()
            };
        }
        self.live = previous;
        if defect != Defect::RestoreWithoutIncarnation {
            self.incarnation += 1;
        }
    }
}
