#[cfg(test)]
use super::Faults;
use super::{
    Client, Durability, Error, Handle, RecordEdit, Status, Store, Submission, Write, WriteState,
    journal,
};

impl<S: Store> Client<S> {
    /// Certifies a reopened log and advances the strict acknowledgement if owed.
    pub fn certify(&mut self) -> Result<(), Error> {
        self.check_authority()?;
        if !self.certified_open || self.header.certified < self.header.decided {
            self.apply(
                self.certified_header(),
                Durability::Strict,
                vec![],
                &[],
                &[],
            )?;
            self.certified_open = true;
        }
        Ok(())
    }

    /// Lists pending writes and kept refusals in submission order.
    pub fn writes(&self) -> Result<Vec<Write>, Error> {
        #[cfg(test)]
        let tell = self.faults == Faults::TellBeforeCertification && !self.pending_items.is_empty();
        #[cfg(not(test))]
        let tell = false;
        if tell {
            self.check_authority()?;
        } else {
            self.check_writable()?;
        }
        let mut writes = Vec::with_capacity(self.refusals.len() + self.pending_items.len());
        for (item, state) in self
            .refusals
            .iter()
            .map(|kept| (&kept.submission, WriteState::Refused(kept.reason)))
            .chain(
                self.pending_items
                    .iter()
                    .map(|item| (item, WriteState::Pending)),
            )
        {
            writes.push(Write {
                handle: self.handle_for(item),
                state,
                operation: item.edit()?,
            });
        }
        #[cfg(test)]
        {
            if self.faults == Faults::TruncateWrites {
                writes.truncate(63);
            }
            if self.faults == Faults::RotateWrites && writes.len() > 2 {
                writes.rotate_left(1);
            }
        }
        Ok(writes)
    }

    /// Deletes a kept refusal belonging to this handle.
    pub fn dismiss(&mut self, handle: Handle) -> Result<(), Error> {
        self.check_writable()?;
        let Some(index) = self.refusals.iter().position(|kept| {
            #[cfg(test)]
            if self.faults == Faults::DismissByNumber {
                return kept.submission.number == handle.number;
            }
            self.handle_for(&kept.submission) == handle
        }) else {
            return Ok(());
        };
        let name = journal::refusal_name(handle.number);
        self.apply(
            self.header,
            Durability::Relaxed,
            vec![],
            &[RecordEdit::Delete { name: &name }],
            &[],
        )?;
        self.refusals.remove(index);
        Ok(())
    }

    pub fn poll(&self, handle: Handle) -> Result<Status, Error> {
        self.check_authority()?;
        if handle.installation != self.header.installation {
            #[cfg(test)]
            match self.faults {
                Faults::ForeignDecided => return Ok(Status::Decided),
                Faults::ForeignNotSaved => return Ok(Status::NotSaved),
                _ => {}
            }
            return Ok(Status::Unknown);
        }
        #[cfg(test)]
        if self.faults == Faults::PollBeforeCertification
            && self
                .pending_items
                .iter()
                .any(|item| self.handle_for(item) == handle)
        {
            return Ok(Status::Pending);
        }
        if !self.certified_open {
            return Ok(Status::Unknown);
        }
        if handle.number > self.header.decided {
            let found = self.pending_items.iter().any(|item| {
                let same_number = item.number == handle.number;
                #[cfg(test)]
                if self.faults == Faults::PollByNumber {
                    return same_number;
                }
                same_number && item.write_id == handle.write_id
            });
            return Ok(if found {
                Status::Pending
            } else {
                Status::NotSaved
            });
        }
        #[cfg(test)]
        if self.faults == Faults::RefusedAsAccepted {
            return Ok(Status::Decided);
        }
        Ok(self
            .refusals
            .iter()
            .find(|kept| kept.submission.number == handle.number)
            .map_or(Status::Decided, |kept| Status::Refused(kept.reason)))
    }

    pub(super) fn check_writable(&self) -> Result<(), Error> {
        self.check_authority()?;
        if !self.certified_open {
            return Err(Error::AwaitingCertification);
        }
        Ok(())
    }

    pub(super) fn handle_for(&self, item: &Submission) -> Handle {
        Handle {
            installation: self.header.installation,
            number: item.number,
            write_id: item.write_id,
        }
    }
}
