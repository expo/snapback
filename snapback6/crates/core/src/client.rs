use crate::{
    Draft, drafts,
    journal::{self, Header},
    notes::{self, Note, SOURCE},
    wire::{self, Edit, Hash, Installation, RUN_LIMIT, Request, Submission, WriteId},
};
use exact_collection::Engine;
use exact_collection_api::{
    Advance, ApplyReply, Batch, Delta, Durability, EdgeState, RecordEdit, SourceState,
};
use exact_store_api::{self as store, Store};
use std::cell::Cell;

#[path = "client/install.rs"]
mod install;
#[path = "client/recovery.rs"]
mod recovery;
use recovery::Recovery;
pub use recovery::{Admission, Candidate};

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
}

impl Handle {
    pub fn note_id(self) -> String {
        format!("note-{:016x}", self.number)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    /// Saved by the strict admission commit and awaiting a server decision.
    Pending,
    Decided,
    Refused(wire::Refusal),
    Unknown,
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
    recovery: Option<Recovery>,
    #[cfg(test)]
    faults: Faults,
    #[cfg(test)]
    unreplayed: Vec<usize>,
}

impl<S: Store> Client<S> {
    /// The caller supplies a fresh installation id for a new store and a fresh grant for
    /// each open. Both stores are exclusively owned by the single caller of this client.
    pub fn open(
        store: S,
        new_installation: Installation,
        incarnation: u64,
        grant: u64,
    ) -> Result<Self, Error> {
        Self::open_inner(store, new_installation, incarnation, grant, None)
    }

