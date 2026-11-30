//! A server of the numbered wire, written from `WIRE.md` alone.
//!
//! Keep the items and signatures in this file exactly. Everything else is the writer's.

#![forbid(unsafe_code)]

use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};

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
    pub const V1: Limits = Limits { run: 64, kept: 192, rows: 256, gone: 256 };
}

/// One server. Equal servers answer every later call alike.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Server {
    incarnation: u64,
    limits: Limits,
    position: u64,
    floor: u64,
    rows: BTreeMap<Vec<u8>, Live>,
    /// Oldest removal first. At most GONE of them.
    removed: VecDeque<(Vec<u8>, u64)>,
    installations: BTreeMap<[u8; 16], Inst>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Live {
    title: Vec<u8>,
    body: Vec<u8>,
    at: u64,
}

/// Chains cover `acknowledged..=frontier`. Verdicts cover `acknowledged+1..=frontier`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Inst {
    frontier: u64,
    acknowledged: u64,
    chains: Vec<[u8; 32]>,
    verdicts: Vec<Verdict>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Verdict {
    kind: u8,
    reason: u8,
}

struct Req {
    incarnation: u64,
    installation: [u8; 16],
    base: u64,
    acknowledged: u64,
    first: u64,
    chain: [u8; 32],
    ops: Vec<Vec<u8>>,
}

enum Applied {
    Refused(u8),
    Unchanged,
    Changed(Change),
}

enum Change {
    Write { key: Vec<u8>, title: Vec<u8>, body: Vec<u8> },
    Remove { key: Vec<u8> },
}

struct Shot {
    key: Vec<u8>,
    present: bool,
    title: Vec<u8>,
    body: Vec<u8>,
}

/// Text bounds from §5.2 and §5.3. They do not scale with `Limits`.
const MAX_OP: u16 = 4229;
const MAX_KEY: usize = 128;
const MAX_FIELD: usize = 4096;
const MAX_TITLE: usize = 64;
const MAX_BODY: usize = 256;

const UNREADABLE: u8 = 1;
const WRONG_PEER: u8 = 2;
const WRONG_BASE: u8 = 3;
const TOO_MANY: u8 = 4;
const EXHAUSTED: u8 = 5;

const TITLE_LONG: u8 = 1;
const MISSING: u8 = 2;
const EXISTS: u8 = 3;
const MALFORMED: u8 = 4;
const BODY_LONG: u8 = 6;
const FULL: u8 = 7;

/// An outcome says accepted or refused. Images are owed by position (§5.9).
const V_ACCEPTED: u8 = 1;
const V_REFUSED: u8 = 2;

/// The other door's own byte, not an outcome's verdict (§5.6).
const DOOR_UNCHANGED: u8 = 0;
const DOOR_CHANGED: u8 = 1;
const DOOR_REFUSED: u8 = 2;

const KIND_CHANGES: u8 = 0;
const KIND_GAP: u8 = 1;
const KIND_MISMATCH: u8 = 2;
const KIND_WHOLE: u8 = 3;
const KIND_STALE: u8 = 4;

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
            floor: 0,
            rows: BTreeMap::new(),
            removed: VecDeque::new(),
            installations: BTreeMap::new(),
        }
    }

    /// Registers an installation (§5.6). One already registered changes nothing.
    pub fn register(&mut self, installation: [u8; 16]) {
        if self.installations.contains_key(&installation) {
            return;
        }
        let chain = chain_zero(&installation, self.incarnation);
        self.installations.insert(
            installation,
            Inst {
                frontier: 0,
                acknowledged: 0,
                chains: vec![chain],
                verdicts: Vec::new(),
            },
        );
    }

    /// One request (§5.5): any bytes in, the reply's bytes out, a response or a refusal.
    pub fn request(&mut self, bytes: &[u8]) -> Vec<u8> {
        // §5.5 rows 1–8 change nothing. Row 9 decides, then answers.
        let Some(req) = parse_request(bytes, self.limits.run) else {
            return refusal(UNREADABLE);
        };
        if req.incarnation != self.incarnation || !self.installations.contains_key(&req.installation) {
            return refusal(WRONG_PEER);
        }
        let (frontier, ack) = {
            let inst = &self.installations[&req.installation];
            (inst.frontier, inst.acknowledged)
        };
        let Some(first_m1) = req.first.checked_sub(1) else {
            return refusal(UNREADABLE);
        };
        // Row 3: the request's acknowledged against frontier and against first − 1.
        if req.base > self.position || req.acknowledged > frontier || req.acknowledged > first_m1 {
            return refusal(WRONG_BASE);
        }
        if first_m1 > frontier {
            return self.encode(&req, KIND_GAP, &[], false);
        }
        // Row 5 is the stored acknowledgement only. A late request ends nothing.
        if first_m1 < ack {
            return self.encode(&req, KIND_STALE, &[], false);
        }
        if !self.chain_ok(&req, first_m1) {
            return self.encode(&req, KIND_MISMATCH, &[], false);
        }
        let Some(new_events) = new_event_count(frontier, req.first, req.ops.len()) else {
            return refusal(UNREADABLE);
        };
        if self.position.checked_add(new_events).is_none() {
            return refusal(EXHAUSTED);
        }
        let Some(high) = high_water(frontier, req.first, req.ops.len()) else {
            return refusal(UNREADABLE);
        };
        let greater_ack = ack.max(req.acknowledged);
        let span = high.saturating_sub(greater_ack);
        if span > u64::from(self.limits.kept) {
            return refusal(TOO_MANY);
        }
        self.decide(&req);
        let shots = self.shots_for(req.base);
        let (kind, shots) = if req.base < self.floor || shots.len() > usize::from(self.limits.rows) {
            (KIND_WHOLE, self.live_shots())
        } else {
            (KIND_CHANGES, shots)
        };
        self.encode(&req, kind, &shots, true)
    }

    /// Another writer's change (§5.6). One byte: 0 unchanged, 1 changed, 2 refused,
    /// and for a refusal the reason. At the position cap a change is 2, reason 5.
    pub fn other(&mut self, operation: &[u8]) -> Vec<u8> {
        match apply(&self.rows, self.limits, operation) {
            Applied::Refused(reason) => vec![DOOR_REFUSED, reason],
            Applied::Unchanged => vec![DOOR_UNCHANGED],
            Applied::Changed(change) => {
                if self.position == u64::MAX {
                    return vec![DOOR_REFUSED, EXHAUSTED];
                }
                self.position += 1;
                self.commit(change);
                vec![DOOR_CHANGED]
            }
        }
    }

    /// A restart (§5.6).
    pub fn restart(&mut self) {
        // Nothing in §5.4 is lost.
    }

    /// A request stopped inside (§5.6): its reply is lost, then a restart. The call is left
    /// whole or absent, and which is this server's to say: this one always leaves it absent.
    pub fn stopped_request(&mut self, _bytes: &[u8], _choice: u64) {
        self.restart();
    }

    /// Another writer's change stopped inside (§5.6): always left absent.
    pub fn stopped_other(&mut self, _operation: &[u8], _choice: u64) {
        self.restart();
    }

    fn chain_ok(&self, req: &Req, first_m1: u64) -> bool {
        let Some(inst) = self.installations.get(&req.installation) else {
            return false;
        };
        // Compare kept chains only at the numbers the run actually carries.
        let Some(start) = chain_at(inst, first_m1) else {
            return false;
        };
        let mut running = start;
        for (k, op) in req.ops.iter().enumerate() {
            let Some(n) = req.first.checked_add(k as u64) else {
                return false;
            };
            running = chain_next(&running, op);
            if n <= inst.frontier {
                let Some(kept) = chain_at(inst, n) else {
                    return false;
                };
                if running != kept {
                    return false;
                }
            }
        }
        running == req.chain
    }

    fn decide(&mut self, req: &Req) {
        let Some(mut inst) = self.installations.remove(&req.installation) else {
            return;
        };
        let new_ack = inst.acknowledged.max(req.acknowledged);
        let drop_u = new_ack.saturating_sub(inst.acknowledged);
        if let Ok(drop_n) = usize::try_from(drop_u) {
            // Chains exist at the acknowledgement; verdicts only above it.
            // Drop verdicts at or below the new acknowledgement, and chain values below it.
            if drop_n <= inst.verdicts.len() && drop_n < inst.chains.len() {
                inst.chains.drain(..drop_n);
                inst.verdicts.drain(..drop_n);
            }
        }
        inst.acknowledged = new_ack;

        if let Some(new_ops) = ops_above_frontier(&inst, req) {
            let mut running = inst.chains.last().copied().unwrap_or([0; 32]);
            let mut number = inst.frontier;
            for op in new_ops {
                let Some(next) = number.checked_add(1) else {
                    break;
                };
                let Some(pos) = self.position.checked_add(1) else {
                    break;
                };
                number = next;
                self.position = pos;
                let verdict = match apply(&self.rows, self.limits, op) {
                    Applied::Refused(reason) => Verdict { kind: V_REFUSED, reason },
                    Applied::Unchanged => Verdict { kind: V_ACCEPTED, reason: 0 },
                    Applied::Changed(change) => {
                        self.commit(change);
                        Verdict { kind: V_ACCEPTED, reason: 0 }
                    }
                };
                running = chain_next(&running, op);
                inst.chains.push(running);
                inst.verdicts.push(verdict);
                inst.frontier = number;
            }
        }
        self.installations.insert(req.installation, inst);
    }

    fn commit(&mut self, change: Change) {
        match change {
            Change::Write { key, title, body } => {
                if let Some(i) = self.removed.iter().position(|(k, _)| k == &key) {
                    self.removed.remove(i);
                }
                self.rows.insert(
                    key,
                    Live { title, body, at: self.position },
                );
            }
            Change::Remove { key } => {
                self.rows.remove(&key);
                self.removed.push_back((key, self.position));
                while self.removed.len() > usize::from(self.limits.gone) {
                    if let Some((_, pos)) = self.removed.pop_front() {
                        self.floor = pos;
                    }
                }
            }
        }
    }

    fn shots_for(&self, base: u64) -> Vec<Shot> {
        let mut by_key: BTreeMap<Vec<u8>, Shot> = BTreeMap::new();
        for (key, live) in &self.rows {
            if live.at > base {
                by_key.insert(
                    key.clone(),
                    Shot {
                        key: key.clone(),
                        present: true,
                        title: live.title.clone(),
                        body: live.body.clone(),
                    },
                );
            }
        }
        for (key, at) in &self.removed {
            if *at > base {
                by_key.insert(
                    key.clone(),
                    Shot {
                        key: key.clone(),
                        present: false,
                        title: Vec::new(),
                        body: Vec::new(),
                    },
                );
            }
        }
        by_key.into_values().collect()
    }

    fn live_shots(&self) -> Vec<Shot> {
        self.rows
            .iter()
            .map(|(key, live)| Shot {
                key: key.clone(),
                present: true,
                title: live.title.clone(),
                body: live.body.clone(),
            })
            .collect()
    }

    /// Every response carries the stored acknowledgement after `frontier`.
    /// A gap, a mismatch and a stale response still write both counts as 0.
    fn encode(&self, req: &Req, kind: u8, images: &[Shot], with_outcomes: bool) -> Vec<u8> {
        let Some(inst) = self.installations.get(&req.installation) else {
            return refusal(WRONG_PEER);
        };
        let mut out = Vec::new();
        out.push(2);
        out.push(kind);
        out.extend_from_slice(&req.incarnation.to_be_bytes());
        out.extend_from_slice(&req.installation);
        out.extend_from_slice(&req.base.to_be_bytes());
        out.extend_from_slice(&self.position.to_be_bytes());
        out.extend_from_slice(&inst.frontier.to_be_bytes());
        out.extend_from_slice(&inst.acknowledged.to_be_bytes());
        match inst.chains.last() {
            Some(chain) => out.extend_from_slice(chain),
            None => out.extend_from_slice(&[0; 32]),
        }
        push_count(&mut out, images.len());
        for image in images {
            push_text(&mut out, &image.key);
            if image.present {
                out.push(1);
                push_text(&mut out, &image.title);
                push_text(&mut out, &image.body);
            } else {
                out.push(0);
            }
        }
        if !with_outcomes {
            push_count(&mut out, 0);
            return out;
        }
        push_count(&mut out, inst.verdicts.len());
        let mut number = inst.acknowledged;
        for verdict in &inst.verdicts {
            number = match number.checked_add(1) {
                Some(n) => n,
                None => break,
            };
            out.extend_from_slice(&number.to_be_bytes());
            out.push(verdict.kind);
            if verdict.kind == V_REFUSED {
                out.push(verdict.reason);
            }
        }
        out
    }
}

