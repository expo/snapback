use super::{Check, RecoveryProbe, World};
use crate::{Error, Op};
use notes_reference::{Action, Edit, WriteId};

impl World {
    pub(super) fn note(&self, arg: u8) -> String {
        match arg % 8 {
            5 => "second-note".into(),
            6 => self.last_note.clone().unwrap_or_else(|| "a".into()),
            7 => "b".into(),
            _ => "a".into(),
        }
    }

    pub(super) fn write_id(arg: u8) -> Option<WriteId> {
        (arg & 128 == 0).then_some([arg; 16])
    }

    pub(super) fn other_edit(&self, arg: u8) -> Edit {
        let row = self.note(arg);
        match arg / 8 % 4 {
            0 if arg == 0 || arg == 5 => Edit::Add(row, "note".into()),
            0 => match arg % 4 {
                0 => Edit::Add(row, "note".into()),
                1 => Edit::Append(row, text(arg)),
                2 => Edit::Replace(row, title(arg)),
                _ => Edit::Remove(row),
            },
            1 => Edit::Append(row, text(arg)),
            2 => Edit::Replace(row, title(arg)),
            _ => Edit::Remove(row),
        }
    }

    pub(super) fn action(&mut self, id: Option<WriteId>, action: Action) -> Check {
        let client = self.owner.as_mut().unwrap();
        let number = self.model.next_number();
        let actual = match &action {
            Action::Type(note, text) => {
                self.drafts.insert(note.clone());
                client.type_draft(note, text).map(|()| None)
            }
            Action::Add(title) => {
                let op = Op::Add {
                    title: title.clone(),
                };
                match id {
                    Some(id) => client.submit_with_write_id(op, id),
                    None => client.submit(op),
                }
                .map(Some)
            }
            Action::Edit(edit) => {
                let op = match edit {
                    Edit::Add(_, title) => Op::Add {
                        title: title.clone(),
                    },
                    Edit::Replace(id, title) => Op::Replace {
                        id: id.clone(),
                        title: title.clone(),
                    },
                    Edit::Remove(id) => Op::Remove { id: id.clone() },
                    Edit::Append(id, text) => Op::Append {
                        id: id.clone(),
                        text: text.clone(),
                    },
                };
                match id {
                    Some(id) => client.submit_with_write_id(op, id),
                    None => client.submit(op),
                }
                .map(Some)
            }
            Action::Save(note) => match id {
                Some(id) => client.save_with_write_id(note, id),
                None => client.save(note),
            }
            .map(Some),
        };
        let store = self.host.take_record();
        let add = matches!(action, Action::Add(_));
        if !self.model.fenced() && self.model.certified() {
            if let Some(id) = id {
                self.last_explicit = Some((id, action.clone()));
            }
            if matches!(actual, Err(Error::AdmissionUnknown)) {
                self.recovery = Some(RecoveryProbe {
                    id: id.unwrap_or_else(|| self.model.default_id(number)),
                    number,
                });
            }
        }
        let handle = actual.as_ref().ok().copied().flatten();
        self.model.action(
            id,
            action,
            &store,
            actual
                .map(|handle| handle.map(super::observations::handle_key))
                .map_err(super::client_error),
        )?;
        if let Some(handle) = handle {
            if add {
                let expected = format!("note-{:032x}", u128::from_be_bytes(handle.write_id()));
                let actual = handle.note_id();
                if actual != expected {
                    return Err(format!("added note id expected {expected}, got {actual}"));
                }
                self.last_note = Some(actual);
            }
            self.remember(handle);
        }
        Ok(())
    }

    pub(super) fn probe_fence(&mut self) -> Check {
        self.action(
            Some([250; 16]),
            Action::Edit(Edit::Append("a".into(), "draft".into())),
        )?;
        self.action(Some([251; 16]), Action::Save("a".into()))?;
        self.action(None, Action::Type("a".into(), "draft".into()))?;
        self.send(false)?;
        self.deliver_response(&self.last_response.clone().unwrap_or_default())
    }

    pub(super) fn remember(&mut self, handle: crate::Handle) {
        if !self.handles.contains(&handle) {
            self.handles.push(handle);
        }
    }
}

pub(super) fn text(arg: u8) -> String {
    if arg.is_multiple_of(19) {
        "é".repeat(128)
    } else {
        ['a', 'b', 'c', 'd'][usize::from(arg % 4)].into()
    }
}

pub(super) fn title(arg: u8) -> String {
    if arg % 16 == 9 {
        "é".repeat(32)
    } else if arg.is_multiple_of(7) {
        "é".repeat(33)
    } else {
        format!("title {arg}")
    }
}
