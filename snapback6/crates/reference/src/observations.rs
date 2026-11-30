use crate::{
    Check, Edit, Model, Row, StoreTrace, WriteId,
    image::{Change, HostFault, Saved},
    require,
};
use std::fmt::Debug;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClientError {
    InvalidWire,
    Store(HostFault),
    HostFault(HostFault),
    Collection(String),
    Descriptor(String),
    OpenStore { collection: u32, remedy: HostFault },
    LostAuthority,
    DamagedJournal,
    WrongPeer,
    ChainMismatch,
    Gap,
    InvalidResponse,
    IntentLimit,
    Exhausted,
    WindowLimit,
    MissingDraft,
    AwaitingCertification,
    AdmissionUnknown,
    WriteIdConflict,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Handle {
    pub installation: [u8; 16],
    pub number: u64,
    pub id: WriteId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenFault {
    Directory,
    Descriptor(u32),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Write {
    pub handle: Handle,
    pub state: Status,
    pub operation: Edit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Unknown,
    NotSaved,
    Pending,
    Accepted,
    Refused(u8),
}

#[derive(Debug, Eq, PartialEq)]
pub struct ViewRow {
    pub id: String,
    pub row: Row,
    pub pending: bool,
}

pub(crate) fn compare<T: Debug + Eq>(call: &str, expected: T, actual: T) -> Check {
    require(expected == actual, || {
        format!("{call} expected {expected:?}, got {actual:?}")
    })
}

pub(crate) fn store_error(fault: HostFault) -> ClientError {
    ClientError::HostFault(fault)
}

impl Model {
    pub(super) fn saved_handle(&self, saved: &Saved) -> Handle {
        Handle {
            installation: self.peer.1,
            number: saved.entry.number,
            id: saved.entry.id,
        }
    }

    pub fn observe_window(
        &mut self,
        actual: Result<Vec<ViewRow>, ClientError>,
        store: &StoreTrace,
    ) -> Check {
        let expected = self.authority().and_then(|()| {
            let views = self.image().window();
            if self.image().confirmed.len() > 256 || views.len() > 256 {
                Err(ClientError::WindowLimit)
            } else {
                Ok(views)
            }
        });
        self.read("window", expected, actual, store)
    }

    pub fn observe_draft(
        &mut self,
        note: &str,
        actual: Result<Option<(String, String)>, ClientError>,
        store: &StoreTrace,
    ) -> Check {
        let expected = self.authority().map(|()| {
            self.image()
                .drafts
                .get(note)
                .map(|text| (note.to_owned(), text.clone()))
        });
        self.read("draft", expected, actual, store)
    }

    pub fn observe_log(
        &mut self,
        actual: Result<Vec<Write>, ClientError>,
        store: &StoreTrace,
    ) -> Check {
        let expected = self.writable().map(|()| {
            self.image()
                .admissions
                .iter()
                .filter_map(|saved| {
                    let state = if saved.entry.number > self.image().frontier {
                        Status::Pending
                    } else {
                        Status::Refused(*self.image().refusals.get(&saved.entry.number)?)
                    };
                    Some(Write {
                        handle: self.saved_handle(saved),
                        state,
                        operation: saved.edit.clone(),
                    })
                })
                .collect()
        });
        self.read("writes", expected, actual, store)
    }

    pub fn dismiss(
        &mut self,
        handle: Handle,
        store: &StoreTrace,
        actual: Result<(), ClientError>,
    ) -> Check {
        let expected = self.writable();
        let change = if expected.is_ok()
            && self
                .lookup(handle.number)
                .is_some_and(|saved| self.saved_handle(saved) == handle)
            && self.image().refusals.contains_key(&handle.number)
        {
            let mut next = self.image().clone();
            next.refusals.remove(&handle.number);
            Some(Change {
                image: next,
                strict: false,
            })
        } else {
            None
        };
        self.images.apply(change, store)?;
        let expected = self.result_after_store(expected, store, false);
        compare("dismiss", expected, actual)
    }

    pub fn observe_handle(
        &mut self,
        handle: Handle,
        actual: Result<Status, ClientError>,
        store: &StoreTrace,
    ) -> Check {
        let expected = self.authority().map(|()| self.handle_status(handle));
        self.read("poll handle", expected, actual, store)
    }

    fn lookup(&self, number: u64) -> Option<&Saved> {
        number
            .checked_sub(1)
            .and_then(|index| self.image().admissions.get(index as usize))
    }

    fn handle_status(&self, handle: Handle) -> Status {
        if handle.installation != self.peer.1 || !self.certified {
            return Status::Unknown;
        }
        if handle.number <= self.image().frontier {
            return self
                .image()
                .refusals
                .get(&handle.number)
                .map_or(Status::Accepted, |reason| Status::Refused(*reason));
        }
        if self
            .lookup(handle.number)
            .is_some_and(|saved| self.saved_handle(saved) == handle)
        {
            Status::Pending
        } else {
            Status::NotSaved
        }
    }

    fn read<T: Debug + Eq>(
        &mut self,
        what: &str,
        expected: Result<T, ClientError>,
        actual: Result<T, ClientError>,
        store: &StoreTrace,
    ) -> Check {
        require(store.commits.is_empty(), || {
            format!("{what} committed: {:?}", store.commits)
        })?;
        let expected = self.result_after_store(expected, store, false);
        compare(what, expected, actual)
    }
}
