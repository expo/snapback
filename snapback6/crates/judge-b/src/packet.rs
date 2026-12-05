//! Packet parsing and hashes, from the "Packets" section of `WIRE.md`.
//!
//! "Integers are unsigned and big-endian. A count or byte length is a u16.
//! Text is length-prefixed UTF-8. A packet is at most 512 KiB."

use sha2::{Digest, Sha256};

pub const MAX_PACKET: usize = 512 * 1024;
pub const MAX_SUBMISSIONS: usize = 64;
pub const MAX_OP_BYTES: usize = 4_229;
pub const MAX_IMAGES: usize = 128;
pub const MAX_OUTCOMES: usize = 192;
pub const MAX_ID_BYTES: usize = 128;
pub const MAX_OP_TEXT: usize = 4_096;
pub const MAX_TITLE_BYTES: usize = 64;
pub const MAX_BODY_BYTES: usize = 256;

fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    let out = h.finalize();
    let mut a = [0u8; 32];
    a.copy_from_slice(&out);
    a
}

/// "Initial chain | ASCII `road1/chain`, installation, incarnation"
pub fn initial_chain(installation: &[u8; 16], incarnation: u64) -> [u8; 32] {
    // UNDECIDED 2: incarnation encoded as the text's only integer form, u64 BE.
    sha256(&[
        b"road1/chain" as &[u8],
        installation as &[u8],
        &incarnation.to_be_bytes() as &[u8],
    ])
}

/// "Submission digest | ASCII `road1/submission`, write ID, exact operation bytes"
pub fn submission_digest(write_id: &[u8; 16], operation: &[u8]) -> [u8; 32] {
    sha256(&[b"road1/submission" as &[u8], write_id as &[u8], operation])
}

/// "Next chain | Previous chain, submission digest"
pub fn next_chain(previous: &[u8; 32], digest: &[u8; 32]) -> [u8; 32] {
    sha256(&[previous as &[u8], digest as &[u8]])
}

pub fn valid_utf8(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok()
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let s = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        let s = self.take(2)?;
        Some(u16::from_be_bytes([s[0], s[1]]))
    }
    fn u64(&mut self) -> Option<u64> {
        let s = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        Some(u64::from_be_bytes(a))
    }
    fn array16(&mut self) -> Option<[u8; 16]> {
        let s = self.take(16)?;
        let mut a = [0u8; 16];
        a.copy_from_slice(s);
        Some(a)
    }
    fn array32(&mut self) -> Option<[u8; 32]> {
        let s = self.take(32)?;
        let mut a = [0u8; 32];
        a.copy_from_slice(s);
        Some(a)
    }
    /// Length-prefixed field; the declared length must be at most `max`
    /// before any bytes are copied out.
    fn text(&mut self, max: usize) -> Option<&'a [u8]> {
        let n = self.u16()? as usize;
        if n > max {
            return None;
        }
        self.take(n)
    }
    fn done(&self) -> bool {
        self.pos == self.buf.len()
    }
}

// ----- Request -----

