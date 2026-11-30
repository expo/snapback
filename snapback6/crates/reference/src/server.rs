use crate::{
    Chain, Check, Edit, Rows, Verdict, WriteId, require,
    wire::{Entry, Peer, Reply, Request},
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Turn {
    Complete,
    BeforeAcknowledgement,
    AfterAcknowledgement,
    BetweenDecisions(u8),
    AfterDecision,
    OtherBeforeSnapshot(Edit),
    AfterSnapshot,
    BeforeExposure,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServerError {
    InvalidPacket,
    WrongPeer,
    WrongBase,
    TooManyChanges,
    Exhausted,
    Interrupted,
    OtherWriterRefused(u8),
}

#[derive(Clone, Default)]
struct Ledger {
    decided: Vec<(Entry, Verdict, bool)>,
    ack: u64,
}

impl Ledger {
    fn frontier(&self) -> u64 {
        self.decided.len() as u64
    }

    fn chain(&self, at: u64, peer: Peer) -> Chain {
        if at == 0 {
            peer.origin()
        } else {
            self.decided[(at - 1) as usize].0.chain
        }
    }

    fn validate(&self, peer: Peer, request: &Request) -> Result<u8, ServerError> {
        let Some(first) = request.entries.first() else {
            return Ok(0);
        };
        let mut through = first
            .number
            .checked_sub(1)
            .ok_or(ServerError::InvalidPacket)?;
        if through > self.frontier() {
            return Ok(1);
        }
        let mut chain = self.chain(through, peer);
        for entry in &request.entries {
            if through.checked_add(1) != Some(entry.number) {
                return Ok(1);
            }
            if !entry.matches(chain)
                || self
                    .decided
                    .get(through as usize)
                    .is_some_and(|(old, _, _)| old != entry)
            {
                return Ok(2);
            }
            through = entry.number;
            chain = entry.chain;
        }
        Ok(0)
    }

    fn covered<'a>(
        &'a self,
        request: &'a Request,
    ) -> impl Iterator<Item = &'a (Entry, Verdict, bool)> {
        self.decided.iter().filter(|(entry, _, _)| {
            entry.number > self.ack
                || request
                    .entries
                    .iter()
                    .any(|item| item.number == entry.number)
        })
    }
}

pub(crate) struct Snapshot {
    peer: Peer,
    base: u64,
    tag: u8,
    revision: u64,
    frontier: u64,
    chain: Chain,
    required: BTreeSet<String>,
    outcomes: Vec<(u64, Verdict)>,
}

#[derive(Clone)]
pub(crate) struct Server {
    incarnation: u64,
    peers: BTreeMap<[u8; 16], Ledger>,
    pub rows: Rows,
    revision: u64,
    changed: BTreeMap<String, u64>,
    ids: BTreeMap<WriteId, (Chain, Verdict)>,
    labels: BTreeMap<u64, u64>,
}

impl Server {
    pub fn new(peer: Peer) -> Self {
        Self {
            incarnation: peer.0,
            peers: BTreeMap::from([(peer.1, Ledger::default())]),
            rows: Rows::new(),
            revision: 0,
            changed: BTreeMap::new(),
            ids: BTreeMap::new(),
            labels: BTreeMap::from([(0, 0)]),
        }
    }

    pub fn register(&mut self, id: [u8; 16]) {
        self.peers.entry(id).or_default();
    }

    pub fn is_at(&self, cut: u64) -> bool {
        self.labels.get(&cut) == Some(&self.revision)
    }

    pub fn other(&mut self, edit: &Edit) -> Result<(), ServerError> {
        let verdict = edit.apply(&mut self.rows, true);
        if let Verdict::Refused(reason) = verdict {
            return Err(ServerError::OtherWriterRefused(reason));
        }
        if verdict == Verdict::Wrote {
            self.revision += 1;
            self.changed.insert(edit.id().into(), self.revision);
        }
        Ok(())
    }

