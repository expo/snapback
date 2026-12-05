use super::{
    Error, RefusedExchange,
    packets::{
        EVIDENCE_LIMIT, Edit, IMAGE_LIMIT, Image, Outcome, Refusal, Reply, Request, Response,
        Submission, chain_start,
    },
    program,
};
use crate::{
    RuntimeError,
    engine::mutation::ProgramHost,
    rows::Rows,
    store_port::{
        AnyStore, AnyTx, ReadSnapshot,
        numbered::{Decision, Frontier, Numbered, Proof},
    },
};
use std::collections::{BTreeMap, btree_map::Entry};

pub(super) struct Encoded {
    pub cut: u64,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy)]
pub(super) enum Schedule<'a> {
    Complete,
    OtherBeforeSnapshot(&'a Edit),
    Stop(StopState),
}

#[derive(Clone, Copy)]
pub(super) enum StopState {
    Rollback,
    CommitPrefix(u8),
    CommitAll,
}

// @ref LLP 3000.043#4-the-wire-a-response-says-what-it-includes — the physical writer commits the numbered run and all of its evidence together.
pub(super) fn send(
    host: ProgramHost<'_>,
    store: &mut AnyStore,
    request: &Request,
    schedule: Schedule<'_>,
) -> Result<Encoded, Error> {
    let tx = store.transaction()?;
    let ledger = tx.numbered()?;
    let mut cut = ledger.cut()?;
    let mut frontier = read_frontier(&ledger, request, cut)?;
    let reply = validate(&ledger, frontier, request)?;
    if reply != Reply::Sync {
        return packet(request, reply, cut, frontier, Vec::new(), Vec::new());
    }

    let before = frontier;
    let prior_cut = cut;
    frontier.ack = frontier.ack.max(request.ack);
    let through = match schedule {
        Schedule::Stop(StopState::CommitPrefix(count)) => {
            before.number.saturating_add(u64::from(count))
        }
        _ => u64::MAX,
    };
    for (index, submission) in request.run.iter().enumerate() {
        if submission.number > through {
            break;
        }
        if submission.number > before.number {
            cut = next_cut(cut)?;
            decide(&host, &tx, &ledger, request, submission, cut, index)?;
            frontier.number = submission.number;
            frontier.chain = submission.chain;
        }
    }
    if let Schedule::OtherBeforeSnapshot(edit) = schedule
        && edit.validate_id().is_ok()
        && let Outcome::Accepted { wrote } = program::run(&host, &tx, edit, "other", 0)?
    {
        cut = next_cut(cut)?;
        if wrote {
            ledger.mark_change(edit.id(), cut)?;
        }
    }
    if frontier != before {
        ledger.set_frontier(&request.installation, frontier)?;
    }
    if cut != prior_cut {
        ledger.set_cut(cut)?;
    }

    // Bounds are checked on the exact owed reply, against the tentative
    // writes. Returning an error here drops and rolls back the SQLite writer.
    let bytes = if matches!(schedule, Schedule::Stop(StopState::CommitPrefix(_))) {
        None
    } else {
        let images = collect_images(&tx, &ledger, request.base)?;
        Some(sync_packet(&tx, &ledger, request, cut, frontier, images)?)
    };
    if (frontier != before || cut != prior_cut)
        && !matches!(schedule, Schedule::Stop(StopState::Rollback))
    {
        tx.commit()?;
    }
    bytes.ok_or(Error::Interrupted)
}

pub(super) fn read(
    tx: &ReadSnapshot<'_>,
    request: &Request,
    after_images: impl FnOnce(),
) -> Result<Encoded, Error> {
    let ledger = tx.numbered()?;
    let cut = ledger.cut()?;
    let images = if request.base <= cut {
        collect_images(tx, &ledger, request.base)?
    } else {
        BTreeMap::new()
    };

    // The independently opened writer is allowed to commit here. Every
    // following read still uses the reader's first SQLite snapshot.
    after_images();
    let frontier = read_frontier(&ledger, request, cut)?;
    sync_packet(tx, &ledger, request, cut, frontier, images)
}

fn read_frontier(ledger: &Numbered<'_>, request: &Request, cut: u64) -> Result<Frontier, Error> {
    let frontier = ledger
        .frontier(&request.installation, request.incarnation)?
        .ok_or(RefusedExchange::WrongPeer)?;
    if request.base > cut || request.ack > frontier.number || request.ack > request.base {
        return Err(RefusedExchange::WrongBase.into());
    }
    Ok(frontier)
}

fn validate(ledger: &Numbered<'_>, frontier: Frontier, request: &Request) -> Result<Reply, Error> {
    let Some(first) = request.run.first() else {
        return Ok(Reply::Sync);
    };
    let mut previous = first
        .number
        .checked_sub(1)
        .ok_or(RefusedExchange::InvalidPacket)?;
    let mut chain = match previous {
        n if n > frontier.number => return Ok(Reply::Gap),
        n if n == frontier.number => frontier.chain,
        0 => chain_start(request.installation, request.incarnation),
        n => ledger.proof(&request.installation, n)?.chain,
    };
    for submission in &request.run {
        if previous.checked_add(1) != Some(submission.number) {
            return Ok(Reply::Gap);
        }
        if !submission.follows(chain) {
            return Ok(Reply::ChainMismatch);
        }
        if submission.number <= frontier.number {
            let proof = ledger.proof(&request.installation, submission.number)?;
            if (proof.write_id, proof.digest, proof.chain)
                != (submission.write_id, submission.digest, submission.chain)
            {
                return Ok(Reply::ChainMismatch);
            }
        }
        previous = submission.number;
        chain = submission.chain;
    }
    Ok(Reply::Sync)
}

