#[cfg(test)]
use super::Faults;
use super::{
    Client, Durability, Error, Handle, Status, Store, WriteId, journal, notes::SOURCE, wire,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Unknown,
    NotSaved,
    Saved(Handle),
}

impl<S: Store> Client<S> {
    /// Makes the readable image durable and advances the strict acknowledgement.
    pub fn certify_open(&mut self) -> Result<(), Error> {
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

    /// Looks up an uncertain admission by the write ID the caller kept.
    pub fn recovered_admission(&self, id: WriteId) -> Result<Admission, Error> {
        self.check_authority()?;
        let Some(handle) = self.pending_handle(id) else {
            return Ok(Admission::NotSaved);
        };
        #[cfg(test)]
        if self.faults == Faults::RecoverySaysSaved {
            return Ok(Admission::Saved(handle));
        }
        Ok(if self.certified_open {
            Admission::Saved(handle)
        } else {
            Admission::Unknown
        })
    }

    /// The submissions still in the reopened log, in number order.
    pub fn pending_handles(&self) -> Result<Vec<Handle>, Error> {
        self.check_authority()?;
        Ok(self.handles.clone())
    }

    pub(super) fn pending_handle(&self, id: WriteId) -> Option<Handle> {
        self.handles
            .iter()
            .find(|handle| handle.write_id == id)
            .copied()
    }

    pub(super) fn check_writable(&self) -> Result<(), Error> {
        self.check_authority()?;
        if !self.certified_open {
            return Err(Error::AwaitingCertification);
        }
        Ok(())
    }

    /// Reconstructs a handle for a number and a caller-kept write ID.
    pub fn rebuild_handle(&self, number: u64, id: WriteId) -> Result<Handle, Error> {
        self.check_authority()?;
        self.rebuild(number, Some(id))
    }

    /// Resolves a number in this installation. Prefer rebuilding with the write ID
    /// when the number comes from a call whose admission was uncertain.
    pub fn handle(&self, number: u64) -> Result<Handle, Error> {
        self.check_authority()?;
        self.rebuild(number, None)
    }

    fn rebuild(&self, number: u64, id: Option<WriteId>) -> Result<Handle, Error> {
        let absent = Handle {
            installation: self.header.installation,
            number,
            write_id: id.unwrap_or_else(|| wire::write_id(self.header.installation, number)),
            identity: None,
            legacy: false,
        };
        let found = if number > self.header.decided {
            self.handles
                .iter()
                .find(|handle| handle.number == number)
                .copied()
        } else if number > 0 {
            Some(match self.receipt(number)? {
                Some((Some((write_id, identity)), _)) => Handle {
                    write_id,
                    identity,
                    legacy: identity.is_none(),
                    ..absent
                },
                // Older images stored only refusal reasons.
                _ if id.is_none() => Handle {
                    legacy: true,
                    ..absent
                },
                _ => absent,
            })
        } else {
            None
        };
        let Some(found) = found else {
            return Ok(absent);
        };
        #[cfg(test)]
        if self.faults == Faults::RecoverByNumber {
            return Ok(found);
        }
        Ok(if id.is_none_or(|id| found.write_id == id) {
            found
        } else {
            absent
        })
    }

    pub fn poll(&self, handle: Handle) -> Result<Status, Error> {
        self.check_authority()?;
        if handle.installation != self.header.installation {
            return Ok(Status::Unknown);
        }
        if handle.identity.is_none() && !handle.legacy {
            return Ok(Status::NotSaved);
        }
        if handle.number > self.header.decided {
            if !self.handles.contains(&handle) {
                return Ok(Status::NotSaved);
            }
            #[cfg(test)]
            if matches!(
                self.faults,
                Faults::PollBeforeCertification | Faults::IgnorePollFence
            ) {
                return Ok(Status::Pending);
            }
            return Ok(if self.certified_open {
                Status::Pending
            } else {
                Status::Unknown
            });
        }
        if !self.certified_open {
            return Ok(Status::Unknown);
        }
        let receipt = self.receipt(handle.number)?;
        let reason = match receipt {
            Some((Some(key), reason)) if key == (handle.write_id, handle.identity) => reason,
            Some((None, reason)) if handle.legacy => reason,
            None if handle.legacy => None,
            _ => return Ok(Status::NotSaved),
        };
        #[cfg(test)]
        if self.faults == Faults::RefusedAsAccepted {
            return Ok(Status::Decided);
        }
        Ok(reason.map_or(Status::Decided, Status::Refused))
    }

    #[doc(hidden)]
    pub fn has_intent(&self, handle: Handle) -> Result<bool, Error> {
        self.check_authority()?;
        if handle.installation != self.header.installation
            || (handle.identity.is_none() && !handle.legacy)
        {
            return Ok(false);
        }
        let record = self.observe(
            self.engine
                .source_read_grant(SOURCE, self.grant)
                .record(&journal::intent_name(handle.number))
                .map_err(Error::from),
        )?;
        let Some(encoded) = record else {
            return Ok(false);
        };
        let intent = journal::decode_intent(&encoded)?;
        Ok(intent.submission.write_id == handle.write_id && intent.identity == handle.identity)
    }

    fn receipt(&self, number: u64) -> Result<Option<journal::Receipt>, Error> {
        self.observe(
            self.engine
                .source_read_grant(SOURCE, self.grant)
                .record(&journal::receipt_name(number))
                .map_err(Error::from),
        )?
        .as_deref()
        .map(journal::decode_receipt)
        .transpose()
    }
}
