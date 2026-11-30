use crate::{
    Check, Model, Row, StoreTrace, Verdict, WriteId,
    image::{HostFault, Saved},
    require,
};
use std::fmt::Debug;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClientError {
    InvalidWire,
    Store(String),
    Collection(String),
    Descriptor(String),
    OpenStore { collection: u32, remedy: String },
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
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Handle {
    pub installation: [u8; 16],
    pub number: u64,
    pub id: WriteId,
    pub identity: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Unknown,
    NotSaved,
    Saved(Handle),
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
    ClientError::Collection(
        match fault {
            HostFault::Refused => "Busy",
            HostFault::Full => "Full",
            HostFault::Lost => "HostFailure",
        }
        .into(),
    )
}

impl Model {
    pub(super) fn saved_handle(&self, saved: &Saved) -> Handle {
        Handle {
            installation: self.peer.1,
            number: saved.entry.number,
            id: saved.entry.id,
            identity: Some(saved.identity),
        }
    }

    pub fn observe_window(
        &mut self,
        actual: Result<Vec<ViewRow>, ClientError>,
        store: &StoreTrace,
    ) -> Check {
        let expected = self.authority().and_then(|()| {
            let views = self.image().window();
            if views.len() > 256 {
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
        actual: Result<Vec<Handle>, ClientError>,
        store: &StoreTrace,
    ) -> Check {
        let expected = self.authority().map(|()| {
            self.image()
                .pending()
                .iter()
                .map(|saved| self.saved_handle(saved))
                .collect()
        });
        self.read("log listing", expected, actual, store)
    }

    pub fn observe_recovery(
        &mut self,
        id: WriteId,
        actual: Result<Admission, ClientError>,
        store: &StoreTrace,
    ) -> Check {
        let expected = self.authority().map(|()| {
            self.image()
                .pending()
                .iter()
                .find(|saved| saved.entry.id == id)
                .map_or(Admission::NotSaved, |saved| {
                    if self.certified {
                        Admission::Saved(self.saved_handle(saved))
                    } else {
                        Admission::Unknown
                    }
                })
        });
        self.read("recovery notification", expected, actual, store)
    }

    pub fn observe_rebuilt(
        &mut self,
        number: u64,
        id: WriteId,
        actual: Result<Handle, ClientError>,
        store: &StoreTrace,
    ) -> Check {
        let expected = self.authority().map(|()| {
            self.lookup(number)
                .filter(|saved| saved.entry.id == id)
                .map_or(
                    Handle {
                        installation: self.peer.1,
                        number,
                        id,
                        identity: None,
                    },
                    |saved| self.saved_handle(saved),
                )
        });
        self.read("rebuild handle", expected, actual, store)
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
        if handle.installation != self.peer.1 {
            return Status::Unknown;
        }
        if handle.identity.is_none() {
            return Status::NotSaved;
        }
        if handle.number <= self.image().frontier && !self.certified {
            return Status::Unknown;
        }
        let Some(saved) = self.lookup(handle.number) else {
            return Status::NotSaved;
        };
        if self.saved_handle(saved) != handle {
            return Status::NotSaved;
        }
        if !self.certified {
            return Status::Unknown;
        }
        match self.image().verdicts.get(&handle.number) {
            None => Status::Pending,
            Some(Verdict::Refused(reason)) => Status::Refused(*reason),
            Some(_) => Status::Accepted,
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
