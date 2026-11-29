use crate::{
    Check, Edit, Rows, Verdict, WriteId,
    wire::{Entry, Peer, Reply, Request},
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Turn {
    Complete,
    BeforeAcknowledgement,
    AfterAcknowledgement,
    AfterDecision,
    AfterSnapshot,
    BeforeExposure,
}

pub(crate) struct Server {
    pub rows: Rows,
    pub cut: u64,
    changed: BTreeMap<String, u64>,
    ledger: Vec<(Entry, Verdict)>,
    ids: BTreeSet<WriteId>,
    ack: u64,
}

impl Server {
    pub fn new() -> Self {
        Self {
            rows: Rows::new(),
            cut: 0,
            changed: BTreeMap::new(),
            ledger: vec![],
            ids: BTreeSet::new(),
            ack: 0,
        }
    }

    pub fn other(&mut self, edit: &Edit) -> Verdict {
        let verdict = edit.apply(&mut self.rows, true);
        if !matches!(verdict, Verdict::Refused(_)) {
            self.cut += 1;
        }
        if verdict == Verdict::Wrote {
            self.changed.insert(edit.id().into(), self.cut);
        }
        verdict
    }

    pub fn reply(&mut self, peer: Peer, bytes: &[u8], turn: Turn) -> Check<Option<Reply>> {
        if turn == Turn::BeforeAcknowledgement {
            return Ok(None);
        }
        let request = Request::decode(bytes, peer)?;
        let previous_frontier = self.ledger.len() as u64;
        if request.base > self.cut || request.ack > previous_frontier || request.ack > request.base
        {
            return Err("request has an impossible base or acknowledgement".into());
        }
        let tag = self.validate(peer, &request)?;
        let mut images = vec![];
        let mut outcomes = vec![];
        if tag == 0 {
            self.ack = self.ack.max(request.ack);
            if turn == Turn::AfterAcknowledgement {
                return Ok(None);
            }
            for entry in request
                .entries
                .iter()
                .filter(|entry| entry.number > previous_frontier)
            {
                let verdict = if !self.ids.insert(entry.id) {
                    self.cut += 1;
                    Verdict::Refused(5)
                } else if let Some(edit) = entry.edit() {
                    let before = self.cut;
                    let verdict = self.other(&edit);
                    self.cut = before + 1;
                    verdict
                } else {
                    self.cut += 1;
                    Verdict::Refused(4)
                };
                self.ledger.push((entry.clone(), verdict));
            }
            if turn != Turn::Complete {
                return Ok(None);
            }
            images.extend(
                self.changed
                    .iter()
                    .filter(|(_, cut)| **cut > request.base)
                    .map(|(id, _)| (id.clone(), self.rows.get(id).cloned())),
            );
            for (entry, verdict) in &self.ledger {
                if entry.number > self.ack
                    || request
                        .entries
                        .iter()
                        .any(|item| item.number == entry.number)
                {
                    outcomes.push((entry.number, *verdict));
                }
            }
        }
        if turn != Turn::Complete {
            return Ok(None);
        }
        Ok(Some(Reply {
            tag,
            base: request.base,
            cut: self.cut,
            frontier: self.ledger.len() as u64,
            chain: self
                .ledger
                .last()
                .map_or_else(|| peer.origin(), |(entry, _)| entry.chain),
            images,
            outcomes,
        }))
    }

    fn validate(&self, peer: Peer, request: &Request) -> Check<u8> {
        let Some(first) = request.entries.first() else {
            return Ok(0);
        };
        let mut through = first.number.checked_sub(1).ok_or("zero submission")?;
        if through > self.ledger.len() as u64 {
            return Ok(1);
        }
        let mut chain = if through == 0 {
            peer.origin()
        } else {
            self.ledger[(through - 1) as usize].0.chain
        };
        for entry in &request.entries {
            if entry.number != through + 1 {
                return Ok(1);
            }
            if !entry.matches(chain)
                || self
                    .ledger
                    .get(through as usize)
                    .is_some_and(|(retained, _)| retained != entry)
            {
                return Ok(2);
            }
            through = entry.number;
            chain = entry.chain;
        }
        Ok(0)
    }
}
