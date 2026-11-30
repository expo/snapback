#![forbid(unsafe_code)]

use snapback6_core::wire::{
    Content, EVIDENCE_LIMIT, Edit, Hash, IMAGE_LIMIT, Image, Installation, Invalid, Outcome,
    Refusal, Reply, Request, Response, Submission, WriteId, chain_start,
};
use std::collections::{BTreeMap, BTreeSet};

#[path = "decisions.rs"]
mod decisions;
use decisions::{Data, Ledger};

#[derive(Debug, Eq, PartialEq)]
pub enum Error {
    InvalidPacket,
    WrongPeer,
    WrongBase,
    TooManyChanges,
    Exhausted,
    OtherWriterRefused(Refusal),
    #[cfg(test)]
    InterruptedTurn,
}

impl From<Invalid> for Error {
    fn from(_: Invalid) -> Self {
        Self::InvalidPacket
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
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
    peers: BTreeMap<Installation, Ledger>,
    data: Data,
    #[cfg(test)]
    faults: Faults,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[allow(dead_code)]
pub(crate) enum Faults {
    #[default]
    None,
    DecideGap,
    ExecuteTwice,
    SkipOutcomeCollection,
    ForgetCollectedVerdict,
    ReadFrontierBeforeDeciding,
    SkipRetainedChain,
    AdoptIncarnation,
    IgnorePeer,
    SkipDigest,
    TruncateNoteId,
    ExclusiveTitleLimit,
    SortByWriteId,
    InvertReplay,
    ConflictAccepted,
    RefuseSameWrite,
    ExecuteSameWrite,
    HistoricalRow,
    SparseCuts,
    ExtraImages,
    ExtraOutcome,
    SkipUnchangedWrite,
    IgnoreRecordedProof,
    FutureAck,
    OtherInvalidId,
    ReevaluateBodyRefusal,
    OverwriteVerdict,
    SecondaryNumberOne,
    SecondaryZeroBase,
    RejectFullRequest,
    RestartLosesDecisions,
    RowReasonFirst,
}

#[cfg(test)]
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub(crate) enum Turn {
    Complete,
    BeforeAcknowledgement,
    AfterAcknowledgement,
    BetweenDecisions(u8),
    AfterDecision,
    OtherBeforeSnapshot(Edit),
    AfterSnapshot,
    BeforeExposure,
}

impl Server {
    pub fn new(incarnation: u64, installation: Installation) -> Self {
        Self {
            incarnation,
            installation,
            peers: BTreeMap::from([(installation, Ledger::default())]),
            data: Data::default(),
            #[cfg(test)]
            faults: Faults::default(),
        }
    }

    /// Registration is explicit so a foreign packet cannot create a numbered history.
    pub fn register_installation(&mut self, id: Installation) {
        self.peers.entry(id).or_default();
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn with_faults(
        incarnation: u64,
        installation: Installation,
        faults: Faults,
    ) -> Self {
        let mut server = Self::new(incarnation, installation);
        server.faults = faults;
        server.data.faults = faults;
        if faults == Faults::SparseCuts {
            server.data.stride = 2;
        }
        server
    }

    pub fn rows(&self) -> impl Iterator<Item = (&str, &Content)> {
        self.data
            .rows
            .iter()
            .filter_map(|(id, (_, row))| row.as_ref().map(|row| (id.as_str(), row)))
    }

    pub fn retained(&self) -> usize {
        self.peers[&self.installation].outcomes.len()
    }

    pub fn decision(&self, write_id: WriteId) -> Option<&Decision> {
        self.data.writes.get(&write_id)
    }

    pub fn evaluations(&self) -> u64 {
        self.data.evaluations
    }

    pub fn other(&mut self, edit: Edit) -> Result<(), Error> {
        self.data.other(edit)
    }

    pub fn restart(&mut self) {
        #[cfg(test)]
        if self.faults == Faults::RestartLosesDecisions {
            self.peers
                .values_mut()
                .for_each(|ledger| *ledger = Ledger::default());
            self.data.writes.clear();
        }
    }

    pub fn respond(&mut self, bytes: &[u8]) -> Result<Vec<u8>, Error> {
        #[cfg(test)]
        if self.faults == Faults::RejectFullRequest
            && Request::decode(bytes)?.run.len() == EVIDENCE_LIMIT / 3
        {
            return Err(Error::TooManyChanges);
        }
        self.respond_at(
            bytes,
            #[cfg(test)]
            Turn::Complete,
        )
    }

    pub(crate) fn respond_at(
        &mut self,
        bytes: &[u8],
        #[cfg(test)] turn: Turn,
    ) -> Result<Vec<u8>, Error> {
        #[cfg(test)]
        if turn == Turn::BeforeAcknowledgement {
            return Err(Error::InterruptedTurn);
        }
        let request = Request::decode(bytes)?;
        #[cfg(test)]
        if self.faults == Faults::AdoptIncarnation {
            self.incarnation = request.incarnation;
        }
        let foreign = request.incarnation != self.incarnation
            || !self.peers.contains_key(&request.installation);
        #[cfg(test)]
        let foreign = foreign && self.faults != Faults::IgnorePeer;
        if foreign {
            return Err(Error::WrongPeer);
        }
        #[cfg(test)]
        let faults = self.faults;
        let peer = request.installation;
        #[cfg(test)]
        let peer = if self.peers.contains_key(&peer) {
            peer
        } else {
            self.installation
        };
        let ledger = self.peers.get_mut(&peer).ok_or(Error::WrongPeer)?;
        let future_ack = request.ack > ledger.frontier() || request.ack > request.base;
        #[cfg(test)]
        let future_ack = future_ack && faults != Faults::FutureAck;
        if request.base > self.data.cut || future_ack {
            return Err(Error::WrongBase);
        }

        let reply = ledger.validate_run(
            &request.run,
            chain_start(peer, self.incarnation),
            #[cfg(test)]
            faults,
        )?;
        if reply != Reply::Sync {
            #[cfg(test)]
            if turn != Turn::Complete && !matches!(turn, Turn::OtherBeforeSnapshot(_)) {
                return Err(Error::InterruptedTurn);
            }
            return self.data.response(
                &request,
                ledger,
                reply,
                ledger.frontier(),
                ledger.frontier(),
            );
        }

        #[cfg(test)]
        if peer != self.installation
            && (faults == Faults::SecondaryNumberOne
                && request.run.iter().any(|item| item.number > 1)
                || faults == Faults::SecondaryZeroBase
                    && request.base > 0
                    && !request.run.is_empty())
        {
            return Err(Error::WrongPeer);
        }
        let prior = ledger.frontier();
        let ack = ledger.acknowledged.max(request.ack);
        let fresh = request
            .run
            .iter()
            .filter(|entry| entry.number > prior)
            .count();
        #[cfg(test)]
        let other = if let Turn::OtherBeforeSnapshot(edit) = &turn {
            Some(edit)
        } else {
            None
        };
        #[cfg(not(test))]
        let other = None;
        self.data
            .check_bounds(&request, ledger, ack, fresh, other)?;
        ledger.collect(
            ack,
            #[cfg(test)]
            faults,
        );
        #[cfg(test)]
        if turn == Turn::AfterAcknowledgement {
            return Err(Error::InterruptedTurn);
        }

        let mut items: Vec<_> = request.run.iter().collect();
        #[cfg(test)]
        if faults == Faults::SortByWriteId {
            items.sort_by_key(|item| item.write_id);
        }
        for item in items.drain(..) {
            if item.number > prior {
                self.data.decide(item, ledger);
                #[cfg(test)]
                if let Turn::BetweenDecisions(after) = turn
                    && usize::from(after) < fresh
                    && ledger.frontier() - prior == u64::from(after)
                {
                    return Err(Error::InterruptedTurn);
                }
            } else {
                #[cfg(test)]
                if faults == Faults::ExecuteTwice
                    && let Ok(edit) = item.edit()
                {
                    let _ = self.data.other(edit);
                }
            }
        }
        #[cfg(test)]
        if faults == Faults::SortByWriteId {
            ledger.history.sort_by_key(|decision| decision.number);
        }
        #[cfg(test)]
        if turn == Turn::AfterDecision {
            return Err(Error::InterruptedTurn);
        }
        #[cfg(test)]
        if let Some(edit) = other {
            let _ = self.data.other(edit.clone());
        }
        let frontier = ledger.frontier();
        #[cfg(test)]
        let frontier = if faults == Faults::ReadFrontierBeforeDeciding {
            prior
        } else {
            frontier
        };
        let packet = self
            .data
            .response(&request, ledger, Reply::Sync, frontier, prior)?;
        #[cfg(test)]
        if matches!(turn, Turn::AfterSnapshot | Turn::BeforeExposure) {
            return Err(Error::InterruptedTurn);
        }
        Ok(packet)
    }
}

impl Data {
    fn check_bounds(
        &self,
        request: &Request,
        ledger: &Ledger,
        ack: u64,
        fresh: usize,
        other: Option<&Edit>,
    ) -> Result<(), Error> {
        let retained = ledger
            .outcomes
            .range((std::ops::Bound::Excluded(ack), std::ops::Bound::Unbounded))
            .count();
        let replayed = request
            .run
            .iter()
            .filter(|entry| entry.number <= ack)
            .count();
        if retained + fresh + replayed > EVIDENCE_LIMIT {
            return Err(Error::TooManyChanges);
        }
        self.cut
            .checked_add(self.stride * (fresh as u64 + u64::from(other.is_some())))
            .ok_or(Error::Exhausted)?;

        let mut possible: BTreeSet<_> = self
            .changed(request.base)
            .map(|(id, _)| id.to_owned())
            .collect();
        if possible.len() > IMAGE_LIMIT {
            return Err(Error::TooManyChanges);
        }
        possible.extend(
            request
                .run
                .iter()
                .filter_map(|entry| entry.edit().ok())
                .map(|edit| edit.id().to_owned()),
        );
        possible.extend(other.map(|edit| edit.id().to_owned()));
        possible.extend(
            ledger
                .outcome_images(request, ledger.frontier(), ack)
                .cloned(),
        );
        if possible.len() > IMAGE_LIMIT {
            // Near the limit, count only the images the decided turn really owes.
            let mut data = self.clone();
            let mut ledger = ledger.clone();
            ledger.collect(
                ack,
                #[cfg(test)]
                self.faults,
            );
            let prior = ledger.frontier();
            for item in request.run.iter().filter(|item| item.number > prior) {
                data.decide(item, &mut ledger);
            }
            if let Some(edit) = other {
                let _ = data.other(edit.clone());
            }
            let needed: BTreeSet<_> = data
                .changed(request.base)
                .map(|(id, _)| id)
                .chain(
                    ledger
                        .outcome_images(request, ledger.frontier(), ack)
                        .map(String::as_str),
                )
                .collect();
            if needed.len() > IMAGE_LIMIT {
                return Err(Error::TooManyChanges);
            }
        }
        Ok(())
    }

    fn response(
        &self,
        request: &Request,
        ledger: &Ledger,
        reply: Reply,
        frontier: u64,
        _prior: u64,
    ) -> Result<Vec<u8>, Error> {
        let mut images = BTreeMap::new();
        let mut outcomes = Vec::new();
        if reply == Reply::Sync {
            #[cfg(test)]
            let base = if self.faults == Faults::ExtraImages && self.rows.len() <= IMAGE_LIMIT {
                0
            } else {
                request.base
            };
            #[cfg(not(test))]
            let base = request.base;
            images.extend(self.changed(base).map(|(id, row)| (id, row.cloned())));
            for id in ledger.outcome_images(request, frontier, ledger.acknowledged) {
                images.insert(id, self.rows.get(id).and_then(|(_, row)| row.clone()));
            }
            #[cfg(test)]
            if self.faults == Faults::HistoricalRow {
                for (id, row) in &mut images {
                    if let Some((at, old)) = self.previous.get(*id)
                        && *at < request.base
                    {
                        row.clone_from(old);
                    }
                }
            }
            outcomes = ledger.evidence(
                request,
                frontier,
                #[cfg(test)]
                _prior,
                #[cfg(test)]
                self.faults,
            );
            #[cfg(test)]
            if self.faults == Faults::ExtraOutcome
                && ledger.acknowledged > 0
                && outcomes.len() < EVIDENCE_LIMIT
                && let Err(at) =
                    outcomes.binary_search_by_key(&ledger.acknowledged, |(number, _)| *number)
            {
                let number = ledger.acknowledged;
                let decision = &ledger.history[(number - 1) as usize];
                let include = if let Some(id) = ledger.written_id(number) {
                    if images.len() < IMAGE_LIMIT || images.contains_key(id) {
                        images.insert(id, self.rows.get(id).and_then(|(_, row)| row.clone()));
                        true
                    } else {
                        false
                    }
                } else {
                    true
                };
                if include {
                    outcomes.insert(at, (number, decision.verdict));
                }
            }
        }
        let images = images
            .into_iter()
            .map(|(id, row)| Image {
                id: id.to_owned(),
                row,
            })
            .collect();
        Ok(Response {
            incarnation: request.incarnation,
            installation: request.installation,
            base: request.base,
            cut: self.cut,
            decided_through: frontier,
            chain: ledger.chain_at(
                frontier,
                chain_start(request.installation, request.incarnation),
            ),
            reply,
            images,
            outcomes,
        }
        .encode()?)
    }
}

#[cfg(test)]
mod tests;
