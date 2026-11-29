use crate::data::*;
use crate::oracle::{History, Observation, ReadAt, ServerEvent, replay, replay_outcome};
use crate::search::{Model, bounded};
use crate::store::{Commit, Durability, Store};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

// The local save ordinal is deliberately absent from the set protocol's packet.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Write {
    id: WriteId,
    mutation: Mutation,
    pinned: Inputs,
}

impl Write {
    fn new(id: WriteId, mutation: Mutation) -> Self {
        Self {
            id,
            mutation,
            pinned: Inputs {
                message_id: id,
                body_tag: match mutation {
                    Mutation::Send(_, tag) | Mutation::Edit(_, _, tag) => tag,
                    _ => 0,
                },
                generation: 1,
            },
        }
    }

    fn action(self, number: Number) -> Action {
        Action {
            number,
            id: self.id,
            mutation: self.mutation,
            pinned: self.pinned,
        }
    }

    fn from_action(action: Action) -> Self {
        Self {
            id: action.id,
            mutation: action.mutation,
            pinned: action.pinned,
        }
    }

    fn digest(self) -> u64 {
        digest(&(self.mutation, self.pinned))
    }

    fn target(self) -> Part {
        self.mutation.target()
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Receipt {
    digest: u64,
    part: Part,
    cut: u32,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Server {
    rows: [Rows; 2],
    cut: u32,
    receipts: BTreeMap<WriteId, Receipt>,
    owed: BTreeMap<WriteId, Outcome>,
}

impl Server {
    fn new() -> Self {
        Self {
            rows: Rows::initial(),
            cut: 0,
            receipts: BTreeMap::new(),
            owed: BTreeMap::new(),
        }
    }

    fn record(&self, history: &mut History, decision: Option<Decision>) {
        history.record_event(ServerEvent {
            incarnation: 1,
            head: self.cut,
            decided: 0,
            rows: self.rows.clone(),
            decision,
        });
    }

    fn decide(&mut self, write: Write) -> Option<Decision> {
        if self.receipts.contains_key(&write.id) {
            return None;
        }
        let action = write.action(0);
        let evaluation = evaluate(&self.rows, action);
        if let Some(delta) = evaluation.delta {
            delta.apply(&mut self.rows[write.target().index()]);
        }
        let outcome = if evaluation.refused {
            Outcome::Refused
        } else {
            Outcome::Accepted
        };
        self.cut += 1;
        let digest = write.digest();
        self.receipts.insert(
            write.id,
            Receipt {
                digest,
                part: write.target(),
                cut: self.cut,
            },
        );
        self.owed.insert(write.id, outcome);
        Some(Decision {
            action,
            digest,
            outcome,
            sequence: self.cut,
        })
    }

    fn image(&self, part: Part) -> Installed {
        Installed {
            cut: self.cut,
            rows: self.rows[part.index()].clone(),
            members: self
                .receipts
                .iter()
                .filter(|(_, receipt)| receipt.part == part)
                .map(|(&id, receipt)| (id, receipt.digest))
                .collect(),
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Installed {
    cut: u32,
    rows: Rows,
    members: BTreeMap<WriteId, u64>,
}

impl Installed {
    fn includes(&self, write: Write) -> bool {
        self.members.get(&write.id) == Some(&write.digest())
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Disk {
    images: [Installed; 2],
    pending: BTreeMap<Number, Write>,
    local: BTreeMap<WriteId, Write>,
    refused: BTreeSet<WriteId>,
}

impl Disk {
    fn includes(&self, write: Write) -> bool {
        self.images[write.target().index()].includes(write)
    }

    fn view(&self) -> ([Rows; 2], bool) {
        let mut rows = self.images.clone().map(|image| image.rows);
        for (&number, &write) in &self.pending {
            if !self.includes(write)
                && !self.refused.contains(&write.id)
                && let Some(delta) = evaluate(&rows, write.action(number)).delta
            {
                delta.apply(&mut rows[write.target().index()]);
            }
        }
        (rows, self.images[0].cut != self.images[1].cut)
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Capture {
    part: Part,
    image: Installed,
    refused: BTreeSet<WriteId>,
    // The observer follows the physical server read, independent of the packet body.
    observed: ReadAt,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Check {
    Existing,
    Unmixed,
    OwnOrder,
    Atomic,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Fault {
    None,
    LateEvidence,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct World {
    server: Server,
    store: Store<Disk>,
    history: History,
    observed: Store<Observation>,
    submissions: Vec<Write>,
    responses: Vec<Arc<Capture>>,
    app_refused: BTreeSet<WriteId>,
    remote_b: bool,
    open: bool,
    first_decision: Option<ReadAt>,
    deferred: Option<Arc<Capture>>,
    wait_for_create: bool,
    check: Check,
    fault: Fault,
}

#[derive(Clone, Copy, Debug)]
enum Event {
    Save(Number),
    Offer(Number),
    Arrive(usize),
    LoseSubmission(usize),
    DuplicateSubmission(usize),
    Capture(Part),
    Install(usize),
    LoseResponse(usize),
    DuplicateResponse(usize),
    RemoteB,
    Certify,
    Cut(usize),
    Reopen,
    InstallEvidence,
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Save(1) => write!(f, "Strictly save action 1, create row A:1 with body 1"),
            Self::Save(2) => write!(f, "Strictly save action 2, edit row A:1 to body 2"),
            Self::Save(number) => write!(f, "Strictly save action {number}"),
            Self::Offer(n) => write!(f, "Offer locally saved action {n}"),
            Self::Arrive(i) => write!(f, "Deliver submission packet {}", i + 1),
            Self::LoseSubmission(i) => write!(f, "Lose submission packet {}", i + 1),
            Self::DuplicateSubmission(i) => write!(f, "Duplicate submission packet {}", i + 1),
            Self::Capture(part) => {
                write!(f, "Capture a sync image for {part:?}, sending durable ACKs")
            }
            Self::Install(i) => write!(f, "Install response packet {}", i + 1),
            Self::LoseResponse(i) => write!(f, "Lose response packet {}", i + 1),
            Self::DuplicateResponse(i) => write!(f, "Duplicate response packet {}", i + 1),
            Self::RemoteB => write!(f, "Another writer increments B"),
            Self::Certify => write!(f, "Certify the relaxed suffix"),
            Self::Cut(keep) => write!(f, "Cut power, retaining {keep} relaxed batches"),
            Self::Reopen => write!(f, "Reopen the store"),
            Self::InstallEvidence => write!(f, "Install deferred evidence in a separate batch"),
        }
    }
}

impl World {
    fn new(check: Check, fault: Fault) -> Self {
        let server = Server::new();
        let images = Part::BOTH.map(|part| server.image(part));
        Self {
            server,
            store: Store::new(Disk {
                images,
                pending: BTreeMap::new(),
                local: BTreeMap::new(),
                refused: BTreeSet::new(),
            }),
            history: History::new(&crate::server::Server::new()),
            observed: Store::new(Observation::default()),
            submissions: vec![],
            responses: vec![],
            app_refused: BTreeSet::new(),
            remote_b: false,
            open: true,
            first_decision: None,
            deferred: None,
            wait_for_create: false,
            check,
            fault,
        }
    }

    fn save(&mut self, number: Number) {
        let mut disk = self.store.current().clone();
        let mutation = match number {
            1 => Mutation::Send(Part::A, 1),
            2 => Mutation::Edit(Part::A, 1, 2),
            _ => unreachable!(),
        };
        let write = Write::new(number, mutation);
        disk.pending.insert(number, write);
        disk.local.insert(write.id, write);
        self.history.saved.insert(write.id, write.action(number));
        self.store.commit(disk, Durability::Strict, Commit::Known);
        self.observed.maintenance_complete();
    }

    fn arrive(&mut self, index: usize) {
        let write = self.submissions.remove(index);
        if self.wait_for_create
            && matches!(write.mutation, Mutation::Edit(..))
            && !self.server.receipts.contains_key(&1)
        {
            return;
        }
        let before = self.history.last();
        if let Some(decision) = self.server.decide(write) {
            self.first_decision.get_or_insert(before);
            self.server.record(&mut self.history, Some(decision));
        }
    }

    fn capture(&mut self, part: Part) {
        let durable = self.store.durable();
        for write in durable.local.values().copied() {
            if durable.includes(write) {
                self.server.owed.remove(&write.id);
            }
        }
        let capture = Arc::new(Capture {
            part,
            image: self.server.image(part),
            refused: self
                .server
                .owed
                .iter()
                .filter(|&(&id, outcome)| {
                    *outcome == Outcome::Refused && self.server.receipts[&id].part == part
                })
                .map(|(&id, _)| id)
                .collect(),
            observed: self.history.last(),
        });
        self.responses.push(capture);
    }

    fn install(&mut self, capture: Arc<Capture>, only_evidence: bool) {
        let part = capture.part.index();
        let mut disk = self.store.current().clone();
        let old = &disk.images[part];
        if capture.image.cut < old.cut {
            return;
        }
        let mut observed = self.observed.current().clone();
        let mut image = capture.image.clone();
        if only_evidence {
            image.cut = old.cut;
            image.rows = old.rows.clone();
        } else {
            observed.images[part] = capture.observed;
            if self.fault == Fault::LateEvidence && old.members != image.members {
                self.deferred = Some(capture.clone());
                image.members.clone_from(&old.members);
            }
        }
        disk.images[part] = image;
        let refusals = capture.refused.iter().copied().filter(|id| {
            disk.local
                .get(id)
                .is_some_and(|write| disk.includes(*write))
        });
        let newly_refused: Vec<_> = refusals.filter(|id| !disk.refused.contains(id)).collect();
        disk.refused.extend(newly_refused.iter().copied());
        disk.pending
            .retain(|_, write| !disk.images[write.target().index()].includes(*write));
        if &disk == self.store.current() && &observed == self.observed.current() {
            return;
        }
        let durability = if newly_refused.is_empty() {
            Durability::Relaxed
        } else {
            Durability::Strict
        };
        self.store.commit(disk, durability, Commit::Known);
        self.observed.commit(observed, durability, Commit::Known);
        self.app_refused.extend(newly_refused);
    }

    fn actual_decision(&self, write: Write, at: ReadAt) -> Option<Decision> {
        self.history
            .decisions_through(at)
            .find(|decision| Write::from_action(decision.action) == write)
    }

    fn expected_view(&self) -> ([Rows; 2], bool) {
        let cuts = self.observed.current().images;
        let mut rows =
            Part::BOTH.map(|part| self.history.at(cuts[part.index()]).rows[part.index()].clone());
        let mut pending = false;
        for &action in self.history.saved.values() {
            let write = Write::from_action(action);
            if self
                .actual_decision(write, cuts[write.target().index()])
                .is_none()
            {
                pending = true;
                replay(&mut rows, action);
            }
        }
        (rows, pending)
    }

    fn own_order(&self) -> Option<String> {
        let start = self.first_decision?;
        let decisions: Vec<_> = self
            .history
            .decisions_through(self.history.last())
            .collect();
        if self.history.saved.len() != 2 {
            return None;
        }
        // B's only external writer is disjoint from the create/edit pair's read/write sets.
        let mut rows = self.history.at(start).rows.clone();
        if self
            .history
            .saved
            .values()
            .all(|&action| replay_outcome(&mut rows, action))
            && decisions
                .iter()
                .any(|decision| decision.outcome == Outcome::Refused)
        {
            return Some("Own order: saving create then edit accepts both, but arrival order refused the edit".into());
        }
        None
    }

    fn existing(
        &self,
        require_single_cut: bool,
        previous: Option<(&Self, &Event)>,
    ) -> Option<String> {
        let disk = self.store.current();
        let observed = self.observed.current();
        let (view, mixed) = disk.view();
        let (expected, pending) = self.expected_view();
        let saved = self.history.saved.values().copied().map(Write::from_action);
        for write in saved {
            if disk.local.get(&write.id) != Some(&write)
                || !disk.pending.values().any(|&queued| queued == write)
                    && self
                        .actual_decision(write, observed.images[write.target().index()])
                        .is_none()
            {
                return Some(format!(
                    "Invariant 1: saved action {} disappeared",
                    write.id
                ));
            }
        }
        if disk
            .pending
            .values()
            .any(|write| disk.local.get(&write.id) != Some(write))
        {
            return Some("Invariant 2: an intent has no matching local key".into());
        }
        let mut decided = BTreeSet::new();
        if self
            .history
            .decisions_through(self.history.last())
            .any(|d| !decided.insert(d.action.id))
        {
            return Some("Invariant 3: a write id was decided twice".into());
        }
        for part in Part::BOTH {
            let index = part.index();
            let source = self.history.at(observed.images[index]);
            let image = &disk.images[index];
            if image.cut != source.head {
                return Some("Invariant 6: a reader's image and cut disagree".into());
            }
            if image.rows != source.rows[index] {
                return Some("Invariant 7: confirmed rows differ from the server capture".into());
            }
            if let Some((before, event)) = previous {
                let floor = if matches!(event, Event::Cut(_)) {
                    before.store.durable()
                } else {
                    before.store.current()
                };
                if image.cut < floor.images[index].cut {
                    return Some("Invariant 8: installed cut regressed".into());
                }
            }
        }
        if !self.app_refused.is_subset(&disk.refused) {
            return Some("Invariant 10: a reported refusal disappeared".into());
        }
        if view
            .iter()
            .chain(&self.server.rows)
            .chain(disk.images.iter().map(|image| &image.rows))
            .any(|rows| rows.count as usize != rows.messages.len())
        {
            return Some("Invariant 11: a count does not match its rows".into());
        }
        if self.open && view != expected {
            return Some(format!(
                "Invariant {}: reference view {expected:?} differs from {view:?}",
                if pending { 4 } else { 5 }
            ));
        }
        if self.open
            && !pending
            && !self.history.contains_rows(&view)
            && (require_single_cut || !mixed)
        {
            return Some("Settled read: rows were never held together by the server".into());
        }
        None
    }

    fn atomic(&self, previous: Option<(&Self, &Event)>) -> Option<String> {
        if self.fault == Fault::LateEvidence
            && !matches!(previous, Some((before, Event::Cut(_))) if before.deferred.is_none())
        {
            return None;
        }
        for part in Part::BOTH {
            let index = part.index();
            let expected: BTreeMap<_, _> = self
                .history
                .decisions_through(self.observed.current().images[index])
                .filter(|decision| decision.action.mutation.target() == part)
                .map(|decision| (decision.action.id, decision.digest))
                .collect();
            if expected != self.store.current().images[index].members {
                return Some("Set and image: a cut retained rows whose membership evidence was in a later batch".into());
            }
        }
        None
    }
}

impl Model for World {
    type Event = Event;

    fn events(&self) -> Vec<Event> {
        let mut events = vec![];
        if !self.remote_b {
            events.push(Event::RemoteB);
        }
        for i in 0..self.submissions.len() {
            events.extend([Event::Arrive(i), Event::LoseSubmission(i)]);
            if self.submissions.len() == 1 {
                events.push(Event::DuplicateSubmission(i));
            }
        }
        if !self.open {
            events.push(Event::Reopen);
            return events;
        }
        let saved = self.store.current().local.len() as Number;
        if saved < 2 {
            events.push(Event::Save(saved + 1));
        }
        if self.submissions.len() < 2 {
            for (&number, write) in &self.store.current().pending {
                if !self.submissions.contains(write) {
                    events.push(Event::Offer(number));
                }
            }
        }
        for i in 0..self.responses.len() {
            events.extend([Event::Install(i), Event::LoseResponse(i)]);
            if self.responses.len() == 1 {
                events.push(Event::DuplicateResponse(i));
            }
        }
        if self.responses.len() < 2 {
            for part in Part::BOTH {
                events.push(Event::Capture(part));
            }
        }
        if self.store.relaxed_count() > 0 {
            events.push(Event::Certify);
            for keep in 0..self.store.relaxed_count() {
                events.push(Event::Cut(keep));
            }
        }
        if self.deferred.is_some() {
            events.push(Event::InstallEvidence);
        }
        events
    }

    fn apply(&mut self, event: &Event) {
        match *event {
            Event::Save(number) => self.save(number),
            Event::Offer(n) => self.submissions.push(self.store.current().pending[&n]),
            Event::Arrive(index) => self.arrive(index),
            Event::LoseSubmission(index) => {
                self.submissions.remove(index);
            }
            Event::DuplicateSubmission(index) => self.submissions.push(self.submissions[index]),
            Event::Capture(part) => self.capture(part),
            Event::Install(index) => {
                let capture = self.responses.remove(index);
                self.install(capture, false);
            }
            Event::LoseResponse(index) => {
                self.responses.remove(index);
            }
            Event::DuplicateResponse(index) => self.responses.push(self.responses[index].clone()),
            Event::RemoteB => {
                self.remote_b = true;
                self.server.cut += 1;
                self.server.rows[Part::B.index()].counter += 1;
                self.server.record(&mut self.history, None);
            }
            Event::Certify => {
                self.store.maintenance_complete();
                self.observed.maintenance_complete();
            }
            Event::Cut(keep) => {
                self.store.cut(keep);
                self.observed.cut(keep);
                self.open = false;
            }
            Event::Reopen => self.open = true,
            Event::InstallEvidence => {
                let capture = self.deferred.take().unwrap();
                self.install(capture, true);
            }
        }
    }

    fn violation(&self, previous: Option<(&Self, &Event)>) -> Option<String> {
        match self.check {
            Check::Existing | Check::Unmixed => {
                self.existing(self.check == Check::Unmixed, previous)
            }
            Check::OwnOrder => self.own_order(),
            Check::Atomic => self.atomic(previous),
        }
    }

    fn summary(&self) -> String {
        format!(
            "Server cuts: {}; server rows: {:?}; decisions: {:?}; installed cuts: {:?}; mixed: {}",
            self.server.cut,
            self.server.rows,
            self.history
                .decisions_through(self.history.last())
                .map(|d| (d.action.id, d.outcome))
                .collect::<Vec<_>>(),
            self.store
                .current()
                .images
                .each_ref()
                .map(|image| image.cut),
            self.store.current().view().1,
        )
    }
}

fn run(label: &str, check: Check, fault: Fault, depth: usize) {
    let result = bounded(World::new(check, fault), depth, 220_000);
    let search = result.search;
    println!(
        "{label}: depth {}, {} states{}",
        search.depth,
        search.states,
        if result.complete { "" } else { " (state cap)" },
    );
    if let Some(failure) = search.failure {
        println!("{failure}");
    }
}

pub(crate) fn sets() {
    run(
        "S existing (mixed allowed)",
        Check::Existing,
        Fault::None,
        11,
    );
    run("S existing (original)", Check::Unmixed, Fault::None, 11);
    run("S own order", Check::OwnOrder, Fault::None, 11);
    run("S set and image together", Check::Atomic, Fault::None, 11);
    run(
        "S late evidence seed",
        Check::Atomic,
        Fault::LateEvidence,
        11,
    );
    let mut repair = World::new(Check::OwnOrder, Fault::None);
    repair.wait_for_create = true;
    let repaired = bounded(repair, 11, 220_000);
    assert!(repaired.complete && repaired.search.failure.is_none());
    println!(
        "S with a create-before-edit dependency: depth {}, {} states",
        repaired.search.depth, repaired.search.states
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_images_and_order_probe() {
        let cases = [
            (Check::Existing, Fault::None, None),
            (Check::Unmixed, Fault::None, Some((6, "Settled read"))),
            (Check::OwnOrder, Fault::None, Some((4, "Own order"))),
            (
                Check::Atomic,
                Fault::LateEvidence,
                Some((7, "Set and image")),
            ),
        ];
        for (check, fault, expected) in cases {
            let search = bounded(World::new(check, fault), 8, 220_000);
            assert!(search.complete);
            assert_eq!(
                search.search.failure.as_ref().map(|failure| (
                    failure.trace.len(),
                    failure.reason.split(':').next().unwrap()
                )),
                expected
            );
        }
    }
}
