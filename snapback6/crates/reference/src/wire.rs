use crate::{Chain, Check, Edit, Row, Verdict, WriteId};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Peer(pub u64, pub [u8; 16]);

impl Peer {
    fn encode(self, out: &mut Vec<u8>) {
        number(out, self.0);
        out.extend(self.1);
    }

    pub fn origin(self) -> Chain {
        hash(&[b"road1/chain", &self.1, &self.0.to_be_bytes()])
    }

    pub fn write_id(self, number: u64) -> WriteId {
        hash(&[b"road1/write", &self.1, &number.to_be_bytes()])[..16]
            .try_into()
            .unwrap()
    }
}

fn hash(segments: &[&[u8]]) -> Chain {
    let mut hash = Sha256::new();
    for segment in segments {
        hash.update(segment);
    }
    hash.finalize().into()
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub number: u64,
    pub id: WriteId,
    pub digest: Chain,
    pub chain: Chain,
    pub operation: Vec<u8>,
}

impl Entry {
    pub fn new(number: u64, id: WriteId, edit: &Edit, previous: Chain) -> Self {
        let (tag, text) = match edit {
            Edit::Add(_, text) => (0, Some(text)),
            Edit::Replace(_, text) => (1, Some(text)),
            Edit::Remove(_) => (2, None),
            Edit::Append(_, text) => (3, Some(text)),
        };
        let mut operation = vec![tag];
        bytes(&mut operation, edit.id().as_bytes());
        if let Some(text) = text {
            bytes(&mut operation, text.as_bytes());
        }
        Self::raw(number, id, operation, previous)
    }

    pub fn raw(number: u64, id: WriteId, operation: Vec<u8>, previous: Chain) -> Self {
        let digest = hash(&[b"road1/submission", &id, &operation]);
        Self {
            number,
            id,
            digest,
            chain: hash(&[&previous, &digest]),
            operation,
        }
    }

    pub fn matches(&self, previous: Chain) -> bool {
        self.digest == hash(&[b"road1/submission", &self.id, &self.operation])
            && self.chain == hash(&[&previous, &self.digest])
    }

