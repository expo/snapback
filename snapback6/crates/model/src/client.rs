use crate::data::*;
use crate::protocol::{Form, LocalLedger, Membership, Saved, Token};
use crate::server::{JoinReady, Reply, Response, RunReply, Server, Submission};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Intent {
    pub(crate) action: Action,
    cached: Option<Evaluation>,
    receipt: Option<u32>,
    predicted: [bool; 2],
    written: Option<[bool; 2]>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct LocalKey {
    pub(crate) number: Number,
    pub(crate) tag: u8,
    pub(crate) refused: bool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Seal {
    pub(crate) cut: Option<Cut>,
    pub(crate) count: usize,
    pub(crate) hash: u64,
}

impl Seal {
    fn for_image(cut: Option<Cut>, rows: &Rows) -> Self {
        Self {
            cut,
            count: rows.row_count(),
            hash: digest(rows),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) struct Version {
    pub(crate) rows: Rows,
    pub(crate) seal: Option<Seal>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Attempt {
    pub(crate) version: VersionId,
    pub(crate) cut: Cut,
    pub(crate) cursor: usize,
    pub(crate) tail: bool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct SharedCut {
    pub(crate) cut: Cut,
    pub(crate) behind: [bool; 2],
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Join {
    pub(crate) part: Part,
    pub(crate) peer_version: Option<VersionId>,
    pub(crate) peer_cursor: usize,
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) enum JoinRule {
    #[default]
    Reserve,
    ReleaseAtReopen,
    ServerDecides,
    AttachTail,
}

impl JoinRule {
    pub(crate) fn reserves(self) -> bool {
        matches!(self, Self::Reserve | Self::ReleaseAtReopen)
    }
}

pub(crate) struct ReadView {
    pub(crate) rows: [Rows; 2],
    pub(crate) behind: [bool; 2],
    pub(crate) mixed: bool,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Disk {
    pub(crate) epoch: u32,
    pub(crate) next_number: Number,
    pub(crate) next_version: VersionId,
    pub(crate) current: [VersionId; 2],
    pub(crate) versions: BTreeMap<(Part, VersionId), Version>,
    pub(crate) attempts: [Option<Attempt>; 2],
    abandoned: [Option<VersionId>; 2],
    pub(crate) intents: BTreeMap<Number, Intent>,
    pub(crate) local: BTreeMap<WriteId, LocalKey>,
    pub(crate) refused: BTreeMap<WriteId, Decision>,
    pub(crate) overlay_stamp: u64,
    pub(crate) validation_cursor: Option<Number>,
    first_stale_head: Option<u32>,
    pub(crate) shared: Option<SharedCut>,
    pub(crate) join: Option<Join>,
    pub(crate) join_rule: JoinRule,
    caught_up: [Option<VersionId>; 2],
    catchup_goal: Option<Cut>,
    pub(crate) membership: [Option<Arc<Membership>>; 2],
    pub(crate) ledger: Option<Arc<LocalLedger>>,
    matched_frontier: Option<(u32, Number)>,
}

impl Disk {
    // The toy budget counts changed data keys. Fixed metadata and the bounded
    // intent queue have their own reserved space in an atomic batch.
    pub(crate) const SYNC_KEYS: usize = 2;

    pub(crate) fn new(server: &Server) -> Self {
        let mut disk = Self {
            epoch: server.incarnation,
            next_number: 1,
            next_version: 3,
            current: [1, 2],
            versions: BTreeMap::new(),
            attempts: [None; 2],
            abandoned: [None; 2],
            intents: BTreeMap::new(),
            local: BTreeMap::new(),
            refused: BTreeMap::new(),
            overlay_stamp: 0,
            validation_cursor: None,
            first_stale_head: None,
            shared: None,
            join: None,
            join_rule: JoinRule::Reserve,
            caught_up: [None; 2],
            catchup_goal: None,
            membership: Part::BOTH.map(|part| server.membership(part)),
            ledger: server.form().map(LocalLedger::new).map(Arc::new),
            matched_frontier: None,
        };
        for part in Part::BOTH {
            let image = server.image(part);
            disk.versions.insert(
                (part, disk.current[part.index()]),
                Version {
                    seal: Some(Seal::for_image(Some(image.cut), &image.rows)),
                    rows: image.rows,
                },
            );
        }
        disk.overlay_stamp = disk.stamp();
        disk
    }

    pub(crate) fn use_shared_cut(mut self) -> Self {
        self.shared = Some(SharedCut {
            cut: self.cut(Part::A),
            behind: [false; 2],
        });
        for part in Part::BOTH {
            self.active_mut(part).seal.as_mut().unwrap().cut = None;
        }
        self.overlay_stamp = self.stamp();
        self
    }

    pub(crate) fn active(&self, part: Part) -> &Version {
        &self.versions[&(part, self.current[part.index()])]
    }

    fn active_mut(&mut self, part: Part) -> &mut Version {
        self.versions
            .get_mut(&(part, self.current[part.index()]))
            .unwrap()
    }

    pub(crate) fn behind(&self) -> [bool; 2] {
        self.shared.map_or([false; 2], |shared| shared.behind)
    }

    pub(crate) fn attached_scope(&self) -> Option<Scope> {
        match self.behind() {
            [false, false] => Some(Scope::Both),
            [false, true] => Some(Scope::One(Part::A)),
            [true, false] => Some(Scope::One(Part::B)),
            [true, true] => None,
        }
    }

    pub(crate) fn next_repair(&self) -> Option<Part> {
        self.join
            .is_none()
            .then(|| {
                Part::BOTH.into_iter().find(|&part| {
                    let index = part.index();
                    self.behind()[index]
                        && self.attempts[index].is_none()
                        && (self.join_rule != JoinRule::ServerDecides
                            || self.join_ready(part).is_none_or(|ready| {
                                let header = self.catchup_goal.unwrap_or(self.shared.unwrap().cut);
                                (ready.cut.incarnation, ready.cut.head)
                                    < (header.incarnation, header.head)
                            }))
                })
            })
            .flatten()
    }

    pub(crate) fn join_ready(&self, part: Part) -> Option<JoinReady> {
        let index = part.index();
        let version = self.caught_up[index]?;
        (self.join_rule == JoinRule::ServerDecides
            && self.behind()[index]
            && self.attempts[index].is_none()
            && self.current[index] == version)
            .then(|| JoinReady {
                version,
                cut: self.cut(part),
            })
    }

    pub(crate) fn join_base(&self, part: Part) -> Option<JoinReady> {
        self.behind()[part.index()].then(|| JoinReady {
            version: self.current[part.index()],
            cut: self.cut(part),
        })
    }

    pub(crate) fn run(&self, limit: usize, defect: Defect) -> Vec<Submission> {
        let ledger = self.ledger.as_ref().unwrap();
        let through = self
            .matched_frontier
            .filter(|(epoch, _)| *epoch == self.epoch)
            .map_or(0, |(_, number)| number);
        ledger
            .saved
            .range((through + 1)..)
            .skip(usize::from(defect == Defect::LaterRun))
            .take(limit)
            .map(|(_, saved)| self.packet(saved.action))
            .collect()
    }

    fn match_frontier(&mut self, cut: Cut, proof: &Membership, defect: Defect) {
        if self.form() == Some(Form::O2)
            && cut.incarnation == self.epoch
            && self.accepts_membership(cut, proof, defect)
        {
            let frontier = (cut.incarnation, cut.decided);
            self.matched_frontier = Some(
                self.matched_frontier
                    .map_or(frontier, |old| old.max(frontier)),
            );
        }
    }

    pub(crate) fn hear_run(&mut self, response: &RunReply, defect: Defect) {
        self.match_frontier(response.cut, &response.proof, defect);
    }

    pub(crate) fn read(&self, defect: Defect) -> ReadView {
        ReadView {
            rows: self.visible(defect),
            behind: if defect == Defect::HideBehind {
                [false; 2]
            } else {
                self.behind()
            },
            mixed: self.form() == Some(Form::S) && {
                let [a, b] = Part::BOTH.map(|part| self.cut(part));
                (a.incarnation, a.head) != (b.incarnation, b.head)
            },
        }
    }

    pub(crate) fn cut(&self, part: Part) -> Cut {
        if let Some(shared) = self.shared
            && !shared.behind[part.index()]
        {
            return shared.cut;
        }
        self.active(part).seal.unwrap().cut.unwrap()
    }

    pub(crate) fn confirmed(&self) -> [Rows; 2] {
        Part::BOTH.map(|part| self.active(part).rows.clone())
    }

    pub(crate) fn stamp(&self) -> u64 {
        digest(&(
            self.current,
            self.shared,
            Part::BOTH.map(|part| self.active(part).seal),
            &self.intents,
            &self.refused,
            self.validation_cursor,
            &self.membership,
        ))
    }

    pub(crate) fn has_epoch(&self) -> bool {
        Part::BOTH
            .iter()
            .all(|&part| self.cut(part).incarnation == self.epoch)
    }

    pub(crate) fn ack(&self, defect: Defect) -> Number {
        if self.form() == Some(Form::O2) {
            let through = self
                .matched_frontier
                .filter(|(epoch, _)| *epoch == self.epoch)
                .map_or(0, |(_, number)| number);
            return self
                .intents
                .first_key_value()
                .map_or(through, |(&first, _)| through.min(first - 1));
        }
        if let Some(shared) = self.shared
            && defect != Defect::MinAck
        {
            return if shared.cut.incarnation == self.epoch {
                shared.cut.decided
            } else {
                0
            };
        }
        if !self.has_epoch() {
            return 0;
        }
        self.cut(Part::A).decided.min(self.cut(Part::B).decided)
    }

    pub(crate) fn form(&self) -> Option<Form> {
        self.ledger.as_ref().map(|ledger| ledger.form)
    }

    pub(crate) fn packet(&self, mut action: Action) -> Submission {
        let (numbering, digest) = self
            .ledger
            .as_ref()
            .map_or((None, digest(&action)), |ledger| {
                let saved = ledger.saved[&action.number];
                let numbering = saved.numbering.map(|mut wire| {
                    wire.chain = ledger.chain_at(self.epoch, action.number).unwrap();
                    wire
                });
                (numbering, saved.digest)
            });
        if self.form() == Some(Form::S) {
            action.number = 0;
        }
        Submission {
            incarnation: self.epoch,
            action,
            digest,
            numbering,
        }
    }

    pub(crate) fn exact_acks(&self, defect: Defect) -> BTreeSet<Token> {
        let Some(ledger) = &self.ledger else {
            return BTreeSet::new();
        };
        let mut tokens = BTreeSet::new();
        for &saved in ledger.saved.values() {
            let covered = match ledger.form {
                Form::S => Part::BOTH.into_iter().all(|part| {
                    !saved.action.mutation.writes()[part.index()]
                        || self.cut(part).incarnation == self.epoch
                            && self.covers(part, saved, defect)
                }),
                Form::O2 => {
                    saved.action.number > self.ack(defect)
                        && self.matched_frontier.is_some_and(|(epoch, through)| {
                            epoch == self.epoch && saved.action.number <= through
                        })
                        && !self.intents.contains_key(&saved.action.number)
                }
                Form::H => {
                    saved.action.number > self.ack(defect)
                        && Part::BOTH.into_iter().any(|part| {
                            !self.behind()[part.index()]
                                && self.cut(part).incarnation == self.epoch
                                && self.covers(part, saved, defect)
                        })
                }
                _ => false,
            };
            if covered {
                tokens.insert(Token {
                    id: saved.action.id,
                    digest: saved.digest,
                });
            }
        }
        tokens
    }

    pub(crate) fn same_submission(&self, decision: Decision, defect: Defect) -> bool {
        let Some(ledger) = &self.ledger else {
            return true;
        };
        self.local
            .get(&decision.action.id)
            .and_then(|key| ledger.saved.get(&key.number))
            .is_some_and(|saved| {
                saved.digest == decision.digest || defect == Defect::IgnoreSettlementDigest
            })
    }

    pub(crate) fn covers(&self, part: Part, saved: Saved, defect: Defect) -> bool {
        self.membership[part.index()]
            .as_ref()
            .is_some_and(|membership| {
                membership.covers(
                    saved,
                    self.cut(part).decided,
                    defect == Defect::IgnoreSettlementDigest,
                )
            })
    }

    fn included(&self, part: Part, intent: &Intent, defect: Defect) -> bool {
        if let Some(ledger) = &self.ledger {
            return self.covers(part, ledger.saved[&intent.action.number], defect);
        }
        let cut = self.cut(part);
        if defect == Defect::Watermark {
            intent
                .receipt
                .is_some_and(|sequence| cut.watermark >= sequence)
        } else {
            intent.action.number <= cut.decided
        }
    }

    fn overlay_parts(&self, intent: &Intent, defect: Defect) -> [bool; 2] {
        Part::BOTH.map(|part| {
            intent.action.mutation.writes()[part.index()] && !self.included(part, intent, defect)
        })
    }

    pub(crate) fn visible(&self, defect: Defect) -> [Rows; 2] {
        let mut view = self.confirmed();
        for (&number, intent) in &self.intents {
            if self.validation_cursor.is_some_and(|cursor| number > cursor) {
                break;
            }
            if !self.refused.contains_key(&intent.action.id)
                && let Some(evaluation) = intent.cached
            {
                evaluation.apply(
                    &mut view,
                    intent.action.mutation.target(),
                    self.overlay_parts(intent, defect),
                );
            }
        }
        view
    }

    fn validation_basis(&self) -> ([Rows; 2], [Cut; 2], [Option<Arc<Membership>>; 2]) {
        (
            self.confirmed(),
            Part::BOTH.map(|part| self.cut(part)),
            self.membership.clone(),
        )
    }

    pub(crate) fn next_validation(&self) -> Option<Number> {
        let cursor = self.validation_cursor?;
        self.intents
            .range((Excluded(cursor), Unbounded))
            .next()
            .map(|(&number, _)| number)
    }

    // @ref LLP 3000.043#6-predictions — at most one intent moves from hidden to validated in a batch.
    pub(crate) fn revalidate_turn(&mut self, defect: Defect, installing: bool) {
        let Some(number) = self.next_validation() else {
            self.validation_cursor = None;
            self.overlay_stamp = self.stamp();
            return;
        };
        let intent = self.intents[&number];
        let skip = (installing && defect == Defect::SkipRevalidation)
            || (!installing && defect == Defect::ThirdStale && number == 3);
        if !skip
            && !self.refused.contains_key(&intent.action.id)
            && self.overlay_parts(&intent, defect).contains(&true)
        {
            let view = self.visible(defect);
            if intent
                .cached
                .is_none_or(|evaluation| !evaluation.read.matches(&view))
            {
                let cached = Self::evaluate_prediction(&view, intent.action, defect);
                let current = self.intents.get_mut(&number).unwrap();
                current.cached = Some(cached);
                current.predicted = union(
                    current.predicted,
                    cached.written(intent.action.mutation.target()),
                );
            }
        }
        self.validation_cursor = self
            .intents
            .range((Excluded(number), Unbounded))
            .next()
            .map(|_| number);
        self.overlay_stamp = self.stamp();
    }

    fn evaluate_prediction(view: &[Rows; 2], action: Action, defect: Defect) -> Evaluation {
        let mut result = evaluate(view, action);
        match (defect, action.mutation, &mut result.delta) {
            (Defect::DoubleIncrement, Mutation::Increment(_), Some(Delta::Counter(value))) => {
                *value += 1;
            }
            (
                Defect::RowWithoutCount,
                Mutation::Send(_, _),
                Some(Delta::Message { count_delta, .. }),
            ) => {
                *count_delta = 0;
            }
            (
                Defect::FourthMessage,
                Mutation::Send(part, _),
                Some(Delta::Message { count_delta, .. }),
            ) if view[part.index()].messages.len() == 3 => {
                *count_delta = 0;
            }
            _ => {}
        }
        result
    }

    pub(crate) fn admit(&mut self, action: Action, defect: Defect) {
        self.next_number += 1;
        if let Some(ledger) = &mut self.ledger {
            Arc::make_mut(ledger).admit(self.epoch, action);
        }
        let cached = self
            .validation_cursor
            .is_none()
            .then(|| Self::evaluate_prediction(&self.visible(defect), action, defect));
        // @ref LLP 3000.043#5-a-user-action — these keys become visible together at the strict commit.
        if defect != Defect::LocalWithoutIntent {
            self.intents.insert(
                action.number,
                Intent {
                    action,
                    cached,
                    receipt: None,
                    predicted: cached.map_or_else(
                        || action.mutation.writes(),
                        |evaluation| evaluation.written(action.mutation.target()),
                    ),
                    written: None,
                },
            );
        }
        self.local.insert(
            action.id,
            LocalKey {
                number: action.number,
                tag: action.pinned.body_tag,
                refused: false,
            },
        );
        self.overlay_stamp = self.stamp();
    }

    fn detach(&mut self, part: Part) {
        if let Some(shared) = self.shared
            && !shared.behind[part.index()]
        {
            self.caught_up[part.index()] = None;
            self.active_mut(part).seal.as_mut().unwrap().cut = Some(shared.cut);
            self.shared.as_mut().unwrap().behind[part.index()] = true;
        }
    }

    fn observe_epoch(&mut self, incarnation: u32) {
        if incarnation > self.epoch {
            self.epoch = incarnation;
            self.attempts = [None; 2];
            self.join = None;
            self.caught_up = [None; 2];
            self.catchup_goal = None;
            for part in Part::BOTH {
                self.detach(part);
            }
        }
    }

    pub(crate) fn learn_writes(&mut self, evidence: &[(Number, [bool; 2])]) {
        if self.form() == Some(Form::O2) {
            for &(number, written) in evidence {
                if let Some(intent) = self.intents.get_mut(&number) {
                    intent.written = Some(written);
                }
            }
            self.overlay_stamp = self.stamp();
        }
    }

    fn settle(&mut self, refusals: &[Decision], mut invalidates: bool, defect: Defect) {
        for decision in refusals {
            if !self.same_submission(*decision, defect) {
                continue;
            }
            let id = decision.action.id;
            if let Some(key) = self.local.get_mut(&id)
                && !key.refused
            {
                key.refused = true;
                invalidates = true;
            }
            self.refused.insert(id, *decision);
        }
        if self.has_epoch() {
            let cuts = Part::BOTH.map(|part| self.cut(part));
            let retired: Vec<_> = self
                .intents
                .iter()
                .filter_map(|(&number, intent)| {
                    let needed = match self.form() {
                        Some(Form::O2) => {
                            let written = intent.written?;
                            if defect == Defect::RetirePredictedOnly {
                                intent.predicted
                            } else {
                                union(intent.predicted, written)
                            }
                        }
                        Some(Form::S) => intent.action.mutation.writes(),
                        _ => [true; 2],
                    };
                    let mut covered = Part::BOTH
                        .into_iter()
                        .filter(|part| needed[part.index()])
                        .map(|part| self.included(part, intent, defect));
                    let retire = if defect == Defect::RetireAny {
                        covered.any(|included| included)
                    } else {
                        covered.all(|included| included)
                    };
                    retire.then_some(number)
                })
                .collect();
            for number in retired {
                self.intents.remove(&number);
            }
            if self.shared.is_some() && self.ledger.is_none() {
                self.refused.retain(|_, decision| {
                    cuts.iter().any(|cut| cut.decided < decision.action.number)
                });
            }
        }
        if invalidates {
            self.validation_cursor = Some(0);
            self.revalidate_turn(defect, true);
        } else {
            if self.next_validation().is_none() {
                self.validation_cursor = None;
            }
            self.overlay_stamp = self.stamp();
        }
    }

    fn accepts_membership(&self, cut: Cut, membership: &Membership, defect: Defect) -> bool {
        self.ledger.as_ref().is_some_and(|ledger| {
            ledger.accepts(
                membership,
                cut.incarnation,
                cut.decided,
                defect == Defect::IgnoreSettlementDigest,
            )
        })
    }

    pub(crate) fn accepts_response(&self, response: &Response, defect: Defect) -> bool {
        response.cut.incarnation >= self.epoch
            && response.cut.generation == Server::GENERATION
            && response
                .membership
                .iter()
                .flatten()
                .all(|proof| self.accepts_membership(response.cut, proof, defect))
    }

    pub(crate) fn install(&mut self, response: &Response, defect: Defect) -> [bool; 2] {
        if !self.accepts_response(response, defect) {
            return [false; 2];
        }
        let before = self.validation_basis();
        self.observe_epoch(response.cut.incarnation);
        self.learn_writes(&response.written);
        if let Some(proof) = response.membership.iter().flatten().next() {
            self.match_frontier(response.cut, proof, defect);
        }
        if self.shared.is_some() {
            let installed = self.install_shared(response, defect);
            self.install_membership(installed, &response.membership, defect);
            self.settle(
                &response.refusals,
                before != self.validation_basis(),
                defect,
            );
            return installed;
        }
        let mut installed = [false; 2];
        for &part in response.scope.parts() {
            let old = self.cut(part);
            let cut = response.cut;
            if self.attempts[part.index()].is_some()
                || cut.incarnation != old.incarnation
                || cut.decided < old.decided
            {
                continue;
            }
            if cut.head < old.head {
                if defect != Defect::SecondStale {
                    continue;
                }
                if self.first_stale_head.is_none_or(|first| cut.head <= first) {
                    self.first_stale_head = Some(cut.head);
                    continue;
                }
            }
            let rows = response.images[part.index()].as_ref().unwrap();
            let installed_cut = Cut {
                watermark: old.watermark.max(cut.watermark),
                decided: if defect == Defect::MissingDecided {
                    old.decided
                } else {
                    cut.decided
                },
                ..cut
            };
            self.write_image(part, rows, Seal::for_image(Some(installed_cut), rows));
            installed[part.index()] = true;
        }
        self.install_membership(installed, &response.membership, defect);
        self.settle(
            &response.refusals,
            before != self.validation_basis(),
            defect,
        );
        installed
    }

    fn install_membership(
        &mut self,
        installed: [bool; 2],
        membership: &[Option<Arc<Membership>>; 2],
        defect: Defect,
    ) {
        if defect != Defect::LateMembership {
            for part in Part::BOTH {
                let index = part.index();
                if installed[index] {
                    self.membership[index].clone_from(&membership[index]);
                }
            }
        }
    }

    pub(crate) fn install_late_membership(&mut self, response: &Response) {
        let installed = Part::BOTH.map(|part| {
            let cut = self.cut(part);
            response.membership[part.index()].is_some()
                && (cut.incarnation, cut.head) == (response.cut.incarnation, response.cut.head)
        });
        self.install_membership(installed, &response.membership, Defect::None);
        self.settle(&response.refusals, true, Defect::None);
    }

    pub(crate) fn install_reply(&mut self, reply: Reply, decision: Decision, defect: Defect) {
        if reply.incarnation != self.epoch || !self.same_submission(decision, defect) {
            return;
        }
        self.learn_writes(&[(decision.action.number, decision.written)]);
        let mut invalidates = false;
        if defect == Defect::Watermark
            && let Some(intent) = self.intents.get_mut(&reply.number)
            && intent.action.id == decision.action.id
        {
            invalidates = intent.receipt != Some(decision.sequence);
            intent.receipt = Some(decision.sequence);
        }
        let refusals = if decision.outcome == Outcome::Refused {
            std::slice::from_ref(&decision)
        } else {
            &[]
        };
        self.settle(refusals, invalidates, defect);
    }

    pub(crate) fn allocate(&mut self, part: Part, cut: Cut, defect: Defect) -> VersionId {
        self.observe_epoch(cut.incarnation);
        self.detach(part);
        let version = match (defect, self.abandoned[part.index()]) {
            (Defect::ReuseVersion, Some(id)) => id,
            _ => self.new_version(part),
        };
        self.versions.entry((part, version)).or_default();
        self.attempts[part.index()] = Some(Attempt {
            version,
            cut,
            cursor: 0,
            tail: false,
        });
        self.overlay_stamp = self.stamp();
        version
    }

    fn new_version(&mut self, part: Part) -> VersionId {
        let version = self.next_version;
        self.next_version += 1;
        self.versions.insert((part, version), Version::default());
        version
    }

    pub(crate) fn abandon(&mut self, part: Part, defect: Defect) {
        let attempt = self.attempts[part.index()].take().unwrap();
        if self.join.is_some_and(|join| join.part == part) {
            self.join = None;
        }
        if defect == Defect::ReuseVersion {
            self.abandoned[part.index()] = Some(attempt.version);
        }
    }

    pub(crate) fn stage(&mut self, part: Part, step: &Segment) {
        let attempt = self.attempts[part.index()].as_mut().unwrap();
        let version = self.versions.get_mut(&(part, attempt.version)).unwrap();
        step.writes[attempt.cursor].apply(&mut version.rows);
        attempt.cursor += 1;
    }

    pub(crate) fn start_tail(&mut self, part: Part, cut: Cut) {
        let attempt = self.attempts[part.index()].as_mut().unwrap();
        attempt.cut = cut;
        attempt.tail = true;
        attempt.cursor = 0;
    }

    pub(crate) fn reserve_join(&mut self, part: Part, segment: &Segment) -> Vec<RowWrite> {
        assert!(self.join.is_none());
        let peer = part.other();
        let staged = segment.companion.as_ref().filter(|rows| {
            !self.behind()[peer.index()]
                && self.active(peer).rows.changed_keys(rows) > Self::SYNC_KEYS
        });
        let (peer_version, writes) = staged.map_or((None, vec![]), |rows| {
            let image = Image {
                cut: segment.image.cut,
                rows: rows.clone(),
            };
            (
                Some(self.new_version(peer)),
                Segment::new(image, vec![], None).writes,
            )
        });
        self.join = Some(Join {
            part,
            peer_version,
            peer_cursor: 0,
        });
        writes
    }

    pub(crate) fn stage_peer(&mut self, writes: &[RowWrite]) {
        let join = self.join.as_mut().unwrap();
        let version = self
            .versions
            .get_mut(&(join.part.other(), join.peer_version.unwrap()))
            .unwrap();
        writes[join.peer_cursor].apply(&mut version.rows);
        join.peer_cursor += 1;
    }

    pub(crate) fn publish(
        &mut self,
        part: Part,
        completed_version: VersionId,
        segment: &Segment,
        peer_writes: usize,
        defect: Defect,
    ) -> Option<VersionId> {
        let attempt = self.attempts[part.index()]?;
        let old = self.cut(part);
        let cut = segment.image.cut;
        let version = self.versions.get(&(part, attempt.version))?;
        let expected = Seal::for_image(Some(cut), &segment.image.rows);
        let older_prefix = cut.decided < old.decided;
        let stale_cut = cut.decided == old.decided && cut.head < old.head;
        // @ref LLP 3000.043#7-installing-what-the-server-sends — detached rows do not become current until the strict seal and pointer flip.
        if cut.incarnation != self.epoch
            || cut.generation != Server::GENERATION
            || (attempt.version != completed_version && defect != Defect::IgnoreCompletionVersion)
            || attempt.cut != cut
            || segment.membership[part.index()]
                .as_ref()
                .is_some_and(|proof| !self.accepts_membership(cut, proof, defect))
            || attempt.cursor != segment.writes.len()
            || version.rows.row_count() != expected.count
            || digest(&version.rows) != expected.hash
            || (old.incarnation == cut.incarnation
                && (stale_cut || (older_prefix && defect != Defect::LowerDecided)))
        {
            return None;
        }
        let before = self.validation_basis();
        let mut seal = expected;
        let keeps_behind = !self.join_rule.reserves() && self.shared.is_some();
        if keeps_behind && !self.behind()[part.index()] {
            return None;
        }
        if self.shared.is_some() && !keeps_behind {
            if !self.join_shared(part, segment, peer_writes) {
                return None;
            }
            seal.cut = None;
        }
        self.versions
            .get_mut(&(part, attempt.version))
            .unwrap()
            .seal = Some(seal);
        self.current[part.index()] = attempt.version;
        self.attempts[part.index()] = None;
        if keeps_behind {
            self.caught_up[part.index()] = Some(attempt.version);
        }
        let installed = Part::BOTH.map(|p| {
            p == part
                || !keeps_behind && self.shared.is_some_and(|shared| !shared.behind[p.index()])
        });
        self.install_membership(installed, &segment.membership, defect);
        self.learn_writes(&segment.written);
        self.settle(&segment.refusals, before != self.validation_basis(), defect);
        Some(attempt.version)
    }

    pub(crate) fn reclaimable(&self) -> Option<(Part, VersionId)> {
        self.versions.keys().copied().find(|&(part, id)| {
            self.current[part.index()] != id
                && self.attempts[part.index()].is_none_or(|a| a.version != id)
                && self
                    .join
                    .is_none_or(|join| join.part.other() != part || join.peer_version != Some(id))
        })
    }

    pub(crate) fn reclaim(&mut self, key: (Part, VersionId)) {
        let version = self.versions.get_mut(&key).unwrap();
        if version.rows.messages.pop_first().is_none() {
            self.versions.remove(&key);
        }
    }

    fn write_image(&mut self, part: Part, rows: &Rows, seal: Seal) {
        let version = self.active_mut(part);
        version.rows.clone_from(rows);
        version.seal = Some(seal);
    }

    fn fresh_shared(&self, response: &Response) -> Option<SharedCut> {
        let shared = self.shared?;
        let cut = response.cut;
        let attached = self.attached_scope().is_some();
        let epoch_compatible = if cut.incarnation == shared.cut.incarnation {
            cut.head >= shared.cut.head && cut.decided >= shared.cut.decided
        } else {
            !attached && !self.join_rule.reserves() && cut.incarnation > shared.cut.incarnation
        };
        (cut.incarnation == self.epoch
            && cut.generation == Server::GENERATION
            && epoch_compatible
            && (attached || !self.join_rule.reserves())
            && Part::BOTH
                .into_iter()
                .all(|p| shared.behind[p.index()] || response.images[p.index()].is_some()))
        .then_some(shared)
    }

    pub(crate) fn stage_oversized(&self, response: &Response, budget: usize) -> [bool; 2] {
        let Some(shared) = self.fresh_shared(response) else {
            return [false; 2];
        };
        let changes: usize = Part::BOTH
            .into_iter()
            .filter(|part| !shared.behind[part.index()])
            .map(|part| {
                self.active(part)
                    .rows
                    .changed_keys(response.images[part.index()].as_ref().unwrap())
            })
            .sum();
        Part::BOTH.map(|part| changes > budget && !shared.behind[part.index()])
    }

    fn install_shared(&mut self, response: &Response, defect: Defect) -> [bool; 2] {
        let Some(mut shared) = self.fresh_shared(response) else {
            return [false; 2];
        };
        let joins = Part::BOTH.map(|part| {
            response.joins[part.index()].filter(|&candidate| {
                self.join_ready(part) == Some(candidate) && candidate.matches(response.cut)
            })
        });
        let tails = Part::BOTH.map(|part| {
            response.tails[part.index()].as_ref().filter(|tail| {
                self.join_base(part)
                    .is_some_and(|local| local == tail.base || defect == Defect::ApplyWrongJoinBase)
            })
        });
        if shared.behind == [true; 2] && joins == [None; 2] && tails.iter().all(Option::is_none) {
            if self.catchup_goal.is_none_or(|old| {
                (old.incarnation, old.head) <= (response.cut.incarnation, response.cut.head)
            }) {
                self.catchup_goal = Some(response.cut);
            }
            return [false; 2];
        }
        self.catchup_goal = None;
        let previous_watermark = if shared.cut.incarnation == response.cut.incarnation {
            shared.cut.watermark
        } else {
            0
        };
        shared.cut = Cut {
            watermark: previous_watermark.max(response.cut.watermark),
            decided: if defect == Defect::MissingDecided {
                shared.cut.decided
            } else {
                response.cut.decided
            },
            ..response.cut
        };
        for part in Part::BOTH {
            if !shared.behind[part.index()] {
                let rows = response.images[part.index()].as_ref().unwrap();
                self.write_image(part, rows, Seal::for_image(None, rows));
            } else if let Some(tail) = tails[part.index()] {
                let active = self.active_mut(part);
                for &write in &tail.writes {
                    write.apply(&mut active.rows);
                }
                active.seal = Some(Seal::for_image(None, &active.rows));
                self.caught_up[part.index()] = None;
                shared.behind[part.index()] = false;
                shared.cut.watermark = shared.cut.watermark.max(tail.base.cut.watermark);
            } else if let Some(candidate) = joins[part.index()] {
                // The caught-up image is already sealed at this exact cut.
                // Attachment changes only its cut ownership and the common header.
                self.active_mut(part).seal.as_mut().unwrap().cut = None;
                self.caught_up[part.index()] = None;
                shared.behind[part.index()] = false;
                shared.cut.watermark = shared.cut.watermark.max(candidate.cut.watermark);
            }
        }
        self.shared = Some(shared);
        shared.behind.map(|behind| !behind)
    }

    fn join_shared(&mut self, part: Part, segment: &Segment, peer_writes: usize) -> bool {
        let Some(join) = self.join.filter(|join| join.part == part) else {
            return false;
        };
        let mut shared = self.shared.unwrap();
        let mut cut = segment.image.cut;
        if cut.incarnation == shared.cut.incarnation {
            if cut.head < shared.cut.head || cut.decided < shared.cut.decided {
                return false;
            }
            cut.watermark = cut.watermark.max(shared.cut.watermark);
        }
        let peer = part.other();
        if !shared.behind[peer.index()] {
            let rows = segment.companion.as_ref().unwrap();
            let seal = Seal::for_image(None, rows);
            if let Some(version) = join.peer_version {
                let staged = self.versions.get_mut(&(peer, version)).unwrap();
                if join.peer_cursor != peer_writes || &staged.rows != rows {
                    return false;
                }
                staged.seal = Some(seal);
                self.current[peer.index()] = version;
            } else {
                if self.active(peer).rows.changed_keys(rows) > Self::SYNC_KEYS {
                    return false;
                }
                self.write_image(peer, rows, seal);
            }
        }
        shared.cut = cut;
        shared.behind[part.index()] = false;
        self.shared = Some(shared);
        self.join = None;
        true
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum RowWrite {
    Counter(i32),
    Message(WriteId, Option<u8>),
    Count(i32),
}

impl RowWrite {
    pub(crate) fn apply(self, rows: &mut Rows) {
        match self {
            Self::Counter(value) => rows.counter = value,
            Self::Message(id, Some(body)) => {
                rows.messages.insert(id, body);
            }
            Self::Message(id, None) => {
                rows.messages.remove(&id);
            }
            Self::Count(value) => rows.count = value,
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Segment {
    pub(crate) image: Image,
    pub(crate) refusals: Vec<Decision>,
    pub(crate) writes: Vec<RowWrite>,
    pub(crate) companion: Option<Rows>,
    pub(crate) membership: [Option<Arc<Membership>>; 2],
    pub(crate) written: Vec<(Number, [bool; 2])>,
}

impl Segment {
    pub(crate) fn new(image: Image, refusals: Vec<Decision>, before: Option<&Rows>) -> Self {
        let mut writes = vec![];
        if before.is_none_or(|old| old.counter != image.rows.counter) {
            writes.push(RowWrite::Counter(image.rows.counter));
        }
        if let Some(old) = before {
            for &id in old.messages.keys() {
                if !image.rows.messages.contains_key(&id) {
                    writes.push(RowWrite::Message(id, None));
                }
            }
        }
        for (&id, &body) in &image.rows.messages {
            if before.and_then(|old| old.messages.get(&id)) != Some(&body) {
                writes.push(RowWrite::Message(id, Some(body)));
            }
        }
        if before.is_none_or(|old| old.count != image.rows.count) {
            writes.push(RowWrite::Count(image.rows.count));
        }
        Self {
            image,
            refusals,
            writes,
            companion: None,
            membership: [None, None],
            written: vec![],
        }
    }
}

fn union(a: [bool; 2], b: [bool; 2]) -> [bool; 2] {
    [a[0] || b[0], a[1] || b[1]]
}
