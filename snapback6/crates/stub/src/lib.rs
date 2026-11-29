#![forbid(unsafe_code)]

use snapback6_core::wire::{
    Content, EVIDENCE_LIMIT, Edit, Hash, IMAGE_LIMIT, Image, Installation, Invalid, Outcome,
    Refusal, Reply, Request, Response, Submission, WriteId, chain_start,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Eq, PartialEq)]
pub enum Error {
    InvalidPacket,
    WrongPeer,
    WrongBase,
    TooManyChanges,
    Exhausted,
    OtherWriterRefused(Refusal),
}

impl From<Invalid> for Error {
    fn from(_: Invalid) -> Self {
        Self::InvalidPacket
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct Decision {
    pub write_id: WriteId,
    pub number: u64,
    pub digest: Hash,
    pub chain: Hash,
    pub verdict: Outcome,
}

pub struct Server {
    incarnation: u64,
    installation: Installation,
    cut: u64,
    initial_chain: Hash,
    // A numbered chain proof is retained even if a conflicting write id was refused.
    history: Vec<Decision>,
    writes: BTreeMap<WriteId, usize>,
    outcomes: BTreeMap<u64, Outcome>,
    acknowledged: u64,
    rows: BTreeMap<String, (u64, Option<Content>)>,
    evaluations: u64,
    #[cfg(any(test, feature = "test-faults"))]
    fault: Option<Fault>,
}

#[cfg(any(test, feature = "test-faults"))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    ReadFrontierBeforeDeciding,
    SkipOutcomeCollection,
}

impl Server {
    pub fn new(incarnation: u64, installation: Installation) -> Self {
        Self {
            incarnation,
            installation,
            cut: 0,
            initial_chain: chain_start(installation, incarnation),
            history: vec![],
            writes: BTreeMap::new(),
            outcomes: BTreeMap::new(),
            acknowledged: 0,
            rows: BTreeMap::new(),
            evaluations: 0,
            #[cfg(any(test, feature = "test-faults"))]
            fault: None,
        }
    }

    #[cfg(any(test, feature = "test-faults"))]
    pub fn set_fault(&mut self, fault: Option<Fault>) {
        self.fault = fault;
    }

    pub fn rows(&self) -> impl Iterator<Item = (&str, &Content)> {
        self.rows
            .iter()
            .filter_map(|(id, (_, row))| row.as_ref().map(|row| (id.as_str(), row)))
    }

    pub fn retained(&self) -> usize {
        self.outcomes.len()
    }

    pub fn decision(&self, write_id: WriteId) -> Option<&Decision> {
        self.writes
            .get(&write_id)
            .map(|&index| &self.history[index])
    }

    pub fn evaluations(&self) -> u64 {
        self.evaluations
    }

    pub fn other(&mut self, edit: Edit) -> Result<(), Error> {
        edit.validate_id()?;
        edit.validate_title().map_err(Error::OtherWriterRefused)?;
        let cut = self.cut.checked_add(1).ok_or(Error::Exhausted)?;
        self.execute(edit, cut).map_err(Error::OtherWriterRefused)?;
        self.cut = cut;
        Ok(())
    }

    pub fn respond(&mut self, bytes: &[u8]) -> Result<Vec<u8>, Error> {
        let request = Request::decode(bytes)?;
        if request.incarnation != self.incarnation || request.installation != self.installation {
            return Err(Error::WrongPeer);
        }
        if request.base > self.cut || request.ack > self.frontier() || request.ack > request.base {
            return Err(Error::WrongBase);
        }

        let reply = self.validate_run(&request.run)?;
        if reply != Reply::Sync {
            return Ok(self.response(&request, reply, self.frontier()).encode()?);
        }
        // Preflight the bounded response before changing the ledger. This counts
        // candidates, so a write that will be refused can still take a slot.
        let mut candidates: BTreeSet<_> = self
            .changed(request.base)
            .take(IMAGE_LIMIT + 1)
            .map(|(id, _)| id.to_owned())
            .collect();
        let mut fresh = 0;
        for item in &request.run {
            if item.number > self.frontier() {
                fresh += 1;
                if let Ok(edit) = item.edit() {
                    candidates.insert(edit.id().to_owned());
                }
            }
        }
        if candidates.len() > IMAGE_LIMIT {
            return Err(Error::TooManyChanges);
        }
        self.cut.checked_add(fresh).ok_or(Error::Exhausted)?;
        let ack = self.acknowledged.max(request.ack);
        if self
            .outcomes
            .range((std::ops::Bound::Excluded(ack), std::ops::Bound::Unbounded))
            .count()
            + fresh as usize
            + request.run.iter().filter(|item| item.number <= ack).count()
            > EVIDENCE_LIMIT
        {
            return Err(Error::TooManyChanges);
        }
        if ack > self.acknowledged {
            self.acknowledged = ack;
            #[cfg(any(test, feature = "test-faults"))]
            let collect = self.fault != Some(Fault::SkipOutcomeCollection);
            #[cfg(not(any(test, feature = "test-faults")))]
            let collect = true;
            if collect {
                self.outcomes.retain(|number, _| *number > ack);
            }
        }
        #[cfg(any(test, feature = "test-faults"))]
        let prior = self.frontier();
        for item in &request.run {
            if item.number > self.frontier() {
                self.decide(item);
            }
        }
        let frontier = self.frontier();
        #[cfg(any(test, feature = "test-faults"))]
        let frontier = if self.fault == Some(Fault::ReadFrontierBeforeDeciding) {
            prior
        } else {
            frontier
        };
        Ok(self.response(&request, reply, frontier).encode()?)
    }

