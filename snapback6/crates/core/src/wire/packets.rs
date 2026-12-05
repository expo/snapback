use super::{
    ACCEPTED_TITLE_LIMIT, BODY_LIMIT, Content, EVIDENCE_LIMIT, Hash, ID_LIMIT, IMAGE_LIMIT,
    Installation, Invalid, RUN_LIMIT, Reader, Refusal, Submission, blob, count,
};
#[cfg(test)]
use crate::client::{Faults, selected};

const PACKET_LIMIT: usize = 512 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request {
    pub incarnation: u64,
    pub installation: Installation,
    pub base: u64,
    pub ack: u64,
    pub run: Vec<Submission>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reply {
    Sync,
    Gap,
    ChainMismatch,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Image {
    pub id: String,
    pub row: Option<Content>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Accepted { wrote: bool },
    Refused(Refusal),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Response {
    pub incarnation: u64,
    pub installation: Installation,
    pub base: u64,
    pub cut: u64,
    pub decided_through: u64,
    pub chain: Hash,
    pub reply: Reply,
    pub images: Vec<Image>,
    pub outcomes: Vec<(u64, Outcome)>,
}

impl Request {
    pub fn encode(&self) -> Result<Vec<u8>, Invalid> {
        let mut out = vec![1];
        out.extend(self.incarnation.to_be_bytes());
        out.extend(self.installation);
        out.extend(self.base.to_be_bytes());
        out.extend(self.ack.to_be_bytes());
        count(&mut out, self.run.len(), RUN_LIMIT)?;
        for item in &self.run {
            item.encode(&mut out)?;
        }
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Invalid> {
        let mut r = packet(bytes, 1)?;
        #[cfg(test)]
        let limit = RUN_LIMIT + usize::from(selected() == Faults::Accept65Entries);
        #[cfg(not(test))]
        let limit = RUN_LIMIT;
        let result = Self {
            incarnation: r.number()?,
            installation: r.array()?,
            base: r.number()?,
            ack: r.number()?,
            run: (0..r.count(limit)?)
                .map(|_| Submission::decode(&mut r))
                .collect::<Result<_, _>>()?,
        };
        r.finish()?;
        Ok(result)
    }
}

impl Response {
    pub fn encode(&self) -> Result<Vec<u8>, Invalid> {
        let mut out = vec![2];
        out.push(match self.reply {
            Reply::Sync => 0,
            Reply::Gap => 1,
            Reply::ChainMismatch => 2,
        });
        out.extend(self.incarnation.to_be_bytes());
        out.extend(self.installation);
        out.extend(self.base.to_be_bytes());
        out.extend(self.cut.to_be_bytes());
        out.extend(self.decided_through.to_be_bytes());
        out.extend(self.chain);
        count(&mut out, self.images.len(), IMAGE_LIMIT)?;
        for image in &self.images {
            blob(&mut out, image.id.as_bytes(), ID_LIMIT)?;
            out.push(u8::from(image.row.is_some()));
            if let Some(row) = &image.row {
                blob(&mut out, row.title.as_bytes(), ACCEPTED_TITLE_LIMIT)?;
                blob(&mut out, row.body.as_bytes(), BODY_LIMIT)?;
            }
        }
        count(&mut out, self.outcomes.len(), EVIDENCE_LIMIT)?;
        for (number, outcome) in &self.outcomes {
            out.extend(number.to_be_bytes());
            out.push(match outcome {
                Outcome::Accepted { wrote: false } => 1,
                Outcome::Accepted { wrote: true } => 2,
                Outcome::Refused(_) => 3,
            });
            if let Outcome::Refused(reason) = outcome {
                out.push(*reason as u8);
            }
        }
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Invalid> {
        let mut r = packet(bytes, 2)?;
        let reply = match r.byte()? {
            0 => Reply::Sync,
            1 => Reply::Gap,
            2 => Reply::ChainMismatch,
            _ => return Err(Invalid),
        };
        let incarnation = r.number()?;
        let installation = r.array()?;
        let base = r.number()?;
        let cut = r.number()?;
        let decided_through = r.number()?;
        let chain = r.array()?;
        if base > cut || decided_through > cut {
            return Err(Invalid);
        }
        #[cfg(test)]
        let image_limit = IMAGE_LIMIT + usize::from(selected() == Faults::Accept129Images);
        #[cfg(not(test))]
        let image_limit = IMAGE_LIMIT;
        let mut images = Vec::new();
        for _ in 0..r.count(image_limit)? {
            let id = r.text(ID_LIMIT)?;
            let unordered = images.last().is_some_and(|prior: &Image| prior.id >= id);
            #[cfg(test)]
            let unordered = unordered && selected() != Faults::UnorderedImages;
            if id.is_empty() || unordered {
                return Err(Invalid);
            }
            let row = match r.byte()? {
                0 => None,
                1 => Some(Content {
                    title: r.text(ACCEPTED_TITLE_LIMIT)?,
                    body: r.text(BODY_LIMIT)?,
                }),
                _ => return Err(Invalid),
            };
            images.push(Image { id, row });
        }
        #[cfg(test)]
        let outcome_limit = EVIDENCE_LIMIT + usize::from(selected() == Faults::Accept193Outcomes);
        #[cfg(not(test))]
        let outcome_limit = EVIDENCE_LIMIT;
        let mut outcomes = Vec::new();
        for _ in 0..r.count(outcome_limit)? {
            let number = r.number()?;
            if number == 0
                || number > decided_through
                || outcomes
                    .last()
                    .is_some_and(|prior: &(u64, Outcome)| prior.0 >= number)
            {
                return Err(Invalid);
            }
            let outcome = match r.byte()? {
                1 => Outcome::Accepted { wrote: false },
                2 => Outcome::Accepted { wrote: true },
                3 => Outcome::Refused(Refusal::from_byte(r.byte()?)?),
                _ => return Err(Invalid),
            };
            outcomes.push((number, outcome));
        }
        r.finish()?;
        if reply != Reply::Sync && (!images.is_empty() || !outcomes.is_empty()) {
            return Err(Invalid);
        }
        Ok(Self {
            incarnation,
            installation,
            base,
            cut,
            decided_through,
            chain,
            reply,
            images,
            outcomes,
        })
    }
}

fn packet(bytes: &[u8], tag: u8) -> Result<Reader<'_>, Invalid> {
    let mut r = Reader(bytes);
    if bytes.len() > PACKET_LIMIT || r.byte()? != tag {
        return Err(Invalid);
    }
    Ok(r)
}