#[derive(Clone, Debug)]
pub struct SubmissionP {
    pub number: u64,
    pub write_id: [u8; 16],
    pub digest: [u8; 32],
    pub chain: [u8; 32],
    pub op: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct RequestP {
    pub incarnation: u64,
    pub installation: [u8; 16],
    pub base: u64,
    pub ack: u64,
    pub submissions: Vec<SubmissionP>,
}

/// Header fields readable even when the rest of the packet is bad.
#[derive(Clone, Debug)]
pub struct Header {
    pub incarnation: u64,
    pub installation: [u8; 16],
    pub base: u64,
    pub ack: u64,
}

pub enum ReqParse {
    Good(RequestP),
    /// A packet error; the header, if it could be read.
    Bad(Option<Header>),
}

pub fn parse_request(bytes: &[u8]) -> ReqParse {
    // "both receivers refuse a packet of more than 512 KiB"
    if bytes.len() > MAX_PACKET {
        return ReqParse::Bad(None);
    }
    let mut r = Reader::new(bytes);
    let header = parse_request_header(&mut r);
    let Some(h) = header else {
        return ReqParse::Bad(None);
    };
    match parse_submissions(&mut r) {
        Some(submissions) => ReqParse::Good(RequestP {
            incarnation: h.incarnation,
            installation: h.installation,
            base: h.base,
            ack: h.ack,
            submissions,
        }),
        None => ReqParse::Bad(Some(h)),
    }
}

fn parse_request_header(r: &mut Reader<'_>) -> Option<Header> {
    if r.u8()? != 1 {
        return None;
    }
    Some(Header {
        incarnation: r.u64()?,
        installation: r.array16()?,
        base: r.u64()?,
        ack: r.u64()?,
    })
}

fn parse_submissions(r: &mut Reader<'_>) -> Option<Vec<SubmissionP>> {
    let count = r.u16()? as usize;
    // "submission count (<=64)"
    if count > MAX_SUBMISSIONS {
        return None;
    }
    let mut subs = Vec::with_capacity(count);
    for _ in 0..count {
        let number = r.u64()?;
        let write_id = r.array16()?;
        let digest = r.array32()?;
        let chain = r.array32()?;
        // "operation byte length (<=4,229)"
        let op = r.text(MAX_OP_BYTES)?.to_vec();
        subs.push(SubmissionP {
            number,
            write_id,
            digest,
            chain,
            op,
        });
    }
    // "exact end of packet"
    if !r.done() {
        return None;
    }
    // Rule 3: "A run's first number is not zero (a packet error)."
    if subs.first().is_some_and(|s| s.number == 0) {
        return None;
    }
    Some(subs)
}

// ----- Operation -----

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpKind {
    Add,
    Replace,
    Remove,
    Append,
}

#[derive(Clone, Debug)]
pub struct OpP {
    pub kind: OpKind,
    pub id: Vec<u8>,
    /// Title for add/replace, append text for append, empty for remove.
    pub text: Vec<u8>,
}

pub enum OpParse {
    Good(OpP),
    /// Unreadable operation. `title_too_long`: a title field beyond the
    /// 4,096-byte packet bound is also title-too-long territory.
    Malformed {
        title_too_long: bool,
    },
    /// Empty or overlong ID (length prefix readable).
    BadId,
}

pub fn parse_operation(bytes: &[u8]) -> OpParse {
    let malformed = || OpParse::Malformed {
        title_too_long: false,
    };
    let mut r = Reader::new(bytes);
    let Some(tag) = r.u8() else {
        return malformed();
    };
    let kind = match tag {
        0 => OpKind::Add,
        1 => OpKind::Replace,
        2 => OpKind::Remove,
        3 => OpKind::Append,
        _ => return malformed(),
    };
    let Some(id_len) = r.u16() else {
        return malformed();
    };
    // "nonempty ID (<=128 B)"
    if id_len == 0 || id_len as usize > MAX_ID_BYTES {
        return OpParse::BadId;
    }
    let Some(id) = r.take(id_len as usize) else {
        return malformed();
    };
    // UNDECIDED 14: IDs are length-prefixed UTF-8 text.
    if !valid_utf8(id) {
        return malformed();
    }
    let id = id.to_vec();
    if kind == OpKind::Remove {
        // "Remove (2) has no payload."
        if !r.done() {
            return malformed();
        }
        return OpParse::Good(OpP {
            kind,
            id,
            text: Vec::new(),
        });
    }
    let Some(text_len) = r.u16() else {
        return malformed();
    };
    if text_len as usize > MAX_OP_TEXT {
        return OpParse::Malformed {
            title_too_long: kind != OpKind::Append,
        };
    }
    let Some(text) = r.take(text_len as usize) else {
        return malformed();
    };
    if !valid_utf8(text) || !r.done() {
        return malformed();
    }
    OpParse::Good(OpP {
        kind,
        id,
        text: text.to_vec(),
    })
}

// ----- Response -----

#[derive(Clone, Debug)]
pub struct ImageP {
    pub id: Vec<u8>,
    pub present: bool,
    pub title: Vec<u8>,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct OutcomeP {
    pub number: u64,
    pub tag: u8,
    pub reason: Option<u8>,
}

#[derive(Clone, Debug)]
pub struct ResponseP {
    pub reply: u8,
    pub incarnation: u64,
    pub installation: [u8; 16],
    pub base: u64,
    pub served: u64,
    pub frontier: u64,
    pub chain: [u8; 32],
    pub images: Vec<ImageP>,
    pub outcomes: Vec<OutcomeP>,
}

pub fn parse_response(bytes: &[u8]) -> Option<ResponseP> {
    if bytes.len() > MAX_PACKET {
        return None;
    }
    let mut r = Reader::new(bytes);
    if r.u8()? != 2 {
        return None;
    }
    let reply = r.u8()?;
    // "Reply tags are sync (0), gap (1) and chain mismatch (2)"
    if reply > 2 {
        return None;
    }
    let incarnation = r.u64()?;
    let installation = r.array16()?;
    let base = r.u64()?;
    let served = r.u64()?;
    let frontier = r.u64()?;
    let chain = r.array32()?;
    // "A response's served cut is at least its base and its frontier."
    if served < base || served < frontier {
        return None;
    }
    let images = parse_images(&mut r)?;
    let outcomes = parse_outcomes(&mut r, frontier)?;
    if !r.done() {
        return None;
    }
    // "a gap or mismatch carries no images and no outcomes"
    if reply != 0 && (!images.is_empty() || !outcomes.is_empty()) {
        return None;
    }
    Some(ResponseP {
        reply,
        incarnation,
        installation,
        base,
        served,
        frontier,
        chain,
        images,
        outcomes,
    })
}

fn parse_images(r: &mut Reader<'_>) -> Option<Vec<ImageP>> {
    let count = r.u16()? as usize;
    // "image count (<=128)"
    if count > MAX_IMAGES {
        return None;
    }
    let mut images = Vec::with_capacity(count);
    for _ in 0..count {
        let id = r.text(MAX_ID_BYTES)?;
        // "nonempty ID (<=128 B)"; "Images are strictly increasing by ID."
        if id.is_empty() || !valid_utf8(id) {
            return None;
        }
        if let Some(prev) = images.last() {
            let prev: &ImageP = prev;
            if prev.id.as_slice() >= id {
                return None;
            }
        }
        let id = id.to_vec();
        let presence = r.u8()?;
        let (present, title, body) = match presence {
            0 => (false, Vec::new(), Vec::new()),
            1 => {
                // "title (<=64 B) and body (<=256 B) if present (1)"
                let title = r.text(MAX_TITLE_BYTES)?;
                if !valid_utf8(title) {
                    return None;
                }
                let title = title.to_vec();
                let body = r.text(MAX_BODY_BYTES)?;
                if !valid_utf8(body) {
                    return None;
                }
                (true, title, body.to_vec())
            }
            _ => return None,
        };
        images.push(ImageP {
            id,
            present,
            title,
            body,
        });
    }
    Some(images)
}

fn parse_outcomes(r: &mut Reader<'_>, frontier: u64) -> Option<Vec<OutcomeP>> {
    let count = r.u16()? as usize;
    // "outcome count (<=192)"
    if count > MAX_OUTCOMES {
        return None;
    }
    let mut outcomes = Vec::with_capacity(count);
    for _ in 0..count {
        let number = r.u64()?;
        // "Outcomes are strictly increasing by number, nonzero, and at
        // most the decided frontier."
        if number == 0 || number > frontier {
            return None;
        }
        if let Some(prev) = outcomes.last() {
            let prev: &OutcomeP = prev;
            if prev.number >= number {
                return None;
            }
        }
        let tag = r.u8()?;
        // "Outcome tags are accepted without a row write (1), accepted
        // with a write (2), or refused (3)."
        let reason = match tag {
            1 | 2 => None,
            3 => {
                let reason = r.u8()?;
                // Refusal reasons are numbered 1..=6 in the text's list.
                if !(1..=6).contains(&reason) {
                    return None;
                }
                Some(reason)
            }
            _ => return None,
        };
        outcomes.push(OutcomeP {
            number,
            tag,
            reason,
        });
    }
    Some(outcomes)
}
