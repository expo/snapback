use super::{Check, RecoveryProbe, World};
use crate::{Admission, Error, Handle, Status as SubjectStatus};
use notes_reference::{ClientError, Row, Status, ViewRow};

impl World {
    pub(super) fn observe(&mut self) -> Check {
        if self.owner.is_none() {
            return Ok(());
        }
        let rows = self
            .owner
            .as_mut()
            .unwrap()
            .window()
            .map(|notes| {
                notes
                    .into_iter()
                    .map(|note| ViewRow {
                        id: note.id,
                        row: Row {
                            title: note.title,
                            body: note.body,
                        },
                        pending: note.pending,
                    })
                    .collect()
            })
            .map_err(client_error);
        self.model.observe_window(rows, &self.host.take_record())?;
        let owner = self.owner.as_ref().unwrap();
        let log = owner.pending_handles();
        self.model.observe_log(
            log.as_ref()
                .map(|handles| handles.iter().copied().map(handle_key).collect())
                .map_err(borrow_error),
            &self.host.take_record(),
        )?;
        for note in &self.drafts {
            let draft = owner
                .draft(note)
                .map(|draft| draft.map(|draft| (draft.note, draft.text)))
                .map_err(client_error);
            self.model
                .observe_draft(note, draft, &self.host.take_record())?;
        }
        if let Some(probe) = self.recovery {
            self.recovery_read(probe)?;
        }
        if let Ok(log) = log {
            for handle in log {
                self.remember(handle);
            }
        }
        if self.model.fenced() {
            self.rebuild(1, [1; 16])?;
        }
        for i in 0..self.handles.len() {
            self.poll(self.handles[i])?;
        }
        if self.model.fenced() && !self.fence_probed {
            self.probe_fence()?;
            self.fence_probed = true;
        }
        Ok(())
    }

    fn recovery_read(&mut self, probe: RecoveryProbe) -> Check {
        let actual = self.query_recovery(probe.id)?;
        self.rebuild(probe.number, probe.id)?;
        let mut wrong = probe.id;
        wrong[0] ^= 1;
        let _ = self.query_recovery(wrong)?;
        self.rebuild(probe.number, wrong)?;
        if matches!(actual, Ok(Admission::NotSaved | Admission::Saved(_))) {
            self.recovery = None;
        }
        Ok(())
    }

    fn query_recovery(&mut self, id: notes_reference::WriteId) -> Check<Result<Admission, Error>> {
        let actual = self.owner.as_ref().unwrap().recovered_admission(id);
        self.model.observe_recovery(
            id,
            actual
                .as_ref()
                .map(|admission| match *admission {
                    Admission::Unknown => notes_reference::Admission::Unknown,
                    Admission::NotSaved => notes_reference::Admission::NotSaved,
                    Admission::Saved(handle) => {
                        notes_reference::Admission::Saved(handle_key(handle))
                    }
                })
                .map_err(borrow_error),
            &self.host.take_record(),
        )?;
        Ok(actual)
    }

    pub(super) fn rebuild(&mut self, number: u64, id: notes_reference::WriteId) -> Check {
        let result = self.owner.as_ref().unwrap().rebuild_handle(number, id);
        self.model.observe_rebuilt(
            number,
            id,
            result
                .as_ref()
                .copied()
                .map(handle_key)
                .map_err(borrow_error),
            &self.host.take_record(),
        )?;
        if let Ok(handle) = result {
            self.remember(handle);
        }
        Ok(())
    }

    fn poll(&mut self, handle: Handle) -> Check {
        let key = handle_key(handle);
        let actual = self
            .owner
            .as_ref()
            .unwrap()
            .poll(handle)
            .map(|status| match status {
                SubjectStatus::Pending => Status::Pending,
                SubjectStatus::Decided => Status::Accepted,
                SubjectStatus::Refused(reason) => Status::Refused(reason as u8),
                SubjectStatus::Unknown => Status::Unknown,
                SubjectStatus::NotSaved => Status::NotSaved,
            })
            .map_err(client_error);
        self.model
            .observe_handle(key, actual.clone(), &self.host.take_record())?;
        if let Some(identity) = key.identity {
            let attempt = (key.number, key.id, identity);
            if actual == Ok(Status::Accepted) {
                self.previously_accepted.insert(attempt);
                self.reaccepted += usize::from(self.reverted.remove(&attempt));
            } else if actual == Ok(Status::Pending) && self.previously_accepted.contains(&attempt) {
                self.reverted.insert(attempt);
            }
        }
        Ok(())
    }
}

pub(super) fn handle_key(handle: Handle) -> notes_reference::Handle {
    notes_reference::Handle {
        installation: handle.installation(),
        number: handle.number,
        id: handle.write_id(),
        identity: handle.admission_identity(),
    }
}

pub(super) fn client_error(error: Error) -> ClientError {
    borrow_error(&error)
}

pub(super) fn borrow_error(error: &Error) -> ClientError {
    match error {
        Error::InvalidWire => ClientError::InvalidWire,
        Error::Store(error) => ClientError::Store(match error {
            exact_store_api::Refusal::HostFailure(_) => "HostFailure".to_owned(),
            error => format!("{error:?}"),
        }),
        Error::Collection(error) => ClientError::Collection(format!("{error:?}")),
        Error::Descriptor(exact_collection_api::DescriptorError::OpenStore(collection, remedy)) => {
            ClientError::OpenStore {
                collection: *collection,
                remedy: (*remedy).to_owned(),
            }
        }
        Error::Descriptor(error) => ClientError::Descriptor(format!("{error:?}")),
        Error::LostAuthority => ClientError::LostAuthority,
        Error::DamagedJournal => ClientError::DamagedJournal,
        Error::WrongPeer => ClientError::WrongPeer,
        Error::ChainMismatch => ClientError::ChainMismatch,
        Error::Gap => ClientError::Gap,
        Error::InvalidResponse => ClientError::InvalidResponse,
        Error::IntentLimit => ClientError::IntentLimit,
        Error::Exhausted => ClientError::Exhausted,
        Error::WindowLimit => ClientError::WindowLimit,
        Error::MissingDraft => ClientError::MissingDraft,
        Error::AwaitingCertification => ClientError::AwaitingCertification,
        Error::AdmissionUnknown => ClientError::AdmissionUnknown,
    }
}