    fn frontier(&self) -> u64 {
        self.history.len() as u64
    }

    fn chain_at(&self, number: u64) -> Hash {
        if number == 0 {
            self.initial_chain
        } else {
            self.history[(number - 1) as usize].chain
        }
    }

    // Prove the entire run before deciding any new submission.
    fn validate_run(&self, run: &[Submission]) -> Result<Reply, Error> {
        let Some(first) = run.first() else {
            return Ok(Reply::Sync);
        };
        if first.number == 0 {
            return Err(Error::InvalidPacket);
        }
        if first.number - 1 > self.frontier() {
            return Ok(Reply::Gap);
        }
        let mut previous = first.number - 1;
        let mut chain = self.chain_at(previous);
        for item in run {
            if previous.checked_add(1) != Some(item.number) {
                return Ok(Reply::Gap);
            }
            if !item.follows(chain) {
                return Ok(Reply::ChainMismatch);
            }
            if item.number <= self.frontier() {
                let proof = &self.history[(item.number - 1) as usize];
                if (proof.write_id, proof.digest, proof.chain)
                    != (item.write_id, item.digest, item.chain)
                {
                    return Ok(Reply::ChainMismatch);
                }
            }
            previous = item.number;
            chain = item.chain;
        }
        Ok(Reply::Sync)
    }

    fn decide(&mut self, item: &Submission) {
        self.cut += 1;
        let result = if self.writes.contains_key(&item.write_id) {
            Err(Refusal::WriteIdConflict)
        } else {
            item.edit()
                .map_err(|_| Refusal::MalformedOperation)
                .and_then(|edit| {
                    self.evaluations += 1;
                    edit.validate_title()?;
                    self.execute(edit, self.cut)
                })
        };
        self.writes
            .entry(item.write_id)
            .or_insert(self.history.len());
        let verdict = match result {
            Ok(wrote) => Outcome::Accepted { wrote },
            Err(reason) => Outcome::Refused(reason),
        };
        self.history.push(Decision {
            write_id: item.write_id,
            number: item.number,
            digest: item.digest,
            chain: item.chain,
            verdict,
        });
        self.outcomes.insert(item.number, verdict);
    }

    fn execute(&mut self, edit: Edit, cut: u64) -> Result<bool, Refusal> {
        let mut row = self.rows.get(edit.id()).and_then(|(_, row)| row.clone());
        let wrote = edit.apply(&mut row)?;
        if wrote {
            self.rows.insert(edit.id().to_owned(), (cut, row));
        }
        Ok(wrote)
    }

    fn changed(&self, base: u64) -> impl Iterator<Item = (&str, Option<&Content>)> + '_ {
        self.rows
            .iter()
            .filter(move |(_, (at, _))| *at > base)
            .map(|(id, (_, row))| (id.as_str(), row.as_ref()))
    }

    fn response(&self, request: &Request, reply: Reply, frontier: u64) -> Response {
        let mut images = Vec::new();
        let mut outcomes = Vec::new();
        if reply == Reply::Sync {
            images.extend(self.changed(request.base).map(|(id, row)| Image {
                id: id.to_owned(),
                row: row.cloned(),
            }));
            // Run validation proves the requested prefix matches this history.
            outcomes.extend(
                request
                    .run
                    .iter()
                    .take_while(|item| item.number <= self.acknowledged.min(frontier))
                    .map(|item| {
                        (
                            item.number,
                            self.history[(item.number - 1) as usize].verdict,
                        )
                    }),
            );
            outcomes.extend(
                self.outcomes
                    .iter()
                    .filter(|&(&n, _)| n > self.acknowledged && n <= frontier)
                    .map(|(&n, &outcome)| (n, outcome)),
            );
        }
        Response {
            incarnation: self.incarnation,
            installation: self.installation,
            base: request.base,
            cut: self.cut,
            decided_through: frontier,
            chain: self.chain_at(frontier),
            reply,
            images,
            outcomes,
        }
    }
}

#[cfg(test)]
mod tests;
