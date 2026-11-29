use crate::data::{
    Action, Decision, Inputs, Mutation, Number, Outcome, Part, Rows, WriteId, digest, evaluate,
};
use crate::oracle;
use crate::search::{self, Model};
use crate::store::{Commit, Durability, Store};
use std::collections::BTreeMap;
use std::fmt;

type Installation = u32;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Advertisement {
    installation: Installation,
    last_admitted: Number,
    ack: Number,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Packet {
    source: usize,
    claim: Advertisement,
    action: Action,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Reply {
    Forked,
    Decided,
    Gap,
    Outcome(Decision),
}

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
struct Ledger {
    decided: Number,
    ack: Number,
    retained: BTreeMap<Number, Decision>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Server {
    rows: [Rows; 2],
    head: u32,
    installations: BTreeMap<Installation, Ledger>,
    by_id: BTreeMap<WriteId, Decision>,
}

impl Server {
    fn new() -> Self {
        Self {
            rows: Rows::initial(),
            head: 0,
            installations: BTreeMap::new(),
            by_id: BTreeMap::new(),
        }
    }

    fn ack(&self, installation: Installation) -> Number {
        self.installations
            .get(&installation)
            .map_or(0, |ledger| ledger.ack)
    }

    fn validate(
        &mut self,
        claim: Advertisement,
        action: Option<Action>,
        ignore_regression: bool,
    ) -> bool {
        let ledger = self.installations.entry(claim.installation).or_default();
        // An outcome here is decided but unacknowledged. A number whose
        // outcome was collected has no retained digest to compare.
        let mismatch = action.is_some_and(|action| {
            ledger
                .retained
                .get(&action.number)
                .is_some_and(|d| operation_digest(action) != d.digest)
        });
        if mismatch
            || (!ignore_regression
                && (claim.ack < ledger.ack || claim.last_admitted < ledger.decided))
        {
            return false;
        }
        if claim.ack <= ledger.decided && claim.ack > ledger.ack {
            ledger.ack = claim.ack;
            ledger.retained.retain(|&number, _| number > claim.ack);
        }
        true
    }

    fn submit(&mut self, packet: Packet, ignore_regression: bool) -> (Reply, Option<Decision>) {
        let action = packet.action;
        if !self.validate(packet.claim, Some(action), ignore_regression) {
            return (Reply::Forked, None);
        }
        let ledger = self
            .installations
            .get_mut(&packet.claim.installation)
            .unwrap();
        if action.number <= ledger.ack {
            return (Reply::Decided, None);
        }
        if let Some(decision) = ledger.retained.get(&action.number) {
            return (Reply::Outcome(*decision), None);
        }
        if action.number != ledger.decided + 1 {
            return (Reply::Gap, None);
        }

        let digest = operation_digest(action);
        let (outcome, executed) = if let Some(old) = self.by_id.get(&action.id) {
            if old.digest != digest {
                return (Reply::Forked, None);
            }
            (old.outcome, false)
        } else {
            let evaluation = evaluate(&self.rows, action);
            if let Some(delta) = evaluation.delta {
                delta.apply(&mut self.rows[action.mutation.target().index()]);
            }
            (
                if evaluation.refused {
                    Outcome::Refused
                } else {
                    Outcome::Accepted
                },
                true,
            )
        };

        self.head += 1;
        let decision = Decision {
            action,
            digest,
            outcome,
            sequence: self.head,
        };
        ledger.decided = action.number;
        ledger.retained.insert(action.number, decision);
        if executed {
            self.by_id.insert(action.id, decision);
        }
        (Reply::Outcome(decision), executed.then_some(decision))
    }
}

fn operation_digest(action: Action) -> u64 {
    digest(&(action.id, action.mutation, action.pinned))
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Image {
    installation: Installation,
    last_admitted: Number,
    decided: Number,
    rows: [Rows; 2],
    pending: BTreeMap<Number, Action>,
}

impl Image {
    fn new(installation: Installation, rows: [Rows; 2]) -> Self {
        Self {
            installation,
            last_admitted: 0,
            decided: 0,
            rows,
            pending: BTreeMap::new(),
        }
    }

    fn admit(&mut self, mut action: Action) -> Action {
        self.last_admitted += 1;
        action.number = self.last_admitted;
        self.pending.insert(action.number, action);
        action
    }

    fn view(&self) -> [Rows; 2] {
        let mut rows = self.rows.clone();
        for &action in self.pending.values() {
            if let Some(delta) = evaluate(&rows, action).delta {
                delta.apply(&mut rows[action.mutation.target().index()]);
            }
        }
        rows
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Client {
    store: Store<Image>,
    told: BTreeMap<WriteId, Action>,
    forked: bool,
}

impl Client {
    fn new(image: Image) -> Self {
        Self {
            store: Store::new(image),
            told: BTreeMap::new(),
            forked: false,
        }
    }

    fn advertise(&self) -> Advertisement {
        let image = self.store.current();
        Advertisement {
            installation: image.installation,
            last_admitted: image.last_admitted,
            ack: self.store.durable().decided,
        }
    }
}

// The harness supplies the physical cut from the server observation. It does
// not use the number in the response to identify which write id was executed.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct World {
    server: Server,
    clients: [Option<Client>; 2],
    backup: Option<Client>,
    booted: bool,
    packets: Vec<Packet>,
    next_id: WriteId,
    next_installation: Installation,
    seen: Vec<[Rows; 2]>,
    observed: [Store<u32>; 2],
    copied_head: u32,
    decisions: Vec<Decision>,
    ignore_regression: bool,
}

#[derive(Clone, Copy, Debug)]
enum Event {
    Snapshot(Number),
    Boot {
        keep_original: bool,
        recorded_ack: Number,
    },
    Admit(usize, Part, Number),
    Offer(usize, Number),
    Deliver(usize),
    Sync(usize),
    Barrier(usize),
    Recover(usize),
}

impl World {
    fn new(ignore_regression: bool) -> Self {
        let server = Server::new();
        let initial = Client::new(Image::new(1, server.rows.clone()));
        Self {
            seen: vec![server.rows.clone()],
            server,
            clients: [Some(initial), None],
            backup: None,
            booted: false,
            packets: vec![],
            next_id: 1,
            next_installation: 2,
            observed: [Store::new(0), Store::new(0)],
            copied_head: 0,
            decisions: vec![],
            ignore_regression,
        }
    }

    fn client(&self, slot: usize) -> &Client {
        self.clients[slot].as_ref().unwrap()
    }

    fn client_mut(&mut self, slot: usize) -> &mut Client {
        self.clients[slot].as_mut().unwrap()
    }

    fn admission(&mut self, slot: usize, part: Part) {
        let id = self.next_id;
        self.next_id += 1;
        let cut = *self.observed[slot].current();
        self.observed[slot].commit(cut, Durability::Strict, Commit::Known);
        let client = self.client_mut(slot);
        let mut image = client.store.current().clone();
        let action = image.admit(Action {
            number: 0,
            id,
            mutation: Mutation::Increment(part),
            pinned: Inputs {
                message_id: id,
                body_tag: 1,
                generation: 1,
            },
        });
        client
            .store
            .commit(image, Durability::Strict, Commit::Known);
        client.told.insert(id, action);
    }

    fn delivery(&mut self, index: usize) {
        let packet = self.packets.remove(index);
        let old_head = self.server.head;
        let (reply, decision) = self.server.submit(packet, self.ignore_regression);
        if self.server.head != old_head {
            self.seen.push(self.server.rows.clone());
        }
        self.decisions.extend(decision);
        if reply == Reply::Forked
            && let Some(client) = &mut self.clients[packet.source]
            && client.store.current().installation == packet.claim.installation
        {
            client.forked = true;
        }
    }

    fn sync(&mut self, slot: usize) {
        let claim = self.client(slot).advertise();
        if !self.server.validate(claim, None, self.ignore_regression) {
            self.client_mut(slot).forked = true;
            return;
        }
        let decided = self.server.installations[&claim.installation].decided;
        let rows = self.server.rows.clone();
        self.observed[slot].commit(self.server.head, Durability::Relaxed, Commit::Known);
        let client = self.client_mut(slot);
        let mut image = client.store.current().clone();
        image.rows = rows;
        image.decided = decided;
        image.pending.retain(|&number, _| number > decided);
        client
            .store
            .commit(image, Durability::Relaxed, Commit::Known);
    }

    fn recover(&mut self, slot: usize) {
        let installation = self.next_installation;
        self.next_installation += 1;
        let mut image = Image::new(installation, self.server.rows.clone());
        let pending = &self.client(slot).store.current().pending;
        for &action in pending.values() {
            if !self.server.by_id.contains_key(&action.id) {
                image.admit(action);
            }
        }
        self.observed[slot].commit(self.server.head, Durability::Strict, Commit::Known);
        let client = self.client_mut(slot);
        client
            .store
            .commit(image, Durability::Strict, Commit::Known);
        client.forked = false;
    }
}

impl Model for World {
    type Event = Event;

    fn events(&self) -> Vec<Event> {
        let mut events = Vec::new();
        if !self.booted
            && let Some(original) = &self.clients[0]
        {
            if self.backup.is_none() {
                events.push(Event::Snapshot(original.store.durable().last_admitted));
            } else {
                for keep_original in [true, false] {
                    events.push(Event::Boot {
                        keep_original,
                        recorded_ack: self.server.ack(1),
                    });
                }
            }
        }
        for (slot, client) in self.clients.iter().enumerate() {
            let Some(client) = client else { continue };
            if client.forked {
                events.push(Event::Recover(slot));
                continue;
            }
            let image = client.store.current();
            if self.next_id <= 4 && image.pending.len() < 2 {
                events.extend(
                    Part::BOTH.map(|part| Event::Admit(slot, part, image.last_admitted + 1)),
                );
            }
            if self.packets.len() < 2 {
                events.extend(image.pending.keys().filter_map(|&number| {
                    (!self
                        .packets
                        .iter()
                        .any(|packet| packet.source == slot && packet.action.number == number))
                    .then_some(Event::Offer(slot, number))
                }));
            }
            events.push(Event::Sync(slot));
            if client.store.current() != client.store.durable() {
                events.push(Event::Barrier(slot));
            }
        }
        events.extend((0..self.packets.len()).map(Event::Deliver));
        events
    }

    fn apply(&mut self, event: &Event) {
        match *event {
            Event::Snapshot(_) => {
                let original = self.client(0);
                let strict = original.store.durable().clone();
                let mut copy = Client::new(strict);
                copy.told.clone_from(&original.told);
                self.copied_head = *self.observed[0].durable();
                self.backup = Some(copy);
            }
            Event::Boot { keep_original, .. } => {
                self.clients[1] = self.backup.take();
                self.observed[1] = Store::new(self.copied_head);
                if !keep_original {
                    self.clients[0] = None;
                }
                self.booted = true;
            }
            Event::Admit(slot, part, _) => self.admission(slot, part),
            Event::Offer(source, number) => {
                let client = self.client(source);
                self.packets.push(Packet {
                    source,
                    claim: client.advertise(),
                    action: client.store.current().pending[&number],
                });
            }
            Event::Deliver(index) => self.delivery(index),
            Event::Sync(slot) => self.sync(slot),
            Event::Barrier(slot) => {
                let cut = *self.observed[slot].current();
                self.observed[slot].commit(cut, Durability::Strict, Commit::Known);
                let client = self.client_mut(slot);
                let image = client.store.current().clone();
                client
                    .store
                    .commit(image, Durability::Strict, Commit::Known);
            }
            Event::Recover(slot) => self.recover(slot),
        }
    }

    fn violation(&self, _: Option<(&Self, &Event)>) -> Option<String> {
        for (slot, client) in self.clients.iter().enumerate() {
            let Some(client) = client else { continue };
            let image = client.store.current();
            let at = *self.observed[slot].current();
            let mut expected = self.seen[at as usize].clone();
            for &action in client.told.values() {
                let actual = self.decisions.iter().find(|d| d.action.id == action.id);
                if let Some(decision) = actual
                    && decision.sequence <= at
                {
                    continue;
                }
                if !image
                    .pending
                    .values()
                    .any(|pending| pending.id == action.id)
                    && actual.is_none()
                {
                    return Some(format!(
                        "Invariant 1: replica {slot} retired saved write id {} on prefix {} without any decision for that write id",
                        action.id, image.decided
                    ));
                }
                oracle::replay(&mut expected, action);
            }
            let view = image.view();
            if view != expected {
                return Some(format!(
                    "Invariant 4: replica {slot} shows {view:?} but the decision history requires {expected:?}"
                ));
            }
        }
        None
    }

    fn summary(&self) -> String {
        format!(
            "server={:?}\nclients={:?}\nactual decisions={:?}",
            self.server.rows, self.clients, self.decisions
        )
    }
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Snapshot(last) => write!(f, "Copy original strict image at last_admitted {last}"),
            Self::Boot {
                keep_original,
                recorded_ack,
            } => write!(
                f,
                "Open copied image (original continues: {keep_original}, server ack {recorded_ack})"
            ),
            Self::Admit(slot, part, number) => {
                write!(f, "Replica {slot} saves increment of {part:?} as #{number}")
            }
            Self::Offer(slot, number) => write!(
                f,
                "Replica {slot} sends #{number} with L and acknowledgement"
            ),
            Self::Deliver(index) => write!(f, "Deliver and answer submission in slot {index}"),
            Self::Sync(slot) => write!(f, "Replica {slot} requests and installs sync, if accepted"),
            Self::Barrier(slot) => write!(f, "Replica {slot} strictly covers its installed state"),
            Self::Recover(slot) => write!(
                f,
                "Replica {slot} takes a new installation id and resolves by write id"
            ),
        }
    }
}

pub(crate) fn reading() {
    // The acknowledged subset isolates the review's original bug from the
    // equal-frontier ambiguity in the general candidate.
    let acknowledged = |event: &Event| match event {
        Event::Snapshot(last) => *last == 0,
        Event::Boot { recorded_ack, .. } => *recorded_ack > 0,
        Event::Admit(_, Part::A, number) => *number == 1,
        Event::Admit(..) => false,
        _ => true,
    };
    let clean = search::explore_where(World::new(false), 12, acknowledged);
    println!(
        "Candidate, previously acknowledged subset: depth {}, {} clean states",
        clean.depth, clean.states
    );
    if let Some(failure) = clean.failure {
        panic!("Clean model failed in acknowledged subset\n{failure}");
    }
    let seed = search::explore_where(World::new(true), 12, acknowledged);
    let failure = seed.failure.expect("the pre-forking defect escaped");
    println!(
        "Ignore regressed request: depth {}, {} states\n{failure}",
        seed.depth, seed.states
    );
    assert!(failure.reason.starts_with("Invariant 1"));

    let candidate = search::explore(World::new(false), 9);
    let failure = candidate
        .failure
        .expect("the candidate is ambiguous before acknowledgement");
    println!(
        "Unseeded proposed client-restore rule: depth {}, {} states\n{failure}",
        candidate.depth, candidate.states
    );
    assert!(failure.reason.starts_with("Invariant 1"));
}

#[cfg(test)]
mod tests {
    #[test]
    fn copied_store_fork_detection_and_equal_frontier_counterexample() {
        super::reading();
    }
}
