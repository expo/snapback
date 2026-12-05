//! The judge proper: a set of possible worlds. A `Stopped` exchange may
//! have decided any prefix of its run (UNDECIDED 1), so one world is kept
//! per reachable state and each later observation filters the set.

use std::collections::BTreeSet;

use crate::model::{Inst, Verdict, World};
use crate::packet::{
    Header, MAX_IMAGES, MAX_OUTCOMES, ReqParse, RequestP, ResponseP, next_chain, parse_request,
    parse_response, submission_digest,
};
use crate::{OtherSeen, Refusal, Seen};

/// Cap on possible worlds; deduplication keeps honest histories at one.
const MAX_WORLDS: usize = 32;

pub struct Inner {
    worlds: Vec<World>,
}

impl Inner {
    pub fn new(incarnation: u64) -> Self {
        Inner {
            worlds: vec![World::new(incarnation)],
        }
    }

    pub fn register(&mut self, installation: [u8; 16]) {
        for w in &mut self.worlds {
            let incarnation = w.incarnation;
            w.insts
                .entry(installation)
                .or_insert_with(|| Inst::new(incarnation, &installation));
        }
    }

    pub fn restart(&mut self) {
        // Rule 9: "A restart loses no decision, verdict, write ID record
        // or acknowledgement." Every world survives unchanged.
    }

