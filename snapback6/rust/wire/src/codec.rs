//! Strict big-endian binary codec for `SyncRequest` and `SyncReply`.

use alloc::string::String;
use alloc::vec::Vec;

use crate::{
    ActionOutcome, Chain, ClientVersion, Installation, MAX_COLLECTION_BYTES, MAX_KEY_BYTES,
    MAX_OP_BYTES, MAX_TEXT_BYTES, ResponseKind, RowImage, Salt, SubmittedAction, SyncReply,
    SyncRequest, SyncResponse, UpdateRequiredInfo, Verdict, WireRefusal,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodecError;

const TAG_REQUEST: u8 = 1;
const TAG_RESPONSE: u8 = 2;
const TAG_REFUSAL: u8 = 3;

pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    pub fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    pub fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    pub fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    pub fn fixed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn bytes16(&mut self, bytes: &[u8]) {
        assert!(bytes.len() <= u16::MAX as usize);
        self.u16(bytes.len() as u16);
        self.buf.extend_from_slice(bytes);
    }

    pub fn bytes32(&mut self, bytes: &[u8]) {
        assert!(bytes.len() <= u32::MAX as usize);
        self.u32(bytes.len() as u32);
        self.buf.extend_from_slice(bytes);
    }

    pub fn text16(&mut self, s: &str) {
        self.bytes16(s.as_bytes());
    }

    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

impl Default for Writer {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    pub fn finish(&self) -> Result<(), CodecError> {
        if self.pos == self.bytes.len() {
            Ok(())
        } else {
            Err(CodecError)
        }
    }

    pub fn take(&mut self, n: usize) -> Result<&'a [u8], CodecError> {
        let end = self.pos.checked_add(n).ok_or(CodecError)?;
        if end > self.bytes.len() {
            return Err(CodecError);
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    pub fn u8(&mut self) -> Result<u8, CodecError> {
        Ok(self.take(1)?[0])
    }

    pub fn u16(&mut self) -> Result<u16, CodecError> {
        let b: [u8; 2] = self.take(2)?.try_into().map_err(|_| CodecError)?;
        Ok(u16::from_be_bytes(b))
    }

    pub fn u32(&mut self) -> Result<u32, CodecError> {
        let b: [u8; 4] = self.take(4)?.try_into().map_err(|_| CodecError)?;
        Ok(u32::from_be_bytes(b))
    }

    pub fn u64(&mut self) -> Result<u64, CodecError> {
        let b: [u8; 8] = self.take(8)?.try_into().map_err(|_| CodecError)?;
        Ok(u64::from_be_bytes(b))
    }

    pub fn i64(&mut self) -> Result<i64, CodecError> {
        let b: [u8; 8] = self.take(8)?.try_into().map_err(|_| CodecError)?;
        Ok(i64::from_be_bytes(b))
    }

    pub fn fixed<const N: usize>(&mut self) -> Result<[u8; N], CodecError> {
        self.take(N)?.try_into().map_err(|_| CodecError)
    }

    pub fn bytes16(&mut self, max: usize) -> Result<Vec<u8>, CodecError> {
        let len = self.u16()? as usize;
        if len > max {
            return Err(CodecError);
        }
        Ok(self.take(len)?.to_vec())
    }

    pub fn bytes32(&mut self, max: usize) -> Result<Vec<u8>, CodecError> {
        let len = self.u32()? as usize;
        if len > max {
            return Err(CodecError);
        }
        Ok(self.take(len)?.to_vec())
    }

    pub fn text16(&mut self, max: usize) -> Result<String, CodecError> {
        let raw = self.bytes16(max)?;
        String::from_utf8(raw).map_err(|_| CodecError)
    }
}

pub fn encode_request(req: &SyncRequest) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(TAG_REQUEST);
    w.u16(req.version.protocol_version);
    w.u32(req.version.schema_family);
    w.u32(req.version.schema_revision);
    w.u32(req.version.app_build);
    w.u64(req.incarnation);
    w.fixed(&req.installation);
    w.u64(req.base);
    w.u64(req.acknowledged);
    w.u64(req.first_number);
    w.fixed(&req.chain);
    w.u16(req.actions.len() as u16);
    for act in &req.actions {
        w.fixed(&act.salt);
        w.bytes16(&act.op_bytes);
    }
    w.finish()
}

pub fn decode_request(bytes: &[u8]) -> Result<SyncRequest, CodecError> {
    let mut r = Reader::new(bytes);
    if r.u8()? != TAG_REQUEST {
        return Err(CodecError);
    }
    let version = ClientVersion {
        protocol_version: r.u16()?,
        schema_family: r.u32()?,
        schema_revision: r.u32()?,
        app_build: r.u32()?,
    };
    let incarnation = r.u64()?;
    let installation: Installation = r.fixed()?;
    let base = r.u64()?;
    let acknowledged = r.u64()?;
    let first_number = r.u64()?;
    let chain: Chain = r.fixed()?;
    let count = r.u16()? as usize;
    let mut actions = Vec::with_capacity(count.min(256));
    for _ in 0..count {
        let salt: Salt = r.fixed()?;
        let op_bytes = r.bytes16(MAX_OP_BYTES)?;
        actions.push(SubmittedAction { salt, op_bytes });
    }
    r.finish()?;
    Ok(SyncRequest {
        version,
        incarnation,
        installation,
        base,
        acknowledged,
        first_number,
        chain,
        actions,
    })
}

pub fn encode_reply(reply: &SyncReply) -> Vec<u8> {
    let mut w = Writer::new();
    match reply {
        SyncReply::Response(resp) => {
            w.u8(TAG_RESPONSE);
            w.u8(resp.kind as u8);
            w.u64(resp.incarnation);
            w.fixed(&resp.installation);
            w.u64(resp.base);
            w.u64(resp.position);
            w.u64(resp.durable_position);
            w.u64(resp.frontier);
            w.u64(resp.acknowledged);
            w.fixed(&resp.chain);
            w.u16(resp.images.len() as u16);
            for img in &resp.images {
                w.text16(&img.collection);
                w.text16(&img.key);
                match &img.value {
                    Some(v) => {
                        w.u8(1);
                        w.bytes16(v);
                    }
                    None => w.u8(0),
                }
            }
            w.u16(resp.outcomes.len() as u16);
            for out in &resp.outcomes {
                w.u64(out.number);
                match out.verdict {
                    Verdict::Accepted { position } => {
                        w.u8(1);
                        w.u64(position);
                    }
                    Verdict::Refused { reason, position } => {
                        w.u8(2);
                        w.u8(reason);
                        w.u64(position);
                    }
                }
            }
        }
        SyncReply::Refusal(refusal) => {
            w.u8(TAG_REFUSAL);
            w.u8(refusal.tag());
            match refusal {
                WireRefusal::UpdateRequired(info) => {
                    w.u16(info.min_protocol_version);
                    w.u32(info.min_schema_family);
                    w.u32(info.min_schema_revision);
                    w.u32(info.min_app_build);
                    w.text16(&info.update_url);
                    w.text16(&info.message);
                }
                WireRefusal::FamilyRetired { min_schema_family } => {
                    w.u32(*min_schema_family);
                }
                WireRefusal::Unreadable
                | WireRefusal::WrongPeer
                | WireRefusal::WrongBase
                | WireRefusal::Exhausted
                | WireRefusal::TooMany
                | WireRefusal::AccountDeleted => {}
            }
        }
    }
    w.finish()
}

pub fn decode_reply(bytes: &[u8]) -> Result<SyncReply, CodecError> {
    let mut r = Reader::new(bytes);
    match r.u8()? {
        TAG_RESPONSE => {
            let kind = ResponseKind::from_u8(r.u8()?).ok_or(CodecError)?;
            let incarnation = r.u64()?;
            let installation: Installation = r.fixed()?;
            let base = r.u64()?;
            let position = r.u64()?;
            let durable_position = r.u64()?;
            if durable_position > position {
                return Err(CodecError);
            }
            let frontier = r.u64()?;
            let acknowledged = r.u64()?;
            let chain: Chain = r.fixed()?;
            let img_count = r.u16()? as usize;
            let mut images = Vec::with_capacity(img_count.min(1024));
            for _ in 0..img_count {
                let collection = r.text16(MAX_COLLECTION_BYTES)?;
                let key = r.text16(MAX_KEY_BYTES)?;
                let value = match r.u8()? {
                    0 => None,
                    1 => Some(r.bytes16(MAX_OP_BYTES)?),
                    _ => return Err(CodecError),
                };
                images.push(RowImage {
                    collection,
                    key,
                    value,
                });
            }
            let out_count = r.u16()? as usize;
            let mut outcomes = Vec::with_capacity(out_count.min(256));
            for _ in 0..out_count {
                let number = r.u64()?;
                let verdict = match r.u8()? {
                    1 => Verdict::Accepted { position: r.u64()? },
                    2 => {
                        let reason = r.u8()?;
                        let position = r.u64()?;
                        Verdict::Refused { reason, position }
                    }
                    _ => return Err(CodecError),
                };
                outcomes.push(ActionOutcome { number, verdict });
            }
            r.finish()?;
            Ok(SyncReply::Response(SyncResponse {
                kind,
                incarnation,
                installation,
                base,
                position,
                durable_position,
                frontier,
                acknowledged,
                chain,
                images,
                outcomes,
            }))
        }
        TAG_REFUSAL => {
            let tag = r.u8()?;
            let refusal = match tag {
                1 => WireRefusal::Unreadable,
                2 => WireRefusal::WrongPeer,
                3 => WireRefusal::WrongBase,
                4 => WireRefusal::Exhausted,
                5 => WireRefusal::TooMany,
                6 => WireRefusal::UpdateRequired(UpdateRequiredInfo {
                    min_protocol_version: r.u16()?,
                    min_schema_family: r.u32()?,
                    min_schema_revision: r.u32()?,
                    min_app_build: r.u32()?,
                    update_url: r.text16(MAX_TEXT_BYTES)?,
                    message: r.text16(MAX_TEXT_BYTES)?,
                }),
                7 => WireRefusal::AccountDeleted,
                8 => WireRefusal::FamilyRetired {
                    min_schema_family: r.u32()?,
                },
                _ => return Err(CodecError),
            };
            r.finish()?;
            Ok(SyncReply::Refusal(refusal))
        }
        _ => Err(CodecError),
    }
}