    pub fn expected(&mut self, bytes: &[u8], turn: Turn) -> Result<Snapshot, ServerError> {
        if turn == Turn::BeforeAcknowledgement {
            return Err(ServerError::Interrupted);
        }
        let (peer, request) = Request::decode(bytes).map_err(|_| ServerError::InvalidPacket)?;
        let mut ledger = self.peers.remove(&peer.1).ok_or(ServerError::WrongPeer)?;
        let expected = self.expected_for(peer, &mut ledger, &request, turn);
        self.peers.insert(peer.1, ledger);
        expected
    }

    fn expected_for(
        &mut self,
        peer: Peer,
        ledger: &mut Ledger,
        request: &Request,
        turn: Turn,
    ) -> Result<Snapshot, ServerError> {
        if peer.0 != self.incarnation {
            return Err(ServerError::WrongPeer);
        }
        let base = *self
            .labels
            .get(&request.base)
            .ok_or(ServerError::WrongBase)?;
        if request.ack > ledger.frontier() || request.ack > request.base {
            return Err(ServerError::WrongBase);
        }
        let tag = ledger.validate(peer, request)?;
        if tag != 0 {
            if turn != Turn::Complete && !matches!(turn, Turn::OtherBeforeSnapshot(_)) {
                return Err(ServerError::Interrupted);
            }
            return Ok(self.snapshot(peer, request, ledger, tag, base));
        }

        let prior = ledger.frontier();
        let fresh = request.entries.iter().filter(|entry| entry.number > prior);
        let ack = ledger.ack.max(request.ack);
        let replayed = request
            .entries
            .iter()
            .filter(|entry| entry.number <= ack)
            .count();
        if prior as usize - ack as usize + fresh.clone().count() + replayed > 192 {
            return Err(ServerError::TooManyChanges);
        }
        let existing = self.changed.iter().filter(|(_, at)| **at > base).count();
        if existing > 128 {
            return Err(ServerError::TooManyChanges);
        }
        let possible = existing
            + fresh.clone().count()
            + ledger
                .covered(request)
                .filter(|(_, _, repeated)| *repeated)
                .count()
            + usize::from(matches!(turn, Turn::OtherBeforeSnapshot(_)));
        if possible > 128 {
            let mut trial = self.clone();
            let mut ledger = ledger.clone();
            ledger.ack = ack;
            for item in fresh.clone() {
                trial.decide(item, &mut ledger);
            }
            if let Turn::OtherBeforeSnapshot(edit) = &turn {
                let _ = trial.other(edit);
            }
            if trial
                .snapshot(peer, request, &ledger, 0, base)
                .required
                .len()
                > 128
            {
                return Err(ServerError::TooManyChanges);
            }
        }

        ledger.ack = ack;
        if turn == Turn::AfterAcknowledgement {
            return Err(ServerError::Interrupted);
        }
        let count = fresh.clone().count();
        for (index, entry) in fresh.enumerate() {
            self.decide(entry, ledger);
            if let Turn::BetweenDecisions(after) = turn
                && index + 1 == usize::from(after)
                && index + 1 < count
            {
                return Err(ServerError::Interrupted);
            }
        }
        if let Turn::OtherBeforeSnapshot(edit) = &turn {
            let _ = self.other(edit);
        }
        if matches!(
            turn,
            Turn::AfterDecision | Turn::AfterSnapshot | Turn::BeforeExposure
        ) {
            return Err(ServerError::Interrupted);
        }
        Ok(self.snapshot(peer, request, ledger, 0, base))
    }

    fn decide(&mut self, entry: &Entry, ledger: &mut Ledger) {
        self.revision += 1;
        let (verdict, repeated) = match self.ids.get(&entry.id) {
            Some((digest, verdict)) if *digest == entry.digest => {
                (*verdict, *verdict == Verdict::Wrote)
            }
            Some(_) => (Verdict::Refused(5), false),
            None => {
                let verdict = if let Some(edit) = entry.edit() {
                    let verdict = edit.apply(&mut self.rows, true);
                    if verdict == Verdict::Wrote {
                        self.changed.insert(edit.id().into(), self.revision);
                    }
                    verdict
                } else {
                    Verdict::Refused(4)
                };
                self.ids.insert(entry.id, (entry.digest, verdict));
                (verdict, false)
            }
        };
        ledger.decided.push((entry.clone(), verdict, repeated));
    }

