use super::{AppHandle, Client, Handle, Host, NOTES, Probe, World};
use crate::{Admission, Status as SubjectStatus, world::Check};
use notes_reference::{Row, Status, ViewRow};

impl World {
    pub(super) fn observe(&mut self) -> Check {
        if self.owner.is_none() {
            return Ok(());
        }
        let owner = self.owner.as_mut().unwrap();
        if let Some(rows) = read(&self.host, || owner.window())? {
            let rows: Vec<_> = rows
                .into_iter()
                .map(|note| ViewRow {
                    id: note.id,
                    row: Row {
                        title: note.title,
                        body: note.body,
                    },
                    pending: note.pending,
                })
                .collect();
            self.model.observe_window(&rows)?;
        }
        if self.host.stopped() {
            return Ok(());
        }
        let client = self.owner.as_ref().unwrap();
        for id in NOTES {
            if let Some(draft) = read(&self.host, || client.draft(id))? {
                self.model
                    .observe_draft(id, draft.as_ref().map(|draft| draft.text.as_str()))?;
            }
            if self.host.stopped() {
                return Ok(());
            }
        }
        for (&attempt, &handle) in &self.handles {
            let status = match handle {
                AppHandle::Unknown => match client.recovered_admission() {
                    Some(Admission::Saved(handle)) => poll(&self.host, client, handle)?,
                    Some(Admission::NotSaved) => Some(Status::NotSaved),
                    Some(Admission::Unknown) => Some(Status::Unknown),
                    None => return Err(format!("reopened without a status for attempt {attempt}")),
                },
                AppHandle::Saved(handle) => poll(&self.host, client, handle)?,
                AppHandle::NotSaved => Some(Status::NotSaved),
            };
            if let Some(status) = status {
                self.model.observe_handle(attempt, status)?;
                if status == Status::Accepted {
                    self.previously_accepted.insert(attempt);
                    self.reaccepted += usize::from(self.reverted.remove(&attempt));
                } else if status == Status::Pending && self.previously_accepted.contains(&attempt) {
                    self.reverted.insert(attempt);
                }
            }
            if self.host.stopped() {
                return Ok(());
            }
        }
        Ok(())
    }
}

fn read<T>(host: &Host, get: impl FnOnce() -> Result<T, crate::Error>) -> Check<Option<T>> {
    host.start_read();
    match get() {
        Ok(value) => Ok(Some(value)),
        Err(_) if host.stopped() || host.refused() => Ok(None),
        Err(error) => Err(format!("app read failed: {error:?}")),
    }
}

fn poll(host: &Host, client: &Client<Probe>, handle: Handle) -> Check<Option<Status>> {
    Ok(
        read(host, || client.poll(handle))?.map(|status| match status {
            SubjectStatus::Pending => Status::Pending,
            SubjectStatus::Decided => Status::Accepted,
            SubjectStatus::Refused(reason) => Status::Refused(reason as u8),
            SubjectStatus::Unknown => Status::Unknown,
        }),
    )
}
