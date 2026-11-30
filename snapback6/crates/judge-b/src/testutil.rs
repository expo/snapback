//! Test-only packet encoders (built from the layout in `WIRE.md`) and a
//! small honest server used to produce replies for the judge to accept.

use std::collections::BTreeSet;

use crate::model::{Inst, Verdict, World, evaluate};
use crate::packet::{
    OpParse, ReqParse, SubmissionP, initial_chain, next_chain, parse_operation, parse_request,
    submission_digest,
};
use crate::{OtherSeen, Refusal};

pub const INC: u64 = 7;

pub fn inst() -> [u8; 16] {
    [3u8; 16]
}

pub fn wid(b: u8) -> [u8; 16] {
    [b; 16]
}

fn put_u16(out: &mut Vec<u8>, v: usize) {
    out.extend_from_slice(&(v as u16).to_be_bytes());
}

fn put_text(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u16(out, bytes.len());
    out.extend_from_slice(bytes);
}

/// Operation record: tag, ID, and text unless remove (tag 2).
pub fn enc_op(tag: u8, id: &[u8], text: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    put_text(&mut out, id);
    if tag != 2 {
        put_text(&mut out, text);
    }
    out
}

pub fn add(id: &str, title: &str) -> Vec<u8> {
    enc_op(0, id.as_bytes(), title.as_bytes())
}

pub fn replace(id: &str, title: &str) -> Vec<u8> {
    enc_op(1, id.as_bytes(), title.as_bytes())
}

pub fn remove(id: &str) -> Vec<u8> {
    enc_op(2, id.as_bytes(), &[])
}

pub fn append(id: &str, text: &str) -> Vec<u8> {
    enc_op(3, id.as_bytes(), text.as_bytes())
}

pub fn enc_submission(
    number: u64,
    write_id: [u8; 16],
    digest: [u8; 32],
    chain: [u8; 32],
    op: &[u8],
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&number.to_be_bytes());
    out.extend_from_slice(&write_id);
    out.extend_from_slice(&digest);
    out.extend_from_slice(&chain);
    put_text(&mut out, op);
    out
}

pub fn enc_request(
    incarnation: u64,
    installation: [u8; 16],
    base: u64,
    ack: u64,
    submissions: &[Vec<u8>],
) -> Vec<u8> {
    let mut out = vec![1u8];
    out.extend_from_slice(&incarnation.to_be_bytes());
    out.extend_from_slice(&installation);
    out.extend_from_slice(&base.to_be_bytes());
    out.extend_from_slice(&ack.to_be_bytes());
    put_u16(&mut out, submissions.len());
    for s in submissions {
        out.extend_from_slice(s);
    }
    out
}

/// One image argument to `enc_response`: the ID and, when present, its
/// `(title, body)`.
pub type ImageArg = (Vec<u8>, Option<(Vec<u8>, Vec<u8>)>);

/// Images as `(id, Some((title, body)))` for present, `(id, None)` for a
/// tombstone; outcomes as `(number, tag, reason)`.
#[allow(clippy::too_many_arguments)]
pub fn enc_response(
    reply: u8,
    incarnation: u64,
    installation: [u8; 16],
    base: u64,
    served: u64,
    frontier: u64,
    chain: [u8; 32],
    images: &[ImageArg],
    outcomes: &[(u64, u8, Option<u8>)],
) -> Vec<u8> {
    let mut out = vec![2u8, reply];
    out.extend_from_slice(&incarnation.to_be_bytes());
    out.extend_from_slice(&installation);
    out.extend_from_slice(&base.to_be_bytes());
    out.extend_from_slice(&served.to_be_bytes());
    out.extend_from_slice(&frontier.to_be_bytes());
    out.extend_from_slice(&chain);
    put_u16(&mut out, images.len());
    for (id, row) in images {
        put_text(&mut out, id);
        match row {
            None => out.push(0),
            Some((title, body)) => {
                out.push(1);
                put_text(&mut out, title);
                put_text(&mut out, body);
            }
        }
    }
    put_u16(&mut out, outcomes.len());
    for (number, tag, reason) in outcomes {
        out.extend_from_slice(&number.to_be_bytes());
        out.push(*tag);
        if let Some(r) = reason {
            out.push(*r);
        }
    }
    out
}

