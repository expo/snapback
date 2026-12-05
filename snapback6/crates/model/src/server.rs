use crate::client::{RowWrite, Segment};
use crate::data::*;
use crate::protocol::{Form, Ledger, Membership, Numbering, Token, submission_digest};
use std::collections::{BTreeMap, BTreeSet};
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
    pub(crate) numbering: Option<Numbering>,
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
pub(crate) struct RunReply {
    pub(crate) cut: Cut,
    pub(crate) proof: Arc<Membership>,
    pub(crate) gap: bool,
    pub(crate) replies: Vec<Reply>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct JoinTail {
    pub(crate) base: JoinReady,
    pub(crate) writes: Vec<RowWrite>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Response {
    pub(crate) scope: Scope,
    pub(crate) cut: Cut,
    pub(crate) images: [Option<Rows>; 2],
    pub(crate) refusals: Vec<Decision>,
    pub(crate) written: Vec<(Number, [bool; 2])>,
    pub(crate) membership: [Option<Arc<Membership>>; 2],
    pub(crate) joins: [Option<JoinReady>; 2],
    pub(crate) tails: [Option<JoinTail>; 2],
    pub(crate) segments: [Option<(JoinReady, Segment)>; 2],
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct JoinReady {
    pub(crate) version: VersionId,
    pub(crate) cut: Cut,
}

impl JoinReady {
    pub(crate) fn matches(self, cut: Cut) -> bool {
        let own = self.cut;
        (own.incarnation, own.generation, own.head, own.decided)
            == (cut.incarnation, cut.generation, cut.head, cut.decided)
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct State {
    rows: [Rows; 2],
    head: u32,
    decided: Number,
    ack: Number,
    outcomes: BTreeMap<Number, Decision>,
    effects: BTreeMap<WriteId, u32>,
    ledger: Option<Ledger>,
    uploads: BTreeMap<WriteId, Part>,
    ready: BTreeSet<WriteId>,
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
    join_history: Arc<Vec<(u32, [Rows; 2])>>,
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
                ledger: None,
                uploads: BTreeMap::new(),
                ready: BTreeSet::new(),
            }),
            checkpoints: Arc::default(),
            checkpoint_limit: 1,
            evaluations: BTreeMap::new(),
            exposed: 0,
            join_history: Arc::default(),
        }
    }

    pub(crate) fn with_form(mut self, form: Form) -> Self {
        Arc::make_mut(&mut self.live).ledger = Some(Ledger::new(form));
        self
    }

    pub(crate) fn form(&self) -> Option<Form> {
        self.live.ledger.as_ref().map(|ledger| ledger.form)
    }

    pub(crate) fn decisions(&self) -> usize {
        self.live
            .ledger
            .as_ref()
            .map_or(self.decided() as usize, Ledger::count)
    }

    pub(crate) fn membership(&self, part: Part) -> Option<Arc<Membership>> {
        self.live
            .ledger
            .as_ref()
            .map(|ledger| Arc::new(ledger.image(self.incarnation, part)))
    }

    pub(crate) fn acknowledge_exact(&mut self, epoch: u32, exact: &BTreeSet<Token>) {
        if epoch == self.incarnation
            && !exact.is_empty()
            && let Some(ledger) = &mut Arc::make_mut(&mut self.live).ledger
        {
            ledger.acknowledge(0, exact);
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
        if let Some(ledger) = &self.live.ledger {
            return ledger.refused();
        }
        self.live
            .outcomes
            .values()
            .copied()
            .filter(|decision| decision.outcome == Outcome::Refused)
            .collect()
    }

    pub(crate) fn write_evidence(&self) -> Vec<(Number, [bool; 2])> {
        self.live
            .ledger
            .as_ref()
            .filter(|ledger| ledger.form == Form::O2)
            .map_or_else(Vec::new, Ledger::write_evidence)
    }

    pub(crate) fn ack(&self) -> Number {
        self.live.ack
    }

    pub(crate) fn retained(&self) -> usize {
        self.live
            .ledger
            .as_ref()
            .map_or(self.live.outcomes.len(), Ledger::retain_count)
    }

    pub(crate) fn retains_outcome(&self, id: WriteId) -> bool {
        self.live
            .ledger
            .as_ref()
            .is_some_and(|ledger| ledger.retained(id).is_some())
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
        if self.form() == Some(Form::O2) {
            let history = Arc::make_mut(&mut self.join_history);
            if history
                .last()
                .is_none_or(|(head, _)| *head != self.live.head)
            {
                history.push((self.live.head, self.live.rows.clone()));
            }
        }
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
        if self.live.ledger.is_some() {
            return self.submit_form(submission, defect);
        }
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
            let (outcome, written) = if action.pinned.generation != self.generation {
                (Outcome::Refused, [false; 2])
            } else {
                let evaluation = evaluate(&live.rows, action);
                *self.evaluations.entry(action.id).or_default() += 1;
                evaluation.apply(&mut live.rows, action.mutation.target(), [true; 2]);
                let outcome = if evaluation.refused {
                    Outcome::Refused
                } else {
                    Outcome::Accepted
                };
                (outcome, evaluation.written(action.mutation.target()))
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
                written,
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

    // @ref LLP 3000.043#4-the-wire-a-response-says-what-it-includes — each member executes only at the next number.
    pub(crate) fn submit_run(
        &mut self,
        run: &[Submission],
        defect: Defect,
        mut observed: impl FnMut(&Self, Decision),
    ) -> RunReply {
        debug_assert_eq!(self.form(), Some(Form::O2));
        let gap = run.first().is_some_and(|s| {
            s.incarnation == self.incarnation && s.action.number > self.decided() + 1
        });
        let mut replies = vec![];
        if !gap {
            for &submission in run {
                let before = self.head();
                let reply = self.submit(submission, defect);
                if self.head() != before {
                    let Answer::Outcome(decision) = reply.answer else {
                        unreachable!("a new decision must have an outcome");
                    };
                    observed(self, decision);
                }
                replies.push(reply);
                if !matches!(reply.answer, Answer::Outcome(_) | Answer::Decided) {
                    break;
                }
            }
        }
        RunReply {
            cut: self.cut(false),
            proof: self.membership(Part::A).unwrap(),
            gap,
            replies,
        }
    }

    fn submit_form(&mut self, submission: Submission, defect: Defect) -> Reply {
        let number = submission.numbering.map_or(0, |wire| wire.number);
        let answer = self.answer_form(submission, defect);
        Reply {
            incarnation: self.incarnation,
            number,
            answer,
        }
    }

    fn answer_form(&mut self, submission: Submission, defect: Defect) -> Answer {
        let action = submission.action;
        let ledger = self.live.ledger.as_ref().unwrap();
        let form = ledger.form;
        if submission.incarnation != self.incarnation {
            return Answer::Incarnation;
        }
        if submission.digest
            != submission_digest(action, submission.numbering.and_then(|n| n.dependency))
            || submission.numbering.map_or(0, |n| n.number) != action.number
        {
            return Answer::Mismatch;
        }
        if let Some(matches) = ledger.matches(action.id, action.number, submission.digest) {
            let same_chain = form != Form::O2
                || submission.numbering.is_some_and(|wire| {
                    wire.chain == ledger.chain_at(self.incarnation, wire.number)
                });
            if (!matches || !same_chain) && defect != Defect::IgnoreSettlementDigest {
                return Answer::Mismatch;
            }
            return match ledger.retained(action.id) {
                Some(decision)
                    if decision.action.pinned.generation != self.generation
                        && defect != Defect::HideGenerationMismatch =>
                {
                    Answer::GenerationMismatch(decision)
                }
                Some(decision) => Answer::Outcome(decision),
                None => Answer::Decided,
            };
        }
        if let Err(answer) = ledger.can_decide(
            self.incarnation,
            submission.numbering,
            submission.digest,
            defect == Defect::IgnoreDependencies,
        ) {
            return answer;
        }
        if let Mutation::Upload(part, _) = action.mutation {
            Arc::make_mut(&mut self.live)
                .uploads
                .insert(action.id, part);
            if !matches!(form, Form::OPlus | Form::O2) && !self.live.ready.contains(&action.id) {
                return Answer::Gap;
            }
        } else if defect == Defect::BlockEligible
            && self
                .live
                .uploads
                .keys()
                .any(|id| !self.live.ready.contains(id))
        {
            return Answer::Gap;
        }
        self.checkpoint();
        let live = Arc::make_mut(&mut self.live);
        let (outcome, written) = if action.pinned.generation != self.generation {
            (Outcome::Refused, [false; 2])
        } else {
            *self.evaluations.entry(action.id).or_default() += 1;
            let evaluated = evaluate(&live.rows, action);
            evaluated.apply(&mut live.rows, action.mutation.target(), [true; 2]);
            let outcome = if evaluated.refused {
                Outcome::Refused
            } else {
                Outcome::Accepted
            };
            (outcome, evaluated.written(action.mutation.target()))
        };
        if outcome == Outcome::Accepted {
            *live.effects.entry(action.id).or_default() += 1;
            if let Mutation::Upload(part, _) = action.mutation
                && live.ready.contains(&action.id)
            {
                Self::ready_body(live, part, action.id);
            }
        }
        live.head += 1;
        let decision = Decision {
            action,
            digest: submission.digest,
            outcome,
            sequence: live.head,
            written,
        };
        let ledger = live.ledger.as_mut().unwrap();
        ledger.decide(decision);
        live.decided = ledger.through();
        Answer::Outcome(decision)
    }

    fn ready_body(live: &mut State, part: Part, id: WriteId) -> bool {
        if let Some(body) = live.rows[part.index()].messages.get_mut(&id)
            && *body & ASSET_PENDING != 0
        {
            *body = (*body & !ASSET_PENDING) | ASSET_READY;
            return true;
        }
        false
    }

    pub(crate) fn pending_uploads(&self) -> impl Iterator<Item = WriteId> + '_ {
        self.live
            .uploads
            .keys()
            .copied()
            .filter(|id| !self.live.ready.contains(id))
    }

    pub(crate) fn finish_upload(&mut self, id: WriteId) {
        let part = self.live.uploads[&id];
        self.checkpoint();
        let live = Arc::make_mut(&mut self.live);
        live.ready.insert(id);
        if Self::ready_body(live, part, id) {
            live.head += 1;
        }
    }

    pub(crate) fn sync(&mut self, scope: Scope, epoch: u32, ack: Number, lag: bool) -> Response {
        if epoch == self.incarnation && ack > self.live.ack && ack <= self.live.decided {
            let live = Arc::make_mut(&mut self.live);
            live.ack = ack;
            live.outcomes.retain(|&number, _| number > ack);
            if let Some(ledger) = &mut live.ledger {
                ledger.acknowledge(ack, &BTreeSet::new());
            }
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
            written: self.write_evidence(),
            membership: Part::BOTH.map(|part| {
                scope
                    .parts()
                    .contains(&part)
                    .then(|| self.membership(part))
                    .flatten()
            }),
            joins: [None; 2],
            tails: [None, None],
            segments: [None, None],
        }
    }

    pub(crate) fn announce_joins(&self, response: &mut Response, ready: [Option<JoinReady>; 2]) {
        for part in Part::BOTH {
            let index = part.index();
            if let Some(candidate) =
                ready[index].filter(|candidate| candidate.matches(response.cut))
            {
                response.joins[index] = Some(candidate);
                response.membership[index] = self.membership(part);
            }
        }
    }

    // The base rows come from the server's own retained cuts. The wire delta
    // carries only writes, so applying it to a different base can lose rows.
    pub(crate) fn carry_join_tails(
        &self,
        response: &mut Response,
        bases: [Option<JoinReady>; 2],
        mut budget: usize,
    ) {
        for part in Part::BOTH {
            let index = part.index();
            let Some(base) = bases[index] else { continue };
            let image = Image {
                cut: response.cut,
                rows: self.live.rows[index].clone(),
            };
            let old = (base.cut.incarnation == response.cut.incarnation
                && base.cut.generation == response.cut.generation)
                .then(|| {
                    if base.cut.head == self.head() {
                        return Some(&self.live.rows[index]);
                    }
                    self.join_history
                        .iter()
                        .find(|(head, _)| *head == base.cut.head)
                        .map(|(_, rows)| &rows[index])
                })
                .flatten();
            let mut segment = Segment::new(image, response.refusals.clone(), old);
            segment.membership[index] = self.membership(part);
            if old.is_some() && segment.writes.len() <= budget {
                budget -= segment.writes.len();
                response.tails[index] = Some(JoinTail {
                    base,
                    writes: segment.writes,
                });
                response.membership[index] = segment.membership[index].take();
            } else if base.cut.incarnation != response.cut.incarnation
                || base.cut.head < response.cut.head
            {
                // A large segment pins the whole target, then the replacement
                // path stages its rows in bounded steps before publishing behind.
                let mut pinned = Segment::new(segment.image, segment.refusals, None);
                pinned.membership = segment.membership;
                pinned.written.clone_from(&response.written);
                response.segments[index] = Some((base, pinned));
            }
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

    pub(crate) fn remote_message(&mut self, part: Part, id: WriteId, body: u8) {
        self.checkpoint();
        let live = Arc::make_mut(&mut self.live);
        let rows = &mut live.rows[part.index()];
        rows.count += i32::from(rows.messages.insert(id, body).is_none());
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
            (Restore::KeepDecisions, _) => {
                if let (Some(before), Some(now)) = (&previous.ledger, &self.live.ledger) {
                    before.count() == now.count()
                } else {
                    previous.decided == self.live.decided
                }
            }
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
            if matches!((&state.ledger, &self.live.ledger), (Some(a), Some(b)) if a.count() == b.count())
            {
                state.ledger.clone_from(&self.live.ledger);
            }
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
        self.join_history = Arc::default();
        if defect != Defect::RestoreWithoutIncarnation {
            self.incarnation += 1;
        }
    }
}
