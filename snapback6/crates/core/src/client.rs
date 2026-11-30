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
pub use recovery::Admission;

#[cfg(test)]
#[path = "client/faults.rs"]
mod faults;
#[cfg(test)]
pub(crate) use faults::Faults;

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
    pub number: u64,
    write_id: WriteId,
    identity: Option<u64>,
    legacy: bool,
}

impl Handle {
    pub fn write_id(self) -> WriteId {
        self.write_id
    }

    #[doc(hidden)]
    pub fn admission_identity(self) -> Option<u64> {
        self.identity.or(self.legacy.then_some(0))
    }

    pub fn installation(self) -> Installation {
        self.installation
    }

    pub fn note_id(self) -> String {
        if self.legacy {
            return format!("note-{:016x}", self.number);
        }
        format!("note-{:032x}", u128::from_be_bytes(self.write_id))
    }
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
    engine: Engine<'static, S>,
    header: Header,
    seq: u64,
    tail: (u64, Hash),
    pending: Vec<Edit>,
    grant: u64,
    uncertain: Cell<bool>,
    certified_open: bool,
    handles: Vec<Handle>,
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
        Self::open_inner(store, new_installation, incarnation, grant, false)
    }

    /// Use when the host guarantees the opened image already survived a barrier.
    pub fn open_durable(
        store: S,
        new_installation: Installation,
        incarnation: u64,
        grant: u64,
    ) -> Result<Self, Error> {
        Self::open_inner(store, new_installation, incarnation, grant, true)
    }

    fn open_inner(
        store: S,
        new_installation: Installation,
        incarnation: u64,
        grant: u64,
        durable: bool,
    ) -> Result<Self, Error> {
        let engine =
            Engine::new_with_local_collections(&notes::SCHEMA, store).map_err(Error::Descriptor)?;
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
        let log = if fresh {
            vec![]
        } else {
            journal::load(&engine.source_read_grant(SOURCE, grant), header)?
        };
        let tail = log.last().map_or((header.decided, header.chain), |s| {
            (s.submission.number, s.submission.chain)
        });
        let mut client = Self {
            engine,
            header,
            seq: resume.head,
            tail,
            pending: log
                .iter()
                .map(|item| item.submission.edit())
                .collect::<Result<_, _>>()?,
            grant,
            uncertain: Cell::new(false),
            certified_open: fresh || durable,
            handles: log
                .iter()
                .map(|item| Handle {
                    installation: header.installation,
                    number: item.submission.number,
                    write_id: item.submission.write_id,
                    identity: item.identity,
                    legacy: item.identity.is_none(),
                })
                .collect(),
            #[cfg(test)]
            previous_window: None,
            #[cfg(test)]
            faults: Faults::default(),
            #[cfg(test)]
            unreplayed: vec![],
        };
        if fresh {
            client.apply(
                header,
                Durability::Strict,
                vec![notes::load_span()],
                &[],
                &[],
            )?;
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
        let receipt = self
            .engine
            .open_for(self.grant, notes::demand())
            .map_err(Error::from);
        let receipt = self.observe(receipt)?;
        let pending = &self.pending;
        #[cfg(test)]
        let projection = self.faulty_projection();
        #[cfg(test)]
        let pending = match &projection {
            Ok(Some(edits)) => edits,
            _ => pending,
        };
        let result = if receipt.high.state == EdgeState::End {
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
        .map(|log| log.into_iter().map(|item| item.submission).collect())
    }

    fn observe<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        use exact_collection_api::Refusal as CollectionError;
        if matches!(
            result,
            Err(
                Error::Store(store::Refusal::HostFailure(_) | store::Refusal::Superseded { .. })
                    | Error::Collection(
                        CollectionError::HostFailure | CollectionError::LostAuthority
                    )
                    | Error::LostAuthority
            )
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