/// Builds consecutive, correctly chained submissions for one installation.
pub struct RunBuilder {
    pub chain: [u8; 32],
    pub next: u64,
}

impl RunBuilder {
    pub fn new(incarnation: u64, installation: &[u8; 16]) -> Self {
        RunBuilder {
            chain: initial_chain(installation, incarnation),
            next: 1,
        }
    }

    pub fn sub(&mut self, write_id: [u8; 16], op: Vec<u8>) -> Vec<u8> {
        let digest = submission_digest(&write_id, &op);
        self.chain = next_chain(&self.chain, &digest);
        let encoded = enc_submission(self.next, write_id, digest, self.chain, &op);
        self.next += 1;
        encoded
    }
}

pub enum Srv {
    Resp(Vec<u8>),
    Ref(Refusal),
}

/// A small honest server (tests only). Cut values equal version numbers,
/// which is one spacing the text allows: rule 2, "how far apart later
/// cuts are is the server's choice".
pub struct Server {
    pub world: World,
}

impl Server {
    pub fn new(incarnation: u64) -> Self {
        Server {
            world: World::new(incarnation),
        }
    }

    pub fn register(&mut self, installation: [u8; 16]) {
        let incarnation = self.world.incarnation;
        self.world
            .insts
            .entry(installation)
            .or_insert_with(|| Inst::new(incarnation, &installation));
    }

    fn cut(&self) -> u64 {
        self.world.latest_version() as u64
    }

    fn note_cut(&mut self) {
        let v = self.world.latest_version();
        let _ = self.world.record_cut(v as u64, v);
    }

    pub fn row(&self, id: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
        self.world
            .rows()
            .get(id)
            .map(|r| (r.title.clone(), r.body.clone()))
    }

    pub fn handle(&mut self, bytes: &[u8]) -> Srv {
        let req = match parse_request(bytes) {
            ReqParse::Bad(_) => return Srv::Ref(Refusal::PacketError),
            ReqParse::Good(req) => req,
        };
        if req.incarnation != self.world.incarnation
            || !self.world.insts.contains_key(&req.installation)
        {
            return Srv::Ref(Refusal::WrongPeer);
        }
        let frontier = self.world.insts[&req.installation].frontier;
        if req.base > self.cut() || req.ack > frontier || req.ack > req.base {
            return Srv::Ref(Refusal::WrongBase);
        }
        let subs = &req.submissions;
        let gap = !subs.is_empty()
            && (subs[0].number > frontier + 1
                || subs
                    .windows(2)
                    .any(|w| w[0].number.checked_add(1) != Some(w[1].number)));
        if gap {
            return self.non_sync(&req, 1);
        }
        if self.chain_bad(&req.installation, subs) {
            return self.non_sync(&req, 2);
        }
        self.sync(req, frontier)
    }

    fn non_sync(&mut self, req: &crate::packet::RequestP, reply: u8) -> Srv {
        let inst = &self.world.insts[&req.installation];
        Srv::Resp(enc_response(
            reply,
            self.world.incarnation,
            req.installation,
            req.base,
            self.cut(),
            inst.frontier,
            inst.chain(),
            &[],
            &[],
        ))
    }

    fn chain_bad(&self, installation: &[u8; 16], subs: &[SubmissionP]) -> bool {
        let inst = &self.world.insts[installation];
        for (i, sub) in subs.iter().enumerate() {
            if submission_digest(&sub.write_id, &sub.op) != sub.digest {
                return true;
            }
            let previous = if i == 0 {
                inst.chain_at(sub.number - 1)
            } else {
                subs[i - 1].chain
            };
            if next_chain(&previous, &sub.digest) != sub.chain {
                return true;
            }
            if sub.number <= inst.frontier {
                let rec = &inst.numbers[(sub.number - 1) as usize];
                if rec.write_id != sub.write_id
                    || rec.digest != sub.digest
                    || rec.chain != sub.chain
                {
                    return true;
                }
            }
        }
        false
    }