    fn open_inner(
        store: S,
        new_installation: Installation,
        incarnation: u64,
        grant: u64,
        candidate: Option<Candidate>,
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
        let tail = log
            .last()
            .map_or((header.decided, header.chain), |s| (s.number, s.chain));
        let mut client = Self {
            engine,
            header,
            seq: resume.head,
            tail,
            pending: log.iter().map(Submission::edit).collect::<Result<_, _>>()?,
            grant,
            uncertain: Cell::new(false),
            recovery: candidate
                .map(|candidate| Recovery::inspect(candidate, header.installation, &log)),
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

    pub fn draft(&self, note: &str) -> Result<Option<Draft>, Error> {
        self.check_authority()?;
        self.observe(
            self.engine
                .lookup(drafts::COLLECTION, &notes::key(note))
                .map_err(Error::from),
        )?
        .map(Draft::decode)
        .transpose()
    }

    pub fn type_draft(&mut self, note: &str, text: &str) -> Result<(), Error> {
        self.check_writable()?;
        wire::validate_id(note)?;
        if text.len() > wire::APPEND_LIMIT {
            return Err(Error::InvalidWire);
        }
        let delta = Draft {
            note: note.to_owned(),
            text: text.to_owned(),
        }
        .put();
        if self.header.certified == self.header.decided {
            let result = self.engine.apply_local(&[delta]);
            return self.observe(result.map_err(Error::from));
        }
        // This strict barrier also covers the earlier relaxed header.
        self.apply(
            self.certified_header(),
            Durability::Strict,
            vec![],
            &[],
            &[delta],
        )
    }

    pub fn save(&mut self, note: &str) -> Result<Handle, Error> {
        self.save_inner(note, None)
    }

    pub fn save_with_write_id(&mut self, note: &str, id: WriteId) -> Result<Handle, Error> {
        self.save_inner(note, Some(id))
    }

    fn save_inner(&mut self, note: &str, id: Option<WriteId>) -> Result<Handle, Error> {
        self.check_writable()?;
        let draft = self.draft(note)?.ok_or(Error::MissingDraft)?;
        self.submit_inner(
            Op::Append {
                id: draft.note,
                text: draft.text,
            },
            id,
            &[drafts::remove(note)],
        )
    }

    fn certified_header(&self) -> Header {
        Header {
            certified: self.header.decided,
            ..self.header
        }
    }

    pub fn submit(&mut self, op: Op) -> Result<Handle, Error> {
        self.submit_inner(op, None, &[])
    }

    pub fn submit_with_write_id(&mut self, op: Op, id: WriteId) -> Result<Handle, Error> {
        self.submit_inner(op, Some(id), &[])
    }

    fn submit_inner(
        &mut self,
        op: Op,
        id: Option<WriteId>,
        local: &[Delta],
    ) -> Result<Handle, Error> {
        self.check_writable()?;
        if self.pending.len() == RUN_LIMIT {
            return Err(Error::IntentLimit);
        }
        let handle = Handle {
            installation: self.header.installation,
            number: self.tail.0.checked_add(1).ok_or(Error::Exhausted)?,
        };
        let edit = match op {
            Op::Add { title } => Edit::Add {
                id: handle.note_id(),
                title,
            },
            Op::Replace { id, title } => Edit::Replace { id, title },
            Op::Remove { id } => Edit::Remove { id },
            Op::Append { id, text } => Edit::Append { id, text },
        };
        let item = Submission::new(
            handle.number,
            id.unwrap_or_else(|| wire::write_id(handle.installation, handle.number)),
            self.tail.1,
            &edit,
        )?;
        let mut encoded = Vec::new();
        item.encode(&mut encoded)?;
        // Only expose the new handle and projection after the strict commit returns.
        let admission = self.admit(item.number, encoded, local);
        #[cfg(test)]
        if self.faults == Faults::SavedBeforeReturn && admission.is_err() {
            return Ok(handle);
        }
        admission?;
        self.pending.push(edit);
        self.tail = (item.number, item.chain);
        Ok(handle)
    }

    fn admit(&mut self, number: u64, encoded: Vec<u8>, local: &[Delta]) -> Result<(), Error> {
        let name = journal::intent_name(number);
        let records = [RecordEdit::Put {
            name: &name,
            value: &encoded,
        }];
        #[cfg(test)]
        if self.faults == Faults::SplitSave && !local.is_empty() {
            self.apply(
                self.certified_header(),
                Durability::Strict,
                vec![],
                &records,
                &[],
            )?;
            let result = self.engine.apply_local(local).map_err(Error::from);
            return self.observe(result);
        }
        self.apply(
            self.certified_header(),
            Durability::Strict,
            vec![],
            &records,
            local,
        )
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

    /// Reconstruct a handle by its number within the reopened installation.
    pub fn handle(&self, number: u64) -> Handle {
        Handle {
            installation: self.header.installation,
            number,
        }
    }

    pub fn poll(&self, handle: Handle) -> Result<Status, Error> {
        self.check_authority()?;
        if self.hides_candidate(handle) {
            return Ok(Status::Unknown);
        }
        if handle.installation != self.header.installation
            || handle.number == 0
            || handle.number > self.tail.0
        {
            return Ok(Status::Unknown);
        }
        if handle.number > self.header.decided {
            return Ok(Status::Pending);
        }
        let receipt = self.observe(
            self.engine
                .source_read_grant(SOURCE, self.grant)
                .record(&journal::refusal_name(handle.number))
                .map_err(Error::from),
        )?;
        let status = match receipt.as_deref() {
            None => Status::Decided,
            Some([reason]) => Status::Refused(wire::Refusal::from_byte(*reason)?),
            Some(_) => return Err(Error::DamagedJournal),
        };
        Ok(status)
    }

    /// Reports whether this installation still holds the handle's durable intent.
    #[doc(hidden)]
    pub fn has_intent(&self, handle: Handle) -> Result<bool, Error> {
        self.check_authority()?;
        if handle.installation != self.header.installation {
            return Ok(false);
        }
        self.observe(
            self.engine
                .source_read_grant(SOURCE, self.grant)
                .record(&journal::intent_name(handle.number))
                .map(|record| record.is_some())
                .map_err(Error::from),
        )
    }

    pub fn window(&mut self) -> Result<Vec<Note>, Error> {
        self.check_authority()?;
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
        let token = next.encode();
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