fn refusal(reason: u8) -> Vec<u8> {
    vec![3, reason]
}

fn push_count(out: &mut Vec<u8>, n: usize) {
    let n = u16::try_from(n).unwrap_or(u16::MAX);
    out.extend_from_slice(&n.to_be_bytes());
}

fn push_text(out: &mut Vec<u8>, text: &[u8]) {
    let n = u16::try_from(text.len()).unwrap_or(u16::MAX);
    out.extend_from_slice(&n.to_be_bytes());
    let n = usize::from(n);
    out.extend_from_slice(&text[..n.min(text.len())]);
}

fn chain_at(inst: &Inst, number: u64) -> Option<[u8; 32]> {
    if number < inst.acknowledged || number > inst.frontier {
        return None;
    }
    let index = usize::try_from(number - inst.acknowledged).ok()?;
    inst.chains.get(index).copied()
}

fn ops_above_frontier<'a>(inst: &Inst, req: &'a Req) -> Option<&'a [Vec<u8>]> {
    if req.ops.is_empty() {
        return None;
    }
    let start = inst.frontier.checked_add(1)?;
    let last = req.first.checked_add(req.ops.len() as u64 - 1)?;
    if last < start {
        return None;
    }
    let off = start.checked_sub(req.first)?;
    let index = usize::try_from(off).ok()?;
    req.ops.get(index..)
}

/// An empty run's last number is first − 1, in every rule that names it.
fn run_last(first: u64, nops: usize) -> Option<u64> {
    if nops == 0 {
        first.checked_sub(1)
    } else {
        first.checked_add(nops as u64 - 1)
    }
}

fn new_event_count(frontier: u64, first: u64, nops: usize) -> Option<u64> {
    let last = run_last(first, nops)?;
    if last > frontier {
        Some(last - frontier)
    } else {
        Some(0)
    }
}

fn high_water(frontier: u64, first: u64, nops: usize) -> Option<u64> {
    let last = run_last(first, nops)?;
    Some(last.max(frontier))
}

fn chain_zero(installation: &[u8; 16], incarnation: u64) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"numbered/1/chain");
    hasher.update(installation);
    hasher.update(incarnation.to_be_bytes());
    finish(hasher)
}

/// `chain(n)` is `chain(n − 1)` and then the 32 bytes of a second SHA-256
/// over the label and the operation's bytes, without the length field.
fn chain_next(prev: &[u8; 32], operation: &[u8]) -> [u8; 32] {
    let mut inner = Sha256::new();
    inner.update(b"numbered/1/operation");
    inner.update(operation);
    let digest = finish(inner);
    let mut hasher = Sha256::new();
    hasher.update(prev);
    hasher.update(digest);
    finish(hasher)
}

fn finish(hasher: Sha256) -> [u8; 32] {
    let digest = hasher.finalize();
    let mut out = [0; 32];
    out.copy_from_slice(&digest);
    out
}

fn parse_request(bytes: &[u8], run: u16) -> Option<Req> {
    let mut i = 0;
    let tag = *take(bytes, &mut i, 1)?.first()?;
    if tag != 1 {
        return None;
    }
    let incarnation = read_u64(bytes, &mut i)?;
    let mut installation = [0; 16];
    installation.copy_from_slice(take(bytes, &mut i, 16)?);
    let base = read_u64(bytes, &mut i)?;
    let acknowledged = read_u64(bytes, &mut i)?;
    let first = read_u64(bytes, &mut i)?;
    let mut chain = [0; 32];
    chain.copy_from_slice(take(bytes, &mut i, 32)?);
    let count = read_u16(bytes, &mut i)?;
    // A count is in range by this server's RUN. Past it, the packet is unreadable.
    if count > run || first == 0 {
        return None;
    }
    if count > 0 && first.checked_add(u64::from(count - 1)).is_none() {
        return None;
    }
    let mut ops = Vec::new();
    for _ in 0..count {
        let len = read_u16(bytes, &mut i)?;
        // UNDECIDED 1
        if len > MAX_OP {
            return None;
        }
        ops.push(take(bytes, &mut i, usize::from(len))?.to_vec());
    }
    if i != bytes.len() {
        return None;
    }
    Some(Req {
        incarnation,
        installation,
        base,
        acknowledged,
        first,
        chain,
        ops,
    })
}

fn apply(rows: &BTreeMap<Vec<u8>, Live>, limits: Limits, operation: &[u8]) -> Applied {
    // §5.3, the first row that holds.
    let Some(op) = parse_operation(operation) else {
        return Applied::Refused(MALFORMED);
    };
    match op {
        Op::Add { key, title } => {
            if title.len() > MAX_TITLE {
                return Applied::Refused(TITLE_LONG);
            }
            if rows.contains_key(&key) {
                return Applied::Refused(EXISTS);
            }
            if rows.len() >= usize::from(limits.rows) {
                return Applied::Refused(FULL);
            }
            Applied::Changed(Change::Write { key, title, body: Vec::new() })
        }
        Op::Replace { key, title } => {
            if title.len() > MAX_TITLE {
                return Applied::Refused(TITLE_LONG);
            }
            let Some(live) = rows.get(&key) else {
                return Applied::Refused(MISSING);
            };
            if title == live.title {
                return Applied::Unchanged;
            }
            Applied::Changed(Change::Write {
                key,
                title,
                body: live.body.clone(),
            })
        }
        Op::Remove { key } => {
            if !rows.contains_key(&key) {
                return Applied::Unchanged;
            }
            Applied::Changed(Change::Remove { key })
        }
        Op::Append { key, text } => {
            let Some(live) = rows.get(&key) else {
                return Applied::Refused(MISSING);
            };
            if text.is_empty() {
                return Applied::Unchanged;
            }
            match live.body.len().checked_add(text.len()) {
                Some(n) if n <= MAX_BODY => {
                    let mut body = live.body.clone();
                    body.extend_from_slice(&text);
                    Applied::Changed(Change::Write {
                        key,
                        title: live.title.clone(),
                        body,
                    })
                }
                _ => Applied::Refused(BODY_LONG),
            }
        }
    }
}

enum Op {
    Add { key: Vec<u8>, title: Vec<u8> },
    Replace { key: Vec<u8>, title: Vec<u8> },
    Remove { key: Vec<u8> },
    Append { key: Vec<u8>, text: Vec<u8> },
}