fn decide(
    host: &ProgramHost<'_>,
    tx: &AnyTx<'_>,
    ledger: &Numbered<'_>,
    request: &Request,
    submission: &Submission,
    cut: u64,
    index: usize,
) -> Result<(), Error> {
    let edit = submission.edit();
    let verdict = match ledger.write_id(&submission.write_id)? {
        Some((digest, verdict)) if digest == submission.digest => verdict,
        Some(_) => encode_outcome(Outcome::Refused(Refusal::WriteIdConflict)),
        None => {
            let outcome = match &edit {
                Ok(edit) => {
                    let outcome = program::run(host, tx, edit, "alice", index)?;
                    if outcome == (Outcome::Accepted { wrote: true }) {
                        ledger.mark_change(edit.id(), cut)?;
                    }
                    outcome
                }
                Err(_) => Outcome::Refused(Refusal::MalformedOperation),
            };
            let verdict = encode_outcome(outcome);
            ledger.record_write_id(&submission.write_id, &submission.digest, verdict)?;
            verdict
        }
    };
    // A written outcome owes its key's image even when the request is
    // already at that cut, or presents an acknowledged number again.
    let image_key = match (&edit, decode_outcome(verdict)?) {
        (Ok(edit), Outcome::Accepted { wrote: true }) => Some(edit.id()),
        (_, Outcome::Accepted { wrote: true }) => {
            return Err(RuntimeError::Store("recorded Notes write has no image key".into()).into());
        }
        _ => None,
    };
    ledger.record(
        &request.installation,
        Decision {
            number: submission.number,
            proof: Proof {
                write_id: submission.write_id,
                digest: submission.digest,
                chain: submission.chain,
            },
            cut,
            verdict,
            image_key,
        },
    )?;
    Ok(())
}

fn collect_images(
    rows: &impl Rows,
    ledger: &Numbered<'_>,
    base: u64,
) -> Result<BTreeMap<String, Option<super::packets::Content>>, RuntimeError> {
    let keys = ledger.changed(base, IMAGE_LIMIT + 1)?;
    // Defer the overflow verdict to sync_packet, after peer validation.
    if keys.len() > IMAGE_LIMIT {
        return Ok(keys.into_iter().map(|key| (key, None)).collect());
    }
    keys.into_iter()
        .map(|key| {
            let row = program::image(rows, &key)?;
            Ok((key, row))
        })
        .collect()
}

fn sync_packet(
    rows: &impl Rows,
    ledger: &Numbered<'_>,
    request: &Request,
    cut: u64,
    frontier: Frontier,
    mut images: BTreeMap<String, Option<super::packets::Content>>,
) -> Result<Encoded, Error> {
    if images.len() > IMAGE_LIMIT {
        return Err(RefusedExchange::TooManyChanges.into());
    }
    let replay = request
        .run
        .first()
        .zip(request.run.last())
        .map_or((0, 0), |(first, last)| {
            (first.number, last.number.min(frontier.ack))
        });
    let evidence = ledger.evidence(
        &request.installation,
        frontier.ack,
        replay,
        EVIDENCE_LIMIT + 1,
    )?;
    if evidence.len() > EVIDENCE_LIMIT {
        return Err(RefusedExchange::TooManyChanges.into());
    }
    let mut outcomes = Vec::with_capacity(evidence.len());
    for item in evidence {
        outcomes.push((item.number, decode_outcome(item.verdict)?));
        if let Some(key) = item.image_key
            && let Entry::Vacant(place) = images.entry(key)
        {
            let row = program::image(rows, place.key())?;
            place.insert(row);
        }
    }
    if images.len() > IMAGE_LIMIT {
        return Err(RefusedExchange::TooManyChanges.into());
    }
    packet(
        request,
        Reply::Sync,
        cut,
        frontier,
        images
            .into_iter()
            .map(|(id, row)| Image { id, row })
            .collect(),
        outcomes,
    )
}

fn packet(
    request: &Request,
    reply: Reply,
    cut: u64,
    frontier: Frontier,
    images: Vec<Image>,
    outcomes: Vec<(u64, Outcome)>,
) -> Result<Encoded, Error> {
    let bytes = Response {
        incarnation: request.incarnation,
        installation: request.installation,
        base: request.base,
        cut,
        decided_through: frontier.number,
        chain: frontier.chain,
        reply,
        images,
        outcomes,
    }
    .encode()
    .map_err(|_| RuntimeError::Store("Notes program produced an unencodable image".into()))?;
    Ok(Encoded { cut, bytes })
}

fn encode_outcome(outcome: Outcome) -> u8 {
    match outcome {
        Outcome::Accepted { wrote: false } => 1,
        Outcome::Accepted { wrote: true } => 2,
        Outcome::Refused(reason) => reason as u8 + 2,
    }
}

fn decode_outcome(verdict: u8) -> Result<Outcome, RuntimeError> {
    match verdict {
        1 => Ok(Outcome::Accepted { wrote: false }),
        2 => Ok(Outcome::Accepted { wrote: true }),
        n => Refusal::from_byte(n.saturating_sub(2))
            .map(Outcome::Refused)
            .map_err(|_| RuntimeError::Store("invalid stored Notes decision".into())),
    }
}

pub(super) fn next_cut(cut: u64) -> Result<u64, Error> {
    // SQLite INTEGER is signed. Refuse before binding a value it cannot store.
    cut.checked_add(1)
        .filter(|&n| i64::try_from(n).is_ok())
        .ok_or_else(|| RefusedExchange::Exhausted.into())
}