    fn snapshot(
        &self,
        peer: Peer,
        request: &Request,
        ledger: &Ledger,
        tag: u8,
        base: u64,
    ) -> Snapshot {
        let mut required = BTreeSet::new();
        let mut outcomes = vec![];
        if tag == 0 {
            required.extend(
                self.changed
                    .iter()
                    .filter(|(_, at)| **at > base)
                    .map(|(id, _)| id.clone()),
            );
            for (entry, verdict, repeated) in ledger.covered(request) {
                outcomes.push((entry.number, *verdict));
                if *repeated && let Some(edit) = entry.edit() {
                    required.insert(edit.id().to_owned());
                }
            }
        }
        let frontier = ledger.frontier();
        Snapshot {
            peer,
            base: request.base,
            tag,
            revision: self.revision,
            frontier,
            chain: ledger.chain(frontier, peer),
            required,
            outcomes,
        }
    }

    pub fn judge(
        &mut self,
        expected: Result<Snapshot, ServerError>,
        actual: Result<Vec<u8>, ServerError>,
    ) -> Check<Option<Vec<u8>>> {
        let (want, bytes) = match (expected, actual) {
            (Err(want), Err(got)) if want == got => return Ok(None),
            (Err(want), Err(got)) => {
                return Err(format!("expected server refusal {want:?}, got {got:?}"));
            }
            (Err(want), Ok(_)) => {
                return Err(format!("expected server refusal {want:?}, got a packet"));
            }
            (Ok(_), Err(got)) => return Err(format!("server refused an answer with {got:?}")),
            (Ok(want), Ok(bytes)) => (want, bytes),
        };
        let (peer, got) = Reply::decode(&bytes).map_err(|why| format!("server response: {why}"))?;
        require(
            peer == want.peer && got.tag == want.tag && got.base == want.base,
            || {
                format!(
                    "server response peer, reply, or base differs: {peer:?}, tag {}, base {}",
                    got.tag, got.base
                )
            },
        )?;
        require(
            got.frontier == want.frontier && got.chain == want.chain,
            || {
                format!(
                    "server snapshot revision {} owes frontier {} and its chain, got frontier {}",
                    want.revision, want.frontier, got.frontier
                )
            },
        )?;
        require(got.outcomes == want.outcomes, || {
            format!(
                "server outcomes owed {:?}, got {:?}",
                want.outcomes, got.outcomes
            )
        })?;
        for (id, row) in &got.images {
            require(self.rows.get(id) == row.as_ref(), || {
                format!(
                    "image {id} does not represent snapshot revision {}",
                    want.revision
                )
            })?;
        }
        for id in &want.required {
            require(
                got.images
                    .binary_search_by(|(supplied, _)| supplied.cmp(id))
                    .is_ok(),
                || {
                    format!(
                        "server omitted image {id} at snapshot revision {}",
                        want.revision
                    )
                },
            )?;
        }
        if let Some(&revision) = self.labels.get(&got.cut) {
            require(revision == want.revision, || {
                format!(
                    "cut {} named revision {revision}, now used for revision {}",
                    got.cut, want.revision
                )
            })?;
        } else {
            let (&last_cut, &last_revision) = self.labels.last_key_value().unwrap();
            // Unobserved changes also need space for distinct ordered cut values.
            let required_advance = (want.revision - last_revision).max(1);
            require(
                got.cut
                    .checked_sub(last_cut)
                    .is_some_and(|advance| advance >= required_advance),
                || {
                    format!(
                        "cut {} cannot label revision {} after cut {last_cut} labeled {last_revision}",
                        got.cut, want.revision
                    )
                },
            )?;
            self.labels.insert(got.cut, want.revision);
        }
        Ok(Some(bytes))
    }
}
