use crate::data::*;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Restore {
    KeepDecisions,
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
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Server {
    pub(crate) incarnation: u32,
    live: Arc<State>,
    previous: Option<Arc<State>>,
    pub(crate) evaluations: BTreeMap<WriteId, u32>,
}

impl Server {
    pub(crate) const GENERATION: u32 = 1;

    pub(crate) fn new() -> Self {
        Self {
            incarnation: 1,
            live: Arc::new(State {
                rows: Rows::initial(),
                head: 0,
                decided: 0,
                ack: 0,
                outcomes: BTreeMap::new(),
            }),
            previous: None,
            evaluations: BTreeMap::new(),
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
            if submission.digest == decision.digest {
                Answer::Outcome(*decision)
            } else {
                Answer::Mismatch
            }
        } else if action.number != self.live.decided + 1 {
            Answer::Gap
        } else {
            self.previous = Some(self.live.clone());
            let live = Arc::make_mut(&mut self.live);
            let outcome = if action.pinned.generation != Self::GENERATION {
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
            generation: Self::GENERATION,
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
        self.previous = Some(self.live.clone());
        let live = Arc::make_mut(&mut self.live);
        live.rows[part.index()].counter += 1;
        live.head += 1;
    }

    pub(crate) fn can_restore(&self, policy: Restore, defect: Defect) -> bool {
        let Some(previous) = &self.previous else {
            return false;
        };
        previous.decided == self.live.decided
            || policy == Restore::Literal
            || defect == Defect::RestoreWithoutIncarnation
    }

    pub(crate) fn restore(&mut self, defect: Defect) {
        let mut previous = self.previous.take().unwrap();
        if previous.decided == self.live.decided && defect != Defect::RestoreWithoutIncarnation {
            // An acknowledgement can arrive after the checkpoint's data read.
            // A decision-preserving restore keeps the later retention boundary.
            let state = Arc::make_mut(&mut previous);
            state.ack = self.live.ack;
            state.outcomes.clone_from(&self.live.outcomes);
        }
        self.live = previous;
        if defect != Defect::RestoreWithoutIncarnation {
            self.incarnation += 1;
        }
    }
}
