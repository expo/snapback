use crate::{
    Chain, Edit, Row, Verdict,
    wire::{Entry, Peer, Reply, Request},
};

pub const REQUEST_VARIANTS: u8 = 19;
pub const REPLY_VARIANTS: u8 = 19;
pub const ENVELOPES: u8 = 10;

pub fn request_variant(bytes: &[u8], previous: Chain, variant: u8) -> Option<Vec<u8>> {
    let (mut peer, mut request) = Request::decode(bytes).ok()?;
    match variant {
        0 | 1 => step(&mut request.entries.first_mut()?.number, variant),
        2 | 3 => step(&mut request.base, variant),
        4 | 5 => step(&mut request.ack, variant),
        6 | 7 => step(&mut peer.0, variant),
        8 => peer.1[0] ^= 1,
        9..=11 => change_list(&mut request.entries, variant - 9)?,
        12 => {
            let item = request.entries.first_mut()?;
            *item.operation.last_mut()? ^= 1;
        }
        13 | 14 => {
            let item = request.entries.first_mut()?;
            if variant == 13 {
                *item.operation.last_mut()? ^= 1;
            } else {
                *item.operation.first_mut()? = u8::MAX;
            }
            let mut chain = previous;
            for item in &mut request.entries {
                *item = Entry::raw(
                    item.number,
                    item.id,
                    std::mem::take(&mut item.operation),
                    chain,
                );
                chain = item.chain;
            }
        }
        15 => request.entries.first_mut()?.digest[0] ^= 1,
        16 => request.entries.first_mut()?.chain[0] ^= 1,
        17 => return Some(truncate(request.encode(peer))),
        18 => return Some(append_byte(request.encode(peer))),
        _ => return None,
    }
    Some(request.encode(peer))
}

pub fn reply_variant(bytes: &[u8], variant: u8) -> Option<Vec<u8>> {
    let (mut peer, mut reply) = Reply::decode(bytes).ok()?;
    match variant {
        0 | 1 => step(&mut reply.base, variant),
        2 | 3 => step(&mut reply.cut, variant),
        4 | 5 => step(&mut reply.frontier, variant),
        6 | 7 => step(&mut peer.0, variant),
        8 => peer.1[0] ^= 1,
        9..=11 => change_list(&mut reply.images, variant - 9)?,
        12..=14 => change_list(&mut reply.outcomes, variant - 12)?,
        15 => reply.chain[0] ^= 1,
        16 => step(&mut reply.outcomes.first_mut()?.0, 0),
        17 => return Some(truncate(reply.encode(peer))),
        18 => return Some(append_byte(reply.encode(peer))),
        _ => return None,
    }
    Some(reply.encode(peer))
}

/// Returns the destination and bytes. Excess counts have valid elements and proofs.
pub fn envelope(peer: Peer, variant: u8) -> (bool, Vec<u8>) {
    let mut reply = Reply {
        tag: 0,
        base: 0,
        cut: 1,
        frontier: 0,
        chain: peer.origin(),
        images: vec![],
        outcomes: vec![],
    };
    let request = Request {
        base: 0,
        ack: 0,
        entries: vec![],
    };
    match variant {
        0 | 1 => {
            let mut chain = peer.origin();
            let entries = (1..=64 + u64::from(variant))
                .map(|number| {
                    let entry = Entry::new(
                        number,
                        [number as u8; 16],
                        &Edit::Remove(format!("note-{number}")),
                        chain,
                    );
                    chain = entry.chain;
                    entry
                })
                .collect();
            (true, Request { entries, ..request }.encode(peer))
        }
        2 | 3 => {
            reply.images = (0..126 + u16::from(variant))
                .map(|number| {
                    (
                        format!("note-{number:03}"),
                        Some(Row {
                            title: "title".into(),
                            body: String::new(),
                        }),
                    )
                })
                .collect();
            (false, reply.encode(peer))
        }
        4 | 5 => {
            reply.frontier = 188 + u64::from(variant);
            reply.cut = reply.frontier;
            reply.outcomes = (1..=reply.frontier)
                .map(|number| (number, Verdict::Unchanged))
                .collect();
            (false, reply.encode(peer))
        }
        6 | 7 => {
            let mut bytes = request.encode(peer);
            bytes.resize(512 * 1024 + usize::from(variant % 2), 0);
            (true, bytes)
        }
        8 | 9 => {
            let mut bytes = reply.encode(peer);
            bytes.resize(512 * 1024 + usize::from(variant % 2), 0);
            (false, bytes)
        }
        _ => unreachable!("unknown envelope variation"),
    }
}

fn step(number: &mut u64, direction: u8) {
    *number = if direction.is_multiple_of(2) {
        number.wrapping_add(1)
    } else {
        number.wrapping_sub(1)
    };
}

fn change_list<T: Clone>(list: &mut Vec<T>, edit: u8) -> Option<()> {
    match edit {
        0 if !list.is_empty() => {
            list.remove(0);
        }
        1 => list.insert(0, list.first()?.clone()),
        2 if list.len() >= 2 => list.swap(0, 1),
        _ => return None,
    }
    Some(())
}

fn truncate(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes.pop();
    bytes
}

fn append_byte(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes.push(0);
    bytes
}