    pub fn request(&mut self, bytes: &[u8], seen: Seen<'_>) -> Result<(), String> {
        let mut kept: Vec<World> = Vec::new();
        let mut first_err: Option<String> = None;
        for w in &self.worlds {
            match process_request(w, bytes, seen) {
                Ok(next) => {
                    for n in next {
                        if !kept.contains(&n) {
                            kept.push(n);
                        }
                    }
                }
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        self.finish(kept, first_err)
    }

    pub fn other(&mut self, operation: &[u8], seen: OtherSeen) -> Result<(), String> {
        let mut kept: Vec<World> = Vec::new();
        let mut first_err: Option<String> = None;
        for w in &self.worlds {
            match crate::other::process_other(w, operation, seen) {
                Ok(next) => {
                    for n in next {
                        if !kept.contains(&n) {
                            kept.push(n);
                        }
                    }
                }
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        self.finish(kept, first_err)
    }

    fn finish(&mut self, mut kept: Vec<World>, first_err: Option<String>) -> Result<(), String> {
        if kept.is_empty() {
            return Err(first_err.unwrap_or_else(|| "no rule allows this step".to_string()));
        }
        kept.truncate(MAX_WORLDS);
        self.worlds = kept;
        Ok(())
    }
}

fn process_request(world: &World, bytes: &[u8], seen: Seen<'_>) -> Result<Vec<World>, String> {
    match parse_request(bytes) {
        ReqParse::Bad(header) => process_bad_packet(world, header.as_ref(), seen),
        ReqParse::Good(req) => process_good(world, &req, seen),
    }
}

fn process_bad_packet(
    world: &World,
    header: Option<&Header>,
    seen: Seen<'_>,
) -> Result<Vec<World>, String> {
    let err = || "Packets: a packet that fails the checks is a packet error".to_string();
    match seen {
        Seen::Stopped | Seen::Refused(Refusal::PacketError) => Ok(vec![world.clone()]),
        // UNDECIDED 7: with a readable header, a wrong-peer or wrong-base
        // ground that independently holds is also accepted.
        Seen::Refused(Refusal::WrongPeer) => match header {
            Some(h) if peer_wrong(world, h.incarnation, &h.installation) => Ok(vec![world.clone()]),
            _ => Err(err()),
        },
        Seen::Refused(Refusal::WrongBase) => match header {
            Some(h)
                if !peer_wrong(world, h.incarnation, &h.installation)
                    && base_definitely_wrong(world, h) =>
            {
                Ok(vec![world.clone()])
            }
            _ => Err(err()),
        },
        _ => Err(err()),
    }
}

fn peer_wrong(world: &World, incarnation: u64, installation: &[u8; 16]) -> bool {
    // Rule 1: "A request from another incarnation or an unregistered
    // installation is refused as a wrong peer and changes nothing."
    incarnation != world.incarnation || !world.insts.contains_key(installation)
}

fn base_definitely_wrong(world: &World, h: &Header) -> bool {
    let Some(inst) = world.insts.get(&h.installation) else {
        return false;
    };
    // Rule 2: base above the latest cut, or acknowledgement above the
    // frontier or above the base.
    h.ack > inst.frontier || h.ack > h.base || world.base_above_latest(h.base) == Some(true)
}

fn expect_refusal(
    world: &World,
    seen: Seen<'_>,
    want: Refusal,
    msg: &str,
) -> Result<Vec<World>, String> {
    match seen {
        Seen::Stopped => Ok(vec![world.clone()]),
        Seen::Refused(r) if r == want => Ok(vec![world.clone()]),
        _ => Err(msg.to_string()),
    }
}

fn process_good(world: &World, req: &RequestP, seen: Seen<'_>) -> Result<Vec<World>, String> {
    if peer_wrong(world, req.incarnation, &req.installation) {
        return expect_refusal(world, seen, Refusal::WrongPeer, "rule 1: wrong peer");
    }
    let Some(inst) = world.insts.get(&req.installation) else {
        return expect_refusal(world, seen, Refusal::WrongPeer, "rule 1: wrong peer");
    };
    let old_frontier = inst.frontier;
    let old_ack = inst.ack;
    // Rule 2 (base and acknowledgement). UNDECIDED 8: when "above the
    // latest cut" is unknowable, a wrong-base refusal is also allowed.
    let ack_bad = req.ack > old_frontier || req.ack > req.base;
    let above = world.base_above_latest(req.base);
    if ack_bad || above == Some(true) {
        return expect_refusal(world, seen, Refusal::WrongBase, "rule 2: wrong base");
    }
    if above.is_none() && seen == Seen::Refused(Refusal::WrongBase) {
        return Ok(vec![world.clone()]);
    }
    // Rule 3, gap: "If it is above the frontier plus one, or the numbers
    // are not consecutive, the reply is a gap."
    let subs = &req.submissions;
    let gap = !subs.is_empty()
        && (subs[0].number > old_frontier.saturating_add(1)
            || subs
                .windows(2)
                .any(|w| w[0].number.checked_add(1) != Some(w[1].number)));
    if gap {
        return expect_non_sync(world, req, seen, 1, "rule 3: a gap reply was owed");
    }
    if chain_bad(inst, subs) {
        return expect_non_sync(world, req, seen, 2, "rule 3: a chain mismatch was owed");
    }
    process_sync(world, req, seen, old_frontier, old_ack)
}

fn chain_bad(inst: &Inst, subs: &[crate::packet::SubmissionP]) -> bool {
    for (i, sub) in subs.iter().enumerate() {
        // "Each submission's digest must be the digest of its write ID
        // and operation bytes"
        if submission_digest(&sub.write_id, &sub.op) != sub.digest {
            return true;
        }
        // "and its chain the next chain from the previous submission
        // (from the recorded chain at the number before the first)"
        let previous = if i == 0 {
            inst.chain_at(sub.number - 1)
        } else {
            subs[i - 1].chain
        };
        if next_chain(&previous, &sub.digest) != sub.chain {
            return true;
        }
        // "a number already decided must carry exactly the recorded
        // write ID, digest and chain"
        if sub.number <= inst.frontier {
            let rec = &inst.numbers[(sub.number - 1) as usize];
            if rec.write_id != sub.write_id || rec.digest != sub.digest || rec.chain != sub.chain {
                return true;
            }
        }
    }
    false
}

fn expect_non_sync(
    world: &World,
    req: &RequestP,
    seen: Seen<'_>,
    want_reply: u8,
    msg: &str,
) -> Result<Vec<World>, String> {
    match seen {
        Seen::Stopped => Ok(vec![world.clone()]),
        Seen::Response(bytes) => {
            let resp = parse_response(bytes)
                .ok_or_else(|| "Packets: malformed response packet".to_string())?;
            if resp.reply != want_reply {
                return Err(msg.to_string());
            }
            check_echo(world, req, &resp)?;
            let inst = &world.insts[&req.installation];
            // "A gap or mismatch returns the current cut, frontier and
            // chain and changes nothing." UNDECIDED 12.
            if resp.frontier != inst.frontier || resp.chain != inst.chain() {
                return Err("rule 3: gap/mismatch must return current frontier and chain".into());
            }
            let mut next = world.clone();
            if !next.record_cut(resp.served, next.latest_version()) {
                return Err("rule 2: served cut names another snapshot".into());
            }
            Ok(vec![next])
        }
        Seen::Refused(_) => Err(msg.to_string()),
    }
}

fn check_echo(world: &World, req: &RequestP, resp: &ResponseP) -> Result<(), String> {
    // UNDECIDED 12: the response echoes incarnation, installation and
    // request base cut.
    if resp.incarnation != world.incarnation
        || resp.installation != req.installation
        || resp.base != req.base
    {
        return Err("Packets: response does not echo the request".to_string());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn process_sync(
    world: &World,
    req: &RequestP,
    seen: Seen<'_>,
    old_frontier: u64,
    old_ack: u64,
) -> Result<Vec<World>, String> {
    let subs = &req.submissions;
    let fresh: Vec<&crate::packet::SubmissionP> =
        subs.iter().filter(|s| s.number > old_frontier).collect();
    // Rule 5: "The stored acknowledgement becomes the larger of the
    // stored one and the request's."
    let new_ack = old_ack.max(req.ack);

    let mut sim = world.clone();
    for sub in &fresh {
        sim.decide(&req.installation, sub);
    }
    if let Some(inst) = sim.insts.get_mut(&req.installation) {
        inst.ack = new_ack;
    }
    let new_frontier = sim.insts[&req.installation].frontier;

    // Rule 8 owed outcomes (UNDECIDED 16: against the updated stored ack):
    // every decided number above it, plus every number at or below it
    // presented again in this run.
    let presented_below = subs.iter().filter(|s| s.number <= new_ack).count() as u64;
    let outcome_count = (new_frontier - new_ack) + presented_below;
    let mut owed_outcomes: BTreeSet<u64> = BTreeSet::new();
    let mut n = new_ack.saturating_add(1);
    while n <= new_frontier {
        owed_outcomes.insert(n);
        n += 1;
    }
    for s in subs {
        if s.number <= new_ack {
            owed_outcomes.insert(s.number);
        }
    }
    let (base_lo, base_hi) = world.base_range(req.base);
    let upto = sim.latest_version();
    let mut owed_lo = sim.owed_images(base_lo, upto);
    let mut owed_hi = sim.owed_images(base_hi, upto);
    // A write-bit outcome owes its key's image too (rule 8), including
    // for re-presented numbers at or below the acknowledgement.
    {
        let inst = &sim.insts[&req.installation];
        for number in &owed_outcomes {
            if let Verdict::Accepted {
                must_write: true,
                key,
            } = &inst.numbers[(*number - 1) as usize].verdict
            {
                owed_lo.insert(key.clone());
                owed_hi.insert(key.clone());
            }
        }
    }
    // Rule 4: "If the outcomes or images the reply would owe exceed their
    // envelope, the exchange refuses with too many changes before
    // changing anything."
    let tmc_definite = outcome_count > MAX_OUTCOMES as u64 || owed_hi.len() > MAX_IMAGES;
    let tmc_possible = outcome_count > MAX_OUTCOMES as u64 || owed_lo.len() > MAX_IMAGES;

    match seen {
        Seen::Stopped => {
            if tmc_definite {
                // Bounds are refused "before changing anything".
                return Ok(vec![world.clone()]);
            }
            Ok(stopped_worlds(world, req, &fresh, old_ack, new_ack))
        }
        Seen::Refused(Refusal::TooManyChanges) => {
            if tmc_possible {
                Ok(vec![world.clone()])
            } else {
                Err("rule 4: the owed reply fit its envelope".to_string())
            }
        }
        Seen::Refused(other) => Err(format!(
            "rule 8: a sync reply was owed, not refusal {other:?}"
        )),
        Seen::Response(bytes) => {
            if tmc_definite {
                return Err("rule 4: too many changes was owed".to_string());
            }
            let resp = parse_response(bytes)
                .ok_or_else(|| "Packets: malformed response packet".to_string())?;
            if resp.reply != 0 {
                return Err("rule 8: a sync reply was owed".to_string());
            }
            validate_sync(sim, req, &resp, &owed_hi, &owed_outcomes).map(|w| vec![w])
        }
    }
}

/// Worlds reachable when the server stopped during a sync exchange:
/// any prefix of the fresh numbers decided, acknowledgement stored or not.
/// UNDECIDED 1.
fn stopped_worlds(
    world: &World,
    req: &RequestP,
    fresh: &[&crate::packet::SubmissionP],
    old_ack: u64,
    new_ack: u64,
) -> Vec<World> {
    let mut out: Vec<World> = Vec::new();
    for k in 0..=fresh.len() {
        let mut w = world.clone();
        for sub in &fresh[..k] {
            w.decide(&req.installation, sub);
        }
        for ack in [old_ack, new_ack] {
            let mut w = w.clone();
            if let Some(inst) = w.insts.get_mut(&req.installation) {
                inst.ack = ack;
            }
            if !out.contains(&w) {
                out.push(w);
            }
        }
    }
    out
}

fn validate_sync(
    mut sim: World,
    req: &RequestP,
    resp: &ResponseP,
    owed_images: &BTreeSet<Vec<u8>>,
    owed_outcomes: &BTreeSet<u64>,
) -> Result<World, String> {
    check_echo(&sim, req, resp)?;
    let inst = &sim.insts[&req.installation];
    // "The reply's frontier and chain are the installation's, read after
    // its decisions."
    if resp.frontier != inst.frontier {
        return Err("rule 8: wrong decided frontier in reply".to_string());
    }
    if resp.chain != inst.chain() {
        return Err("rule 8: wrong chain in reply".to_string());
    }
    // Images: owed ones present; "further images must also describe
    // their key at that cut".
    let rows = sim.rows().clone();
    let mut image_ids: BTreeSet<&[u8]> = BTreeSet::new();
    for img in &resp.images {
        image_ids.insert(&img.id);
        let truthful = match rows.get(&img.id) {
            Some(row) => img.present && img.title == row.title && img.body == row.body,
            None => !img.present,
        };
        if !truthful {
            return Err("rule 8: image does not describe its key at the served cut".into());
        }
    }
    for id in owed_images {
        if !image_ids.contains(id.as_slice()) {
            return Err("rule 8: missing owed image".to_string());
        }
    }
    // Outcomes: owed ones present, every one true; "it may carry further
    // true outcomes for numbers already decided, inside the bound of 192".
    let mut seen_numbers: BTreeSet<u64> = BTreeSet::new();
    for oc in &resp.outcomes {
        seen_numbers.insert(oc.number);
        let inst = &sim.insts[&req.installation];
        let rec = &inst.numbers[(oc.number - 1) as usize];
        match &rec.verdict {
            Verdict::Accepted { must_write, key } => {
                if oc.tag == 3 {
                    return Err("rule 8: untrue outcome (accepted reported refused)".into());
                }
                // "The write bit must be set when the decision changed
                // the key's image and may be set when it did not"
                // (UNDECIDED 6); "when it is set the reply carries that
                // key's image".
                if *must_write && oc.tag != 2 {
                    return Err("rule 8: write bit missing for a changed image".into());
                }
                if oc.tag == 2 && !image_ids.contains(key.as_slice()) {
                    return Err("rule 8: write bit set without the key's image".into());
                }
            }
            Verdict::Refused { reasons } => {
                if oc.tag != 3 {
                    return Err("rule 8: untrue outcome (refused reported accepted)".into());
                }
                let Some(reason) = oc.reason else {
                    return Err("Packets: refusal outcome without a reason".to_string());
                };
                if !reasons.contains(&reason) {
                    return Err("rule 6: untrue refusal reason".to_string());
                }
            }
        }
    }
    for n in owed_outcomes {
        if !seen_numbers.contains(n) {
            return Err("rule 8: missing owed outcome".to_string());
        }
    }
    // Narrow recorded refusal reasons to the reported ones.
    for oc in &resp.outcomes {
        if let (3, Some(reason)) = (oc.tag, oc.reason) {
            let write_id = {
                let Some(inst) = sim.insts.get_mut(&req.installation) else {
                    continue;
                };
                let rec = &mut inst.numbers[(oc.number - 1) as usize];
                let write_id = rec.write_id;
                if let Verdict::Refused { reasons } = &mut rec.verdict {
                    *reasons = vec![reason];
                }
                write_id
            };
            if let Some((_, Verdict::Refused { reasons })) = sim.write_ids.get_mut(&write_id)
                && reasons.contains(&reason)
            {
                *reasons = vec![reason];
            }
        }
    }
    if !sim.record_cut(resp.served, sim.latest_version()) {
        return Err("rule 2: served cut names another snapshot".to_string());
    }
    Ok(sim)
}
