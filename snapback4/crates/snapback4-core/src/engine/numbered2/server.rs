//! The Notes server shared by the engine tests, conformance harness, and development carriage.

use std::path::{Path, PathBuf};

use super::ledger::{Head, Judgment, Ledger, Peer};
use super::packets::{Chain, Installation, Kind, Refusal, Request, Response, genesis, link};
use crate::{RuntimeError, store::Store};

type Result<T> = std::result::Result<T, RuntimeError>;
type Open = fn(&Path) -> Result<Store>;

pub(super) const DATA_LOCK_FILE: &str = ".serve.lock";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Limits {
    pub run: u16,
    pub kept: u16,
    pub rows: u16,
    pub gone: u16,
}

pub(super) enum Exchange<'a> {
    Request(&'a [u8]),
    Other(&'a [u8]),
}

pub(super) struct Server {
    pub(super) store: Option<Store>,
    path: PathBuf,
    _temporary: Option<Directory>,
    open: Open,
}

pub(super) struct Directory(pub(super) PathBuf);

impl Directory {
    pub(super) fn new(parent: &Path) -> Self {
        std::fs::create_dir_all(parent).unwrap();
        let path = parent.join(format!(
            "wire2-{}-{:016x}",
            std::process::id(),
            crate::ids::seed()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            eprintln!("remove {}: {error}", self.0.display());
        }
    }
}

impl Server {
    pub(super) fn start(
        parent: &Path,
        open: Open,
        incarnation: u64,
        limits: Limits,
        position: u64,
    ) -> Self {
        let directory = Directory::new(parent);
        let path = directory.0.join("notes.sqlite");
        let mut store = open(&path).unwrap();
        let tx = store.transaction().unwrap();
        Ledger(tx.test_support_conn())
            .initialize(incarnation, limits, position)
            .unwrap();
        tx.commit().unwrap();
        Self {
            store: Some(store),
            path,
            _temporary: Some(directory),
            open,
        }
    }

    pub(super) fn open_persistent(
        directory: &Path,
        open: Open,
        incarnation: u64,
        limits: Limits,
    ) -> Result<Self> {
        let path = directory.join("notes.sqlite");
        if !path
            .try_exists()
            .map_err(|error| RuntimeError::Store(format!("{}: {error}", path.display())))?
        {
            let mut entries = std::fs::read_dir(directory).map_err(|error| {
                RuntimeError::Store(format!("{}: {error}", directory.display()))
            })?;
            if entries.any(|entry| !entry.is_ok_and(|entry| entry.file_name() == DATA_LOCK_FILE)) {
                return Err(RuntimeError::Store(format!(
                    "{} contains files but no notes.sqlite ledger",
                    directory.display()
                )));
            }
        }

        let mut store = open(&path)?;
        let tx = store.transaction()?;
        let conn = tx.test_support_conn();
        let ledger = Ledger(conn);
        let exists: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = '_road2_head')",
            [],
            |row| row.get(0),
        )?;
        if exists {
            let saved = ledger.head()?;
            for (name, stored, supplied) in [
                ("incarnation", saved.incarnation, incarnation),
                ("run", saved.limits.run.into(), limits.run.into()),
                ("kept", saved.limits.kept.into(), limits.kept.into()),
                ("rows", saved.limits.rows.into(), limits.rows.into()),
                ("gone", saved.limits.gone.into(), limits.gone.into()),
            ] {
                if stored != supplied {
                    return Err(RuntimeError::Store(format!(
                        "ledger {name} differs: stored {stored}, supplied {supplied}"
                    )));
                }
            }
        } else {
            ledger.initialize(incarnation, limits, 0)?;
        }
        tx.commit()?;
        Ok(Self {
            store: Some(store),
            path,
            _temporary: None,
            open,
        })
    }

    pub(super) fn register(&mut self, installation: Installation) {
        self.try_register(installation).unwrap();
    }

    pub(super) fn try_register(&mut self, installation: Installation) -> Result<()> {
        let tx = self.store.as_mut().unwrap().transaction()?;
        let ledger = Ledger(tx.test_support_conn());
        let incarnation = ledger.head()?.incarnation;
        ledger.register(installation, genesis(installation, incarnation))?;
        tx.commit()
    }

    pub(super) fn exchange(&mut self, call: Exchange<'_>, commit: bool) -> Vec<u8> {
        self.try_exchange(call, commit).unwrap()
    }

    pub(super) fn try_exchange(&mut self, call: Exchange<'_>, commit: bool) -> Result<Vec<u8>> {
        // The reply and its effects share the store's existing writer snapshot.
        // @ref LLP 3000.043#4-the-wire-a-response-says-what-it-includes — hold the reply snapshot inside the authority transaction.
        let tx = self.store.as_mut().unwrap().transaction()?;
        let ledger = Ledger(tx.test_support_conn());
        let head = ledger.head()?;
        let reply = match call {
            Exchange::Request(bytes) => request(&ledger, head, bytes),
            Exchange::Other(bytes) => other(&ledger, head, bytes),
        }?;
        if commit {
            tx.commit()?;
        } else {
            tx.rollback()?;
        }
        Ok(reply)
    }

    pub(super) fn restart(&mut self) {
        drop(self.store.take());
        self.store = Some((self.open)(&self.path).unwrap());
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
