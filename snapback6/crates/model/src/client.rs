use crate::data::*;
use crate::server::{Reply, Response, Server};
use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Unbounded};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Intent {
    pub(crate) action: Action,
    cached: Option<Evaluation>,
    receipt: Option<u32>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct LocalKey {
    pub(crate) number: Number,
    pub(crate) tag: u8,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Seal {
    pub(crate) cut: Cut,
    pub(crate) count: usize,
    pub(crate) hash: u64,
}

impl Seal {
    fn for_image(cut: Cut, rows: &Rows) -> Self {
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
    pub(crate) detached: [bool; 2],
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
        };
        for part in Part::BOTH {
            let image = server.image(part);
            disk.versions.insert(
                (part, disk.current[part.index()]),
                Version {
                    seal: Some(Seal::for_image(image.cut, &image.rows)),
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
            detached: [false; 2],
        });
        self
    }

    pub(crate) fn active(&self, part: Part) -> &Version {
        &self.versions[&(part, self.current[part.index()])]
    }

    pub(crate) fn cut(&self, part: Part) -> Cut {
        if let Some(shared) = self.shared
            && !shared.detached[part.index()]
        {
            return shared.cut;
        }
        self.active(part).seal.unwrap().cut
    }

    pub(crate) fn confirmed(&self) -> [Rows; 2] {
        Part::BOTH.map(|part| self.active(part).rows.clone())
    }

    pub(crate) fn stamp(&self) -> u64 {
        digest(&(
            self.current,
            Part::BOTH.map(|part| self.active(part).seal),
            &self.intents,
            &self.refused,
            self.validation_cursor,
        ))
    }

    pub(crate) fn has_epoch(&self) -> bool {
        Part::BOTH
            .iter()
            .all(|&part| self.cut(part).incarnation == self.epoch)
    }

    pub(crate) fn ack(&self) -> Number {
        if !self.has_epoch() {
            return 0;
        }
        self.cut(Part::A).decided.min(self.cut(Part::B).decided)
    }

    fn included(cut: Cut, intent: &Intent, defect: Defect) -> bool {
        if defect == Defect::Watermark {
            intent
                .receipt
                .is_some_and(|sequence| cut.watermark >= sequence)
        } else {
            intent.action.number <= cut.decided
        }
    }

    pub(crate) fn visible(&self, defect: Defect) -> [Rows; 2] {
        let mut view = self.confirmed();
        for (&number, intent) in &self.intents {
            if self.validation_cursor.is_some_and(|cursor| number > cursor) {
                break;
            }
            let part = intent.action.mutation.target();
            if !self.refused.contains_key(&intent.action.id)
                && !Self::included(self.cut(part), intent, defect)
                && let Some(delta) = intent.cached.and_then(|evaluation| evaluation.delta)
            {
                delta.apply(&mut view[part.index()]);
            }
        }
        view
    }

    fn validation_basis(&self) -> ([Rows; 2], [Cut; 2]) {
        (self.confirmed(), Part::BOTH.map(|part| self.cut(part)))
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
        let target = intent.action.mutation.target();
        let skip = (installing && defect == Defect::SkipRevalidation)
            || (!installing && defect == Defect::ThirdStale && number == 3);
        if !skip
            && !self.refused.contains_key(&intent.action.id)
            && !Self::included(self.cut(target), &intent, defect)
        {
            let view = self.visible(defect);
            if intent
                .cached
                .is_none_or(|evaluation| !evaluation.read.matches(&view))
            {
                let cached = Self::evaluate_prediction(&view, intent.action, defect);
                self.intents.get_mut(&number).unwrap().cached = Some(cached);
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
                },
            );
        }
        self.local.insert(
            action.id,
            LocalKey {
                number: action.number,
                tag: action.pinned.body_tag,
            },
        );
        self.overlay_stamp = self.stamp();
    }

    fn observe_epoch(&mut self, incarnation: u32) {
        if incarnation > self.epoch {
            self.epoch = incarnation;
            self.attempts = [None; 2];
            if let Some(shared) = &mut self.shared {
                shared.detached = [true; 2];
            }
        }
    }

    fn settle(&mut self, refusals: &[Decision], mut invalidates: bool, defect: Defect) {
        for decision in refusals {
            invalidates |= self.refused.insert(decision.action.id, *decision).is_none();
        }
        if self.has_epoch() {
            let cuts = Part::BOTH.map(|part| self.cut(part));
            self.intents.retain(|_, intent| {
                let mut covered = cuts.iter().map(|&cut| Self::included(cut, intent, defect));
                if defect == Defect::RetireAny {
                    !covered.any(|included| included)
                } else {
                    !covered.all(|included| included)
                }
            });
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

    pub(crate) fn install(&mut self, response: &Response, defect: Defect) -> [bool; 2] {
        if response.cut.incarnation < self.epoch || response.cut.generation != Server::GENERATION {
            return [false; 2];
        }
        let before = self.validation_basis();
        self.observe_epoch(response.cut.incarnation);
        if self.shared.is_some() {
            let installed = self.install_shared(response, defect);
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
            let mut seal = Seal::for_image(cut, rows);
            seal.cut.watermark = old.watermark.max(cut.watermark);
            if defect == Defect::MissingDecided {
                seal.cut.decided = old.decided;
            }
            self.write_image(part, rows, seal);
            installed[part.index()] = true;
        }
        self.settle(
            &response.refusals,
            before != self.validation_basis(),
            defect,
        );
        installed
    }

    pub(crate) fn install_reply(&mut self, reply: Reply, decision: Decision, defect: Defect) {
        if reply.incarnation != self.epoch {
            return;
        }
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
        if let Some(shared) = &mut self.shared {
            shared.detached[part.index()] = true;
        }
        let version = match (defect, self.abandoned[part.index()]) {
            (Defect::ReuseVersion, Some(id)) => id,
            _ => {
                let id = self.next_version;
                self.next_version += 1;
                id
            }
        };
        self.versions.entry((part, version)).or_default();
        self.attempts[part.index()] = Some(Attempt {
            version,
            cut,
            cursor: 0,
            tail: false,
        });
        version
    }

    pub(crate) fn abandon(&mut self, part: Part, defect: Defect) {
        let attempt = self.attempts[part.index()].take().unwrap();
        let old = self.cut(part);
        if let Some(shared) = &mut self.shared {
            shared.detached[part.index()] = old != shared.cut || old.incarnation != self.epoch;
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

    pub(crate) fn publish(&mut self, part: Part, segment: &Segment, defect: Defect) -> bool {
        let attempt = self.attempts[part.index()].unwrap();
        let old = self.cut(part);
        let cut = segment.image.cut;
        let Some(version) = self.versions.get(&(part, attempt.version)) else {
            return false;
        };
        let expected = Seal::for_image(cut, &segment.image.rows);
        let older_prefix = cut.decided < old.decided;
        let stale_cut = cut.decided == old.decided && cut.head < old.head;
        // @ref LLP 3000.043#7-installing-what-the-server-sends — detached rows do not become current until the strict seal and pointer flip.
        if cut.incarnation != self.epoch
            || cut.generation != Server::GENERATION
            || attempt.cut != cut
            || attempt.cursor != segment.writes.len()
            || version.rows.row_count() != expected.count
            || digest(&version.rows) != expected.hash
            || (old.incarnation == cut.incarnation
                && (stale_cut || (older_prefix && defect != Defect::LowerDecided)))
        {
            return false;
        }
        let before = self.validation_basis();
        let mut seal = expected;
        if self.shared.is_some() && !self.join_shared(part, segment, &mut seal) {
            return false;
        }
        self.versions
            .get_mut(&(part, attempt.version))
            .unwrap()
            .seal = Some(seal);
        self.current[part.index()] = attempt.version;
        self.attempts[part.index()] = None;
        self.settle(&segment.refusals, before != self.validation_basis(), defect);
        true
    }

    pub(crate) fn reclaimable(&self) -> Option<(Part, VersionId)> {
        self.versions.keys().copied().find(|&(part, id)| {
            self.current[part.index()] != id
                && self.attempts[part.index()].is_none_or(|a| a.version != id)
        })
    }

    pub(crate) fn reclaim(&mut self, key: (Part, VersionId)) {
        let version = self.versions.get_mut(&key).unwrap();
        if version.rows.messages.pop_first().is_none() {
            self.versions.remove(&key);
        }
    }

    fn write_image(&mut self, part: Part, rows: &Rows, seal: Seal) {
        let version = self
            .versions
            .get_mut(&(part, self.current[part.index()]))
            .unwrap();
        version.rows.clone_from(rows);
        version.seal = Some(seal);
    }

    fn fresh_shared(&self, cut: Cut) -> Option<SharedCut> {
        let shared = self.shared?;
        (cut.incarnation == self.epoch
            && cut.incarnation == shared.cut.incarnation
            && cut.generation == Server::GENERATION
            && cut.head >= shared.cut.head
            && cut.decided >= shared.cut.decided
            && shared.detached != [true; 2])
            .then_some(shared)
    }

    pub(crate) fn stage_oversized(&self, response: &Response) -> [bool; 2] {
        let Some(shared) = self.fresh_shared(response.cut) else {
            return [false; 2];
        };
        let changes: usize = Part::BOTH
            .into_iter()
            .filter(|part| !shared.detached[part.index()])
            .map(|part| {
                self.active(part)
                    .rows
                    .changed_keys(response.images[part.index()].as_ref().unwrap())
            })
            .sum();
        Part::BOTH.map(|part| changes > Self::SYNC_KEYS && !shared.detached[part.index()])
    }

    fn install_shared(&mut self, response: &Response, defect: Defect) -> [bool; 2] {
        assert_eq!(response.scope, Scope::Both);
        let Some(mut shared) = self.fresh_shared(response.cut) else {
            return [false; 2];
        };
        shared.cut = Cut {
            watermark: shared.cut.watermark.max(response.cut.watermark),
            decided: if defect == Defect::MissingDecided {
                shared.cut.decided
            } else {
                response.cut.decided
            },
            ..response.cut
        };
        for part in Part::BOTH {
            if !shared.detached[part.index()] {
                let rows = response.images[part.index()].as_ref().unwrap();
                let mut seal = Seal::for_image(response.cut, rows);
                seal.cut = shared.cut;
                self.write_image(part, rows, seal);
            }
        }
        self.shared = Some(shared);
        shared.detached.map(|behind| !behind)
    }

    fn join_shared(&mut self, part: Part, segment: &Segment, seal: &mut Seal) -> bool {
        let mut shared = self.shared.unwrap();
        let cut = seal.cut;
        if cut.incarnation == shared.cut.incarnation {
            if cut.head < shared.cut.head || cut.decided < shared.cut.decided {
                return false;
            }
            seal.cut.watermark = cut.watermark.max(shared.cut.watermark);
        }
        let peer = part.other();
        if !shared.detached[peer.index()] {
            let rows = segment.companion.as_ref().unwrap();
            if self.active(peer).rows.changed_keys(rows) > Self::SYNC_KEYS {
                // The peer must stage its changes before this version can
                // join. Publishing here would split two attached cuts.
                return false;
            }
            self.write_image(peer, rows, Seal::for_image(seal.cut, rows));
        }
        shared.cut = seal.cut;
        shared.detached[part.index()] = false;
        self.shared = Some(shared);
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
        }
    }
}
