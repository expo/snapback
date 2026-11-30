use crate::{
    journal::{self, Header},
    notes::{self, Note, SOURCE},
    wire::{self, Edit, Hash, Installation, Request, Submission, WriteId},
};
use exact_collection::Engine;
use exact_collection_api::{
    Advance, ApplyReply, Batch, Delta, Durability, EdgeState, RecordEdit, SourceState,
};
use exact_store_api::{self as store, Store};
use std::cell::Cell;

#[path = "client/admission.rs"]
mod admission;
#[path = "client/install.rs"]
mod install;
#[path = "client/recovery.rs"]
mod recovery;
#[path = "client/store_calls.rs"]
mod store_calls;
use store_calls::StoreCalls;

#[cfg(test)]
#[path = "client/faults.rs"]
mod faults;
#[cfg(test)]
#[allow(unused_imports)] // The walk compiles these sources and selects switches with it.
pub(crate) use faults::{Faults, selected, with_fault};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Op {
    Add { title: String },
    Replace { id: String, title: String },
    Remove { id: String },
    Append { id: String, text: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Handle {
    installation: Installation,
    number: u64,
    write_id: WriteId,
}

impl Handle {
    pub fn write_id(self) -> WriteId {
        self.write_id
    }

    pub fn number(self) -> u64 {
        self.number
    }

    pub fn installation(self) -> Installation {
        self.installation
    }

    pub fn note_id(self) -> String {
        #[cfg(test)]
        if faults::selected() == Faults::TruncateMintedId && self.write_id[0] == 0 {
            let mut id = self.write_id;
            id[15] = 0;
            return note_id(id);
        }
        note_id(self.write_id)
    }
}

fn note_id(id: WriteId) -> String {
    format!("note-{:032x}", u128::from_be_bytes(id))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    /// Saved by the strict admission commit and awaiting a server decision.
    Pending,
    Decided,
    Refused(wire::Refusal),
    Unknown,
    NotSaved,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteState {
    Pending,
    Refused(wire::Refusal),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Write {
    pub handle: Handle,
    pub state: WriteState,
    pub operation: Edit,
}

#[derive(Debug)]
pub enum Error {
    InvalidWire,
    Store(store::Refusal),
    Collection(exact_collection_api::Refusal),
    Descriptor(exact_collection_api::DescriptorError),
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

impl From<wire::Invalid> for Error {
    fn from(_: wire::Invalid) -> Self {
        Self::InvalidWire
    }
}

impl From<store::Refusal> for Error {
    fn from(error: store::Refusal) -> Self {
        Self::Store(error)
    }
}

impl From<exact_collection_api::Refusal> for Error {
    fn from(error: exact_collection_api::Refusal) -> Self {
        Self::Collection(error)
    }
}

pub struct Client<S> {
    engine: Engine<'static, StoreCalls<S>>,
    header: Header,
    seq: u64,
    tail: (u64, Hash),
    pending: Vec<Edit>,
    grant: u64,
    uncertain: Cell<bool>,
    certified_open: bool,
    pending_items: Vec<Submission>,
    refusals: Vec<journal::Kept>,
    #[cfg(test)]
    faults: Faults,
    #[cfg(test)]
    unreplayed: Vec<usize>,
    #[cfg(test)]
    previous_window: Option<Vec<Note>>,
}

impl<S: Store> Client<S> {
    /// Opens the readable image. The caller supplies a fresh grant on each open.
    pub fn open(
        store: S,
        new_installation: Installation,
        incarnation: u64,
        grant: u64,
    ) -> Result<Self, Error> {
        #[cfg(test)]
        let faults = faults::selected();
        let engine = Engine::new_with_local_collections(&notes::SCHEMA, StoreCalls::new(store))
            .map_err(Error::Descriptor);
        #[cfg(test)]
        let engine = engine.map_err(|error| faults.open_error(error));
        let engine = engine?;
        let resume = engine.resume(SOURCE)?;
        let fresh = resume.head == 0 && resume.tokens.is_empty();
        let header = if fresh {
            Header {
                incarnation,
                installation: new_installation,
                cut: 0,
                decided: 0,
                chain: wire::chain_start(new_installation, incarnation),
                certified: 0,
            }
        } else {
            Header::decode(&resume.tokens)?
        };
        if header.incarnation != incarnation {
            return Err(Error::WrongPeer);
        }
        let (pending_items, refusals) = if fresh {
            (vec![], vec![])
        } else {
            let source = engine.source_read_grant(SOURCE, grant);
            let pending = journal::load(&source, header)?;
            let refused = journal::load_refusals(&source, header, pending.len())?;
            (pending, refused)
        };
        let tail = pending_items
            .last()
            .map_or((header.decided, header.chain), |item| {
                (item.number, item.chain)
            });
        let certified_open =
            pending_items.is_empty() && refusals.is_empty() && header.decided == header.certified;
        let mut client = Self {
            engine,
            header,
            seq: resume.head,
            tail,
            pending: pending_items
                .iter()
                .map(Submission::edit)
                .collect::<Result<_, _>>()?,
            grant,
            uncertain: Cell::new(false),
            certified_open,
            pending_items,
            refusals,
            #[cfg(test)]
            previous_window: None,
            #[cfg(test)]
            faults,
            #[cfg(test)]
            unreplayed: vec![],
        };
        #[cfg(test)]
        client.during_open(fresh)?;
        if fresh {
            #[cfg(test)]
            let durability = if faults == Faults::RelaxedOpen {
                Durability::Relaxed
            } else {
                Durability::Strict
            };
            #[cfg(not(test))]
            let durability = Durability::Strict;
            client.apply(header, durability, vec![notes::load_span()], &[], &[])?;
        }
        Ok(client)
    }

    pub fn request(&self) -> Result<Vec<u8>, Error> {
        self.check_writable()?;
        let run = self.load_intents()?;
        let ack = self.header.certified;
        #[cfg(test)]
        let (ack, run) = self.request_parts(ack, run)?;
        Ok(Request {
            incarnation: self.header.incarnation,
            installation: self.header.installation,
            base: self.header.cut,
            ack,
            run,
        }
        .encode()?)
    }

    pub fn window(&mut self) -> Result<Vec<Note>, Error> {
        self.check_authority()?;
        #[cfg(test)]
        if let Some(previous) = self.previous_window.take() {
            return Ok(previous);
        }
        // The engine refuses a demand whose rows exceed the window; that is this
        // call's limit, not a store failure.
        let receipt =
            self.engine
                .open_for(self.grant, notes::demand())
                .map_err(|error| match error {
                    #[cfg(test)]
                    error if self.faults == Faults::WindowLimitAsStoreError => Error::from(error),
                    exact_collection_api::Refusal::OversizeDemand(_) => Error::WindowLimit,
                    error => Error::from(error),
                });
        let receipt = self.observe(receipt)?;
        let pending = &self.pending;
        #[cfg(test)]
        let projection = self.faulty_projection();
        #[cfg(test)]
        let pending = match &projection {
            Ok(Some(edits)) => edits,
            _ => pending,
        };
        let complete = receipt.high.state == EdgeState::End;
        let result = if complete {
            self.engine
                .current(receipt.lease)
                .map_err(Error::from)
                .and_then(|view| notes::project(view.rows().map(|row| &row.row), pending))
        } else {
            Err(Error::WindowLimit)
        };
        self.engine.close(receipt.lease)?;
        #[cfg(test)]
        projection?;
        self.observe(result)
    }

    fn load_intents(&self) -> Result<Vec<Submission>, Error> {
        self.observe(journal::load(
            &self.engine.source_read_grant(SOURCE, self.grant),
            self.header,
        ))
    }

    fn observe<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        use exact_collection_api::Refusal as CollectionError;
        if matches!(
            result,
            Err(Error::Store(
                store::Refusal::HostFailure(_)
                    | store::Refusal::Superseded { .. }
                    | store::Refusal::Busy
                    | store::Refusal::Full
            ) | Error::Collection(
                CollectionError::HostFailure
                    | CollectionError::LostAuthority
                    | CollectionError::Busy
                    | CollectionError::Full
            ) | Error::LostAuthority)
        ) {
            self.uncertain.set(true);
        }
        result
    }

    fn check_authority(&self) -> Result<(), Error> {
        if self.uncertain.get() {
            Err(Error::LostAuthority)
        } else {
            Ok(())
        }
    }

    fn apply(
        &mut self,
        next: Header,
        durability: Durability,
        deltas: Vec<Delta>,
        records: &[RecordEdit<'_>],
        local: &[Delta],
    ) -> Result<(), Error> {
        let seq = self.seq.checked_add(1).ok_or(Error::Exhausted)?;
        let expected = if self.seq == 0 {
            vec![]
        } else {
            self.header.encode()
        };
        #[cfg(test)]
        let stored =
            if self.faults == Faults::PersistRelaxedAck && durability == Durability::Relaxed {
                Header {
                    certified: next.decided,
                    ..next
                }
            } else {
                next
            };
        #[cfg(not(test))]
        let stored = next;
        let token = stored.encode();
        let state = if expected == token {
            SourceState::Keep
        } else {
            SourceState::Advance(Advance {
                expected,
                next: token,
            })
        };
        let batch = Batch {
            source: SOURCE,
            seq,
            state,
            durability,
            deltas,
        };
        let reply = self
            .engine
            .source_grant_for(SOURCE, self.grant)
            .apply_with_local(&batch, records, local);
        self.observe(match reply {
            ApplyReply::Accepted(_) => Ok(()),
            ApplyReply::Refused(error) => Err(error.into()),
            ApplyReply::Repeated(_) => Err(Error::LostAuthority),
        })?;
        self.seq = seq;
        self.header = next;
        Ok(())
    }
}