    fn sync(&mut self, req: crate::packet::RequestP, old_frontier: u64) -> Srv {
        let old_ack = self.world.insts[&req.installation].ack;
        let new_ack = old_ack.max(req.ack);
        let mut sim = self.world.clone();
        for sub in req.submissions.iter().filter(|s| s.number > old_frontier) {
            sim.decide(&req.installation, sub);
        }
        let new_frontier = sim.insts[&req.installation].frontier;
        let presented_below = req
            .submissions
            .iter()
            .filter(|s| s.number <= new_ack)
            .count() as u64;
        let outcome_count = (new_frontier - new_ack) + presented_below;
        let base_version = (req.base as usize).min(sim.latest_version());
        let mut image_ids = sim.owed_images(base_version, sim.latest_version());
        // Outcomes first, so write-bit keys join the image set.
        let mut outcomes: Vec<(u64, u8, Option<u8>)> = Vec::new();
        let mut numbers: BTreeSet<u64> = BTreeSet::new();
        let mut n = new_ack + 1;
        while n <= new_frontier {
            numbers.insert(n);
            n += 1;
        }
        for s in &req.submissions {
            if s.number <= new_ack {
                numbers.insert(s.number);
            }
        }
        for number in &numbers {
            let rec = &sim.insts[&req.installation].numbers[(*number - 1) as usize];
            match &rec.verdict {
                Verdict::Accepted { must_write, key } => {
                    if *must_write {
                        image_ids.insert(key.clone());
                        outcomes.push((*number, 2, None));
                    } else {
                        outcomes.push((*number, 1, None));
                    }
                }
                Verdict::Refused { reasons } => outcomes.push((*number, 3, Some(reasons[0]))),
            }
        }
        if outcome_count > 192 || image_ids.len() > 128 {
            return Srv::Ref(Refusal::TooManyChanges);
        }
        self.world = sim;
        if let Some(inst) = self.world.insts.get_mut(&req.installation) {
            inst.ack = new_ack;
        }
        self.note_cut();
        let rows = self.world.rows().clone();
        let images: Vec<ImageArg> = image_ids
            .iter()
            .map(|id| {
                (
                    id.clone(),
                    rows.get(id).map(|r| (r.title.clone(), r.body.clone())),
                )
            })
            .collect();
        let inst = &self.world.insts[&req.installation];
        Srv::Resp(enc_response(
            0,
            self.world.incarnation,
            req.installation,
            req.base,
            self.cut(),
            inst.frontier,
            inst.chain(),
            &images,
            &outcomes,
        ))
    }

    pub fn other(&mut self, operation: &[u8]) -> OtherSeen {
        let parsed = parse_operation(operation);
        if matches!(parsed, OpParse::BadId) {
            return OtherSeen::PacketError;
        }
        match evaluate(self.world.rows(), &parsed) {
            crate::model::Eval::BadId => OtherSeen::PacketError,
            crate::model::Eval::Refused(reasons) => OtherSeen::Refused(reasons[0]),
            crate::model::Eval::Accepted { key, new_row } => {
                self.world.apply_accepted(&key, new_row);
                self.note_cut();
                OtherSeen::Done
            }
        }
    }
}

/// Drive one request through the honest server and judge jointly.
pub fn drive(judge: &mut crate::Judge, server: &mut Server, req: &[u8]) {
    match server.handle(req) {
        Srv::Resp(bytes) => {
            let r = judge.request(req, crate::Seen::Response(&bytes));
            assert!(r.is_ok(), "judge refused honest reply: {r:?}");
        }
        Srv::Ref(r) => {
            let res = judge.request(req, crate::Seen::Refused(r));
            assert!(res.is_ok(), "judge refused honest refusal: {res:?}");
        }
    }
}
