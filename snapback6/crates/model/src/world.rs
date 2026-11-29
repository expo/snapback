use crate::client::{Disk, Segment};
use crate::data::*;
use crate::oracle::{History, Observation, ReadAt};
use crate::search::Model;
use crate::server::{Answer, Reply, Response, Restore, Server, Submission};
use crate::store::{Commit, Durability, Recovery, Store};
use std::collections::BTreeSet;
use std::fmt::{self, Display};
use std::sync::Arc;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Pin {
    pub(crate) version: VersionId,
    pub(crate) base: Segment,
    pub(crate) tail: Option<Segment>,
    base_read: ReadAt,
    tail_read: Option<ReadAt>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Captured {
    response: Response,
    read: ReadAt,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct World {
    pub(crate) defect: Defect,
    pub(crate) restore: Restore,
    pub(crate) server: Server,
    pub(crate) store: Store<Disk>,
    pub(crate) observed: Store<Observation>,
    pub(crate) history: History,
    pub(crate) open: bool,
    pub(crate) pins: [Option<Arc<Pin>>; 2],
    pub(crate) submissions: Vec<Submission>,
    pub(crate) replies: Vec<Reply>,
    pub(crate) responses: Vec<Arc<Captured>>,
    next_action: WriteId,
    unresolved_action: Option<Action>,
    pub(crate) app_accepted: BTreeSet<WriteId>,
    pub(crate) app_not_saved: Option<(WriteId, Commit)>,
    pub(crate) app_refused: BTreeSet<WriteId>,
    pub(crate) allocated_through: VersionId,
    pub(crate) duplicate_version: Option<VersionId>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Event {
    Act(Mutation, Commit),
    Offer(Submission),
    DeliverSubmission(usize, Number),
    LoseSubmission(usize, Number),
    DeliverReply(usize, Reply, Commit),
    LoseReply(usize, Number),
    SendSync(Scope, bool),
    DeliverSync(usize, Scope, Cut, Commit),
    LoseSync(usize, Scope, Cut),
    Revalidate(Number, Commit),
    Other(Part),
    Start(Part, Commit),
    StartPinned(usize, Part, Cut, Commit),
    Step(Part, VersionId, usize, Commit),
    Tail(Part, Commit),
    Publish(Part, VersionId, Cut, Commit),
    Abandon(Part, VersionId, Commit),
    Reclaim(Part, VersionId, Commit),
    Kill,
    PowerCut { keep: usize, drop: usize },
    Restore,
    Reopen,
}

impl Event {
    pub(crate) fn outcome(self) -> Commit {
        match self {
            Self::Act(_, result)
            | Self::DeliverReply(_, _, result)
            | Self::DeliverSync(_, _, _, result)
            | Self::Start(_, result)
            | Self::StartPinned(_, _, _, result)
            | Self::Step(_, _, _, result)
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

    pub(crate) fn new(defect: Defect, restore: Restore) -> Self {
        let server = Server::new();
        let store = Store::new(Disk::new(&server));
        let history = History::new(&server);
        Self {
            defect,
            restore,
            server,
            store,
            observed: Store::new(Observation::default()),
            history,
            open: true,
            pins: [None, None],
            submissions: vec![],
            replies: vec![],
            responses: vec![],
            next_action: 1,
            unresolved_action: None,
            app_accepted: BTreeSet::new(),
            app_not_saved: None,
            app_refused: BTreeSet::new(),
            allocated_through: 2,
            duplicate_version: None,
        }
    }

    pub(crate) fn disk(&self) -> &Disk {
        self.store.current()
    }

    pub(crate) fn use_shared_cut(mut self) -> Self {
        self.store = Store::new(self.disk().clone().use_shared_cut());
        self
    }

    pub(crate) fn with_recovery(mut self, recovery: Recovery) -> Self {
        self.store = self.store.with_recovery(recovery);
        self.observed = self.observed.with_recovery(recovery);
        self
    }

    pub(crate) fn next_write_id(&self) -> WriteId {
        self.next_action
    }

    pub(crate) fn packet(&self, action: Action) -> Submission {
        Submission {
            incarnation: self.disk().epoch,
            action,
            digest: digest(&action),
        }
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
                    Mutation::Send(_, tag) => tag,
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

    fn apply_sync(&mut self, index: usize, result: Commit) {
        let captured = self.responses.remove(index);
        let read = captured.read;
        let mut response = captured.response.clone();
        self.server.finish_read(&mut response, self.defect);
        if response.cut.incarnation < self.disk().epoch {
            return;
        }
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
        let installed = disk.install(&response, self.defect);
        let observation = self.observe_install(installed, read, &response.refusals);
        if &disk != self.disk() {
            let durability = self.refusal_durability(!response.refusals.is_empty());
            self.commit_observed(disk, observation, durability, result);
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
        let Answer::Outcome(decision) = reply.answer else {
            return;
        };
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
        let covered = Part::BOTH
            .iter()
            .map(|&part| disk.cut(part).decided)
            .max()
            .unwrap();
        self.app_accepted
            .extend(disk.local.iter().filter_map(|(&id, key)| {
                (key.number <= covered && !disk.refused.contains_key(&id)).then_some(id)
            }));
    }

    fn refusal_durability(&self, has_refusal: bool) -> Durability {
        if has_refusal && self.defect != Defect::RelaxedRefusal {
            Durability::Strict
        } else {
            Durability::Relaxed
        }
    }

    fn start(&mut self, part: Part, result: Commit) {
        let mut segment = Segment::new(
            self.server.image(part),
            self.server.refusal_evidence(),
            None,
        );
        if self.disk().shared.is_some() {
            segment.companion = Some(self.server.truth()[part.other().index()].clone());
        }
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
        segment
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
        if result.written() {
            for (part, version, segment, read) in builds {
                if version <= self.allocated_through {
                    self.duplicate_version = Some(version);
                } else {
                    self.allocated_through = version;
                }
                self.pins[part.index()] = Some(Arc::new(Pin {
                    version,
                    base: segment,
                    tail: None,
                    base_read: read,
                    tail_read: None,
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
        let shared = self.disk().shared.is_some();
        let pin = Arc::make_mut(self.pins[part.index()].as_mut().unwrap());
        let tail = pin.tail.get_or_insert_with(|| {
            pin.tail_read = Some(self.history.last());
            let mut segment = Segment::new(
                self.server.image(part),
                self.server.refusal_evidence(),
                Some(&pin.base.image.rows),
            );
            if shared {
                segment.companion = Some(self.server.truth()[part.other().index()].clone());
            }
            segment
        });
        let cut = tail.image.cut;
        let mut disk = self.disk().clone();
        disk.start_tail(part, cut);
        self.commit(disk, Durability::Relaxed, result);
    }

    fn publish(&mut self, part: Part, result: Commit) {
        let mut disk = self.disk().clone();
        let segment = self.segment(part).unwrap();
        if disk.publish(part, segment, self.defect) {
            let pin = self.pins[part.index()].as_ref().unwrap();
            let attempt = self.disk().attempts[part.index()].unwrap();
            let read = if attempt.tail {
                pin.tail_read.unwrap()
            } else {
                pin.base_read
            };
            let installed = Part::BOTH.map(|p| {
                p == part
                    || disk
                        .shared
                        .is_some_and(|shared| !shared.detached[p.index()])
            });
            let observation = self.observe_install(installed, read, &segment.refusals);
            let refusals: Vec<_> = segment
                .refusals
                .iter()
                .map(|decision| decision.action.id)
                .collect();
            self.commit_observed(disk, observation, Durability::Strict, result);
            if result.written() {
                self.pins[part.index()] = None;
            }
            if result.known() {
                self.app_refused.extend(refusals);
                self.notify_accepted_from_images();
            }
        }
    }

    fn reopen(&mut self) {
        self.open = true;
        if let Some(action) = self.unresolved_action.take()
            && self
                .disk()
                .intents
                .get(&action.number)
                .is_some_and(|intent| intent.action.id == action.id)
        {
            self.history.saved.insert(action.id, action);
        }
        self.app_refused
            .extend(self.store.recovered_strict().refused.keys().copied());
        self.notify_accepted_from_images();
    }

    pub(crate) fn quiet(&self) -> bool {
        let disk = self.disk();
        self.open
            && self.submissions.is_empty()
            && self.replies.is_empty()
            && self.responses.is_empty()
            && disk.validation_cursor.is_none()
            && disk.epoch == self.server.incarnation
            && self.server.decided() + 1 == disk.next_number
            && Part::BOTH.iter().all(|&part| {
                let cut = disk.cut(part);
                cut.incarnation == disk.epoch && cut.head == self.server.head()
            })
    }

    fn network_events(&self, events: &mut Vec<Event>) {
        for (index, packet) in self.submissions.iter().enumerate() {
            if self.replies.len() < Self::IN_FLIGHT {
                events.push(Event::DeliverSubmission(index, packet.action.number));
            }
            events.push(Event::LoseSubmission(index, packet.action.number));
        }
        for (index, &reply) in self.replies.iter().enumerate() {
            if self.open {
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
        if !self.open {
            return;
        }
        let disk = self.disk();
        if disk.has_epoch() && self.submissions.len() < Self::IN_FLIGHT {
            for intent in disk.intents.values() {
                if intent.action.number <= disk.ack() {
                    continue;
                }
                let packet = self.packet(intent.action);
                if !self.submissions.contains(&packet) {
                    events.push(Event::Offer(packet));
                }
            }
        }
        if self.responses.len() < Self::IN_FLIGHT {
            let scopes = if disk.shared.is_some() {
                &[Scope::Both][..]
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
        for (index, captured) in self.responses.iter().enumerate() {
            let response = &captured.response;
            events.push(Event::LoseSync(index, response.scope, response.cut));
            events.extend(
                Commit::ALL
                    .map(|result| Event::DeliverSync(index, response.scope, response.cut, result)),
            );
            if response.cut.incarnation >= disk.epoch
                && (disk.shared.is_some() || matches!(response.scope, Scope::One(_)))
            {
                for &part in response.scope.parts() {
                    if disk.attempts[part.index()].is_none() {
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

    fn action_events(&self, events: &mut Vec<Event>) {
        if self.disk().intents.len() >= Self::PENDING {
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
            if rows.messages.len() < Self::MESSAGE_LIMIT {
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
        for part in Part::BOTH {
            let Some(attempt) = disk.attempts[part.index()] else {
                events.extend(Commit::ALL.map(|result| Event::Start(part, result)));
                continue;
            };
            if let Some(segment) = self.segment(part) {
                if attempt.cursor < segment.writes.len() {
                    events.extend(Commit::ALL.map(|result| {
                        Event::Step(part, attempt.version, attempt.cursor + 1, result)
                    }));
                } else {
                    events.extend(
                        Commit::ALL.map(|result| {
                            Event::Publish(part, attempt.version, attempt.cut, result)
                        }),
                    );
                    if !attempt.tail
                        && attempt.cut.incarnation == self.server.incarnation
                        && attempt.cut.head < self.server.head()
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
        if self.open {
            self.action_events(&mut events);
        }
        self.network_events(&mut events);
        events.extend(Part::BOTH.map(Event::Other));
        if self.open {
            if let Some(number) = self.disk().next_validation() {
                events.extend(Commit::ALL.map(|result| Event::Revalidate(number, result)));
            }
            self.replacement_events(&mut events);
            events.push(Event::Kill);
        } else {
            events.push(Event::Reopen);
        }
        let relaxed = self.store.relaxed_count();
        events.extend((0..=relaxed).map(|keep| Event::PowerCut {
            keep,
            drop: relaxed - keep,
        }));
        if self.server.can_restore(self.restore, self.defect) {
            events.push(Event::Restore);
        }
        events
    }

    fn apply(&mut self, event: &Event) {
        match *event {
            Event::Act(mutation, result) => self.apply_action(mutation, result),
            Event::Offer(packet) => self.submissions.push(packet),
            Event::DeliverSubmission(index, _) => {
                let packet = self.submissions.remove(index);
                let before = self.server.decided();
                let reply = self.server.submit(packet, self.defect);
                if self.server.decided() != before {
                    let Answer::Outcome(decision) = reply.answer else {
                        unreachable!("the deciding transaction reports its outcome");
                    };
                    self.history.record(&self.server, Some(decision));
                }
                self.replies.push(reply);
            }
            Event::LoseSubmission(index, _) => {
                self.submissions.remove(index);
            }
            Event::DeliverReply(index, _, result) => self.apply_reply(index, result),
            Event::LoseReply(index, _) => {
                self.replies.remove(index);
            }
            Event::SendSync(scope, lag) => {
                let durable = self.store.durable();
                let response = self.server.sync(scope, durable.epoch, durable.ack(), lag);
                self.responses.push(Arc::new(Captured {
                    response,
                    read: self.history.last(),
                }));
            }
            Event::DeliverSync(index, _, _, result) => self.apply_sync(index, result),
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
            Event::Tail(part, result) => self.tail(part, result),
            Event::Publish(part, _, _, result) => self.publish(part, result),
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
                self.open = false;
            }
            Event::Restore => {
                self.server.restore(self.defect);
                self.history.record(&self.server, None);
            }
            Event::Reopen => self.reopen(),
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
            Self::Offer(packet) => write!(
                f,
                "Offer #{} id={} at incarnation {}",
                packet.action.number, packet.action.id, packet.incarnation
            )?,
            Self::DeliverSubmission(slot, number) => {
                write!(f, "Deliver submission #{number} (slot {slot})")?
            }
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
            Self::Reopen => write!(f, "Reopen from the store")?,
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