fn parse_operation(bytes: &[u8]) -> Option<Op> {
    let mut i = 0;
    let tag = *take(bytes, &mut i, 1)?.first()?;
    let key = read_text(bytes, &mut i, 1, MAX_KEY)?;
    let op = match tag {
        0 => Op::Add { key, title: read_text(bytes, &mut i, 0, MAX_FIELD)? },
        1 => Op::Replace { key, title: read_text(bytes, &mut i, 0, MAX_FIELD)? },
        2 => Op::Remove { key },
        3 => Op::Append { key, text: read_text(bytes, &mut i, 0, MAX_FIELD)? },
        _ => return None,
    };
    // A length outside the field bounds, or a byte after the last field, is not an operation.
    if i != bytes.len() {
        return None;
    }
    Some(op)
}

fn read_text(bytes: &[u8], i: &mut usize, min: usize, max: usize) -> Option<Vec<u8>> {
    let len = usize::from(read_u16(bytes, i)?);
    if len < min || len > max {
        return None;
    }
    let data = take(bytes, i, len)?.to_vec();
    if std::str::from_utf8(&data).is_err() {
        return None;
    }
    Some(data)
}

fn read_u16(bytes: &[u8], i: &mut usize) -> Option<u16> {
    let b = take(bytes, i, 2)?;
    Some(u16::from_be_bytes([b[0], b[1]]))
}

fn read_u64(bytes: &[u8], i: &mut usize) -> Option<u64> {
    let b = take(bytes, i, 8)?;
    let mut a = [0; 8];
    a.copy_from_slice(b);
    Some(u64::from_be_bytes(a))
}

