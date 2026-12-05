use super::{Check, World};
use crate::{Error, Handle, Status as SubjectStatus, WriteState, wire};
use notes_reference::{ClientError, Edit, HostFault, Row, Status, ViewRow};

impl World {
    pub(super) fn observe(&mut self) -> Check {
        if self.owner.is_none() {
            return Ok(());
        }
        let log = examine(
            self.owner.as_mut().unwrap(),
            &mut self.model,
            &self.host,
            self.drafts.iter().map(String::as_str),
        )?;
        for handle in log {
            self.remember(handle);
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

    pub(super) fn dismiss(&mut self, handle: Handle) -> Check {
        let actual = self
            .owner
            .as_mut()
            .unwrap()
            .dismiss(handle)
            .map_err(client_error);
        self.model
            .dismiss(handle_key(handle), &self.host.take_record(), actual)
    }

    pub(super) fn poll(&mut self, handle: Handle) -> Check {
        let key = handle_key(handle);
        let actual = status(self.owner.as_ref().unwrap().poll(handle));
        self.model
            .observe_handle(key, actual.clone(), &self.host.take_record())?;
        let attempt = (key.number, key.id);
        if actual == Ok(Status::Accepted) {
            self.previously_accepted.insert(attempt);
            self.reaccepted += usize::from(self.reverted.remove(&attempt));
        } else if actual == Ok(Status::Pending) && self.previously_accepted.contains(&attempt) {
            self.reverted.insert(attempt);
        }
        Ok(())
    }
}

pub(super) fn examine<'a>(
    owner: &mut crate::Client<crate::host::Probe>,
    model: &mut notes_reference::Model,
    host: &crate::host::Host,
    drafts: impl IntoIterator<Item = &'a str>,
) -> Check<Vec<Handle>> {
    let rows = owner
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
    model.observe_window(rows, &host.take_record())?;
    let log = owner.writes();
    model.observe_log(
        log.as_ref()
            .map(|writes| {
                writes
                    .iter()
                    .map(|write| notes_reference::Write {
                        handle: handle_key(write.handle),
                        state: match write.state {
                            WriteState::Pending => Status::Pending,
                            WriteState::Refused(reason) => Status::Refused(reason as u8),
                        },
                        operation: reference_edit(&write.operation),
                    })
                    .collect()
            })
            .map_err(borrow_error),
        &host.take_record(),
    )?;
    for note in drafts {
        let draft = owner
            .draft(note)
            .map(|draft| draft.map(|draft| (draft.note, draft.text)))
            .map_err(client_error);
        model.observe_draft(note, draft, &host.take_record())?;
    }
    Ok(log
        .unwrap_or_default()
        .into_iter()
        .map(|write| write.handle)
        .collect())
}

pub(super) fn status(result: Result<SubjectStatus, Error>) -> Result<Status, ClientError> {
    result
        .map(|status| match status {
            SubjectStatus::Pending => Status::Pending,
            SubjectStatus::Decided => Status::Accepted,
            SubjectStatus::Refused(reason) => Status::Refused(reason as u8),
            SubjectStatus::Unknown => Status::Unknown,
            SubjectStatus::NotSaved => Status::NotSaved,
        })
        .map_err(client_error)
}

pub(super) fn handle_key(handle: Handle) -> notes_reference::Handle {
    notes_reference::Handle {
        installation: handle.installation(),
        number: handle.number(),
        id: handle.write_id(),
    }
}

pub(super) fn client_error(error: Error) -> ClientError {
    borrow_error(&error)
}

pub(super) fn borrow_error(error: &Error) -> ClientError {
    match error {
        Error::InvalidWire => ClientError::InvalidWire,
        Error::Store(error) => match error {
            exact_store_api::Refusal::HostFailure(_) => ClientError::Store(HostFault::Lost),
            exact_store_api::Refusal::Busy => ClientError::Store(HostFault::Refused),
            exact_store_api::Refusal::Full => ClientError::Store(HostFault::Full),
            other => ClientError::Collection(format!("{other:?}")),
        },
        Error::Collection(error) => match error {
            exact_collection_api::Refusal::HostFailure => ClientError::HostFault(HostFault::Lost),
            exact_collection_api::Refusal::Busy => ClientError::HostFault(HostFault::Refused),
            exact_collection_api::Refusal::Full => ClientError::HostFault(HostFault::Full),
            other => ClientError::Collection(format!("{other:?}")),
        },
        Error::Descriptor(exact_collection_api::DescriptorError::OpenStore(collection, remedy)) => {
            use exact_collection_api::Refusal;
            let remedy = [Refusal::HostFailure, Refusal::Busy, Refusal::Full]
                .into_iter()
                .zip([HostFault::Lost, HostFault::Refused, HostFault::Full])
                .find_map(|(kind, fault)| (kind.remedy() == *remedy).then_some(fault));
            match remedy {
                Some(remedy) => ClientError::OpenStore {
                    collection: *collection,
                    remedy,
                },
                None => {
                    ClientError::Descriptor(format!("open collection {collection}: {remedy:?}"))
                }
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
        Error::WriteIdConflict => ClientError::WriteIdConflict,
    }
}

pub(super) fn reference_edit(edit: &wire::Edit) -> Edit {
    match edit {
        wire::Edit::Add { id, title } => Edit::Add(id.clone(), title.clone()),
        wire::Edit::Replace { id, title } => Edit::Replace(id.clone(), title.clone()),
        wire::Edit::Remove { id } => Edit::Remove(id.clone()),
        wire::Edit::Append { id, text } => Edit::Append(id.clone(), text.clone()),
    }
}
