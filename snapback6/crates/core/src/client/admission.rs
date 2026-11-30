#[cfg(test)]
use super::Faults;
use super::{
    Client, Delta, Durability, Edit, Error, Handle, Header, Op, RecordEdit, Store, Submission,
    WriteId, journal, notes, wire,
};
use crate::{Draft, drafts, wire::RUN_LIMIT};

impl<S: Store> Client<S> {
    pub fn draft(&self, note: &str) -> Result<Option<Draft>, Error> {
        self.check_authority()?;
        self.observe(
            self.engine
                .lookup(drafts::COLLECTION, &notes::key(note))
                .map_err(Error::from),
        )?
        .map(Draft::decode)
        .transpose()
    }

    pub fn type_draft(&mut self, note: &str, text: &str) -> Result<(), Error> {
        self.check_writable()?;
        wire::validate_id(note)?;
        if text.len() > wire::APPEND_LIMIT {
            return Err(Error::InvalidWire);
        }
        let delta = Draft {
            note: note.to_owned(),
            text: text.to_owned(),
        }
        .put();
        if self.header.certified == self.header.decided {
            let result = self.engine.apply_local(&[delta]);
            return self.observe(result.map_err(Error::from));
        }
        // This strict barrier also covers the earlier relaxed header.
        self.apply(
            self.certified_header(),
            Durability::Strict,
            vec![],
            &[],
            &[delta],
        )
    }

    pub fn save(&mut self, note: &str) -> Result<Handle, Error> {
        self.save_inner(note, None)
    }

    pub fn save_with_write_id(&mut self, note: &str, id: WriteId) -> Result<Handle, Error> {
        self.save_inner(note, Some(id))
    }

    fn save_inner(&mut self, note: &str, id: Option<WriteId>) -> Result<Handle, Error> {
        self.check_writable()?;
        if let Some(handle) = self.repeated_write(id) {
            return Ok(handle);
        }
        let draft = self.draft(note)?.ok_or(Error::MissingDraft)?;
        self.submit_inner(
            Op::Append {
                id: draft.note,
                text: draft.text,
            },
            id,
            &[drafts::remove(note)],
        )
    }

    pub(super) fn certified_header(&self) -> Header {
        Header {
            certified: self.header.decided,
            ..self.header
        }
    }

    pub fn submit(&mut self, op: Op) -> Result<Handle, Error> {
        self.submit_inner(op, None, &[])
    }

    pub fn submit_with_write_id(&mut self, op: Op, id: WriteId) -> Result<Handle, Error> {
        self.submit_inner(op, Some(id), &[])
    }

    fn submit_inner(
        &mut self,
        op: Op,
        id: Option<WriteId>,
        local: &[Delta],
    ) -> Result<Handle, Error> {
        #[cfg(test)]
        if self.faults != Faults::AdmitBeforeCertification {
            self.check_writable()?;
        } else {
            self.check_authority()?;
        }
        #[cfg(not(test))]
        self.check_writable()?;
        if let Some(handle) = self.repeated_write(id) {
            return Ok(handle);
        }
        if self.pending.len() == RUN_LIMIT {
            return Err(Error::IntentLimit);
        }
        let number = self.tail.0.checked_add(1).ok_or(Error::Exhausted)?;
        let write_id = id.unwrap_or_else(|| self.default_write_id(number));
        let handle = Handle {
            installation: self.header.installation,
            number,
            write_id,
            identity: Some(self.grant),
            legacy: false,
        };
        let edit = match op {
            Op::Add { title } => Edit::Add {
                id: handle.note_id(),
                title,
            },
            Op::Replace { id, title } => Edit::Replace { id, title },
            Op::Remove { id } => Edit::Remove { id },
            Op::Append { id, text } => Edit::Append { id, text },
        };
        let item = Submission::new(handle.number, handle.write_id, self.tail.1, &edit)?;
        let mut encoded = Vec::new();
        item.encode(&mut encoded)?;
        encoded.extend(self.grant.to_be_bytes());
        // Only expose the new handle and projection after the strict commit returns.
        #[cfg(test)]
        let admission = if self.faults == Faults::DoubleAdmission {
            self.admit(item.number, encoded.clone(), local)
                .and_then(|()| self.admit(item.number, encoded, local))
        } else {
            self.admit(item.number, encoded, local)
        };
        #[cfg(not(test))]
        let admission = self.admit(item.number, encoded, local);
        #[cfg(test)]
        if self.faults == Faults::SavedBeforeReturn && admission.is_err() {
            return Ok(handle);
        }
        if let Err(error) = admission {
            #[cfg(test)]
            if self.faults == Faults::UnknownAsInvalidWire {
                return Err(Error::InvalidWire);
            }
            return Err(if self.uncertain.get() {
                Error::AdmissionUnknown
            } else {
                error
            });
        }
        self.pending.push(edit);
        self.handles.push(handle);
        self.tail = (item.number, item.chain);
        Ok(handle)
    }

    fn repeated_write(&self, id: Option<WriteId>) -> Option<Handle> {
        id.or_else(|| {
            self.tail
                .0
                .checked_add(1)
                .map(|number| self.default_write_id(number))
        })
        .and_then(|id| self.pending_handle(id))
    }

    fn default_write_id(&self, number: u64) -> WriteId {
        #[cfg(test)]
        match self.faults {
            Faults::ConstantDefaultId => return wire::constant_write_id(self.header.installation),
            Faults::ZeroDefaultId => return [0; 16],
            _ => {}
        }
        wire::write_id(self.header.installation, number)
    }

    fn admit(&mut self, number: u64, encoded: Vec<u8>, local: &[Delta]) -> Result<(), Error> {
        let name = journal::intent_name(number);
        let records = [RecordEdit::Put {
            name: &name,
            value: &encoded,
        }];
        #[cfg(test)]
        if self.faults == Faults::SplitSave && !local.is_empty() {
            self.apply(
                self.certified_header(),
                Durability::Strict,
                vec![],
                &records,
                &[],
            )?;
            let result = self.engine.apply_local(local).map_err(Error::from);
            return self.observe(result);
        }
        self.apply(
            self.certified_header(),
            Durability::Strict,
            vec![],
            &records,
            local,
        )
    }
}