fn take<'a>(bytes: &'a [u8], i: &mut usize, n: usize) -> Option<&'a [u8]> {
    let end = i.checked_add(n)?;
    if end > bytes.len() {
        return None;
    }
    let out = &bytes[*i..end];
    *i = end;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn sha(parts: &[&[u8]]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        for part in parts {
            hasher.update(part);
        }
        let digest = hasher.finalize();
        let mut out = [0; 32];
        out.copy_from_slice(&digest);
        out
    }

    fn push_u16(out: &mut Vec<u8>, n: u16) {
        out.extend_from_slice(&n.to_be_bytes());
    }

    fn push_u64(out: &mut Vec<u8>, n: u64) {
        out.extend_from_slice(&n.to_be_bytes());
    }

    fn text_field(out: &mut Vec<u8>, bytes: &[u8]) {
        push_u16(out, bytes.len() as u16);
        out.extend_from_slice(bytes);
    }

    fn op_add(key: &[u8], title: &[u8]) -> Vec<u8> {
        let mut v = vec![0];
        text_field(&mut v, key);
        text_field(&mut v, title);
        v
    }

    fn op_replace(key: &[u8], title: &[u8]) -> Vec<u8> {
        let mut v = vec![1];
        text_field(&mut v, key);
        text_field(&mut v, title);
        v
    }

    fn op_remove(key: &[u8]) -> Vec<u8> {
        let mut v = vec![2];
        text_field(&mut v, key);
        v
    }

    fn op_append(key: &[u8], text: &[u8]) -> Vec<u8> {
        let mut v = vec![3];
        text_field(&mut v, key);
        text_field(&mut v, text);
        v
    }

    struct Client {
        incarnation: u64,
        installation: [u8; 16],
        chains: Vec<[u8; 32]>,
        ops: Vec<Vec<u8>>,
        sent: u64,
        ack: u64,
        position: u64,
    }

    impl Client {
        fn new(incarnation: u64, installation: [u8; 16]) -> Self {
            let chain = chain_zero(&installation, incarnation);
            Self {
                incarnation,
                installation,
                chains: vec![chain],
                ops: Vec::new(),
                sent: 0,
                ack: 0,
                position: 0,
            }
        }

        fn push(&mut self, op: Vec<u8>) {
            let next = chain_next(self.chains.last().unwrap(), &op);
            self.ops.push(op);
            self.chains.push(next);
        }

        fn body(&self, base: u64, ack: u64, first: u64, count: usize) -> Vec<u8> {
            let end = (first - 1 + count as u64) as usize;
            let mut out = Vec::new();
            out.push(1);
            push_u64(&mut out, self.incarnation);
            out.extend_from_slice(&self.installation);
            push_u64(&mut out, base);
            push_u64(&mut out, ack);
            push_u64(&mut out, first);
            out.extend_from_slice(&self.chains[end]);
            push_u16(&mut out, count as u16);
            let start = (first as usize) - 1;
            for op in &self.ops[start..start + count] {
                push_u16(&mut out, op.len() as u16);
                out.extend_from_slice(op);
            }
            out
        }

        fn flush(&mut self, server: &mut Server, limits: Limits) {
            loop {
                if self.sent == self.ops.len() as u64 {
                    return;
                }
                let open = self.sent - self.ack;
                let room = u64::from(limits.kept) - open;
                if room == 0 {
                    self.acknowledge(server);
                    continue;
                }
                let remain = self.ops.len() as u64 - self.sent;
                let n = room.min(u64::from(limits.run)).min(remain) as usize;
                let first = self.sent + 1;
                let req = self.body(self.position, self.ack, first, n);
                let parsed = expect_response(&server.request(&req));
                self.sent += n as u64;
                self.position = parsed.position;
                assert_eq!(parsed.frontier, self.sent, "frontier");
                assert!(parsed.kind == KIND_CHANGES || parsed.kind == KIND_WHOLE);
            }
        }

        fn acknowledge(&mut self, server: &mut Server) {
            let req = self.body(self.position, self.sent, self.sent + 1, 0);
            let parsed = expect_response(&server.request(&req));
            assert_eq!(parsed.frontier, self.sent);
            assert_eq!(parsed.position, self.position);
            self.ack = self.sent;
        }

        fn observe(&self, server: &mut Server, base: u64) -> Response {
            let req = self.body(base, 0, self.sent + 1, 0);
            expect_response(&server.request(&req))
        }
    }

    #[derive(Debug)]
    struct Response {
        kind: u8,
        incarnation: u64,
        installation: [u8; 16],
        base: u64,
        position: u64,
        frontier: u64,
        acknowledged: u64,
        chain: [u8; 32],
        images: Vec<Img>,
        outcomes: Vec<Out>,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Img {
        key: Vec<u8>,
        present: bool,
        title: Vec<u8>,
        body: Vec<u8>,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Out {
        number: u64,
        verdict: u8,
        reason: Option<u8>,
    }

    struct Cur<'a> {
        b: &'a [u8],
        i: usize,
    }

    impl<'a> Cur<'a> {
        fn new(b: &'a [u8]) -> Self {
            Self { b, i: 0 }
        }
        fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
            let end = self.i.checked_add(n).ok_or("overflow")?;
            if end > self.b.len() {
                return Err("truncated".into());
            }
            let out = &self.b[self.i..end];
            self.i = end;
            Ok(out)
        }
        fn u8(&mut self) -> Result<u8, String> {
            Ok(self.take(1)?[0])
        }
        fn u16(&mut self) -> Result<u16, String> {
            let b = self.take(2)?;
            Ok(u16::from_be_bytes([b[0], b[1]]))
        }
        fn u64(&mut self) -> Result<u64, String> {
            let b = self.take(8)?;
            let mut a = [0; 8];
            a.copy_from_slice(b);
            Ok(u64::from_be_bytes(a))
        }
        fn text(&mut self, min: usize, max: usize) -> Result<Vec<u8>, String> {
            let len = self.u16()? as usize;
            if len < min || len > max {
                return Err(format!("text length {len}"));
            }
            let data = self.take(len)?.to_vec();
            if std::str::from_utf8(&data).is_err() {
                return Err("utf-8".into());
            }
            Ok(data)
        }
        fn done(self) -> Result<(), String> {
            if self.i != self.b.len() {
                return Err("trailing".into());
            }
            Ok(())
        }
    }

    fn read_reply(bytes: &[u8]) -> Result<Reply, String> {
        if bytes.first() == Some(&3) {
            if bytes.len() != 2 {
                return Err("refusal width".into());
            }
            if !(1..=5).contains(&bytes[1]) {
                return Err("refusal reason".into());
            }
            return Ok(Reply::Refusal(bytes[1]));
        }
        Ok(Reply::Response(read_response(bytes)?))
    }

    enum Reply {
        Refusal(u8),
        Response(Response),
    }

    fn read_response(bytes: &[u8]) -> Result<Response, String> {
        let mut c = Cur::new(bytes);
        if c.u8()? != 2 {
            return Err("tag".into());
        }
        let kind = c.u8()?;
        if kind > KIND_STALE {
            return Err("kind".into());
        }
        let incarnation = c.u64()?;
        let mut installation = [0; 16];
        installation.copy_from_slice(c.take(16)?);
        let base = c.u64()?;
        let position = c.u64()?;
        let frontier = c.u64()?;
        let acknowledged = c.u64()?;
        let mut chain = [0; 32];
        chain.copy_from_slice(c.take(32)?);
        let n_img = c.u16()? as usize;
        let mut images = Vec::new();
        let mut prev_key: Option<Vec<u8>> = None;
        for _ in 0..n_img {
            let key = c.text(1, MAX_KEY)?;
            if let Some(prev) = &prev_key {
                if key <= *prev {
                    return Err("image order".into());
                }
            }
            prev_key = Some(key.clone());
            let presence = c.u8()?;
            let (present, title, body) = match presence {
                1 => (true, c.text(0, MAX_TITLE)?, c.text(0, MAX_BODY)?),
                0 => (false, Vec::new(), Vec::new()),
                _ => return Err("presence".into()),
            };
            if kind == KIND_WHOLE && !present {
                return Err("whole removal".into());
            }
            images.push(Img { key, present, title, body });
        }
        let n_out = c.u16()? as usize;
        if matches!(kind, KIND_GAP | KIND_MISMATCH | KIND_STALE) && (n_img != 0 || n_out != 0) {
            return Err("gap carries data".into());
        }
        let mut outcomes = Vec::new();
        let mut prev: Option<u64> = None;
        for _ in 0..n_out {
            let number = c.u64()?;
            if let Some(p) = prev {
                if number != p + 1 {
                    return Err("outcome numbers".into());
                }
            }
            prev = Some(number);
            let verdict = c.u8()?;
            let reason = match verdict {
                V_ACCEPTED => None,
                V_REFUSED => {
                    let r = c.u8()?;
                    if !matches!(r, 1 | 2 | 3 | 4 | 6 | 7) {
                        return Err("outcome reason".into());
                    }
                    Some(r)
                }
                _ => return Err("verdict".into()),
            };
            outcomes.push(Out { number, verdict, reason });
        }
        if matches!(kind, KIND_CHANGES | KIND_WHOLE) {
            if acknowledged > frontier || n_out as u64 != frontier - acknowledged {
                return Err("outcome span".into());
            }
            if let Some(first) = outcomes.first() {
                if first.number != acknowledged + 1 {
                    return Err("outcome start".into());
                }
            }
        }
        c.done()?;
        Ok(Response {
            kind,
            incarnation,
            installation,
            base,
            position,
            frontier,
            acknowledged,
            chain,
            images,
            outcomes,
        })
    }

    fn expect_response(bytes: &[u8]) -> Response {
        match read_reply(bytes) {
            Ok(Reply::Response(r)) => r,
            Ok(Reply::Refusal(r)) => panic!("refusal {r} {}", hex(bytes)),
            Err(e) => panic!("{e} {}", hex(bytes)),
        }
    }

    fn expect_refusal(bytes: &[u8], reason: u8) {
        assert_eq!(bytes, &vec![3, reason], "{}", hex(bytes));
    }

    fn read_verdict(bytes: &[u8]) -> Result<(), String> {
        match bytes {
            [DOOR_UNCHANGED] | [DOOR_CHANGED] => Ok(()),
            [DOOR_REFUSED, r] if matches!(r, 1 | 2 | 3 | 4 | 5 | 6 | 7) => Ok(()),
            _ => Err(format!("verdict {}", hex(bytes))),
        }
    }

    fn hex(bytes: &[u8]) -> String {
        const H: &[u8] = b"0123456789abcdef";
        let mut s = String::new();
        for (i, b) in bytes.iter().enumerate() {
            if i == 48 {
                s.push_str("...");
                break;
            }
            s.push(H[(b >> 4) as usize] as char);
            s.push(H[(b & 15) as usize] as char);
        }
        s
    }

    fn assert_sound(server: &Server) {
        assert!(server.floor <= server.position);
        assert!(server.removed.len() <= usize::from(server.limits.gone));
        assert!(server.rows.len() <= usize::from(server.limits.rows));
        for (key, _) in &server.removed {
            assert!(!server.rows.contains_key(key));
        }
        let mut seen = BTreeMap::<&Vec<u8>, ()>::new();
        for (key, _) in &server.removed {
            assert!(seen.insert(key, ()).is_none(), "duplicate removal");
        }
        for inst in server.installations.values() {
            assert!(inst.acknowledged <= inst.frontier);
            let span = inst.frontier - inst.acknowledged;
            assert!(span <= u64::from(server.limits.kept));
            assert_eq!(inst.chains.len(), span as usize + 1);
            assert_eq!(inst.verdicts.len(), span as usize);
        }
    }

    fn fresh(limits: Limits) -> (Server, Client) {
        let inst = [7u8; 16];
        let mut server = Server::new(9, limits);
        server.register(inst);
        (server, Client::new(9, inst))
    }

    #[test]
    fn golden_one_add_and_chain_inputs() {
        let incarnation: u64 = 9;
        let installation = [0x11u8; 16];
        let op = op_add(b"k", b"t");
        let c0 = sha(&[b"numbered/1/chain", &installation, &incarnation.to_be_bytes()]);
        let od = sha(&[b"numbered/1/operation", &op]);
        let c1 = sha(&[&c0, &od]);
        assert_eq!(c0, chain_zero(&installation, incarnation));
        assert_eq!(c1, chain_next(&c0, &op));

        let mut req = Vec::new();
        req.push(1);
        push_u64(&mut req, incarnation);
        req.extend_from_slice(&installation);
        push_u64(&mut req, 0);
        push_u64(&mut req, 0);
        push_u64(&mut req, 1);
        req.extend_from_slice(&c1);
        push_u16(&mut req, 1);
        push_u16(&mut req, op.len() as u16);
        req.extend_from_slice(&op);

        let mut server = Server::new(incarnation, Limits::V1);
        assert_eq!(server.request(b""), vec![3, 1]);
        server.register(installation);
        let reply = server.request(&req);
        let mut expect = Vec::new();
        expect.push(2);
        expect.push(0);
        push_u64(&mut expect, incarnation);
        expect.extend_from_slice(&installation);
        push_u64(&mut expect, 0);
        push_u64(&mut expect, 1);
        push_u64(&mut expect, 1);
        push_u64(&mut expect, 0);
        expect.extend_from_slice(&c1);
        push_u16(&mut expect, 1);
        text_field(&mut expect, b"k");
        expect.push(1);
        text_field(&mut expect, b"t");
        text_field(&mut expect, b"");
        push_u16(&mut expect, 1);
        push_u64(&mut expect, 1);
        expect.push(V_ACCEPTED);
        assert_eq!(reply, expect);

        let op2 = op_append(b"k", b"hi");
        let c2 = sha(&[&c1, &sha(&[b"numbered/1/operation", &op2])]);
        let mut req2 = Vec::new();
        req2.push(1);
        push_u64(&mut req2, incarnation);
        req2.extend_from_slice(&installation);
        push_u64(&mut req2, 0);
        push_u64(&mut req2, 0);
        push_u64(&mut req2, 2);
        req2.extend_from_slice(&c2);
        push_u16(&mut req2, 1);
        push_u16(&mut req2, op2.len() as u16);
        req2.extend_from_slice(&op2);
        let parsed = expect_response(&server.request(&req2));
        assert_eq!(parsed.incarnation, incarnation);
        assert_eq!(parsed.installation, installation);
        assert_eq!(parsed.base, 0);
        assert_eq!(parsed.chain, c2);
        assert_eq!(parsed.position, 2);
        assert_eq!(parsed.images.len(), 1);
        assert_eq!(parsed.images[0].body, b"hi");
        assert_eq!(parsed.images[0].title, b"t");
        assert_eq!(parsed.acknowledged, 0);
        assert_eq!(parsed.outcomes, vec![Out { number: 1, verdict: V_ACCEPTED, reason: None }, Out { number: 2, verdict: V_ACCEPTED, reason: None }]);
        assert_sound(&server);
    }

    #[test]
    fn doors_register_restart_other_and_equality() {
        let limits = Limits::V1;
        let mut a = Server::new(3, limits);
        let b = a.clone();
        assert_eq!(a, b);
        a.restart();
        assert_eq!(a, b);
        let inst = [1u8; 16];
        a.register(inst);
        a.register(inst);
        assert_eq!(a.installations.len(), 1);
        assert_ne!(a, b);
        let mut c = a.clone();
        let op = op_add(b"a", b"t");
        assert_eq!(a.other(b""), vec![DOOR_REFUSED, MALFORMED]);
        assert_eq!(a.other(&op_remove(b"z")), vec![DOOR_UNCHANGED]);
        assert_eq!(a, c);
        assert_eq!(a.other(&op), vec![DOOR_CHANGED]);
        assert_ne!(a, c);
        assert_eq!(c.other(&op), vec![DOOR_CHANGED]);
        assert_eq!(a, c);
        assert_eq!(a.other(&op), vec![DOOR_REFUSED, EXISTS]);
        c.restart();
        assert_eq!(a.position, c.position);
        assert_sound(&a);

        let client = Client::new(3, inst);
        let seen = client.observe(&mut a, 0);
        assert_eq!(seen.position, 1);
        assert_eq!(seen.frontier, 0);
        assert_eq!(seen.outcomes.len(), 0);
        assert_eq!(seen.images.len(), 1);
        assert_eq!(seen.kind, KIND_CHANGES);
        let hidden = client.observe(&mut a, 1);
        assert!(hidden.images.is_empty());
        assert_eq!(a.other(&op_add(b"b", b"u")), vec![DOOR_CHANGED]);
        a.restart();
        let both = client.observe(&mut a, 0);
        assert_eq!(both.position, 2);
        assert_eq!(both.frontier, 0);
        assert_eq!(both.images.len(), 2);
        assert_eq!(both.images[0].key, b"a");
        assert_eq!(both.images[1].key, b"b");
    }

    #[test]
    fn request_rows_at_boundaries_and_in_order() {
        let limits = Limits { run: 4, kept: 4, rows: 8, gone: 8 };
        let (mut server, mut client) = fresh(limits);
        let before = server.clone();

        expect_refusal(&server.request(b""), 1);
        expect_refusal(&server.request(&[1]), 1);
        expect_refusal(&server.request(&[0]), 1);
        expect_refusal(&server.request(&[2]), 1);
        assert_eq!(server, before);

        client.push(op_add(b"a", b"t"));
        let ok = client.body(0, 0, 1, 1);
        let mut trailing = ok.clone();
        trailing.push(0);
        let mut wrong_inc = ok.clone();
        wrong_inc[1] ^= 0xff;
        let mut both = trailing.clone();
        both[1] ^= 0xff;
        expect_refusal(&server.request(&both), 1);
        expect_refusal(&server.request(&wrong_inc), 2);
        assert_eq!(server, before);

        let mut unregistered = ok.clone();
        unregistered[9] ^= 0xff;
        expect_refusal(&server.request(&unregistered), 2);

        let mut high_base = ok.clone();
        high_base[25] = 0;
        high_base[32] = 1;
        let mut peer_and_base = high_base.clone();
        peer_and_base[1] ^= 0xff;
        expect_refusal(&server.request(&peer_and_base), 2);
        expect_refusal(&server.request(&high_base), 3);

        let gap = client.body(0, 0, 2, 0);
        let mut gap_and_base = gap.clone();
        gap_and_base[32] = 1;
        expect_refusal(&server.request(&gap_and_base), 3);
        let parsed_gap = expect_response(&server.request(&gap));
        assert_eq!(parsed_gap.kind, KIND_GAP);
        assert_eq!(parsed_gap.base, 0);
        assert_eq!(parsed_gap.installation, [7u8; 16]);
        assert!(parsed_gap.images.is_empty() && parsed_gap.outcomes.is_empty());
        assert_eq!(parsed_gap.frontier, 0);
        assert_eq!(parsed_gap.chain, client.chains[0]);
        assert_eq!(server, before);

        let mut bad_chain = ok.clone();
        bad_chain[49] ^= 0xff;
        let mismatch = expect_response(&server.request(&bad_chain));
        assert_eq!(mismatch.kind, KIND_MISMATCH);
        assert!(mismatch.images.is_empty() && mismatch.outcomes.is_empty());
        assert_eq!(server, before);

        let mut ahead = client.body(0, 0, 2, 0);
        ahead[49] ^= 0xff;
        assert_eq!(expect_response(&server.request(&ahead)).kind, KIND_GAP);

        server.position = u64::MAX;
        let mismatch_at_cap = expect_response(&server.request(&bad_chain));
        assert_eq!(mismatch_at_cap.kind, KIND_MISMATCH);
        assert_eq!(server.position, u64::MAX);
        expect_refusal(&server.request(&ok), 5);
        assert_eq!(server.rows.len(), 0);
        server.position = u64::MAX - 1;
        let at_edge = expect_response(&server.request(&ok));
        assert_eq!(at_edge.position, u64::MAX);
        assert_eq!(at_edge.kind, KIND_CHANGES);
        assert_eq!(at_edge.outcomes[0].verdict, V_ACCEPTED);
        client.sent = 1;
        client.position = u64::MAX;
        // Acknowledgement 2 is above frontier 1, and base is the position so the
        // only failing clause is "acknowledged above frontier".
        expect_refusal(&server.request(&client.body(u64::MAX, 2, 2, 0)), 3);
        let replay_cap = client.body(u64::MAX, 0, 1, 0);
        let held = expect_response(&server.request(&replay_cap));
        assert_eq!(held.position, u64::MAX);
        assert_eq!(held.frontier, 1);
        server.position = u64::MAX - 1;
        client.push(op_add(b"b", b"u"));
        client.push(op_add(b"c", b"v"));
        let two = client.body(0, 0, 2, 2);
        let saved = server.clone();
        expect_refusal(&server.request(&two), 5);
        assert_eq!(server, saved);
        server.position = 1;
        client.position = 1;

        client.push(op_add(b"d", b"w"));
        client.push(op_add(b"e", b"x"));
        let four = client.body(1, 0, 2, 4);
        let saved = server.clone();
        expect_refusal(&server.request(&four), 4);
        assert_eq!(server, saved);
        server.position = u64::MAX;
        expect_refusal(&server.request(&four), 5);
        assert_eq!(server.position, u64::MAX);
        server.position = 1;

        let exactly = client.body(1, 0, 2, 3);
        let decided = expect_response(&server.request(&exactly));
        assert_eq!(decided.frontier, 4);
        assert_eq!(decided.outcomes.len(), 4);
        assert_eq!(decided.position, 4);
        client.sent = 4;
        client.position = 4;
        assert_sound(&server);

        let ack_over_frontier = client.body(4, 5, 5, 0);
        expect_refusal(&server.request(&ack_over_frontier), 3);
        // Acknowledged one above first − 1, and not above frontier.
        let ack_above_first = client.body(4, 4, 4, 0);
        expect_refusal(&server.request(&ack_above_first), 3);
        // Equal to first − 1 stands. The acknowledgement rises and the verdicts at it drop.
        let ack_eq_first = expect_response(&server.request(&client.body(4, 4, 5, 0)));
        assert_eq!(ack_eq_first.frontier, 4);
        assert_eq!(ack_eq_first.acknowledged, 4);
        assert!(ack_eq_first.outcomes.is_empty());

        let mut zero_first = ok.clone();
        for b in &mut zero_first[41..49] {
            *b = 0;
        }
        expect_refusal(&server.request(&zero_first), 1);
        let mut overflow = Vec::new();
        overflow.push(1);
        push_u64(&mut overflow, 9);
        overflow.extend_from_slice(&[7u8; 16]);
        push_u64(&mut overflow, 0);
        push_u64(&mut overflow, 0);
        push_u64(&mut overflow, u64::MAX);
        overflow.extend_from_slice(&[0; 32]);
        push_u16(&mut overflow, 2);
        push_u16(&mut overflow, 0);
        push_u16(&mut overflow, 0);
        expect_refusal(&server.request(&overflow), 1);
        let mut at_max = overflow.clone();
        at_max.truncate(at_max.len() - 2);
        at_max[81] = 0;
        at_max[82] = 1;
        let (mut s2, _) = fresh(limits);
        let reply = s2.request(&at_max);
        assert_ne!(reply, vec![3, 1], "one op at number 2^64-1 is readable");

        let mut counted = Vec::new();
        counted.push(1);
        push_u64(&mut counted, 9);
        counted.extend_from_slice(&[7u8; 16]);
        push_u64(&mut counted, 0);
        push_u64(&mut counted, 0);
        push_u64(&mut counted, 1);
        counted.extend_from_slice(&[0; 32]);
        push_u16(&mut counted, limits.run + 1);
        for _ in 0..(limits.run + 1) {
            push_u16(&mut counted, 0);
        }
        expect_refusal(&server.request(&counted), 1);
        assert_sound(&server);
    }

    #[test]
    fn rule_table_each_row_and_each_order() {
        let limits = Limits { run: 8, kept: 16, rows: 2, gone: 4 };
        let (mut server, mut client) = fresh(limits);

        let bad = vec![9u8, 0, 1, b'a', 0, 1, b't'];
        client.push(bad.clone());
        client.push(op_add(b"a", b"t"));
        client.push({
            let mut v = op_add(b"a", b"u");
            v.push(0xff);
            v
        });
        client.push(op_add(b"a", &vec![b'x'; 65]));
        client.push(op_add(b"b", b"u"));
        client.push(op_add(b"c", b"v"));
        client.flush(&mut server, limits);
        let view = client.observe(&mut server, 0);
        let reasons: Vec<_> = view.outcomes.iter().map(|o| (o.verdict, o.reason)).collect();
        assert_eq!(
            reasons,
            vec![
                (V_REFUSED, Some(4)),
                (V_ACCEPTED, None),
                (V_REFUSED, Some(4)),
                (V_REFUSED, Some(1)),
                (V_ACCEPTED, None),
                (V_REFUSED, Some(7)),
            ]
        );
        // Two owed keys is ROWS, not more, so the reply stays changes.
        assert_eq!(view.kind, KIND_CHANGES);
        assert_eq!(view.images.len(), 2);

        assert_eq!(server.other(&op_add(b"a", &vec![b'y'; 65])), vec![DOOR_REFUSED, TITLE_LONG]);
        assert_eq!(server.other(&op_add(b"a", b"t")), vec![DOOR_REFUSED, EXISTS]);
        assert_eq!(server.other(&op_add(b"c", b"v")), vec![DOOR_REFUSED, FULL]);
        assert_eq!(server.other(&[0xff]), vec![DOOR_REFUSED, MALFORMED]);
        assert_eq!(server.other(&op_remove(b"nope")), vec![DOOR_UNCHANGED]);
        let snap = server.clone();
        assert_eq!(server.other(&[]), vec![DOOR_REFUSED, MALFORMED]);
        assert_eq!(server, snap);

        let (mut server, mut client) = fresh(Limits { run: 8, kept: 16, rows: 8, gone: 8 });
        let wide = vec![b'k'; 128];
        client.push(op_add(b"a", &vec![b'a'; 64]));
        client.push(op_add(&wide, b"t"));
        client.push(op_replace(b"missing", &vec![b'z'; 65]));
        client.push(op_replace(b"missing", b"t"));
        client.push(op_replace(b"a", &vec![b'a'; 64]));
        client.push(op_replace(b"a", b"new"));
        client.push(op_append(b"gone", b""));
        client.push(op_append(b"gone", b"xxxx"));
        client.flush(&mut server, Limits { run: 8, kept: 16, rows: 8, gone: 8 });
        let view = client.observe(&mut server, 0);
        let reasons: Vec<_> = view.outcomes.iter().map(|o| (o.verdict, o.reason)).collect();
        assert_eq!(
            reasons,
            vec![
                (V_ACCEPTED, None),
                (V_ACCEPTED, None),
                (V_REFUSED, Some(1)),
                (V_REFUSED, Some(2)),
                (V_ACCEPTED, None),
                (V_ACCEPTED, None),
                (V_REFUSED, Some(2)),
                (V_REFUSED, Some(2)),
            ]
        );
        let a = view.images.iter().find(|i| i.key == b"a").unwrap();
        assert_eq!(a.title, b"new");
        assert!(a.body.is_empty());
        assert!(view.images.iter().any(|i| i.key == wide));

        client.push(op_append(b"a", b""));
        client.push(op_append(b"a", &vec![b'p'; 256]));
        client.push(op_append(b"a", b"q"));
        client.flush(&mut server, Limits { run: 8, kept: 16, rows: 8, gone: 8 });
        let view = client.observe(&mut server, 0);
        let a = view.images.iter().find(|i| i.key == b"a").unwrap();
        assert_eq!(a.body.len(), 256);
        assert_eq!(a.body[..1], b"p"[..]);
        let tail: Vec<_> = view.outcomes.iter().rev().take(3).collect();
        assert_eq!(tail[2].verdict, V_ACCEPTED);
        assert_eq!(tail[1].verdict, V_ACCEPTED);
        assert_eq!(tail[0], &Out { number: tail[0].number, verdict: V_REFUSED, reason: Some(6) });

        client.push(op_remove(b"a"));
        client.push(op_remove(b"a"));
        client.push(op_add(b"a", b"back"));
        client.push(op_replace(b"a", b"back"));
        client.flush(&mut server, Limits { run: 8, kept: 16, rows: 8, gone: 8 });
        let view = client.observe(&mut server, 0);
        let a = view.images.iter().find(|i| i.key == b"a").unwrap();
        assert!(a.present);
        assert_eq!(a.title, b"back");
        assert_eq!(server.removed.iter().filter(|(k, _)| k == b"a").count(), 0);

        assert_eq!(server.other(&op_add(&[0xff], b"t")), vec![DOOR_REFUSED, MALFORMED]);
        assert_eq!(server.other(&op_add(&[], b"t")), vec![DOOR_REFUSED, MALFORMED]);
        let mut long_key = vec![0];
        text_field(&mut long_key, &vec![b'k'; 129]);
        text_field(&mut long_key, b"t");
        assert_eq!(server.other(&long_key), vec![DOOR_REFUSED, MALFORMED]);
        let mut long_title = vec![0];
        text_field(&mut long_title, b"q");
        text_field(&mut long_title, &vec![b't'; 4097]);
        assert!(long_title.len() <= 4229);
        assert_eq!(server.other(&long_title), vec![DOOR_REFUSED, MALFORMED]);
        let mut max_field = vec![0];
        text_field(&mut max_field, &vec![b'k'; 128]);
        text_field(&mut max_field, &vec![b't'; 4096]);
        assert_eq!(max_field.len(), 4229);
        assert_eq!(server.other(&max_field), vec![DOOR_REFUSED, TITLE_LONG]);
        assert_sound(&server);
    }

    #[test]
    fn replay_acknowledgement_and_prefix() {
        let limits = Limits { run: 4, kept: 4, rows: 8, gone: 8 };
        let (mut server, mut client) = fresh(limits);
        client.push(op_add(b"a", b"t"));
        client.push(op_add(b"a", b"u"));
        client.push(op_append(b"a", b"xy"));
        client.flush(&mut server, limits);
        let first = client.observe(&mut server, 0);
        assert_eq!(
            first.outcomes.iter().map(|o| (o.verdict, o.reason)).collect::<Vec<_>>(),
            vec![(V_ACCEPTED, None), (V_REFUSED, Some(3)), (V_ACCEPTED, None)]
        );
        let again = client.body(0, 0, 1, 3);
        let before = server.clone();
        let replay = expect_response(&server.request(&again));
        assert_eq!(replay.outcomes, first.outcomes);
        assert_eq!(server, before);

        let prefix = client.body(0, 0, 1, 1);
        let partial = expect_response(&server.request(&prefix));
        assert_eq!(partial.kind, KIND_CHANGES);
        assert_eq!(partial.outcomes, first.outcomes);
        assert_eq!(partial.chain, client.chains[3]);
        assert_eq!(server, before);

        client.acknowledge(&mut server);
        assert_eq!(client.ack, 3);
        let saved = server.clone();
        // first − 1 is below the stored acknowledgement, and the request's own
        // acknowledgement is not above first − 1, so the reply is stale.
        let resent = client.body(3, 0, 3, 0);
        assert_eq!(expect_response(&server.request(&resent)).kind, KIND_STALE);
        assert_eq!(server, saved);
        // The request's acknowledgement sits above first − 1: wrong base, before stale.
        let number_at_ack = client.body(3, 3, 3, 1);
        expect_refusal(&server.request(&number_at_ack), 3);
        assert_eq!(server, saved);
        assert_eq!(server.installations[&client.installation].acknowledged, 3);

        client.push(op_append(b"a", b"z"));
        let above = client.body(3, 3, 4, 1);
        let next = expect_response(&server.request(&above));
        assert_eq!(next.outcomes.len(), 1);
        assert_eq!(next.outcomes[0].number, 4);
        assert_eq!(next.outcomes[0].verdict, V_ACCEPTED);
        let image = next.images.iter().find(|i| i.key == b"a").unwrap();
        assert_eq!(image.body, b"xyz");
        client.sent = 4;
        client.position = next.position;

        // The request's acknowledgement is 0 and first − 1 is below the stored one.
        let low = client.body(3, 0, 3, 0);
        let saved = server.clone();
        assert_eq!(expect_response(&server.request(&low)).kind, KIND_STALE);
        assert_eq!(server, saved);
        assert_sound(&server);
    }

    #[test]
    fn limits_counted_after_acknowledgement() {
        let limits = Limits { run: 4, kept: 4, rows: 8, gone: 8 };
        let (mut server, mut client) = fresh(limits);
        for i in 0..4 {
            client.push(op_add(&[b'a' + i], b"t"));
        }
        client.flush(&mut server, limits);
        let saved = server.clone();
        client.push(op_add(b"z", b"t"));
        let too = client.body(4, 0, 5, 1);
        expect_refusal(&server.request(&too), 4);
        assert_eq!(server, saved);
        let raised = client.body(4, 1, 5, 1);
        let ok = expect_response(&server.request(&raised));
        assert_eq!(ok.frontier, 5);
        assert_eq!(ok.outcomes.len(), 4);
        assert_eq!(ok.outcomes[0].number, 2);
        assert_sound(&server);
    }

    #[test]
    fn whole_by_count_and_by_floor() {
        let limits = Limits { run: 2, kept: 4, rows: 2, gone: 2 };
        let (mut server, mut client) = fresh(limits);
        client.push(op_add(b"a", b"t"));
        client.push(op_add(b"b", b"t"));
        client.flush(&mut server, limits);
        let at = client.observe(&mut server, 0);
        assert_eq!(at.kind, KIND_CHANGES);
        assert_eq!(at.images.len(), 2);

        client.push(op_remove(b"a"));
        client.flush(&mut server, limits);
        let at = client.observe(&mut server, 0);
        assert_eq!(at.kind, KIND_CHANGES);
        assert_eq!(at.images.len(), 2);
        assert!(at.images.iter().any(|i| i.key == b"a" && !i.present));

        client.push(op_add(b"c", b"t"));
        client.flush(&mut server, limits);
        let past = client.observe(&mut server, 0);
        assert_eq!(past.kind, KIND_WHOLE);
        assert_eq!(past.images.len(), 2);
        assert!(past.images.iter().all(|i| i.present));
        assert!(past.images.iter().all(|i| i.key != b"a"));
        assert_eq!(server.floor, 0);

        let (mut server, mut client) = fresh(limits);
        client.push(op_add(b"a", b"t"));
        client.push(op_add(b"b", b"u"));
        client.push(op_remove(b"a"));
        client.push(op_remove(b"b"));
        client.flush(&mut server, limits);
        assert_eq!(server.floor, 0);
        let at_gone = client.observe(&mut server, 0);
        assert_eq!(at_gone.kind, KIND_CHANGES);
        assert_eq!(at_gone.images.len(), 2);
        assert!(at_gone.images.iter().all(|i| !i.present));

        client.push(op_add(b"c", b"v"));
        client.push(op_add(b"d", b"w"));
        client.push(op_remove(b"c"));
        client.push(op_remove(b"d"));
        client.flush(&mut server, limits);
        assert_eq!(server.floor, 4);
        let below = client.observe(&mut server, 0);
        assert_eq!(below.kind, KIND_WHOLE);
        assert!(below.images.is_empty());
        let on_floor = client.observe(&mut server, 4);
        assert_eq!(on_floor.kind, KIND_CHANGES);
        assert_eq!(on_floor.images.len(), 2);
        assert!(on_floor.images.iter().all(|i| !i.present));
        let under = client.observe(&mut server, 3);
        assert_eq!(under.kind, KIND_WHOLE);
        assert_sound(&server);
    }

    #[test]
    fn limits_at_v1_and_at_two_four_two_two() {
        exercise_limits(Limits::V1);
        exercise_limits(Limits { run: 2, kept: 4, rows: 2, gone: 2 });
    }

    fn exercise_limits(limits: Limits) {
        let (mut server, mut client) = fresh(limits);
        let n = usize::from(limits.run);
        for _ in 0..n {
            client.push(vec![]);
        }
        client.flush(&mut server, limits);
        assert_eq!(server.position, n as u64);
        let ran = client.observe(&mut server, 0);
        assert_eq!(ran.outcomes.len(), n);
        assert!(ran.outcomes.iter().all(|o| o.reason == Some(4)));

        let mut raw = client.body(server.position, 0, 1, 0);
        raw.truncate(81);
        push_u16(&mut raw, limits.run + 1);
        for _ in 0..(limits.run + 1) {
            push_u16(&mut raw, 0);
        }
        let saved = server.clone();
        expect_refusal(&server.request(&raw), 1);
        assert_eq!(server, saved);

        let mut long = client.body(0, 0, 1, 0);
        long.truncate(81);
        push_u16(&mut long, 1);
        push_u16(&mut long, 4230);
        long.extend(std::iter::repeat(0).take(4230));
        expect_refusal(&server.request(&long), 1);

        let (mut server, mut client) = fresh(limits);
        let kept = usize::from(limits.kept);
        for i in 0..kept {
            client.push(op_add(format!("k{i:04}").as_bytes(), b"t"));
        }
        client.flush(&mut server, limits);
        assert_eq!(client.observe(&mut server, 0).outcomes.len(), kept);
        let saved = server.clone();
        client.push(op_add(b"overflow-kept", b"t"));
        let too = client.body(client.position, client.ack, client.sent + 1, 1);
        expect_refusal(&server.request(&too), 4);
        assert_eq!(server, saved);
        // The same new number fits once the request acknowledges one kept verdict.
        let again = client.body(client.position, client.ack + 1, client.sent + 1, 1);
        let parsed = expect_response(&server.request(&again));
        assert_eq!(parsed.frontier, client.sent + 1);
        client.sent += 1;
        client.position = parsed.position;
        client.ack += 1;

        let (mut server, mut client) = fresh(limits);
        let rows = usize::from(limits.rows);
        for i in 0..rows {
            client.push(op_add(format!("r{i:04}").as_bytes(), b"t"));
        }
        client.flush(&mut server, limits);
        let full = client.observe(&mut server, 0);
        assert_eq!(full.kind, KIND_CHANGES);
        assert_eq!(full.images.len(), rows);
        let saved = server.rows.len();
        client.push(op_add(b"one-past-rows", b"t"));
        client.flush(&mut server, limits);
        assert_eq!(server.rows.len(), saved);
        let last = client.observe(&mut server, client.position.saturating_sub(1));
        assert_eq!(last.outcomes.last().unwrap().reason, Some(7));

        let (mut server, mut client) = fresh(limits);
        let gone = usize::from(limits.gone);
        for i in 0..gone {
            let key = format!("g{i:04}").into_bytes();
            client.push(op_add(&key, b"t"));
            client.push(op_remove(&key));
        }
        client.flush(&mut server, limits);
        assert_eq!(server.floor, 0);
        assert_eq!(server.removed.len(), gone);
        let at = client.observe(&mut server, 0);
        assert_eq!(at.kind, KIND_CHANGES);
        assert_eq!(at.images.len(), gone);
        let key = b"g-past".as_slice();
        client.push(op_add(key, b"t"));
        client.push(op_remove(key));
        client.flush(&mut server, limits);
        assert!(server.floor > 0);
        assert_eq!(server.removed.len(), gone);
        let floor = server.floor;
        let below = client.observe(&mut server, floor - 1);
        assert_eq!(below.kind, KIND_WHOLE);
        let on = client.observe(&mut server, floor);
        if server.removed.len() <= usize::from(limits.rows) && server.rows.len() + server.removed.len() <= usize::from(limits.rows) {
            assert_eq!(on.kind, KIND_CHANGES);
        }
        assert_sound(&server);
    }

    #[test]
    fn limits_are_not_constants() {
        let op = op_add(b"a", b"t");
        let mut small = Server::new(1, Limits { run: 2, kept: 4, rows: 1, gone: 1 });
        let mut big = Server::new(1, Limits { run: 2, kept: 4, rows: 2, gone: 2 });
        assert_eq!(small.other(&op), vec![DOOR_CHANGED]);
        assert_eq!(big.other(&op), vec![DOOR_CHANGED]);
        assert_eq!(small.other(&op_add(b"b", b"t")), vec![DOOR_REFUSED, FULL]);
        assert_eq!(big.other(&op_add(b"b", b"t")), vec![DOOR_CHANGED]);

        let inst = [0u8; 16];
        let mut chain = chain_zero(&inst, 1);
        for _ in 0..3 {
            chain = chain_next(&chain, &[]);
        }
        let mut packet = Vec::new();
        packet.push(1);
        push_u64(&mut packet, 1);
        packet.extend_from_slice(&inst);
        push_u64(&mut packet, 0);
        push_u64(&mut packet, 0);
        push_u64(&mut packet, 1);
        packet.extend_from_slice(&chain);
        push_u16(&mut packet, 3);
        for _ in 0..3 {
            push_u16(&mut packet, 0);
        }
        let mut low = Server::new(1, Limits { run: 2, kept: 4, rows: 2, gone: 2 });
        let mut high = Server::new(1, Limits::V1);
        low.register([0; 16]);
        high.register([0; 16]);
        expect_refusal(&low.request(&packet), 1);
        let parsed = expect_response(&high.request(&packet));
        assert_eq!(parsed.outcomes.len(), 3);
        assert!(parsed.outcomes.iter().all(|o| o.reason == Some(4)));
    }

    #[test]
    fn other_writer_position_cap_and_cross_installation() {
        let (mut server, mut client) = fresh(Limits { run: 4, kept: 8, rows: 4, gone: 2 });
        client.push(op_add(b"a", b"t"));
        let limits = server.limits;
        client.flush(&mut server, limits);
        let frontier = client.sent;
        assert_eq!(server.other(&op_add(b"from-other", b"z")), vec![DOOR_CHANGED]);
        assert_eq!(server.installations[&client.installation].frontier, frontier);
        let seen = client.observe(&mut server, 0);
        assert!(seen.images.iter().any(|i| i.key == b"from-other"));
        assert_eq!(seen.frontier, frontier);

        let inst2 = [8u8; 16];
        server.register(inst2);
        let mut other = Client::new(9, inst2);
        other.position = server.position;
        other.push(op_add(b"a", b"nope"));
        other.flush(&mut server, limits);
        assert_eq!(other.observe(&mut server, 0).outcomes[0].reason, Some(3));

        server.position = u64::MAX;
        let saved = server.clone();
        assert_eq!(server.other(&op_add(b"no", b"t")), vec![DOOR_REFUSED, EXHAUSTED]);
        assert_eq!(server.other(&op_remove(b"missing")), vec![DOOR_UNCHANGED]);
        assert_eq!(server.other(b"not-an-op"), vec![DOOR_REFUSED, MALFORMED]);
        assert_eq!(server, saved);
        assert_sound(&server);
    }

    #[test]
    fn same_request_applies_in_order_and_sorts_keys() {
        let (mut server, mut client) = fresh(Limits::V1);
        client.push(op_add(b"b", b"tb"));
        client.push(op_add(b"a", b"ta"));
        client.push(op_append(b"a", b"ZZ"));
        client.push(op_add(b"a", b"again"));
        client.flush(&mut server, Limits::V1);
        let view = client.observe(&mut server, 0);
        assert_eq!(view.images[0].key, b"a");
        assert_eq!(view.images[1].key, b"b");
        assert_eq!(view.images[0].body, b"ZZ");
        assert_eq!(view.outcomes[3].reason, Some(3));
        let mut server = server;
        let echo = op_add("é".as_bytes(), b"t");
        assert_eq!(server.other(&echo), vec![DOOR_CHANGED]);
        let view = client.observe(&mut server, 0);
        let keys: Vec<_> = view.images.iter().map(|i| i.key.clone()).collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
        assert_sound(&server);
    }

    #[test]
    fn stale_request_changes_nothing() {
        let limits = Limits { run: 4, kept: 8, rows: 4, gone: 4 };
        let (mut server, mut client) = fresh(limits);
        client.push(op_add(b"a", b"t"));
        client.push(op_append(b"a", b"x"));
        client.flush(&mut server, limits);
        client.acknowledge(&mut server);
        assert_eq!(server.installations[&client.installation].acknowledged, 2);

        // The run starts at the stored acknowledgement and continues past the
        // frontier, so row 9 would decide a new number if row 5 did not win.
        client.push(op_append(b"a", b"y"));
        let late = client.body(client.position, 0, 2, 2);
        let saved = server.clone();
        let parsed = expect_response(&server.request(&late));
        assert_eq!(parsed.kind, KIND_STALE);
        assert_eq!(parsed.acknowledged, 2);
        assert_eq!(parsed.frontier, 2);
        assert_eq!(parsed.chain, client.chains[2]);
        assert!(parsed.images.is_empty() && parsed.outcomes.is_empty());
        assert_eq!(parsed.position, saved.position);
        assert_eq!(server, saved);
        assert_eq!(server.rows[b"a".as_slice()].body, b"x");
    }

    #[test]
    fn acknowledged_field_of_every_response_kind() {
        let limits = Limits { run: 4, kept: 8, rows: 1, gone: 1 };
        let (mut server, mut client) = fresh(limits);

        client.push(op_add(b"a", b"t"));
        let changes = expect_response(&server.request(&client.body(0, 0, 1, 1)));
        assert_eq!(changes.kind, KIND_CHANGES);
        assert_eq!(changes.acknowledged, 0);
        assert_eq!(changes.frontier, 1);
        client.sent = 1;
        client.position = changes.position;

        // first − 1 above the frontier. The chain bytes are not consulted.
        let mut gap_req = client.body(client.position, 0, 2, 0);
        gap_req[48] = 3;
        let gap = expect_response(&server.request(&gap_req));
        assert_eq!(gap.kind, KIND_GAP);
        assert_eq!(gap.acknowledged, 0);
        assert_eq!(gap.chain, client.chains[1]);
        assert!(gap.images.is_empty() && gap.outcomes.is_empty());

        let mut bad = client.body(client.position, 0, 1, 1);
        bad[49] ^= 0xff;
        let saved = server.clone();
        let mismatch = expect_response(&server.request(&bad));
        assert_eq!(mismatch.kind, KIND_MISMATCH);
        assert_eq!(mismatch.acknowledged, 0);
        assert_eq!(mismatch.chain, client.chains[1]);
        assert!(mismatch.images.is_empty() && mismatch.outcomes.is_empty());
        assert_eq!(server, saved);

        let raised = expect_response(&server.request(&client.body(client.position, 1, 2, 0)));
        assert_eq!(raised.kind, KIND_CHANGES);
        assert_eq!(raised.acknowledged, 1);
        assert!(raised.outcomes.is_empty());

        let saved = server.clone();
        let stale = expect_response(&server.request(&client.body(client.position, 0, 1, 0)));
        assert_eq!(stale.kind, KIND_STALE);
        assert_eq!(stale.acknowledged, 1);
        assert_eq!(stale.chain, client.chains[1]);
        assert!(stale.images.is_empty() && stale.outcomes.is_empty());
        assert_eq!(server, saved);

        client.ack = 1;
        client.push(op_remove(b"a"));
        client.push(op_add(b"b", b"u"));
        client.push(op_remove(b"b"));
        client.flush(&mut server, limits);
        assert_eq!(server.floor, 2);
        let whole = client.observe(&mut server, 0);
        assert_eq!(whole.kind, KIND_WHOLE);
        assert_eq!(whole.acknowledged, 1);
        assert!(whole.images.is_empty());
    }

    #[test]
    fn one_accepted_verdict() {
        let limits = Limits::V1;
        let (mut server, mut client) = fresh(limits);
        client.push(op_add(b"a", b"same"));
        client.push(op_replace(b"a", b"same"));
        client.push(op_replace(b"a", b"next"));
        client.push(op_remove(b"missing"));
        client.push(op_add(b"a", b"nope"));
        client.flush(&mut server, limits);
        let view = client.observe(&mut server, 0);
        assert_eq!(
            view.outcomes.iter().map(|o| (o.verdict, o.reason)).collect::<Vec<_>>(),
            vec![
                (V_ACCEPTED, None),
                (V_ACCEPTED, None),
                (V_ACCEPTED, None),
                (V_ACCEPTED, None),
                (V_REFUSED, Some(EXISTS)),
            ]
        );
        let row = view.images.iter().find(|i| i.key == b"a").unwrap();
        assert_eq!(row.title, b"next");
        assert!(view.outcomes.iter().all(|o| o.verdict == V_ACCEPTED || o.verdict == V_REFUSED));
    }

    #[test]
    fn other_door_unchanged_changed_and_refused() {
        let mut server = Server::new(1, Limits::V1);
        assert_eq!(server.other(&op_remove(b"none")), vec![DOOR_UNCHANGED]);
        assert_eq!(server.other(&op_add(b"a", b"t")), vec![DOOR_CHANGED]);
        assert_eq!(server.other(&op_replace(b"a", b"t")), vec![DOOR_UNCHANGED]);
        assert_eq!(server.other(&op_replace(b"a", b"u")), vec![DOOR_CHANGED]);
        assert_eq!(server.other(&op_add(b"a", b"t")), vec![DOOR_REFUSED, EXISTS]);
        assert_eq!(server.other(&[9]), vec![DOOR_REFUSED, MALFORMED]);
        assert_eq!(server.rows[b"a".as_slice()].title, b"u");
    }

    #[test]
    fn floor_after_readd_and_removal_past_gone() {
        let limits = Limits { run: 4, kept: 8, rows: 4, gone: 1 };
        let (mut server, mut client) = fresh(limits);
        client.push(op_add(b"a", b"t"));
        client.push(op_remove(b"a"));
        client.push(op_add(b"b", b"u"));
        client.push(op_remove(b"b"));
        client.flush(&mut server, limits);
        assert_eq!(server.floor, 2);
        assert_eq!(server.removed.len(), 1);
        assert_eq!(server.removed[0].0, b"b");
        assert_eq!(server.removed[0].1, 4);

        client.push(op_add(b"b", b"back"));
        client.flush(&mut server, limits);
        assert_eq!(server.floor, 2);
        assert!(server.removed.is_empty());
        assert_eq!(server.rows[b"b".as_slice()].at, 5);

        assert_eq!(server.other(&op_remove(b"b")), vec![DOOR_CHANGED]);
        assert_eq!(server.floor, 2);
        assert_eq!(server.removed.len(), 1);
        assert_eq!(server.removed[0].1, 6);

        assert_eq!(server.other(&op_add(b"c", b"v")), vec![DOOR_CHANGED]);
        assert_eq!(server.other(&op_remove(b"c")), vec![DOOR_CHANGED]);
        assert_eq!(server.floor, 6);
        assert_eq!(server.removed.len(), 1);
        assert_eq!(server.removed[0].0, b"c");
        assert_eq!(server.removed[0].1, 8);

        let floor = server.floor;
        assert_eq!(server.other(&op_add(b"c", b"again")), vec![DOOR_CHANGED]);
        assert_eq!(server.floor, floor);
        assert!(server.removed.is_empty());
        assert!(server.rows.contains_key(b"c".as_slice()));
    }

    #[test]
    fn empty_run_with_a_wrong_chain() {
        let limits = Limits { run: 4, kept: 8, rows: 4, gone: 4 };
        let (mut server, mut client) = fresh(limits);
        client.push(op_add(b"a", b"t"));
        client.push(op_append(b"a", b"z"));
        client.flush(&mut server, limits);
        let saved = server.clone();

        // Last number is 1, below the frontier. The frontier's chain is the wrong one.
        let mut early = client.body(server.position, 0, 2, 0);
        early[49..81].copy_from_slice(&client.chains[2]);
        let mismatch = expect_response(&server.request(&early));
        assert_eq!(mismatch.kind, KIND_MISMATCH);
        assert_eq!(mismatch.acknowledged, 0);
        assert!(mismatch.images.is_empty() && mismatch.outcomes.is_empty());
        assert_eq!(server, saved);

        let ok = expect_response(&server.request(&client.body(server.position, 0, 2, 0)));
        assert_eq!(ok.kind, KIND_CHANGES);
        assert_eq!(ok.frontier, 2);
        assert_eq!(ok.chain, client.chains[2]);
        assert_eq!(server, saved);

        let mut tip = client.body(server.position, 0, 3, 0);
        tip[49] ^= 0xff;
        let tip_bad = expect_response(&server.request(&tip));
        assert_eq!(tip_bad.kind, KIND_MISMATCH);
        assert_eq!(server, saved);
    }

    #[test]
    fn title_of_4097_bytes() {
        let limits = Limits::V1;
        let (mut server, mut client) = fresh(limits);
        let op = op_add(b"k", &vec![b't'; 4097]);
        assert_eq!(op.len(), 4103);
        assert!(op.len() <= usize::from(MAX_OP));
        client.push(op);
        let parsed = expect_response(&server.request(&client.body(0, 0, 1, 1)));
        assert_eq!(parsed.kind, KIND_CHANGES);
        assert_eq!(parsed.outcomes.len(), 1);
        assert_eq!(parsed.outcomes[0].verdict, V_REFUSED);
        assert_eq!(parsed.outcomes[0].reason, Some(MALFORMED));
        assert!(server.rows.is_empty());
        client.sent = 1;
        client.position = parsed.position;

        // The same length through the other door is a refusal, not a stored row.
        assert_eq!(server.other(&op_add(b"k", &vec![b't'; 4097])), vec![DOOR_REFUSED, MALFORMED]);
        assert!(server.rows.is_empty());
        assert_eq!(server.position, client.position);
    }

    #[test]
    fn fuzz_one_hundred_thousand() {
        let limits = Limits { run: 8, kept: 16, rows: 8, gone: 4 };
        let (mut server, mut client) = fresh(limits);
        client.push(op_add(b"a", b"title"));
        client.push(op_append(b"a", b"body"));
        client.push(op_add(b"b", b"other"));
        client.push(op_remove(b"b"));
        client.flush(&mut server, limits);
        client.acknowledge(&mut server);
        server.register([9u8; 16]);
        server.restart();
        assert_eq!(server.other(&op_replace(b"a", b"title")), vec![DOOR_UNCHANGED]);
        assert_sound(&server);

        let mut rng = Lcg(0x6F11_5EED);
        for i in 0..100_000 {
            let len = if i % 997 == 0 {
                4229
            } else {
                (rng.next() % 257) as usize
            };
            let bytes = rng.bytes(len);
            let reply = server.request(&bytes);
            read_reply(&reply).unwrap_or_else(|e| panic!("request {i} {e} {}", hex(&reply)));
            let verdict = server.other(&bytes);
            read_verdict(&verdict).unwrap_or_else(|e| panic!("other {i} {e}"));
        }
        assert_sound(&server);
        let still = client.observe(&mut server, 0);
        assert!(still.position >= 4);
        assert_eq!(still.incarnation, 9);
    }

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_mul(0x9E3779B97F4A7C15).wrapping_add(0xBF58476D1CE4E5B9);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
            z ^ (z >> 31)
        }
        fn bytes(&mut self, n: usize) -> Vec<u8> {
            let mut v = vec![0u8; n];
            let mut i = 0;
            while i < n {
                let x = self.next().to_le_bytes();
                let m = (n - i).min(8);
                v[i..i + m].copy_from_slice(&x[..m]);
                i += m;
            }
            v
        }
    }
}
