//! Opposite directions for the SQLite history fixtures: write requests, read replies.

use super::*;

impl Submission {
    pub(in super::super) fn new(
        number: u64,
        write_id: WriteId,
        previous: Hash,
        edit: &Edit,
    ) -> Result<Self, PacketError> {
        edit.validate_id()?;
        let (tag, text) = match edit {
            Edit::Add { title, .. } => (0, Some(title)),
            Edit::Replace { title, .. } => (1, Some(title)),
            Edit::Remove { .. } => (2, None),
            Edit::Append { text, .. } => (3, Some(text)),
        };
        let mut writer = Writer(vec![tag]);
        writer.bytes(edit.id().as_bytes(), ID_LIMIT)?;
        if let Some(text) = text {
            writer.bytes(text.as_bytes(), OPERATION_TEXT_LIMIT)?;
        }
        let operation = writer.0;
        let digest = submission_digest(write_id, &operation);
        Ok(Self {
            number,
            write_id,
            digest,
            chain: chain_next(previous, digest),
            operation,
        })
    }
}

impl Request {
    pub(in super::super) fn encode(&self) -> Result<Vec<u8>, PacketError> {
        let mut writer = Writer(vec![1]);
        writer.word(self.incarnation);
        writer.raw(&self.installation);
        writer.word(self.base);
        writer.word(self.ack);
        writer.count(self.run.len(), RUN_LIMIT)?;
        for entry in &self.run {
            writer.word(entry.number);
            writer.raw(&entry.write_id);
            writer.raw(&entry.digest);
            writer.raw(&entry.chain);
            writer.bytes(&entry.operation, OPERATION_LIMIT)?;
        }
        writer.packet()
    }
}

impl Response {
    pub(in super::super) fn decode(bytes: &[u8]) -> Result<Self, PacketError> {
        let mut reader = Reader::packet(bytes, 2)?;
        let reply = match reader.byte()? {
            0 => Reply::Sync,
            1 => Reply::Gap,
            2 => Reply::ChainMismatch,
            _ => return Err(PacketError),
        };
        let incarnation = reader.word()?;
        let installation = reader.array()?;
        let base = reader.word()?;
        let cut = reader.word()?;
        let decided_through = reader.word()?;
        let chain = reader.array()?;
        let count = reader.count(IMAGE_LIMIT)?;
        let images = (0..count)
            .map(|_| {
                let id = reader.text(ID_LIMIT)?;
                validate_id(&id)?;
                let row = match reader.byte()? {
                    0 => None,
                    1 => Some(Content {
                        title: reader.text(TITLE_LIMIT)?,
                        body: reader.text(BODY_LIMIT)?,
                    }),
                    _ => return Err(PacketError),
                };
                Ok(Image { id, row })
            })
            .collect::<Result<_, _>>()?;
        let count = reader.count(EVIDENCE_LIMIT)?;
        let outcomes = (0..count)
            .map(|_| {
                let number = reader.word()?;
                let outcome = match reader.byte()? {
                    1 => Outcome::Accepted { wrote: false },
                    2 => Outcome::Accepted { wrote: true },
                    3 => Outcome::Refused(Refusal::from_byte(reader.byte()?)?),
                    _ => return Err(PacketError),
                };
                Ok((number, outcome))
            })
            .collect::<Result<_, _>>()?;
        reader.finish()?;
        let response = Self {
            incarnation,
            installation,
            base,
            cut,
            decided_through,
            chain,
            reply,
            images,
            outcomes,
        };
        response.validate()?;
        Ok(response)
    }
}
