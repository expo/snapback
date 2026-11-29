pub(crate) mod collision;

use crate::data::{
    Action, Decision, Inputs, Mutation, Number, Outcome, Part, Rows, WriteId, digest, evaluate,
};
use crate::oracle;
use crate::search::{self, Model};
use crate::store::{Commit, Durability, Store};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

type Installation = u32;
const INCARNATION: u32 = 1;
const PACKETS: usize = 3;
const SEARCH_STATES: usize = 1_250_000;

// The tuple (installation, incarnation, list of write ids) represents
// recursively pairing the root and each subsequent write id, without collisions.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Chain {
    installation: Installation,
    incarnation: u32,
    ids: Vec<WriteId>,
}

impl Chain {
    fn root(installation: Installation, incarnation: u32, defect: Defect) -> Self {
        Self {
            installation,
            incarnation: if defect == Defect::UnscopedRoot {
                0
            } else {
                incarnation
            },
            ids: vec![],
        }
    }

    fn extend(&self, id: WriteId) -> Self {
        let mut next = self.clone();
        next.ids.push(id);
        next
    }

    fn through(&self, number: Number) -> Option<Self> {
        Some(Self {
            ids: self.ids.get(..number as usize)?.to_vec(),
            ..*self
        })
    }

    fn number(&self) -> Number {
        self.ids.len() as Number
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Defect {
    None,
    RetireBlindly,
    DecideBlindly,
    KeepInstallation,
    ChangeWriteId,
    DropWriteRecord,
    UnscopedRoot,
    UserWideSync,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Answer {
    Forked,
    Decided,
    Gap,
    Outcome(Outcome),
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Frontier {
    installation: Installation,
    decided: Number,
    chain: Chain,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Request {
    slot: usize,
    installation: Installation,
    ack: Number,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum Packet {
    Submit {
        request: Request,
        action: Action,
        chain: Chain,
    },
    Reply {
        slot: usize,
        frontier: Frontier,
        answer: Answer,
    },
    Sync {
        slot: usize,
        frontier: Frontier,
        cut: u32,
        rows: [Rows; 2],
    },
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Ledger {
    chain: Chain,
    ack: Number,
    retained: BTreeMap<Number, Outcome>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Server {
    incarnation: u32,
    rows: [Rows; 2],
    head: u32,
    installations: BTreeMap<Installation, Ledger>,
    by_id: BTreeMap<WriteId, Decision>,
}

impl Server {
    fn new() -> Self {
        Self {
            incarnation: INCARNATION,
            rows: Rows::initial(),
            head: 0,
            installations: BTreeMap::new(),
            by_id: BTreeMap::new(),
        }
    }

    fn ledger(&mut self, request: &Request, defect: Defect) -> &mut Ledger {
        let ledger = self
            .installations
            .entry(request.installation)
            .or_insert_with(|| Ledger {
                chain: Chain::root(request.installation, self.incarnation, defect),
                ack: 0,
                retained: BTreeMap::new(),
            });
        if request.ack > ledger.ack && request.ack <= ledger.chain.number() {
            ledger.ack = request.ack;
            ledger.retained.retain(|&number, _| number > request.ack);
            if defect == Defect::DropWriteRecord {
                for id in &ledger.chain.ids[..request.ack as usize] {
                    self.by_id.remove(id);
                }
            }
        }
        ledger
    }

    fn frontier(&mut self, request: &Request, defect: Defect) -> Frontier {
        let chain = self.ledger(request, defect).chain.clone();
        Frontier {
            installation: request.installation,
            decided: chain.number(),
            chain,
        }
    }

    fn submit(
        &mut self,
        request: &Request,
        action: Action,
        submitted: Chain,
        defect: Defect,
    ) -> (Answer, Option<Decision>) {
        let ledger = self.ledger(request, defect);
        let decided = ledger.chain.number();
        // @ref LLP 3000.043#14-open-questions — ACK can release outcomes, but is not copy evidence.
        if action.number <= decided {
            if defect != Defect::DecideBlindly
                && ledger.chain.through(action.number).as_ref() != Some(&submitted)
            {
                return (Answer::Forked, None);
            }
            return (
                ledger
                    .retained
                    .get(&action.number)
                    .map_or(Answer::Decided, |&outcome| Answer::Outcome(outcome)),
                None,
            );
        }
        if action.number != decided + 1 {
            return (Answer::Gap, None);
        }
        if ledger.chain.extend(action.id) != submitted {
            return (Answer::Forked, None);
        }

        let digest = digest(&(action.id, action.mutation, action.pinned));
        let (outcome, executed) = if let Some(old) = self.by_id.get(&action.id) {
            assert_eq!(old.digest, digest);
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
            written: if outcome == Outcome::Accepted {
                action.mutation.writes()
            } else {
                [false; 2]
            },
        };
        let ledger = self.installations.get_mut(&request.installation).unwrap();
        ledger.chain = submitted;
        ledger.retained.insert(action.number, outcome);
        if executed {
            self.by_id.insert(action.id, decision);
        }
        (Answer::Outcome(outcome), executed.then_some(decision))
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Intent {
    action: Action,
    chain: Chain,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Image {
    chain: Chain,
    decided: Number,
    cut: u32,
    rows: [Rows; 2],
    pending: BTreeMap<Number, Intent>,
}

impl Image {
    fn new(
        installation: Installation,
        incarnation: u32,
        cut: u32,
        rows: [Rows; 2],
        defect: Defect,
    ) -> Self {
        Self {
            chain: Chain::root(installation, incarnation, defect),
            decided: 0,
            cut,
            rows,
            pending: BTreeMap::new(),
        }
    }

    fn admit(&mut self, mut action: Action) -> Action {
        self.chain = self.chain.extend(action.id);
        action.number = self.chain.number();
        self.pending.insert(
            action.number,
            Intent {
                action,
                chain: self.chain.clone(),
            },
        );
        action
    }

    fn view(&self) -> [Rows; 2] {
        let mut rows = self.rows.clone();
        for intent in self.pending.values() {
            let action = intent.action;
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
    forked: bool,
}

impl Client {
    fn new(image: Image) -> Self {
        Self {
            store: Store::new(image),
            forked: false,
        }
    }

    fn request(&self, slot: usize) -> Request {
        Request {
            slot,
            installation: self.store.current().chain.installation,
            ack: self.store.durable().decided,
        }
    }

    fn compare(&mut self, frontier: &Frontier, defect: Defect) -> bool {
        let local = &self.store.current().chain;
        if self.forked || local.installation != frontier.installation {
            return false;
        }
        if defect != Defect::RetireBlindly
            && local.through(frontier.decided).as_ref() != Some(&frontier.chain)
        {
            self.forked = true;
            return false;
        }
        true
    }

    fn install(&mut self, frontier: &Frontier, cut: u32, rows: [Rows; 2]) -> Option<Vec<WriteId>> {
        let current = self.store.current();
        if cut < current.cut || (cut == current.cut && frontier.decided == current.decided) {
            return None;
        }
        let mut image = current.clone();
        image.rows = rows;
        image.cut = cut;
        image.decided = frontier.decided;
        let mut settled = Vec::new();
        image.pending.retain(|&number, intent| {
            if number <= frontier.decided {
                settled.push(intent.action.id);
                false
            } else {
                true
            }
        });
        self.store.commit(image, Durability::Relaxed, Commit::Known);
        Some(settled)
    }
}

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
struct AppHistory {
    cut: u32,
    strict_cut: u32,
    saved: BTreeMap<WriteId, Action>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Backup {
    client: Client,
    app: AppHistory,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ServerCut {
    rows: [Rows; 2],
    advanced: Option<(Installation, WriteId)>,
    decision: Option<Decision>,
}

// Observations of wire traffic and app notifications are distinct from client
// state. The checker only calls the client's view to obtain the actual rows.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct World {
    server: Server,
    clients: [Option<Client>; 2],
    app: [AppHistory; 2],
    backup: Option<Backup>,
    booted: bool,
    packets: Vec<Packet>,
    next_id: WriteId,
    next_installation: Installation,
    history: Arc<Vec<ServerCut>>,
    defect: Defect,
    fault: Option<&'static str>,
    root_probe: Option<(Chain, Option<Chain>)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Event {
    Snapshot,
    Boot { keep_original: bool },
    Admit(usize, Part),
    Offer(usize, Number),
    Submit(usize),
    Receive(usize),
    Duplicate(usize),
    Lose(usize),
    Sync(usize),
    SendSync(usize),
    Barrier(usize),
    Recover(usize),
    Rebase,
}

impl World {
    fn new(defect: Defect) -> Self {
        let server = Server::new();
        let initial = Client::new(Image::new(1, INCARNATION, 0, server.rows.clone(), defect));
        Self {
            history: Arc::new(vec![ServerCut {
                rows: server.rows.clone(),
                advanced: None,
                decision: None,
            }]),
            server,
            clients: [Some(initial), None],
            app: Default::default(),
            backup: None,
            booted: false,
            packets: vec![],
            next_id: 1,
            next_installation: 2,
            defect,
            fault: None,
            root_probe: None,
        }
    }

    fn root_probe(defect: Defect) -> Self {
        let mut world = Self::new(defect);
        let Packet::Sync { frontier, .. } = world.sync(0) else {
            unreachable!()
        };
        world.root_probe = Some((frontier.chain, None));
        world
    }

    fn independent(collision: bool, defect: Defect) -> Self {
        let mut world = Self::new(defect);
        let installation = if collision { 1 } else { 2 };
        world.clients[1] = Some(Client::new(Image::new(
            installation,
            INCARNATION,
            0,
            world.server.rows.clone(),
            defect,
        )));
        world.booted = true;
        world.next_installation = 3;
        world
    }

    fn client(&self, slot: usize) -> &Client {
        self.clients[slot].as_ref().unwrap()
    }

    fn client_mut(&mut self, slot: usize) -> &mut Client {
        self.clients[slot].as_mut().unwrap()
    }

    fn decision(&self, id: WriteId) -> Option<Decision> {
        self.history
            .iter()
            .find_map(|cut| cut.decision.filter(|d| d.action.id == id))
    }

    fn settled(&mut self, ids: Vec<WriteId>, cut: u32) {
        if ids
            .into_iter()
            .any(|id| self.decision(id).is_none_or(|d| d.sequence > cut))
        {
            self.fault = Some("Invariant 1: app settlement without that write id at the cut");
        }
    }

    fn admission(&mut self, slot: usize, part: Part) {
        let id = self.next_id;
        self.next_id += 1;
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
        self.app[slot].saved.insert(id, action);
        self.app[slot].strict_cut = self.app[slot].cut;
    }

    fn receive(&mut self, packet: Packet) {
        let defect = self.defect;
        match packet {
            Packet::Sync {
                slot,
                frontier,
                cut,
                rows,
            } => {
                if let Some(client) = &mut self.clients[slot]
                    && client.compare(&frontier, defect)
                    && let Some(settled) = client.install(&frontier, cut, rows)
                {
                    self.app[slot].cut = cut;
                    self.settled(settled, cut);
                }
            }
            Packet::Reply { slot, frontier, .. } => {
                // Early notice carries a frontier but none of the rows it describes.
                if let Some(client) = &mut self.clients[slot] {
                    client.compare(&frontier, defect);
                }
            }
            Packet::Submit { .. } => unreachable!(),
        }
    }

    fn submit(&mut self, index: usize) {
        let Packet::Submit {
            request,
            action,
            chain,
        } = self.packets.remove(index)
        else {
            unreachable!()
        };
        let mut decided = self.history.iter().filter_map(|cut| {
            cut.advanced
                .filter(|&(installation, _)| installation == request.installation)
                .map(|(_, id)| id)
        });
        let number = action.number as usize;
        let mismatch = decided.clone().count() >= number
            && (!chain.ids.iter().copied().eq(decided.by_ref().take(number))
                || chain.installation != request.installation
                || chain.incarnation != self.server.incarnation);
        let previous = self.server.head;
        let (answer, decision) = self.server.submit(&request, action, chain, self.defect);
        if mismatch && answer != Answer::Forked {
            self.fault = Some("Decided reply accepted the wrong chain");
        }
        if self.server.head != previous {
            if let Some(decision) = decision
                && self.decision(decision.action.id).is_some()
            {
                self.fault = Some("Invariant 3: the server executed a write id twice");
            }
            Arc::make_mut(&mut self.history).push(ServerCut {
                rows: self.server.rows.clone(),
                advanced: Some((request.installation, action.id)),
                decision,
            });
        }
        let frontier = self.server.frontier(&request, self.defect);
        self.packets.push(Packet::Reply {
            slot: request.slot,
            frontier,
            answer,
        });
    }

    fn sync(&mut self, slot: usize) -> Packet {
        let request = self.client(slot).request(slot);
        let mut frontier = self.server.frontier(&request, self.defect);
        if self.defect == Defect::UserWideSync
            && let Some(ledger) = self
                .server
                .installations
                .values()
                .max_by_key(|l| l.chain.number())
        {
            frontier.decided = ledger.chain.number();
            frontier.chain.ids.clone_from(&ledger.chain.ids);
        }
        let decided = self
            .history
            .iter()
            .filter(|cut| {
                cut.advanced
                    .is_some_and(|(installation, _)| installation == request.installation)
            })
            .count();
        if frontier.decided as usize != decided {
            self.fault = Some("Sync advertised another installation's decided prefix");
        }
        Packet::Sync {
            slot,
            frontier,
            cut: self.server.head,
            rows: self.server.rows.clone(),
        }
    }

    fn recover(&mut self, slot: usize) {
        let old = self.client(slot).request(slot).installation;
        let installation = if self.defect == Defect::KeepInstallation {
            old
        } else {
            self.next_installation
        };
        self.next_installation += 1;
        let cut = self.server.head;
        let mut image = Image::new(
            installation,
            self.server.incarnation,
            cut,
            self.server.rows.clone(),
            self.defect,
        );
        let pending: Vec<_> = self
            .client(slot)
            .store
            .current()
            .pending
            .values()
            .map(|intent| intent.action)
            .collect();
        let mut retired = Vec::new();
        for mut action in pending {
            if self.server.by_id.contains_key(&action.id) {
                retired.push(action.id);
            } else {
                if self.defect == Defect::ChangeWriteId {
                    action.id = self.next_id;
                    self.next_id += 1;
                }
                image.admit(action);
            }
        }
        let client = self.client_mut(slot);
        client
            .store
            .commit(image, Durability::Strict, Commit::Known);
        client.forked = false;
        self.app[slot].cut = cut;
        self.app[slot].strict_cut = cut;
        self.settled(retired, cut);
        if old == installation {
            self.fault = Some("Fork recovery reused the installation id");
        }
    }

    fn offer(&self, slot: usize, intent: &Intent) -> Packet {
        Packet::Submit {
            request: self.client(slot).request(slot),
            action: intent.action,
            chain: intent.chain.clone(),
        }
    }
}

pub(crate) fn installations() {
    search::check_clean(
        "distinct installations of one user",
        World::independent(false, Defect::None),
        8,
    );
    search::check_seed(
        "use the user's prefix across installations",
        World::independent(false, Defect::UserWideSync),
        8,
        "Sync advertised another installation",
    );
    search::check_clean(
        "independent installations with colliding ids",
        World::independent(true, Defect::None),
        8,
    );
    search::check_seed(
        "retire by number after an installation id collision",
        World::independent(true, Defect::RetireBlindly),
        8,
        "Invariant 1",
    );
    let mut world = World::independent(true, Defect::None);
    use Event::*;
    for event in [
        Admit(0, Part::A),
        Admit(1, Part::A),
        Offer(0, 1),
        Offer(1, 1),
        Submit(0),
        Submit(0),
        Receive(1),
        Recover(1),
        Offer(1, 1),
        Submit(1),
        Sync(0),
        Sync(1),
        Receive(0),
        Receive(0),
    ] {
        step(&mut world, event);
    }
    assert_eq!(world.server.rows[0].counter, 12);
    assert!(world.packets.is_empty());
    for client in world.clients.iter().flatten() {
        assert!(client.store.current().pending.is_empty());
        assert_eq!(client.store.current().view(), world.server.rows);
    }
}

impl Model for World {
    type Event = Event;

    fn events(&self) -> Vec<Event> {
        if let Some((_, after)) = &self.root_probe {
            return if after.is_none() {
                vec![Event::Rebase]
            } else {
                vec![]
            };
        }
        let mut events = Vec::new();
        if !self.booted {
            if self.backup.is_none() {
                events.push(Event::Snapshot);
            } else {
                events.extend([true, false].map(|keep_original| Event::Boot { keep_original }));
            }
        }
        for (slot, client) in self.clients.iter().enumerate() {
            let Some(client) = client else { continue };
            if client.forked {
                events.push(Event::Recover(slot));
                continue;
            }
            let image = client.store.current();
            if self.next_id <= 3 && image.pending.len() < 2 {
                events.extend(Part::BOTH.map(|part| Event::Admit(slot, part)));
            }
            if self.packets.len() < PACKETS {
                events.extend(image.pending.iter().filter_map(|(&number, intent)| {
                    (!self.packets.contains(&self.offer(slot, intent)))
                        .then_some(Event::Offer(slot, number))
                }));
                events.push(Event::SendSync(slot));
            }
            events.push(Event::Sync(slot));
            if client.store.current() != client.store.durable() {
                events.push(Event::Barrier(slot));
            }
        }
        for (index, packet) in self.packets.iter().enumerate() {
            events.push(match packet {
                Packet::Submit { .. } => Event::Submit(index),
                _ => Event::Receive(index),
            });
            events.push(Event::Lose(index));
            if self.packets.len() < PACKETS {
                events.push(Event::Duplicate(index));
            }
        }
        events
    }

    fn apply(&mut self, event: &Event) {
        match *event {
            Event::Snapshot => {
                let client = Client::new(self.client(0).store.durable().clone());
                let mut app = self.app[0].clone();
                app.cut = app.strict_cut;
                self.backup = Some(Backup { client, app });
            }
            Event::Boot { keep_original } => {
                let backup = self.backup.take().unwrap();
                self.clients[1] = Some(backup.client);
                self.app[1] = backup.app;
                if !keep_original {
                    self.clients[0] = None;
                }
                self.booted = true;
            }
            Event::Admit(slot, part) => self.admission(slot, part),
            Event::Offer(slot, number) => {
                let intent = &self.client(slot).store.current().pending[&number];
                let packet = self.offer(slot, intent);
                if !self.app[slot].saved.contains_key(&intent.action.id) {
                    self.fault = Some("Invariant 1: fork recovery sent a different write id");
                }
                self.packets.push(packet);
            }
            Event::Submit(index) => self.submit(index),
            Event::Receive(index) => {
                let packet = self.packets.remove(index);
                self.receive(packet);
            }
            Event::Duplicate(index) => self.packets.push(self.packets[index].clone()),
            Event::Lose(index) => {
                self.packets.remove(index);
            }
            Event::Sync(slot) => {
                let packet = self.sync(slot);
                self.receive(packet);
            }
            Event::SendSync(slot) => {
                let packet = self.sync(slot);
                self.packets.push(packet);
            }
            Event::Barrier(slot) => {
                let client = self.client_mut(slot);
                let image = client.store.current().clone();
                client
                    .store
                    .commit(image, Durability::Strict, Commit::Known);
                self.app[slot].strict_cut = self.app[slot].cut;
            }
            Event::Recover(slot) => self.recover(slot),
            Event::Rebase => {
                self.server.incarnation += 1;
                self.server.installations.clear();
                self.clients[0] = Some(Client::new(Image::new(
                    1,
                    self.server.incarnation,
                    0,
                    self.server.rows.clone(),
                    self.defect,
                )));
                let Packet::Sync { frontier, .. } = self.sync(0) else {
                    unreachable!()
                };
                self.root_probe.as_mut().unwrap().1 = Some(frontier.chain);
            }
        }
    }

    fn violation(&self, _: Option<(&Self, &Event)>) -> Option<String> {
        if let Some(fault) = self.fault {
            return Some(fault.to_owned());
        }
        if let Some((before, Some(after))) = &self.root_probe
            && before == after
        {
            return Some("Chain root aliases an earlier server incarnation".to_owned());
        }
        for (slot, client) in self.clients.iter().enumerate() {
            let Some(client) = client else { continue };
            let app = &self.app[slot];
            let mut expected = self.history[app.cut as usize].rows.clone();
            for &action in app.saved.values() {
                if self
                    .decision(action.id)
                    .is_none_or(|d| d.sequence > app.cut)
                {
                    oracle::replay(&mut expected, action);
                }
            }
            let view = client.store.current().view();
            if view != expected {
                return Some(format!(
                    "Invariant 4: replica {slot} shows {view:?} but history at cut {} with the app's saved actions requires {expected:?}",
                    app.cut
                ));
            }
        }
        None
    }

    fn summary(&self) -> String {
        format!(
            "server={:?}\nreplicas={:?}\nwire={:?}",
            self.server, self.clients, self.packets
        )
    }
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Snapshot => write!(f, "Copy original strict image"),
            Self::Boot { keep_original } => {
                write!(f, "Open backup (original continues: {keep_original})")
            }
            Self::Admit(slot, part) => write!(f, "Replica {slot} saves an action on {part:?}"),
            Self::Offer(slot, number) => {
                write!(f, "Replica {slot} offers its saved action {number}")
            }
            Self::Submit(index) => write!(
                f,
                "Server receives submission at queue slot {index} and sends reply"
            ),
            Self::Receive(index) => write!(f, "Deliver response at queue slot {index}"),
            Self::Duplicate(index) => write!(f, "Duplicate packet at queue slot {index}"),
            Self::Lose(index) => write!(f, "Lose packet at queue slot {index}"),
            Self::Sync(slot) => write!(f, "Replica {slot} syncs"),
            Self::SendSync(slot) => write!(f, "Capture and queue sync for replica {slot}"),
            Self::Barrier(slot) => write!(f, "Replica {slot} strictly covers its installed view"),
            Self::Recover(slot) => {
                write!(f, "Replica {slot} settles its pending actions by write id")
            }
            Self::Rebase => write!(
                f,
                "Compare the same installation's roots across an incarnation change"
            ),
        }
    }
}

pub(crate) fn reading() {
    equal_frontier();
    reordered();
    let run = search::bounded(World::new(Defect::None), 11, SEARCH_STATES);
    let clean = run.search;
    println!(
        "Backup alphabet: depth {}, {} states (complete: {})",
        clean.depth, clean.states, run.complete,
    );
    if let Some(failure) = clean.failure {
        panic!("Unseeded chain rule failed\n{failure}");
    }
    for (defect, check) in [
        (Defect::RetireBlindly, "Invariant 1: app settlement"),
        (Defect::DecideBlindly, "Decided reply"),
        (Defect::KeepInstallation, "Fork recovery reused"),
        (Defect::ChangeWriteId, "Invariant 1: fork recovery"),
        (Defect::DropWriteRecord, "Invariant 4"),
        (Defect::UnscopedRoot, "Chain root"),
    ] {
        let focus = |event: &Event| {
            !matches!(event, Event::Admit(_, Part::B))
                && (defect != Defect::DropWriteRecord
                    || !matches!(event, Event::SendSync(_) | Event::Duplicate(_)))
        };
        let seed = if defect == Defect::UnscopedRoot {
            let probe = search::explore(World::root_probe(Defect::None), 1);
            assert!(probe.failure.is_none());
            println!(
                "Clean incarnation probe: depth {}, {} states",
                probe.depth, probe.states
            );
            search::explore(World::root_probe(defect), 1)
        } else {
            search::bounded_where(World::new(defect), 12, SEARCH_STATES, focus).search
        };
        let failure = seed.failure.expect("hash-chain seed escaped");
        println!(
            "{defect:?}: depth {}, {} states\n{failure}",
            seed.depth, seed.states
        );
        assert!(failure.reason.starts_with(check), "{failure}");
    }
}

fn step(world: &mut World, event: Event) {
    assert!(world.events().contains(&event), "disabled event {event}");
    let before = world.clone();
    world.apply(&event);
    if let Some(reason) = world.violation(Some((&before, &event))) {
        panic!("{event}: {reason}\n{}", world.summary());
    }
}

fn equal_frontier() {
    use Event::*;
    let mut world = World::new(Defect::None);
    for event in [
        Snapshot,
        Boot {
            keep_original: true,
        },
        Admit(0, Part::A),
        Offer(0, 1),
        Admit(1, Part::A),
        Submit(0),
        Sync(1),
        Recover(1),
        Offer(1, 1),
        Submit(1),
        Sync(1),
        Sync(0),
        Receive(0),
        Receive(0),
    ] {
        step(&mut world, event);
        println!("{event}: {}", world.compact());
    }
    assert_eq!(world.server.rows[0].counter, 12);
    assert!(world.decision(1).is_some() && world.decision(2).is_some());
    assert!(world.packets.is_empty());
    for client in world.clients.iter().flatten() {
        assert!(client.store.current().pending.is_empty());
        assert_eq!(client.store.current().view(), world.server.rows);
    }
}

fn reordered() {
    use Event::*;
    let mut world = World::new(Defect::None);
    for event in [
        Admit(0, Part::A),
        Offer(0, 1),
        Submit(0),
        Offer(0, 1),
        SendSync(0),
        Receive(2),
        Admit(0, Part::A),
        Sync(0),
        Submit(1),
    ] {
        step(&mut world, event);
        println!("{event}: {}", world.compact());
    }
    assert!(matches!(
        world.packets.last(),
        Some(Packet::Reply {
            answer: Answer::Decided,
            ..
        })
    ));
}

impl World {
    fn compact(&self) -> String {
        format!(
            "A={} ledgers={:?} replicas={:?}",
            self.server.rows[0].counter,
            self.server
                .installations
                .iter()
                .map(|(&install, ledger)| (install, &ledger.chain.ids, ledger.ack))
                .collect::<Vec<_>>(),
            self.clients
                .each_ref()
                .map(|client| client.as_ref().map(|client| {
                    let image = client.store.current();
                    (
                        image.chain.installation,
                        image
                            .pending
                            .values()
                            .map(|i| i.action.id)
                            .collect::<Vec<_>>(),
                        client.forked,
                        image.view()[0].counter,
                    )
                }))
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn copied_store_hash_chain() {
        super::reading();
    }

    #[test]
    fn same_user_installations_have_independent_prefixes() {
        super::installations();
    }
}
