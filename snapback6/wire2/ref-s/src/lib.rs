//! A server of the numbered wire, written from `WIRE.md` alone.
//!
//! Keep the items and signatures in this file exactly. Everything else is the writer's.

mod notes;
mod wire;

use std::collections::BTreeMap;

use notes::{Collection, Effect, Image, Reason};
use wire::{Chain, Kind, Refusal, Request, initial_chain, next_chain, write_text};

/// The four limits of `WIRE.md` §5.1. Every rule reads its limit from here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Limits {
    /// RUN: operations in a request.
    pub run: u16,
    /// KEPT: verdicts kept for one installation, and outcomes in a reply.
    pub kept: u16,
    /// ROWS: live rows in the collection, and images in a reply.
    pub rows: u16,
    /// GONE: removed keys a server remembers.
    pub gone: u16,
}

impl Limits {
    pub const V1: Limits = Limits {
        run: 64,
        kept: 192,
        rows: 256,
        gone: 256,
    };
}

/// One server. Equal servers answer every later call alike.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Server {
    incarnation: u64,
    limits: Limits,
    position: u64,
    installations: BTreeMap<[u8; 16], Installation>,
    collection: Collection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Verdict {
    Accepted,
    Refused(Reason),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Decision {
    chain: Chain,
    verdict: Verdict,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Installation {
    acknowledged: u64,
    anchor: Chain,
    decisions: BTreeMap<u64, Decision>,
}

struct NewOperation<'a> {
    number: u64,
    bytes: &'a [u8],
    chain: Chain,
}

impl Installation {
    fn frontier(&self) -> (u64, Chain) {
        match self.decisions.last_key_value() {
            Some((&number, decision)) => (number, decision.chain),
            None => (self.acknowledged, self.anchor),
        }
    }

    fn check_chain<'a>(&self, request: &Request<'a>) -> Option<Vec<NewOperation<'a>>> {
        let mut chain = if request.previous == self.acknowledged {
            self.anchor
        } else {
            self.decisions.get(&request.previous)?.chain
        };
        let mut new = Vec::new();
        for (number, &bytes) in (request.first..=request.last).zip(&request.operations) {
            chain = next_chain(chain, bytes);
            if let Some(decision) = self.decisions.get(&number) {
                if chain != decision.chain {
                    return None;
                }
            } else {
                new.push(NewOperation {
                    number,
                    bytes,
                    chain,
                });
            }
        }
        (chain == request.chain).then_some(new)
    }

    fn acknowledge(&mut self, number: u64) {
        if number <= self.acknowledged {
            return;
        }
        // A higher acknowledgement names a kept decision by row 3.
        if let Some(decision) = self.decisions.get(&number) {
            self.acknowledged = number;
            self.anchor = decision.chain;
            self.decisions = self.decisions.split_off(&number);
            self.decisions.remove(&number);
        }
    }
}

impl Server {
    /// A fresh server: position 0, no rows, no installation.
    pub fn new(incarnation: u64, limits: Limits) -> Self {
        Self::start(incarnation, limits, 0)
    }

    /// Start (§5.6): a fresh server (§5.4) at a position the suite chose.
    pub fn start(incarnation: u64, limits: Limits, position: u64) -> Self {
        Self {
            incarnation,
            limits,
            position,
            installations: BTreeMap::new(),
            collection: Collection::default(),
        }
    }

    /// Registers an installation (§5.6). One already registered changes nothing.
    pub fn register(&mut self, installation: [u8; 16]) {
        self.installations
            .entry(installation)
            .or_insert_with(|| Installation {
                acknowledged: 0,
                anchor: initial_chain(installation, self.incarnation),
                decisions: BTreeMap::new(),
            });
    }

