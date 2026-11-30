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
        .map(|row| {
            #[allow(unused_mut)]
            let mut draft = Draft::decode(row)?;
            #[cfg(test)]
            if self.faults == Faults::SpaceForEmptyDraft && draft.text.is_empty() {
                draft.text.push(' ');
            }
            Ok(draft)
        })
        .transpose()
    }

    pub fn type_draft(&mut self, note: &str, text: &str) -> Result<(), Error> {
        self.check_writable()?;
        wire::validate_id(note)?;
        #[cfg(test)]
        let limit = if self.faults == Faults::OversizeDraft {
            4 * wire::APPEND_LIMIT
        } else {
            wire::APPEND_LIMIT
        };
        #[cfg(not(test))]
        let limit = wire::APPEND_LIMIT;
        #[cfg(test)]
        if self.faults == Faults::RejectEmptyDraft && text.is_empty() {
            return Err(Error::InvalidWire);
        }
        if text.len() > limit {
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
        self.check_writable()?;
        #[cfg(test)]
        if self.faults == Faults::FullBeforeDraft
            && self.header.cut > 0
            && self.log_len() == RUN_LIMIT
        {
            return Err(Error::IntentLimit);
        }
        let draft = self.draft(note)?.ok_or(Error::MissingDraft)?;
        self.submit_inner(
            Op::Append {
                id: draft.note,
                text: draft.text,
            },
            None,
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
        let number = self.tail.0.checked_add(1).ok_or(Error::Exhausted)?;
        let write_id = id.unwrap_or_else(|| self.default_write_id(number));
        let edit = match op {
            Op::Add { title } => Edit::Add {
                id: super::note_id(write_id),
                title,
            },
            Op::Replace { id, title } => Edit::Replace { id, title },
            Op::Remove { id } => Edit::Remove { id },
            Op::Append { id, text } => Edit::Append { id, text },
        };
        let item = Submission::new(number, write_id, self.tail.1, &edit)?;
        if let Some(existing) = self
            .pending_items
            .iter()
            .chain(self.refusals.iter().map(|kept| &kept.submission))
            .find(|existing| existing.write_id == write_id)
        {
            #[cfg(test)]
            if self.faults == Faults::FullRejectsRetry && self.log_len() == RUN_LIMIT {
                return Err(Error::IntentLimit);
            }
            #[cfg(test)]
            if self.faults == Faults::RetryByIdOnly {
                return Ok(self.handle_for(existing));
            }
            if id.is_some() && existing.digest == item.digest {
                return Ok(self.handle_for(existing));
            }
            return Err(Error::WriteIdConflict);
        }
        if self.log_len() == RUN_LIMIT {
            return Err(Error::IntentLimit);
        }
        let handle = self.handle_for(&item);
        let mut encoded = Vec::new();
        item.encode(&mut encoded)?;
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
            #[cfg(test)]
            if self.faults == Faults::UnknownWithoutCommit {
                return Err(Error::AdmissionUnknown);
            }
            return Err(if self.engine.store().unknown_commit {
                Error::AdmissionUnknown
            } else {
                error
            });
        }
        self.pending.push(edit);
        self.tail = (item.number, item.chain);
        self.pending_items.push(item);
        Ok(handle)
    }

    fn log_len(&self) -> usize {
        self.pending_items.len() + self.refusals.len()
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
