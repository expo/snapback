//! In-process Notes wire v2, compiled only into the engine's tests.

mod ledger;
mod packets;
mod tests;

use std::path::PathBuf;

use notes_reference_compare::{
    check::{Stopped, Wire},
    wire::Limits,
};

use crate::{RuntimeError, store::Store};
use ledger::{Head, Judgment, Ledger, Peer};
use packets::{Chain, Installation, Kind, Refusal, Request, Response, genesis, link};

type Result<T> = std::result::Result<T, RuntimeError>;

struct Server<const COMMIT_ONLY: bool = false> {
    store: Option<Store>,
    directory: Directory,
}

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let parent = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target");
        std::fs::create_dir_all(&parent).unwrap();
        let path = parent.join(format!(
            "wire2-{}-{:016x}",
            std::process::id(),
            crate::ids::seed()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn open(&self) -> Store {
        Store::open(&self.0.join("notes.sqlite")).unwrap()
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl<const COMMIT_ONLY: bool> Server<COMMIT_ONLY> {
    fn exchange(&mut self, call: Stopped<'_>, commit: bool) -> Vec<u8> {
        // The reply and its effects share the store's existing writer snapshot.
        // @ref LLP 3000.043#4-the-wire-a-response-says-what-it-includes — hold the reply snapshot inside the authority transaction.
        let tx = self.store.as_mut().unwrap().transaction().unwrap();
        let ledger = Ledger(tx.conn());
        let head = ledger.head().unwrap();
        let reply = match call {
            Stopped::Request(bytes) => request(&ledger, head, bytes),
            Stopped::Other(bytes) => other(&ledger, head, bytes),
        }
        .unwrap();
        if commit {
            tx.commit().unwrap();
        } else {
            tx.rollback().unwrap();
        }
        reply
    }
}

impl<const COMMIT_ONLY: bool> Wire for Server<COMMIT_ONLY> {
    fn start(incarnation: u64, limits: Limits, position: u64) -> Self {
        let directory = Directory::new();
        let mut store = directory.open();
        let tx = store.transaction().unwrap();
        Ledger(tx.conn())
            .initialize(incarnation, limits, position)
            .unwrap();
        tx.commit().unwrap();
        Self {
            store: Some(store),
            directory,
        }
    }

    fn register(&mut self, installation: Installation) {
        let tx = self.store.as_mut().unwrap().transaction().unwrap();
        let ledger = Ledger(tx.conn());
        let incarnation = ledger.head().unwrap().incarnation;
        ledger
            .register(installation, genesis(installation, incarnation))
            .unwrap();
        tx.commit().unwrap();
    }

    fn request(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.exchange(Stopped::Request(bytes), true)
    }

    fn other(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.exchange(Stopped::Other(bytes), true)
    }

    fn restart(&mut self) {
        drop(self.store.take());
        self.store = Some(self.directory.open());
    }

    fn stopped(&mut self, call: Stopped<'_>, choice: u64) {
        self.exchange(call, COMMIT_ONLY || choice & 1 == 0);
        self.restart();
    }
}

fn other(ledger: &Ledger<'_>, mut head: Head, bytes: &[u8]) -> Result<Vec<u8>> {
    Ok(match ledger.judge(bytes, head.limits.rows)? {
        Judgment::Refused(reason) => vec![2, reason as u8],
        Judgment::Unchanged => vec![0],
        Judgment::Changed(change) => {
            let Some(position) = head.position.checked_add(1) else {
                return Ok(vec![2, Refusal::Exhausted as u8]);
            };
            head.position = position;
            ledger.change(change, &mut head)?;
            ledger.save_position(&head)?;
            vec![1]
        }
    })
}

fn request(ledger: &Ledger<'_>, mut head: Head, bytes: &[u8]) -> Result<Vec<u8>> {
    // WIRE.md §5.5 orders refusals, no-change responses and decisions.
    let Some(req) = Request::decode(bytes, head.limits.run) else {
        return Ok(Refusal::Unreadable.packet());
    };
    if req.incarnation != head.incarnation {
        return Ok(Refusal::WrongPeer.packet());
    }
    let Some(mut peer) = ledger.peer(req.installation)? else {
        return Ok(Refusal::WrongPeer.packet());
    };
    if req.base > head.position
        || req.acknowledged > peer.frontier
        || req.acknowledged > req.predecessor
    {
        return Ok(Refusal::WrongBase.packet());
    }
    if req.predecessor > peer.frontier {
        return exceptional(ledger, &head, &req, &peer, Kind::Gap);
    }
    if req.predecessor < peer.acknowledged {
        return exceptional(ledger, &head, &req, &peer, Kind::Stale);
    }
    let Some((fresh, frontier_chain)) = validate_chains(ledger, &req, &peer)? else {
        return exceptional(ledger, &head, &req, &peer, Kind::Mismatch);
    };
    let frontier = req.last.max(peer.frontier);
    let Some(position) = head.position.checked_add(frontier - peer.frontier) else {
        return Ok(Refusal::Exhausted.packet());
    };
    let acknowledged = req.acknowledged.max(peer.acknowledged);
    if frontier - acknowledged > u64::from(head.limits.kept) {
        return Ok(Refusal::TooMany.packet());
    }

    let peer_changed = acknowledged > peer.acknowledged || frontier > peer.frontier;
    if acknowledged > peer.acknowledged {
        peer.anchor = ledger.chain(req.installation, acknowledged)?;
        peer.acknowledged = acknowledged;
        ledger.forget(req.installation, acknowledged)?;
    }
    if !fresh.is_empty() {
        for (operation, chain) in req.ops[req.ops.len() - fresh.len()..].iter().zip(fresh) {
            head.position += 1;
            peer.frontier += 1;
            let reason = match ledger.judge(operation, head.limits.rows)? {
                Judgment::Refused(reason) => Some(reason),
                Judgment::Unchanged => None,
                Judgment::Changed(change) => {
                    ledger.change(change, &mut head)?;
                    None
                }
            };
            ledger.record(req.installation, peer.frontier, chain, reason)?;
        }
        debug_assert_eq!(head.position, position);
        ledger.save_position(&head)?;
    }
    if peer_changed {
        ledger.save_peer(req.installation, &peer)?;
    }

    let mut response = header(&head, &req, &peer, Kind::Changes, frontier_chain);
    if req.base < head.floor {
        response.kind = Kind::Whole;
        response.images = ledger.whole()?;
    } else if req.base < head.position {
        let limit = u32::from(head.limits.rows);
        response.images = ledger.owed(req.base, limit + 1)?;
        if response.images.len() > usize::from(head.limits.rows) {
            response.kind = Kind::Whole;
            response.images = ledger.whole()?;
        }
    }
    if peer.frontier > peer.acknowledged {
        response.outcomes = ledger.outcomes(req.installation)?;
    }
    Ok(response.encode())
}

fn validate_chains(
    ledger: &Ledger<'_>,
    req: &Request<'_>,
    peer: &Peer,
) -> Result<Option<(Vec<Chain>, Chain)>> {
    let first_proof = if req.predecessor == peer.acknowledged {
        req.predecessor + 1
    } else {
        req.predecessor
    };
    let mut proofs = ledger
        .chains(req.installation, first_proof, req.last.min(peer.frontier))?
        .into_iter();
    let mut chain = if req.predecessor == peer.acknowledged {
        peer.anchor
    } else {
        proofs.next().expect("the retained predecessor has a chain")
    };
    let mut fresh = Vec::new();
    let mut number = req.predecessor;
    for op in &req.ops {
        number += 1;
        chain = link(chain, op);
        if number <= peer.frontier {
            if proofs.next() != Some(chain) {
                return Ok(None);
            }
        } else {
            fresh.push(chain);
        }
    }
    if chain != req.chain {
        return Ok(None);
    }
    let frontier_chain = if req.last >= peer.frontier {
        chain
    } else {
        kept_frontier(ledger, req.installation, peer)?
    };
    Ok(Some((fresh, frontier_chain)))
}

fn kept_frontier(ledger: &Ledger<'_>, id: Installation, peer: &Peer) -> Result<Chain> {
    if peer.frontier == peer.acknowledged {
        Ok(peer.anchor)
    } else {
        ledger.chain(id, peer.frontier)
    }
}

fn exceptional(
    ledger: &Ledger<'_>,
    head: &Head,
    req: &Request<'_>,
    peer: &Peer,
    kind: Kind,
) -> Result<Vec<u8>> {
    let chain = kept_frontier(ledger, req.installation, peer)?;
    Ok(header(head, req, peer, kind, chain).encode())
}

fn header<'a>(
    head: &Head,
    request: &'a Request<'a>,
    peer: &Peer,
    kind: Kind,
    chain: Chain,
) -> Response<'a> {
    Response {
        request,
        kind,
        position: head.position,
        frontier: peer.frontier,
        acknowledged: peer.acknowledged,
        chain,
        images: Vec::new(),
        outcomes: Vec::new(),
    }
}