    /// One request (§5.5): any bytes in, the reply's bytes out, a response or a refusal.
    pub fn request(&mut self, bytes: &[u8]) -> Vec<u8> {
        // §5.5 rows 1–8, in order. All checks precede state changes.
        let Some(request) = Request::read(bytes, self.limits.run) else {
            return Refusal::Unreadable.packet();
        };
        if request.incarnation != self.incarnation {
            return Refusal::WrongPeer.packet();
        }
        let Some(installation) = self.installations.get_mut(&request.installation) else {
            return Refusal::WrongPeer.packet();
        };
        let (frontier, _) = installation.frontier();
        if request.base > self.position
            || request.acknowledged > frontier
            || request.acknowledged > request.previous
        {
            return Refusal::WrongBase.packet();
        }
        if request.previous > frontier {
            return response(&request, Kind::Gap, self.position, installation, &[]);
        }
        if request.previous < installation.acknowledged {
            // UNDECIDED 1
            return response(&request, Kind::Stale, self.position, installation, &[]);
        }
        // UNDECIDED 4: the preceding checks ensure the chain anchor is kept.
        let Some(new) = installation.check_chain(&request) else {
            return response(&request, Kind::Mismatch, self.position, installation, &[]);
        };
        if self.position.checked_add(new.len() as u64).is_none() {
            return Refusal::Exhausted.packet();
        }
        let acknowledged = request.acknowledged.max(installation.acknowledged);
        // UNDECIDED 5: the server's actual limit governs every request.
        if request.last.max(frontier) - acknowledged > u64::from(self.limits.kept) {
            return Refusal::TooMany.packet();
        }

        // §5.5 row 9. Each new decision counts as an event, whatever its verdict.
        installation.acknowledge(acknowledged);
        for operation in new {
            self.position += 1; // The full advance was checked in row 7.
            let verdict = match self.collection.apply(operation.bytes, self.limits.rows) {
                Effect::Refused(reason) => Verdict::Refused(reason),
                Effect::Unchanged => Verdict::Accepted,
                Effect::Changed(change) => {
                    self.collection
                        .record(change, self.position, self.limits.gone);
                    Verdict::Accepted
                }
            };
            installation.decisions.insert(
                operation.number,
                Decision {
                    chain: operation.chain,
                    verdict,
                },
            );
        }

        let (kind, images) = self.collection.images(request.base, self.limits);
        response(&request, kind, self.position, installation, &images)
    }

    /// Another writer's change (§5.6): an operation's bytes in; out, the verdict as an
    /// outcome's verdict byte, followed by the reason byte for a refusal.
    pub fn other(&mut self, operation: &[u8]) -> Vec<u8> {
        match self.collection.apply(operation, self.limits.rows) {
            Effect::Refused(reason) => vec![2, reason as u8],
            Effect::Unchanged => vec![0], // UNDECIDED 3
            Effect::Changed(change) => {
                let Some(position) = self.position.checked_add(1) else {
                    return vec![2, Reason::Exhausted as u8];
                };
                self.position = position;
                self.collection.record(change, position, self.limits.gone);
                vec![1]
            }
        }
    }

    /// A restart (§5.6).
    pub fn restart(&mut self) {}

    /// A request stopped inside (§5.6): its reply is lost, then a restart. The call is left
    /// whole or absent, and which is this server's to say: this one always makes it whole.
    pub fn stopped_request(&mut self, bytes: &[u8], _choice: u64) {
        let _ = self.request(bytes);
        self.restart();
    }

    /// Another writer's change stopped inside (§5.6): always made whole.
    pub fn stopped_other(&mut self, operation: &[u8], _choice: u64) {
        let _ = self.other(operation);
        self.restart();
    }
}

fn response(
    request: &Request<'_>,
    kind: Kind,
    position: u64,
    installation: &Installation,
    images: &[Image<'_>],
) -> Vec<u8> {
    let (frontier, chain) = installation.frontier();
    let mut bytes = vec![2, kind as u8];
    bytes.extend(request.incarnation.to_be_bytes());
    bytes.extend(request.installation);
    bytes.extend(request.base.to_be_bytes());
    bytes.extend(position.to_be_bytes());
    bytes.extend(frontier.to_be_bytes());
    bytes.extend(installation.acknowledged.to_be_bytes());
    bytes.extend(chain);
    bytes.extend((images.len() as u16).to_be_bytes());
    for (key, row) in images {
        write_text(&mut bytes, key);
        match row {
            Some(row) => {
                bytes.push(1);
                row.write(&mut bytes);
            }
            None => bytes.push(0),
        }
    }

    if matches!(kind, Kind::Changes | Kind::Whole) {
        // Row 8 bounds this count by KEPT.
        bytes.extend((installation.decisions.len() as u16).to_be_bytes());
        for (&number, decision) in &installation.decisions {
            bytes.extend(number.to_be_bytes());
            match decision.verdict {
                Verdict::Accepted => bytes.push(1),
                Verdict::Refused(reason) => bytes.extend([2, reason as u8]),
            }
        }
    } else {
        bytes.extend(0u16.to_be_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests;