    pub fn edit(&self) -> Option<Edit> {
        let mut input = Input(&self.operation);
        let tag = input.one().ok()?;
        let id = input
            .text()
            .ok()
            .filter(|id| !id.is_empty() && id.len() <= 128)?;
        let edit = match tag {
            0 => Edit::Add(id, input.text().ok().filter(|text| text.len() <= 4096)?),
            1 => Edit::Replace(id, input.text().ok().filter(|text| text.len() <= 4096)?),
            2 => Edit::Remove(id),
            3 => Edit::Append(id, input.text().ok().filter(|text| text.len() <= 4096)?),
            _ => return None,
        };
        input.0.is_empty().then_some(edit)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request {
    pub base: u64,
    pub ack: u64,
    pub entries: Vec<Entry>,
}

impl Request {
    pub fn encode(&self, peer: Peer) -> Vec<u8> {
        let mut out = vec![1];
        peer.encode(&mut out);
        number(&mut out, self.base);
        number(&mut out, self.ack);
        count(&mut out, self.entries.len());
        for entry in &self.entries {
            number(&mut out, entry.number);
            out.extend(entry.id);
            out.extend(entry.digest);
            out.extend(entry.chain);
            bytes(&mut out, &entry.operation);
        }
        out
    }

    pub fn decode(raw: &[u8]) -> Check<(Peer, Self)> {
        let mut input = Input(raw);
        if raw.len() > 512 * 1024 || input.one()? != 1 {
            return Err("invalid request envelope".into());
        }
        let peer = input.peer()?;
        let base = input.number()?;
        let ack = input.number()?;
        let n = input.count()?;
        if n > 64 {
            return Err("request exceeds run limit".into());
        }
        let mut entries = Vec::with_capacity(n);
        for _ in 0..n {
            let number = input.number()?;
            let id = input.take(16)?.try_into().unwrap();
            let digest = input.take(32)?.try_into().unwrap();
            let chain = input.take(32)?.try_into().unwrap();
            let operation = input.blob()?.to_vec();
            if operation.len() > 4229 {
                return Err("oversize operation".into());
            }
            entries.push(Entry {
                number,
                id,
                digest,
                chain,
                operation,
            });
        }
        if !input.0.is_empty() {
            return Err("request has trailing bytes".into());
        }
        Ok((peer, Self { base, ack, entries }))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reply {
    pub tag: u8,
    pub base: u64,
    pub cut: u64,
    pub frontier: u64,
    pub chain: Chain,
    pub images: Vec<(String, Option<Row>)>,
    pub outcomes: Vec<(u64, Verdict)>,
}

impl Reply {
    pub fn encode(&self, peer: Peer) -> Vec<u8> {
        let mut out = vec![2, self.tag];
        peer.encode(&mut out);
        number(&mut out, self.base);
        number(&mut out, self.cut);
        number(&mut out, self.frontier);
        out.extend(self.chain);
        count(&mut out, self.images.len());
        for (id, row) in &self.images {
            bytes(&mut out, id.as_bytes());
            out.push(u8::from(row.is_some()));
            if let Some(row) = row {
                bytes(&mut out, row.title.as_bytes());
                bytes(&mut out, row.body.as_bytes());
            }
        }
        count(&mut out, self.outcomes.len());
        for (at, verdict) in &self.outcomes {
            number(&mut out, *at);
            match verdict {
                Verdict::Unchanged => out.push(1),
                Verdict::Wrote => out.push(2),
                Verdict::Refused(reason) => out.extend([3, *reason]),
                Verdict::Either => unreachable!("an unchanged decision needs a wire bit"),
            }
        }
        out
    }

    pub fn decode(raw: &[u8]) -> Check<(Peer, Self)> {
        let mut input = Input(raw);
        if raw.len() > 512 * 1024 || input.one()? != 2 {
            return Err("invalid response envelope".into());
        }
        let tag = input.one()?;
        if tag > 2 {
            return Err(format!("unknown response tag {tag}"));
        }
        let peer = input.peer()?;
        let base = input.number()?;
        let cut = input.number()?;
        let frontier = input.number()?;
        let chain = input.take(32)?.try_into().unwrap();
        if base > cut || frontier > cut {
            return Err("response cut precedes its base or frontier".into());
        }
        let count = input.count()?;
        if count > 128 {
            return Err(format!("response exceeds image limit with {count} images"));
        }
        let mut images = Vec::with_capacity(count);
        for _ in 0..count {
            let id = input.text()?;
            if id.is_empty()
                || id.len() > 128
                || images.last().is_some_and(|(prior, _)| *prior >= id)
            {
                return Err("invalid response image order or id".into());
            }
            let row = match input.one()? {
                0 => None,
                1 => {
                    let title = input.text()?;
                    let body = input.text()?;
                    if title.len() > 64 || body.len() > 256 {
                        return Err("response image exceeds its text limit".into());
                    }
                    Some(Row { title, body })
                }
                _ => return Err("invalid image presence tag".into()),
            };
            images.push((id, row));
        }
        let count = input.count()?;
        if count > 192 {
            return Err(format!(
                "response exceeds outcome limit with {count} outcomes"
            ));
        }
        let mut outcomes = Vec::with_capacity(count);
        for _ in 0..count {
            let number = input.number()?;
            if number == 0
                || number > frontier
                || outcomes.last().is_some_and(|(prior, _)| *prior >= number)
            {
                return Err("invalid response outcome order or number".into());
            }
            let verdict = match input.one()? {
                1 => Verdict::Unchanged,
                2 => Verdict::Wrote,
                3 => {
                    let reason = input.one()?;
                    if !(1..=6).contains(&reason) {
                        return Err("invalid refusal reason".into());
                    }
                    Verdict::Refused(reason)
                }
                _ => return Err("invalid outcome tag".into()),
            };
            outcomes.push((number, verdict));
        }
        if !input.0.is_empty() || (tag != 0 && (!images.is_empty() || !outcomes.is_empty())) {
            return Err("trailing or unexpected response fields".into());
        }
        Ok((
            peer,
            Self {
                tag,
                base,
                cut,
                frontier,
                chain,
                images,
                outcomes,
            },
        ))
    }
}

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn take(&mut self, count: usize) -> Check<&'a [u8]> {
        let (part, rest) = self.0.split_at_checked(count).ok_or("short packet")?;
        self.0 = rest;
        Ok(part)
    }
    fn peer(&mut self) -> Check<Peer> {
        Ok(Peer(self.number()?, self.take(16)?.try_into().unwrap()))
    }

    fn one(&mut self) -> Check<u8> {
        Ok(self.take(1)?[0])
    }
    fn count(&mut self) -> Check<usize> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()).into())
    }
    fn number(&mut self) -> Check<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn blob(&mut self) -> Check<&'a [u8]> {
        let len = self.count()?;
        self.take(len)
    }
    fn text(&mut self) -> Check<String> {
        String::from_utf8(self.blob()?.to_vec()).map_err(|_| "invalid UTF-8".into())
    }
}

fn count(out: &mut Vec<u8>, n: usize) {
    out.extend(u16::try_from(n).unwrap().to_be_bytes());
}
fn bytes(out: &mut Vec<u8>, value: &[u8]) {
    count(out, value.len());
    out.extend(value);
}

fn number(out: &mut Vec<u8>, n: u64) {
    out.extend(n.to_be_bytes());
}
