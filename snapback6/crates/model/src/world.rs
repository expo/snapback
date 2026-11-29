use crate::client::{Disk, JoinRule, RowWrite, Segment};
use crate::data::*;
use crate::oracle::{History, Observation, ReadAt};
use crate::protocol::{Form, Token};
use crate::search::Model;
use crate::server::{Answer, JoinReady, Reply, Response, Restore, RunReply, Server, Submission};
use crate::store::{Commit, Durability, Recovery, Store};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display};
use std::sync::Arc;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Pin {
    pub(crate) version: VersionId,
    pub(crate) base: Segment,
    pub(crate) tail: Option<Segment>,
    base_read: ReadAt,
    tail_read: Option<ReadAt>,
    pub(crate) peer_writes: Vec<RowWrite>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Captured {
    pub(crate) response: Response,
    pub(crate) read: ReadAt,
    pub(crate) run_reply: Option<RunReply>,
    pub(crate) request_bases: [Option<JoinReady>; 2],
    pub(crate) peer_reads: [Option<ReadAt>; 2],
    pub(crate) budget: usize,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Request {
    pub(crate) run: Vec<Submission>,
    scope: Scope,
    lag: bool,
    epoch: u32,
    ack: Number,
    exact: BTreeSet<Token>,
    ready: [Option<JoinReady>; 2],
    bases: [Option<JoinReady>; 2],
    peer_rows: [Option<Rows>; 2],
    peer_reads: [Option<ReadAt>; 2],
    budget: usize,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Completion {
    part: Part,
    pin: Arc<Pin>,
    tail: bool,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct World {
    pub(crate) defect: Defect,
    pub(crate) restore: Restore,
    pub(crate) strict_evaluations: bool,
    pub(crate) server: Server,
    pub(crate) store: Store<Disk>,
    pub(crate) observed: Store<Observation>,
    pub(crate) history: History,
    pub(crate) open: bool,
    pub(crate) awaiting_certification: bool,
    pub(crate) pins: [Option<Arc<Pin>>; 2],
    pub(crate) submissions: Vec<Submission>,
    pub(crate) replies: Vec<Reply>,
    pub(crate) runs: Vec<Request>,
    pub(crate) run_replies: Vec<Arc<Captured>>,
    pub(crate) responses: Vec<Arc<Captured>>,
    pub(crate) held_sync: Option<Arc<Captured>>,
    pending_limit: usize,
    next_action: WriteId,
    unresolved_action: Option<Action>,
    pub(crate) app_accepted: BTreeSet<WriteId>,
    pub(crate) app_not_saved: Option<(WriteId, Commit)>,
    pub(crate) app_refused: BTreeSet<WriteId>,
    pub(crate) app_generation_mismatches: BTreeMap<WriteId, Decision>,
    deployments: bool,
    delay_completions: bool,
    completion: Option<Completion>,
    pub(crate) completed_publication: Option<VersionId>,
    expire_streams: bool,
    pub(crate) expired_pins: BTreeSet<VersionId>,
    pub(crate) allocated_through: VersionId,
    pub(crate) duplicate_version: Option<VersionId>,
    unexposed_versions: Vec<(Part, VersionId)>,
    deferred_membership: Option<Arc<Captured>>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Event {
    Act(Mutation, Commit),
    Offer(Submission),
    OfferRun(usize),
    DeliverRun(usize),
    LoseRun(usize),
    DuplicateRun(usize),
    DeliverRunReply(usize, Commit),
    LoseRunReply(usize),
    DeliverSubmission(usize, Number),
    DecideWithoutReply(usize, Number),
    LoseSubmission(usize, Number),
    DeliverReply(usize, Reply, Commit),
    LoseReply(usize, Number),
    SendSync(Scope, bool),
    DeliverSync(usize, Scope, Cut, Commit),
    DeliverHeld(Scope, Cut, Commit),
    LoseSync(usize, Scope, Cut),
    Revalidate(Number, Commit),
    Other(Part),
    Start(Part, Commit),
    StartPinned(usize, Part, Cut, Commit),
    Step(Part, VersionId, usize, Commit),
    StagePeer(Part, VersionId, usize, Commit),
    Tail(Part, Commit),
    Publish(Part, VersionId, Cut, Commit),
    Abandon(Part, VersionId, Commit),
    Reclaim(Part, VersionId, Commit),
    Kill,
    PowerCut { keep: usize, drop: usize },
    Restore,
    RestoreOlder(usize),
    Reopen,
    CertifyOpen(Certify),
    Deploy,
    QueueCompletion(Part, VersionId),
    DeliverCompletion(Part, VersionId),
    ExpirePin(Part, VersionId),
    FinishUpload(WriteId),
    FinishMembership,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Certify {
    Maintenance,
    StrictCommit,
}

impl Event {
    pub(crate) fn outcome(self) -> Commit {
        match self {
            Self::Act(_, result)
            | Self::DeliverReply(_, _, result)
            | Self::DeliverRunReply(_, result)
            | Self::DeliverSync(_, _, _, result)
            | Self::DeliverHeld(_, _, result)
            | Self::Start(_, result)
            | Self::StartPinned(_, _, _, result)
            | Self::Step(_, _, _, result)
            | Self::StagePeer(_, _, _, result)
            | Self::Tail(_, result)
            | Self::Publish(_, _, _, result)
            | Self::Abandon(_, _, result)
            | Self::Reclaim(_, _, result)
            | Self::Revalidate(_, result) => result,
            _ => Commit::Known,
        }
    }
}

impl World {
    pub(crate) const PENDING: usize = 3;
    const IN_FLIGHT: usize = 3;
    const MESSAGE_LIMIT: usize = 4;
    pub(crate) const JOIN_STEPS: usize =
        (2 * Self::MESSAGE_LIMIT + 2) + (Self::MESSAGE_LIMIT + 2) + 1;

    pub(crate) fn new(defect: Defect, restore: Restore) -> Self {
        let mut world = Self::new_partitioned(defect, restore);
        world.store = Store::new(world.disk().clone().use_shared_cut());
        world
    }

    pub(crate) fn new_partitioned(defect: Defect, restore: Restore) -> Self {
        Self::new_with_server(defect, restore, Server::new())
    }

    pub(crate) fn new_form(form: Form, defect: Defect) -> Self {
        let mut world = Self::new_with_server(
            defect,
            Restore::KeepDecisions,
            Server::new().with_form(form),
        );
        if form.shared() {
            world.store = Store::new(world.disk().clone().use_shared_cut());
        }
        if form == Form::O2 && defect != Defect::RestoreReservation {
            world = world.with_join_rule(JoinRule::AttachTail);
        }
        world
    }

    fn new_with_server(defect: Defect, restore: Restore, server: Server) -> Self {
        let store = Store::new(Disk::new(&server));
        let history = History::new(&server);
        Self {
            defect,
            restore,
            strict_evaluations: false,
            server,
            store,
            observed: Store::new(Observation::default()),
            history,
            open: true,
            awaiting_certification: false,
            pins: [None, None],
            submissions: vec![],
            replies: vec![],
            runs: vec![],
            run_replies: vec![],
            responses: vec![],
            held_sync: None,
            pending_limit: Self::PENDING,
            next_action: 1,
            unresolved_action: None,
            app_accepted: BTreeSet::new(),
            app_not_saved: None,
            app_refused: BTreeSet::new(),
            app_generation_mismatches: BTreeMap::new(),
            deployments: false,
            delay_completions: false,
            completion: None,
            completed_publication: None,
            expire_streams: false,
            expired_pins: BTreeSet::new(),
            allocated_through: 2,
            duplicate_version: None,
            unexposed_versions: vec![],
            deferred_membership: None,
        }
    }

    pub(crate) fn disk(&self) -> &Disk {
        self.store.current()
    }

    pub(crate) fn has_deferred_membership(&self) -> bool {
        self.deferred_membership.is_some()
    }

    pub(crate) fn queued_payload_keys(&self) -> usize {
        self.responses
            .last()
            .unwrap()
            .response
            .images
            .iter()
            .flatten()
            .map(Rows::row_count)
            .sum()
    }

    pub(crate) fn held_head(&self) -> Option<u32> {
        self.held_sync
            .as_ref()
            .map(|captured| captured.response.cut.head)
    }

    pub(crate) fn with_pending_limit(mut self, limit: usize) -> Self {
        self.pending_limit = limit;
        self
    }

    pub(crate) fn with_join_rule(mut self, rule: JoinRule) -> Self {
        let mut disk = self.disk().clone();
        assert!(disk.shared.is_some() && disk.join.is_none());
        disk.join_rule = rule;
        self.store = Store::new(disk);
        self
    }

    pub(crate) fn with_strict_evaluations(mut self) -> Self {
        self.strict_evaluations = true;
        self
    }

    pub(crate) fn with_recovery(mut self, recovery: Recovery) -> Self {
        self.store = self.store.with_recovery(recovery);
        self.observed = self.observed.with_recovery(recovery);
        self
    }

    pub(crate) fn with_deployment(mut self) -> Self {
        self.deployments = true;
        self
    }

    pub(crate) fn with_delayed_completion(mut self) -> Self {
        self.delay_completions = true;
        self
    }

    pub(crate) fn with_expiring_pins(mut self) -> Self {
        self.expire_streams = true;
        self
    }

    pub(crate) fn with_checkpoints(mut self, limit: usize) -> Self {
        self.server = self.server.with_checkpoints(limit);
        self
    }

    fn pin_available(&self, id: VersionId) -> bool {
        self.defect == Defect::UseExpiredPin || !self.expired_pins.contains(&id)
    }

    pub(crate) fn next_write_id(&self) -> WriteId {
        self.next_action
    }

    pub(crate) fn packet(&self, action: Action) -> Submission {
        self.disk().packet(action)
    }

    fn commit(&mut self, disk: Disk, durability: Durability, result: Commit) -> Commit {
        let observation = self.observed.current().clone();
        self.commit_observed(disk, observation, durability, result)
    }

    fn commit_observed(
        &mut self,
        disk: Disk,
        observation: Observation,
        durability: Durability,
        result: Commit,
    ) -> Commit {
        let outcome = self.store.commit(disk, durability, result);
        self.observed.commit(observation, durability, outcome);
        self.open &= !outcome.unknown();
        if self.awaiting_certification && durability == Durability::Strict && outcome.known() {
            self.finish_open();
        }
        outcome
    }

    fn apply_action(&mut self, mutation: Mutation, result: Commit) {
        let id = self.next_action;
        self.next_action += 1;
        let action = Action {
            number: self.disk().next_number,
            id,
            mutation,
            pinned: Inputs {
                message_id: id,
                body_tag: match mutation {
                    Mutation::Send(_, tag) | Mutation::Upload(_, tag) => tag,
                    _ => 1,
                },
                generation: Server::GENERATION,
            },
        };
        let mut disk = self.disk().clone();
        disk.admit(action, self.defect);
        self.app_not_saved = None;
        match self.commit(disk, Durability::Strict, result) {
            Commit::Known => {
                self.history.saved.insert(id, action);
            }
            Commit::UnknownPresent | Commit::UnknownAbsent => self.unresolved_action = Some(action),
            Commit::Busy | Commit::Full => self.app_not_saved = Some((id, result)),
        }
    }

    pub(crate) fn apply_sync(&mut self, captured: Arc<Captured>, result: Commit) {
        if self.disk().join.is_some() && self.defect != Defect::OutrunJoin {
            let cut = captured.response.cut;
            let order = (cut.incarnation, cut.head, cut.watermark);
            if self.held_sync.as_ref().is_none_or(|current| {
                let old = current.response.cut;
                order >= (old.incarnation, old.head, old.watermark)
            }) {
                self.held_sync = Some(captured);
            }
            return;
        }
        let read = captured.read;
        let mut response = captured.response.clone();
        self.server.finish_read(&mut response, self.defect);
        if !self.disk().accepts_response(&response, self.defect) {
            return;
        }
        response
            .refusals
            .retain(|decision| self.disk().same_submission(*decision, self.defect));
        let oversized = self.disk().stage_oversized(&response);
        if oversized.contains(&true) {
            let builds = Part::BOTH
                .into_iter()
                .filter(|part| oversized[part.index()])
                .map(|part| (part, Self::response_segment(&response, part), read));
            self.allocate(builds, result);
            return;
        }
        let mut disk = self.disk().clone();
        if let Some(run_reply) = &captured.run_reply {
            disk.hear_run(run_reply, self.defect);
        }
        let installed = disk.install(&response, self.defect);
        if self.defect == Defect::LateMembership
            && result.written()
            && Part::BOTH.into_iter().any(|part| {
                installed[part.index()]
                    && self.disk().membership[part.index()] != response.membership[part.index()]
            })
        {
            self.deferred_membership = Some(captured);
        }
        let observation = self.observe_install(installed, read, &response.refusals);
        let mut pinned = vec![];
        for part in Part::BOTH {
            let index = part.index();
            if let Some((base, segment)) = response.segments[index].take()
                && disk.join_base(part) == Some(base)
                && disk.attempts[index].is_none()
            {
                let version = disk.allocate(part, segment.image.cut, self.defect);
                pinned.push((part, version, segment, read));
            }
        }
        if &disk != self.disk() {
            let durability = if pinned.is_empty() {
                self.refusal_durability(!response.refusals.is_empty())
            } else {
                Durability::Strict
            };
            self.commit_observed(disk, observation, durability, result);
            self.keep_allocated_pins(pinned, result);
        }
        if result.known() {
            self.app_refused
                .extend(response.refusals.iter().map(|decision| decision.action.id));
            self.notify_accepted_from_images();
        }
    }

    fn apply_reply(&mut self, index: usize, result: Commit) {
        let reply = self.replies.remove(index);
        if reply.incarnation != self.disk().epoch {
            return;
        }
        if let Answer::GenerationMismatch(original) = reply.answer {
            if !self.disk().same_submission(original, self.defect) {
                return;
            }
            let id = original.action.id;
            // @ref LLP 3000.043#4-the-wire-a-response-says-what-it-includes — program drift is distinct from a refusal of the action.
            self.app_generation_mismatches.insert(id, original);
            if self.defect == Defect::FailGenerationMismatch {
                self.app_refused.insert(id);
            }
            if self.defect == Defect::DropMismatchedIntent {
                let mut disk = self.disk().clone();
                disk.intents.remove(&original.action.number);
                disk.overlay_stamp = disk.stamp();
                self.commit(disk, Durability::Relaxed, result);
            }
            return;
        }
        let Answer::Outcome(decision) = reply.answer else {
            return;
        };
        if !self.disk().same_submission(decision, self.defect) {
            return;
        }
        let mut disk = self.disk().clone();
        disk.install_reply(reply, decision, self.defect);
        let refusal = decision.outcome == Outcome::Refused;
        if &disk != self.disk() {
            let durability = self.refusal_durability(refusal);
            let mut observation = self.observed.current().clone();
            if refusal {
                observation.refused.insert(decision.action.id);
            }
            self.commit_observed(disk, observation, durability, result);
        }
        if result.known() {
            if refusal {
                self.app_refused.insert(decision.action.id);
            } else {
                self.app_accepted.insert(decision.action.id);
            }
        }
    }

    fn observe_install(
        &self,
        installed: [bool; 2],
        read: ReadAt,
        refusals: &[Decision],
    ) -> Observation {
        let mut observation = self.observed.current().clone();
        for part in Part::BOTH {
            if installed[part.index()] {
                observation.images[part.index()] = read;
            }
        }
        observation
            .refused
            .extend(refusals.iter().map(|d| d.action.id));
        observation
    }

    fn notify_accepted_from_images(&mut self) {
        if self.defect == Defect::ReplyOnlyCompletion {
            return;
        }
        let disk = self.store.current();
        if let Some(ledger) = &disk.ledger {
            self.app_accepted
                .extend(ledger.saved.values().copied().filter_map(|saved| {
                    let action = saved.action;
                    (!disk.local[&action.id].refused
                        && Part::BOTH.into_iter().any(|part| {
                            action.mutation.writes()[part.index()]
                                && disk.covers(part, saved, self.defect)
                        }))
                    .then_some(action.id)
                }));
            return;
        }
        let covered = Part::BOTH
            .iter()
            .map(|&part| disk.cut(part).decided)
            .max()
            .unwrap();
        self.app_accepted.extend(
            disk.local
                .iter()
                .filter_map(|(&id, key)| (key.number <= covered && !key.refused).then_some(id)),
        );
    }

    fn refusal_durability(&self, has_refusal: bool) -> Durability {
        if has_refusal && self.defect != Defect::RelaxedRefusal {
            Durability::Strict
        } else {
            Durability::Relaxed
        }
    }

    fn start(&mut self, part: Part, result: Commit) {
        self.expose_current_cut();
        let mut segment = Segment::new(
            self.server.image(part),
            self.server.refusal_evidence(),
            None,
        );
        if self.disk().shared.is_some() {
            segment.companion = Some(self.server.truth()[part.other().index()].clone());
        }
        segment.membership = Part::BOTH.map(|part| self.server.membership(part));
        self.allocate([(part, segment, self.history.last())], result);
    }

    fn start_pinned(&mut self, index: usize, part: Part, result: Commit) {
        let captured = self.responses.remove(index);
        let mut response = captured.response.clone();
        self.server.finish_read(&mut response, self.defect);
        let segment = Self::response_segment(&response, part);
        self.allocate([(part, segment, captured.read)], result);
    }

    fn response_segment(response: &Response, part: Part) -> Segment {
        let image = Image {
            cut: response.cut,
            rows: response.images[part.index()].as_ref().unwrap().clone(),
        };
        let mut segment = Segment::new(image, response.refusals.clone(), None);
        segment.companion = response.images[part.other().index()].clone();
        segment.membership.clone_from(&response.membership);
        segment
    }

    fn record_allocation(&mut self, version: VersionId) {
        if version <= self.allocated_through {
            self.duplicate_version = Some(version);
        } else {
            self.allocated_through = version;
        }
    }

    fn expose_allocation(&mut self, part: Part, version: VersionId, outcome: Commit) {
        if outcome.unknown() && self.store.requires_open_certification() {
            self.unexposed_versions.push((part, version));
        } else {
            self.record_allocation(version);
        }
    }

    fn allocate(
        &mut self,
        builds: impl IntoIterator<Item = (Part, Segment, ReadAt)>,
        result: Commit,
    ) {
        let mut disk = self.disk().clone();
        let builds: Vec<_> = builds
            .into_iter()
            .map(|(part, segment, read)| {
                let version = disk.allocate(part, segment.image.cut, self.defect);
                (part, version, segment, read)
            })
            .collect();
        self.commit(disk, Durability::Strict, result);
        self.keep_allocated_pins(builds, result);
    }

    fn keep_allocated_pins(
        &mut self,
        builds: Vec<(Part, VersionId, Segment, ReadAt)>,
        result: Commit,
    ) {
        if result.written() {
            for (part, version, segment, read) in builds {
                self.expose_allocation(part, version, result);
                self.pins[part.index()] = Some(Arc::new(Pin {
                    version,
                    base: segment,
                    tail: None,
                    base_read: read,
                    tail_read: None,
                    peer_writes: vec![],
                }));
            }
        }
    }

    fn segment(&self, part: Part) -> Option<&Segment> {
        let attempt = self.disk().attempts[part.index()]?;
        let pin = self.pins[part.index()].as_ref()?;
        if attempt.version != pin.version {
            return None;
        }
        if attempt.tail {
            pin.tail.as_ref()
        } else {
            Some(&pin.base)
        }
    }

    fn tail(&mut self, part: Part, result: Commit) {
        self.expose_current_cut();
        let pin = self.pins[part.index()].as_ref().unwrap();
        let mut segment = Segment::new(
            self.server.image(part),
            self.server.refusal_evidence(),
            Some(&pin.base.image.rows),
        );
        segment.membership = Part::BOTH.map(|part| self.server.membership(part));
        let mut disk = self.disk().clone();
        disk.start_tail(part, segment.image.cut);
        let (durability, peer_writes) = if disk.shared.is_some() && disk.join_rule.reserves() {
            segment.companion = Some(self.server.truth()[part.other().index()].clone());
            let writes = disk.reserve_join(part, &segment);
            (Durability::Strict, writes)
        } else {
            (Durability::Relaxed, vec![])
        };
        let peer_version = disk.join.and_then(|join| join.peer_version);
        self.commit(disk, durability, result);
        if result.written() {
            let pin = Arc::make_mut(self.pins[part.index()].as_mut().unwrap());
            pin.tail = Some(segment);
            pin.tail_read = Some(self.history.last());
            pin.peer_writes = peer_writes;
            if let Some(version) = peer_version {
                self.expose_allocation(part.other(), version, result);
            }
        }
    }

    fn capture_completion(&self, part: Part) -> Completion {
        Completion {
            part,
            pin: self.pins[part.index()].as_ref().unwrap().clone(),
            tail: self.disk().attempts[part.index()].unwrap().tail,
        }
    }

    fn publish(&mut self, completion: Completion, result: Commit) -> Option<VersionId> {
        let mut disk = self.disk().clone();
        let Completion { part, pin, tail } = completion;
        if !self.pin_available(pin.version) {
            return None;
        }
        let (segment, read) = if tail {
            (pin.tail.as_ref().unwrap(), pin.tail_read.unwrap())
        } else {
            (&pin.base, pin.base_read)
        };
        let published = disk.publish(
            part,
            pin.version,
            segment,
            pin.peer_writes.len(),
            self.defect,
        )?;
        let installed = Part::BOTH.map(|p| {
            p == part
                || disk.join_rule.reserves()
                    && disk.shared.is_some_and(|shared| !shared.behind[p.index()])
        });
        let refusals: Vec<_> = segment
            .refusals
            .iter()
            .copied()
            .filter(|decision| self.disk().same_submission(*decision, self.defect))
            .collect();
        let mut observation = self.observe_install(installed, read, &refusals);
        observation.versions[part.index()] = published;
        self.commit_observed(disk, observation, Durability::Strict, result);
        if result.written() {
            self.pins[part.index()] = None;
        }
        if result.known() {
            self.app_refused
                .extend(refusals.iter().map(|decision| decision.action.id));
            self.notify_accepted_from_images();
        }
        result.written().then_some(published)
    }

    fn reopen(&mut self) {
        self.open = true;
        if self.disk().join_rule == JoinRule::ReleaseAtReopen
            && let Some(join) = self.disk().join
            && (self.pins[join.part.index()].is_none()
                || self.join_steps_left().is_some_and(|steps| steps > 1))
        {
            // The remaining row step is absent from the recovered prefix.
            let mut disk = self.disk().clone();
            disk.abandon(join.part, self.defect);
            self.commit(disk, Durability::Strict, Commit::Known);
            self.pins[join.part.index()] = None;
        }
        self.awaiting_certification = self.store.requires_open_certification()
            && self.defect != Defect::ReportBeforeCertification;
        if !self.awaiting_certification {
            self.report_open_discoveries();
        }
    }

    // @ref LLP 3000.043#14-open-questions — a readable unknown strict batch can still disappear.
    fn finish_open(&mut self) {
        self.awaiting_certification = false;
        self.report_open_discoveries();
    }

    fn report_open_discoveries(&mut self) {
        if let Some(action) = self.unresolved_action.take()
            && self
                .disk()
                .intents
                .get(&action.number)
                .is_some_and(|intent| intent.action.id == action.id)
        {
            self.history.saved.insert(action.id, action);
        }
        self.app_refused.extend(
            self.store
                .recovered_strict()
                .local
                .iter()
                .filter_map(|(&id, key)| key.refused.then_some(id)),
        );
        for (part, version) in std::mem::take(&mut self.unexposed_versions) {
            if self.disk().versions.contains_key(&(part, version)) {
                self.record_allocation(version);
            }
        }
        self.notify_accepted_from_images();
    }

    pub(crate) fn quiet(&self) -> bool {
        let disk = self.disk();
        self.open
            && !self.awaiting_certification
            && self.submissions.is_empty()
            && self.replies.is_empty()
            && self.runs.is_empty()
            && self.run_replies.is_empty()
            && self.responses.is_empty()
            && self.held_sync.is_none()
            && disk.attempts.iter().all(Option::is_none)
            && self.scheduled_repair().is_none()
            && disk.validation_cursor.is_none()
            && disk.epoch == self.server.incarnation
            && self.server.decisions() + 1 == disk.next_number as usize
            && Part::BOTH.iter().all(|&part| {
                let cut = disk.cut(part);
                cut.incarnation == disk.epoch && cut.head == self.server.head()
            })
    }

    fn expose_current_cut(&mut self) {
        if self.restore == Restore::KeepExposed {
            self.server.expose(self.server.decided());
            self.history
                .expose(self.history.at(self.history.last()).decided);
        }
    }

    fn deliver_submission(&mut self, index: usize, send_reply: bool) {
        let packet = self.submissions.remove(index);
        let before = self.server.head();
        let reply = self.server.submit(packet, self.defect);
        if self.server.head() != before {
            let Answer::Outcome(decision) = reply.answer else {
                unreachable!("the deciding transaction reports its outcome");
            };
            self.history.record(&self.server, Some(decision));
        }
        if send_reply {
            if self.restore == Restore::KeepExposed
                && matches!(
                    reply.answer,
                    Answer::Outcome(_) | Answer::GenerationMismatch(_)
                )
            {
                self.server.expose(reply.number);
                self.history.expose(reply.number);
            }
            self.replies.push(reply);
        }
    }

    pub(crate) fn arrived_response(&self, event: &Event) -> Option<&Captured> {
        match *event {
            Event::DeliverSync(index, ..) => Some(&self.responses[index]),
            Event::DeliverRunReply(index, ..) => Some(&self.run_replies[index]),
            Event::DeliverHeld(..) => self.held_sync.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn run_now(&mut self, run: &[Submission]) -> RunReply {
        self.server
            .submit_run(run, self.defect, |server, decision| {
                self.history.record(server, Some(decision));
            })
    }

    fn run_events(&self, events: &mut Vec<Event>) {
        for index in 0..self.runs.len() {
            if self.run_replies.len() < Self::IN_FLIGHT {
                events.push(Event::DeliverRun(index));
            }
            events.push(Event::LoseRun(index));
            if self.runs.len() < Self::IN_FLIGHT {
                events.push(Event::DuplicateRun(index));
            }
        }
        for (index, reply) in self.run_replies.iter().enumerate() {
            if self.open && !self.awaiting_certification && self.disk().join.is_none() {
                if !reply.response.refusals.is_empty()
                    || reply.response.segments.iter().any(Option::is_some)
                {
                    events.extend(Commit::ALL.map(|result| Event::DeliverRunReply(index, result)));
                } else {
                    events.push(Event::DeliverRunReply(index, Commit::Known));
                }
            }
            events.push(Event::LoseRunReply(index));
        }
        if self.open
            && !self.awaiting_certification
            && self.disk().has_epoch()
            && self.runs.len() < Self::IN_FLIGHT
        {
            for limit in 1..=Self::PENDING {
                let request = self.make_request(self.run_scope(), false, Disk::SYNC_KEYS, limit);
                if request.run.len() == limit && !self.runs.contains(&request) {
                    events.push(Event::OfferRun(limit));
                }
            }
        }
    }

    fn run_scope(&self) -> Scope {
        self.disk().attached_scope().unwrap_or(Scope::Both)
    }

    fn make_request(&self, scope: Scope, lag: bool, budget: usize, limit: usize) -> Request {
        let durable = self.store.durable();
        let run = if self.server.form() == Some(Form::O2) && self.disk().has_epoch() {
            self.disk().run(limit, self.defect)
        } else {
            vec![]
        };
        Request {
            run,
            scope,
            lag,
            epoch: durable.epoch,
            ack: durable.ack(self.defect),
            exact: durable.exact_acks(self.defect),
            ready: Part::BOTH.map(|part| durable.join_ready(part)),
            bases: Part::BOTH.map(|part| durable.join_base(part)),
            peer_rows: Part::BOTH.map(|part| {
                (self.disk().join_rule == JoinRule::AttachTail
                    && scope.parts().contains(&part)
                    && !durable.behind()[part.index()])
                .then(|| durable.active(part).rows.clone())
            }),
            peer_reads: Part::BOTH.map(|part| {
                (self.disk().join_rule == JoinRule::AttachTail
                    && scope.parts().contains(&part)
                    && !durable.behind()[part.index()])
                .then(|| self.observed.durable().images[part.index()])
            }),
            budget,
        }
    }

    fn receive_request(&mut self, request: &Request) -> Captured {
        let run_reply = (self.server.form() == Some(Form::O2)).then(|| self.run_now(&request.run));
        self.expose_current_cut();
        self.server.acknowledge_exact(request.epoch, &request.exact);
        let mut response = self
            .server
            .sync(request.scope, request.epoch, request.ack, request.lag);
        self.server.announce_joins(&mut response, request.ready);
        if self.disk().join_rule == JoinRule::AttachTail {
            let peer_keys: usize = Part::BOTH
                .into_iter()
                .filter_map(|p| {
                    request.peer_rows[p.index()]
                        .as_ref()
                        .map(|base| base.changed_keys(&self.server.truth()[p.index()]))
                })
                .sum();
            self.server.carry_join_tails(
                &mut response,
                request.bases,
                request.budget.saturating_sub(peer_keys),
            );
        }
        if self.restore == Restore::KeepExposed
            && request.epoch == response.cut.incarnation
            && request.ack <= self.history.at(self.history.last()).decided
        {
            self.history.acknowledged = self.history.acknowledged.max(request.ack);
        }
        Captured {
            response,
            read: self.history.last(),
            run_reply,
            request_bases: request.bases,
            peer_reads: request.peer_reads,
            budget: request.budget,
        }
    }

    pub(crate) fn capture_sync(&mut self, scope: Scope, lag: bool, budget: usize) -> Captured {
        let request = self.make_request(scope, lag, budget, Self::PENDING);
        self.receive_request(&request)
    }

    fn network_events(&self, events: &mut Vec<Event>) {
        if self.server.form() == Some(Form::O2) {
            self.run_events(events);
        }
        for (index, packet) in self.submissions.iter().enumerate() {
            if self.replies.len() < Self::IN_FLIGHT {
                events.push(Event::DeliverSubmission(index, packet.action.number));
            }
            if self.restore == Restore::KeepExposed {
                events.push(Event::DecideWithoutReply(index, packet.action.number));
            }
            events.push(Event::LoseSubmission(index, packet.action.number));
        }
        for (index, &reply) in self.replies.iter().enumerate() {
            if self.open && !self.awaiting_certification && self.disk().join.is_none() {
                if matches!(
                    reply.answer,
                    Answer::Outcome(Decision {
                        outcome: Outcome::Refused,
                        ..
                    })
                ) || (self.defect == Defect::Watermark
                    && matches!(reply.answer, Answer::Outcome(_)))
                {
                    events.extend(
                        Commit::ALL.map(|result| Event::DeliverReply(index, reply, result)),
                    );
                } else {
                    events.push(Event::DeliverReply(index, reply, Commit::Known));
                }
            }
            events.push(Event::LoseReply(index, reply.number));
        }
        if !self.open || self.awaiting_certification {
            return;
        }
        let disk = self.disk();
        if self.server.form() != Some(Form::O2)
            && disk.has_epoch()
            && self.submissions.len() < Self::IN_FLIGHT
        {
            for intent in disk.intents.values() {
                if self.server.form().is_none() && intent.action.number <= disk.ack(self.defect) {
                    continue;
                }
                let packet = self.packet(intent.action);
                if !self.submissions.contains(&packet) {
                    events.push(Event::Offer(packet));
                }
            }
        }
        if self.responses.len() < Self::IN_FLIGHT {
            let attached = disk.attached_scope().or_else(|| {
                (disk.join_rule == JoinRule::AttachTail
                    || Part::BOTH
                        .into_iter()
                        .any(|part| disk.join_ready(part).is_some()))
                .then_some(Scope::Both)
            });
            let scopes = if disk.shared.is_some() {
                attached.as_slice()
            } else {
                &Scope::ALL
            };
            for &scope in scopes {
                events.push(Event::SendSync(scope, false));
                if self.server.head() != 0 {
                    events.push(Event::SendSync(scope, true));
                }
            }
        }
        if let Some(captured) = &self.held_sync
            && disk.join.is_none()
        {
            let response = &captured.response;
            events.extend(
                Commit::ALL.map(|result| Event::DeliverHeld(response.scope, response.cut, result)),
            );
        }
        for (index, captured) in self.responses.iter().enumerate() {
            let response = &captured.response;
            events.push(Event::LoseSync(index, response.scope, response.cut));
            events.extend(
                Commit::ALL
                    .map(|result| Event::DeliverSync(index, response.scope, response.cut, result)),
            );
            if disk.join.is_none()
                && self.scheduled_repair().is_none()
                && response.cut.incarnation >= disk.epoch
                && (disk.shared.is_some() || matches!(response.scope, Scope::One(_)))
            {
                for &part in response.scope.parts() {
                    if disk.attempts[part.index()].is_none() && disk.join_ready(part).is_none() {
                        events.extend(
                            Commit::ALL.map(|result| {
                                Event::StartPinned(index, part, response.cut, result)
                            }),
                        );
                    }
                }
            }
        }
    }

    pub(crate) fn scheduled_repair(&self) -> Option<Part> {
        if self.defect == Defect::ForgetRepair {
            None
        } else {
            self.disk().next_repair()
        }
    }

    pub(crate) fn join_steps_left(&self) -> Option<usize> {
        let join = self.disk().join?;
        let attempt = self.disk().attempts[join.part.index()].unwrap();
        let pin = self.pins[join.part.index()].as_ref().unwrap();
        Some(
            pin.tail.as_ref().unwrap().writes.len() - attempt.cursor + pin.peer_writes.len()
                - join.peer_cursor
                + 1,
        )
    }

    fn has_message_room(&self, part: Part) -> bool {
        let mut possible = BTreeSet::new();
        possible.extend(self.server.truth()[part.index()].messages.keys().copied());
        possible.extend(self.disk().active(part).rows.messages.keys().copied());
        possible.extend(self.disk().intents.values().filter_map(|intent| {
            matches!(intent.action.mutation, Mutation::Send(target, _) if target == part)
                .then_some(intent.action.pinned.message_id)
        }));
        possible.len() < Self::MESSAGE_LIMIT
    }

    fn action_events(&self, events: &mut Vec<Event>) {
        if self.disk().intents.len() >= self.pending_limit {
            return;
        }
        let view = self.disk().visible(self.defect);
        let mut actions = vec![
            Mutation::Dependent,
            Mutation::Capped {
                part: Part::A,
                cap: 11,
            },
        ];
        for part in Part::BOTH {
            actions.push(Mutation::Increment(part));
            let rows = &view[part.index()];
            if rows.messages.len() < Self::MESSAGE_LIMIT
                && (self.disk().shared.is_none() || self.has_message_room(part))
            {
                actions.push(Mutation::Send(part, (self.next_action % 3) as u8));
            }
            actions.extend(rows.messages.keys().map(|&id| Mutation::Delete(part, id)));
        }
        for mutation in actions {
            events.extend(Commit::ALL.map(|result| Event::Act(mutation, result)));
        }
    }

    fn replacement_events(&self, events: &mut Vec<Event>) {
        let disk = self.disk();
        if let Some(join) = disk.join {
            let (part, attempt) = (join.part, disk.attempts[join.part.index()].unwrap());
            if !self.pin_available(attempt.version) {
                events.extend(
                    Commit::ALL.map(|result| Event::Abandon(part, attempt.version, result)),
                );
                return;
            }
            let pin = self.pins[part.index()].as_ref().unwrap();
            if attempt.cursor < pin.tail.as_ref().unwrap().writes.len() {
                events.extend(
                    Commit::ALL.map(|result| {
                        Event::Step(part, attempt.version, attempt.cursor + 1, result)
                    }),
                );
            } else if let Some(version) = join.peer_version
                && join.peer_cursor < pin.peer_writes.len()
            {
                events.extend(Commit::ALL.map(|result| {
                    Event::StagePeer(part.other(), version, join.peer_cursor + 1, result)
                }));
            } else {
                events.extend(
                    Commit::ALL
                        .map(|result| Event::Publish(part, attempt.version, attempt.cut, result)),
                );
            }
            return;
        }
        let repair = self.scheduled_repair();
        if let Some(part) = repair
            && disk.join_rule.reserves()
        {
            events.extend(Commit::ALL.map(|result| Event::Start(part, result)));
            return;
        }
        for part in Part::BOTH {
            let Some(attempt) = disk.attempts[part.index()] else {
                if disk.join_rule.reserves() || !disk.behind()[part.index()] || repair == Some(part)
                {
                    events.extend(Commit::ALL.map(|result| Event::Start(part, result)));
                }
                continue;
            };
            if self.pin_available(attempt.version)
                && let Some(segment) = self.segment(part)
            {
                if attempt.cursor < segment.writes.len() {
                    events.extend(Commit::ALL.map(|result| {
                        Event::Step(part, attempt.version, attempt.cursor + 1, result)
                    }));
                } else {
                    if disk.shared.is_none() || !disk.join_rule.reserves() {
                        events.extend(Commit::ALL.map(|result| {
                            Event::Publish(part, attempt.version, attempt.cut, result)
                        }));
                    }
                    if !attempt.tail
                        && attempt.cut.incarnation == self.server.incarnation
                        && ((disk.shared.is_some() && disk.join_rule.reserves())
                            || attempt.cut.head < self.server.head())
                    {
                        events.extend(Commit::ALL.map(|result| Event::Tail(part, result)));
                    }
                }
            }
            events.extend(Commit::ALL.map(|result| Event::Abandon(part, attempt.version, result)));
        }
        if let Some((part, version)) = disk.reclaimable() {
            events.extend(Commit::ALL.map(|result| Event::Reclaim(part, version, result)));
        }
    }
}

impl Model for World {
    type Event = Event;

    fn events(&self) -> Vec<Event> {
        let mut events = vec![];
        let client_work_available = self.open
            && !self.awaiting_certification
            && self.disk().join.is_none()
            && (!self.disk().join_rule.reserves() || self.scheduled_repair().is_none());
        if client_work_available {
            self.action_events(&mut events);
        }
        self.network_events(&mut events);
        events.extend(self.server.pending_uploads().map(Event::FinishUpload));
        if self.open && self.deferred_membership.is_some() {
            events.push(Event::FinishMembership);
        }
        events.extend(Part::BOTH.map(Event::Other));
        if self.open {
            if self.awaiting_certification {
                events
                    .extend([Certify::Maintenance, Certify::StrictCommit].map(Event::CertifyOpen));
            } else {
                if client_work_available && let Some(number) = self.disk().next_validation() {
                    events.extend(Commit::ALL.map(|result| Event::Revalidate(number, result)));
                }
                self.replacement_events(&mut events);
                if self.delay_completions {
                    if let Some(completion) = &self.completion {
                        events.push(Event::DeliverCompletion(
                            completion.part,
                            completion.pin.version,
                        ));
                    } else if let Some((part, version)) =
                        events.iter().find_map(|event| match *event {
                            Event::Publish(part, version, _, Commit::Known) => {
                                Some((part, version))
                            }
                            _ => None,
                        })
                    {
                        events.push(Event::QueueCompletion(part, version));
                    }
                }
            }
            events.push(Event::Kill);
        } else {
            events.push(Event::Reopen);
        }
        let relaxed = self.store.relaxed_count();
        events.extend((0..=relaxed).map(|keep| Event::PowerCut {
            keep,
            drop: relaxed - keep,
        }));
        for distance in 1..=self.server.checkpoint_depth() {
            if self.server.can_restore(distance, self.restore, self.defect) {
                events.push(if distance == 1 {
                    Event::Restore
                } else {
                    Event::RestoreOlder(distance)
                });
            }
        }
        if self.deployments && self.server.generation == Server::GENERATION {
            events.push(Event::Deploy);
        }
        if self.expire_streams {
            for part in Part::BOTH {
                if let Some(attempt) = self.disk().attempts[part.index()]
                    && !self.expired_pins.contains(&attempt.version)
                    && self.pins[part.index()]
                        .as_ref()
                        .is_some_and(|pin| pin.version == attempt.version)
                {
                    events.push(Event::ExpirePin(part, attempt.version));
                }
            }
        }
        events
    }

    fn apply(&mut self, event: &Event) {
        match *event {
            Event::Act(mutation, result) => self.apply_action(mutation, result),
            Event::Offer(packet) => self.submissions.push(packet),
            Event::OfferRun(limit) => {
                let request = self.make_request(self.run_scope(), false, Disk::SYNC_KEYS, limit);
                self.runs.push(request);
            }
            Event::DeliverRun(index) => {
                let request = self.runs.remove(index);
                let reply = self.receive_request(&request);
                self.run_replies.push(Arc::new(reply));
            }
            Event::LoseRun(index) => {
                self.runs.remove(index);
            }
            Event::DuplicateRun(index) => self.runs.push(self.runs[index].clone()),
            Event::DeliverRunReply(index, result) => {
                let captured = self.run_replies.remove(index);
                self.apply_sync(captured, result);
            }
            Event::LoseRunReply(index) => {
                self.run_replies.remove(index);
            }
            Event::DeliverSubmission(index, _) => self.deliver_submission(index, true),
            Event::DecideWithoutReply(index, _) => self.deliver_submission(index, false),
            Event::LoseSubmission(index, _) => {
                self.submissions.remove(index);
            }
            Event::DeliverReply(index, _, result) => self.apply_reply(index, result),
            Event::LoseReply(index, _) => {
                self.replies.remove(index);
            }
            Event::SendSync(scope, lag) => {
                let captured = self.capture_sync(scope, lag, Disk::SYNC_KEYS);
                self.responses.push(Arc::new(captured));
            }
            Event::DeliverSync(index, _, _, result) => {
                let captured = self.responses.remove(index);
                self.apply_sync(captured, result);
            }
            Event::DeliverHeld(scope, cut, result) => {
                let _ = (scope, cut);
                let captured = self.held_sync.take().unwrap();
                self.apply_sync(captured, result);
            }
            Event::LoseSync(index, ..) => {
                self.responses.remove(index);
            }
            Event::Revalidate(_, result) => {
                let mut disk = self.disk().clone();
                disk.revalidate_turn(self.defect, false);
                self.commit(disk, Durability::Relaxed, result);
            }
            Event::Other(part) => {
                self.server.remote_increment(part);
                self.history.record(&self.server, None);
            }
            Event::Start(part, result) => self.start(part, result),
            Event::StartPinned(index, part, _, result) => self.start_pinned(index, part, result),
            Event::Step(part, _, _, result) => {
                let mut disk = self.disk().clone();
                disk.stage(part, self.segment(part).unwrap());
                self.commit(disk, Durability::Relaxed, result);
            }
            Event::StagePeer(part, _, _, result) => {
                let mut disk = self.disk().clone();
                let pin = self.pins[part.other().index()].as_ref().unwrap();
                disk.stage_peer(&pin.peer_writes);
                self.commit(disk, Durability::Relaxed, result);
            }
            Event::Tail(part, result) => self.tail(part, result),
            Event::Publish(part, _, _, result) => {
                self.publish(self.capture_completion(part), result);
            }
            Event::Abandon(part, _, result) => {
                let mut disk = self.disk().clone();
                disk.abandon(part, self.defect);
                self.commit(disk, Durability::Strict, result);
                if result.written() {
                    self.pins[part.index()] = None;
                }
            }
            Event::Reclaim(part, id, result) => {
                let mut disk = self.disk().clone();
                disk.reclaim((part, id));
                self.commit(disk, Durability::Relaxed, result);
            }
            Event::Kill => self.open = false,
            Event::PowerCut { keep, .. } => {
                self.store.cut(keep);
                self.observed.cut(keep);
                self.unexposed_versions
                    .retain(|key| self.store.current().versions.contains_key(key));
                self.open = false;
            }
            Event::Restore | Event::RestoreOlder(_) => {
                let distance = match *event {
                    Event::RestoreOlder(distance) => distance,
                    _ => 1,
                };
                self.server.restore(distance, self.restore, self.defect);
                self.history.record(&self.server, None);
            }
            Event::Reopen => self.reopen(),
            Event::CertifyOpen(Certify::Maintenance) => {
                self.store.maintenance_complete();
                self.observed.maintenance_complete();
                self.finish_open();
            }
            Event::CertifyOpen(Certify::StrictCommit) => {
                self.commit(self.disk().clone(), Durability::Strict, Commit::Known);
            }
            Event::Deploy => self.server.generation += 1,
            Event::QueueCompletion(part, _) => {
                self.completion = Some(self.capture_completion(part))
            }
            Event::DeliverCompletion(..) => {
                let completion = self.completion.take().unwrap();
                self.completed_publication = self.publish(completion, Commit::Known);
            }
            Event::ExpirePin(_, version) => {
                self.expired_pins.insert(version);
            }
            Event::FinishUpload(id) => {
                let old_head = self.server.head();
                self.server.finish_upload(id);
                if self.server.head() != old_head {
                    self.history.record(&self.server, None);
                }
            }
            Event::FinishMembership => {
                let capture = self.deferred_membership.take().unwrap();
                let mut disk = self.disk().clone();
                disk.install_late_membership(&capture.response);
                self.commit(disk, Durability::Relaxed, Commit::Known);
            }
        }
    }

    fn violation(&self, previous: Option<(&Self, &Event)>) -> Option<String> {
        self.check(previous)
    }

    fn summary(&self) -> String {
        let disk = self.disk();
        format!(
            "view={:?}\ntruth={:?}\nconfirmed={:?}\nserver epoch={} head={} decided={} evaluations={:?}\nclient epoch={} open={} versions={:?} cuts={:?} pending={:?} saved={:?} refused={:?}",
            disk.visible(self.defect),
            self.server.truth(),
            disk.confirmed(),
            self.server.incarnation,
            self.server.head(),
            self.server.decided(),
            self.server.evaluations,
            disk.epoch,
            self.open,
            disk.current,
            Part::BOTH.map(|part| disk.cut(part)),
            disk.intents.keys().collect::<Vec<_>>(),
            self.history.saved.keys().collect::<Vec<_>>(),
            self.app_refused,
        )
    }
}

impl Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Act(mutation, _) => write!(f, "Admit {mutation:?} (strict)")?,
            Self::OfferRun(limit) => write!(f, "Offer a submission prefix of length {limit}")?,
            Self::DeliverRun(index) => write!(f, "Deliver submission run {}", index + 1)?,
            Self::LoseRun(index) => write!(f, "Lose submission run {}", index + 1)?,
            Self::DuplicateRun(index) => write!(f, "Duplicate submission run {}", index + 1)?,
            Self::DeliverRunReply(index, _) => {
                write!(f, "Install reply to submission run {}", index + 1)?
            }
            Self::LoseRunReply(index) => write!(f, "Lose reply to submission run {}", index + 1)?,
            Self::Offer(packet) => write!(
                f,
                "Offer #{} id={} at incarnation {}",
                packet.action.number, packet.action.id, packet.incarnation
            )?,
            Self::DeliverSubmission(slot, number) => {
                write!(f, "Deliver submission #{number} (slot {slot})")?
            }
            Self::DecideWithoutReply(slot, number) => write!(
                f,
                "Decide submission #{number} without sending a reply (slot {slot})"
            )?,
            Self::LoseSubmission(slot, number) => {
                write!(f, "Lose submission #{number} (slot {slot})")?
            }
            Self::DeliverReply(slot, reply, _) => {
                write!(
                    f,
                    "Deliver reply #{} (slot {slot}, incarnation {}): ",
                    reply.number, reply.incarnation
                )?;
                match reply.answer {
                    Answer::Outcome(decision) => write!(f, "{:?}", decision.outcome)?,
                    Answer::GenerationMismatch(original) => {
                        write!(f, "{:?} with a generation mismatch", original.outcome)?
                    }
                    other => write!(f, "{other:?}")?,
                }
            }
            Self::LoseReply(slot, number) => write!(f, "Lose reply #{number} (slot {slot})")?,
            Self::SendSync(scope, lag) => write!(
                f,
                "Send sync for {scope:?}, {} watermark",
                if lag { "lagged" } else { "head" }
            )?,
            Self::DeliverSync(slot, scope, cut, _) => write!(
                f,
                "Deliver sync for {scope:?} (slot {slot}, incarnation {}, head {}, watermark {}, decided_through {})",
                cut.incarnation, cut.head, cut.watermark, cut.decided,
            )?,
            Self::DeliverHeld(scope, cut, _) => {
                write!(f, "Install held sync for {scope:?} at head {}", cut.head)?
            }
            Self::LoseSync(slot, scope, cut) => write!(
                f,
                "Lose sync for {scope:?} (slot {slot}, head {})",
                cut.head
            )?,
            Self::Revalidate(number, _) => write!(f, "Revalidate intent #{number} (relaxed)")?,
            Self::Other(part) => write!(f, "Another user increments {part:?}")?,
            Self::Start(part, _) => write!(f, "Start replacement of {part:?} (strict allocation)")?,
            Self::StartPinned(slot, part, cut, _) => write!(
                f,
                "Start replacement of {part:?} from queued cut {} (slot {slot}, decided_through {})",
                cut.head, cut.decided
            )?,
            Self::Step(part, id, cursor, _) => {
                write!(f, "Stage {part:?} v{id} row step {cursor} (relaxed)")?
            }
            Self::StagePeer(part, id, cursor, _) => write!(
                f,
                "Stage join peer {part:?} v{id} row step {cursor} (relaxed)"
            )?,
            Self::Tail(part, _) => write!(f, "Pin changes since the base cut for {part:?}")?,
            Self::Publish(part, id, cut, _) => write!(
                f,
                "Publish {part:?} v{id} at head {}, decided_through {} (strict)",
                cut.head, cut.decided
            )?,
            Self::Abandon(part, id, _) => write!(f, "Abandon {part:?} v{id}")?,
            Self::Reclaim(part, id, _) => write!(f, "Reclaim one part of {part:?} v{id}")?,
            Self::Kill => write!(f, "Kill client, retaining all committed batches")?,
            Self::PowerCut { keep, drop } => {
                write!(f, "Power cut, keep {keep} and drop {drop} relaxed batches")?
            }
            Self::Restore => write!(f, "Restore server to its previous checkpoint")?,
            Self::RestoreOlder(distance) => write!(f, "Restore server by {distance} checkpoints")?,
            Self::Reopen => write!(f, "Reopen from the store")?,
            Self::CertifyOpen(Certify::Maintenance) => {
                write!(f, "Maintenance reports nothing owed")?
            }
            Self::CertifyOpen(Certify::StrictCommit) => {
                write!(f, "Complete a strict commit after open")?
            }
            Self::Deploy => write!(f, "Deploy the next program generation")?,
            Self::QueueCompletion(part, id) => write!(f, "Queue completion for {part:?} v{id}")?,
            Self::DeliverCompletion(part, id) => {
                write!(f, "Deliver queued completion for {part:?} v{id}")?
            }
            Self::ExpirePin(part, id) => {
                write!(f, "Server expires the stream pin for {part:?} v{id}")?
            }
            Self::FinishUpload(id) => write!(f, "External upload for write id {id} completes")?,
            Self::FinishMembership => write!(f, "Install membership in a second batch")?,
        }
        match self.outcome() {
            Commit::Known => Ok(()),
            Commit::UnknownPresent => write!(f, " [unknown commit, batch present]"),
            Commit::UnknownAbsent => write!(f, " [unknown commit, batch absent]"),
            Commit::Busy => write!(f, " [store busy, no batch written]"),
            Commit::Full => write!(f, " [store full, no batch written]"),
        }
    }
}
