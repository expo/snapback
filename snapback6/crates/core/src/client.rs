use crate::{
    Draft, Op, drafts,
    journal::{self, Header},
    notes::{self, Note, SOURCE},
    wire::{
        self, Edit, Hash, Installation, Outcome, RUN_LIMIT, Reply, Request, Response, Submission,
        WriteId,
    },
};
use exact_collection::Engine;
use exact_collection_api::{Advance, ApplyReply, Batch, Delta, Durability, EdgeState, SourceState};
use exact_store_api::{self as store, Operation, Store};
use std::cell::Cell;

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
        let engine = Engine::new(&notes::SCHEMA, store).map_err(Error::Descriptor)?;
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
            journal::load(engine.store(), header)?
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
        };
        if fresh {
            client.apply(header, Durability::Strict, vec![notes::load_span()], vec![])?;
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
        self.check_authority()?;
        Edit::Append {
            id: note.to_owned(),
            text: String::new(),
        }
        .validate_id()?;
        if text.len() > wire::TEXT_LIMIT {
            return Err(Error::InvalidWire);
        }
        self.apply_draft(
            Draft {
                note: note.to_owned(),
                text: text.to_owned(),
            }
            .put(),
        )
    }

    pub fn save(&mut self, note: &str) -> Result<Handle, Error> {
        let draft = self.draft(note)?.ok_or(Error::MissingDraft)?;
        let handle = self.submit(Op::Append {
            id: draft.note,
            text: draft.text,
        })?;
        self.apply_draft(drafts::remove(note))?;
        Ok(handle)
    }

    fn apply_draft(&mut self, delta: Delta) -> Result<(), Error> {
        let seq = self
            .observe(self.engine.resume(drafts::SOURCE).map_err(Error::from))?
            .head
            .checked_add(1)
            .ok_or(Error::Exhausted)?;
        let reply = self.engine.source_grant(self.grant).apply(&Batch {
            source: drafts::SOURCE,
            seq,
            state: SourceState::Keep,
            durability: Durability::Strict,
            deltas: vec![delta],
        });
        self.applied(reply)
    }

    pub fn submit(&mut self, op: Op) -> Result<Handle, Error> {
        self.submit_inner(op, None)
    }

    pub fn submit_with_write_id(&mut self, op: Op, id: WriteId) -> Result<Handle, Error> {
        self.submit_inner(op, Some(id))
    }

    fn submit_inner(&mut self, op: Op, id: Option<WriteId>) -> Result<Handle, Error> {
        self.check_authority()?;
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
        let next = Header {
            certified: self.header.decided,
            ..self.header
        };
        // Only expose the new handle and projection after the strict commit returns.
        self.apply(
            next,
            Durability::Strict,
            vec![],
            vec![Operation::Put(journal::intent_name(item.number), encoded)],
        )?;
        self.pending.push(edit);
        self.tail = (item.number, item.chain);
        Ok(handle)
    }

    pub fn request(&self) -> Result<Vec<u8>, Error> {
        self.check_authority()?;
        Ok(Request {
            incarnation: self.header.incarnation,
            installation: self.header.installation,
            base: self.header.cut,
            ack: self.header.certified,
            run: self.load_intents()?,
        }
        .encode()?)
    }

    pub fn install(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.check_authority()?;
        let response = Response::decode(bytes)?;
        if response.incarnation != self.header.incarnation
            || response.installation != self.header.installation
        {
            return Err(Error::WrongPeer);
        }
        if response.cut < self.header.cut {
            return Ok(());
        }
        if response.reply == Reply::ChainMismatch {
            return Err(Error::ChainMismatch);
        }
        let log = self.load_intents()?;
        // The rows and retirements must agree with the local chain at the stated frontier.
        let Some(retiring) = response
            .decided_through
            .checked_sub(self.header.decided)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n <= log.len())
        else {
            return Err(Error::ChainMismatch);
        };
        let chain = if retiring == 0 {
            self.header.chain
        } else {
            log[retiring - 1].chain
        };
        if response.chain != chain {
            return Err(Error::ChainMismatch);
        }
        if response.reply == Reply::Gap {
            return Err(Error::Gap);
        }
        if response.base > self.header.cut {
            return Err(Error::InvalidResponse);
        }
        if response.cut == self.header.cut {
            return if retiring == 0 {
                Ok(())
            } else {
                Err(Error::InvalidResponse)
            };
        }

        let mut records = Vec::new();
        let mut strict = false;
        let mut outcomes = response.outcomes.into_iter().peekable();
        for item in &log[..retiring] {
            let edit = item.edit()?;
            while outcomes
                .peek()
                .is_some_and(|(number, _)| *number < item.number)
            {
                outcomes.next();
            }
            let Some((number, outcome)) = outcomes.next() else {
                return Err(Error::InvalidResponse);
            };
            if number != item.number {
                return Err(Error::InvalidResponse);
            }
            if outcome == (Outcome::Accepted { wrote: true })
                && response
                    .images
                    .binary_search_by(|image| image.id.as_str().cmp(edit.id()))
                    .is_err()
            {
                return Err(Error::InvalidResponse);
            }
            records.push(Operation::Delete(journal::intent_name(item.number)));
            if let Outcome::Refused(reason) = outcome {
                strict = true;
                records.push(Operation::Put(
                    journal::refusal_name(item.number),
                    vec![reason as u8],
                ));
            }
        }
        let next = Header {
            cut: response.cut,
            decided: response.decided_through,
            chain,
            certified: if strict {
                response.decided_through
            } else {
                self.header.certified
            },
            ..self.header
        };
        let durability = if strict {
            Durability::Strict
        } else {
            Durability::Relaxed
        };
        let deltas = response.images.into_iter().map(notes::delta).collect();
        // A refusal must survive loss of a relaxed suffix once the app can see it.
        self.apply(next, durability, deltas, records)?;
        self.pending.drain(..retiring);
        Ok(())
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
                .store()
                .get(&journal::refusal_key(handle.number))
                .map_err(Error::from),
        )?;
        let status = match receipt.as_deref() {
            None => Status::Decided,
            Some([reason]) => Status::Refused(wire::Refusal::from_byte(*reason)?),
            Some(_) => return Err(Error::DamagedJournal),
        };
        Ok(status)
    }

    pub fn window(&mut self) -> Result<Vec<Note>, Error> {
        self.check_authority()?;
        let receipt = self
            .engine
            .open_for(self.grant, notes::demand())
            .map_err(Error::from);
        let receipt = self.observe(receipt)?;
        let result = if receipt.high.state == EdgeState::End {
            self.engine
                .current(receipt.lease)
                .map_err(Error::from)
                .and_then(|view| notes::project(view.rows().map(|row| &row.row), &self.pending))
        } else {
            Err(Error::WindowLimit)
        };
        self.engine.close(receipt.lease)?;
        result
    }

    fn load_intents(&self) -> Result<Vec<Submission>, Error> {
        self.observe(journal::load(self.engine.store(), self.header))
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
        records: Vec<Operation>,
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
            .source_grant(self.grant)
            .apply_with_records(&batch, &records);
        self.applied(reply)?;
        self.seq = seq;
        self.header = next;
        Ok(())
    }
    fn applied(&self, reply: ApplyReply) -> Result<(), Error> {
        self.observe(match reply {
            ApplyReply::Accepted(_) => Ok(()),
            ApplyReply::Refused(error) => Err(error.into()),
            ApplyReply::Repeated(_) => Err(Error::LostAuthority),
        })
    }
}
