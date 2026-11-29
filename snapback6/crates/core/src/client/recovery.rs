use super::{Client, Error, Handle, Store};
use crate::wire::{Installation, Submission, WriteId};

/// The caller keeps this identity if the next admission does not return.
/// Its number disambiguates retries that supply an already used write ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Candidate {
    handle: Handle,
    write_id: WriteId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Unknown,
    NotSaved,
    Saved(Handle),
}

pub(super) struct Recovery {
    candidate: Candidate,
    found: bool,
    certified: bool,
}

impl Recovery {
    pub(super) fn inspect(
        candidate: Candidate,
        installation: Installation,
        log: &[Submission],
    ) -> Self {
        let found = installation == candidate.handle.installation
            && log.iter().any(|item| {
                item.number == candidate.handle.number && item.write_id == candidate.write_id
            });
        Self {
            candidate,
            found,
            certified: false,
        }
    }
}

impl<S: Store> Client<S> {
    /// Identifies the next admission. Use the same write ID in that submission or Save,
    /// and keep the candidate only while its result is unknown.
    pub fn candidate(&self, write_id: WriteId) -> Result<Candidate, Error> {
        self.check_writable()?;
        Ok(Candidate {
            handle: self.handle(self.tail.0.checked_add(1).ok_or(Error::Exhausted)?),
            write_id,
        })
    }

    /// Makes the readable image available while the host arranges certification.
    pub fn open_recovering(
        store: S,
        new_installation: Installation,
        incarnation: u64,
        grant: u64,
        candidate: Candidate,
    ) -> Result<Self, Error> {
        Self::open_inner(store, new_installation, incarnation, grant, Some(candidate))
    }

    /// Call after the host certifies the image read at open and before offering new work.
    pub fn certify_open(&mut self) -> Result<(), Error> {
        self.check_authority()?;
        if let Some(recovery) = &mut self.recovery {
            recovery.certified = true;
        }
        Ok(())
    }

    pub fn recovered_admission(&self) -> Option<Admission> {
        let recovery = self.recovery.as_ref()?;
        if !recovery.certified {
            Some(Admission::Unknown)
        } else if recovery.found {
            Some(Admission::Saved(recovery.candidate.handle))
        } else {
            Some(Admission::NotSaved)
        }
    }

    pub(super) fn check_writable(&self) -> Result<(), Error> {
        self.check_authority()?;
        if self.recovery.as_ref().is_some_and(|open| !open.certified) {
            return Err(Error::AwaitingCertification);
        }
        Ok(())
    }

    pub(super) fn hides_candidate(&self, handle: Handle) -> bool {
        self.recovery
            .as_ref()
            .is_some_and(|open| !open.certified && open.candidate.handle == handle)
    }

    #[cfg(test)]
    pub(super) fn tell_before_certification(&mut self) {
        if let Some(recovery) = &mut self.recovery {
            recovery.certified = true;
        }
    }
}
