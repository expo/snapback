use crate::{
    Op,
    journal::{self, Header},
    notes::{self, Note, Record, SOURCE},
    wire::{
        self, Edit, Hash, Installation, Outcome, RUN_LIMIT, Reply, Request, Response, Submission,
    },
};
use exact_collection::Engine;
use exact_collection_api::{Advance, ApplyReply, Batch, Delta, Durability, EdgeState, SourceState};
use exact_store_api::{self as store, Operation, Store};
use std::collections::BTreeMap;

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
    grant: u64,
    uncertain: bool,
}

impl<S: Store + Clone> Client<S> {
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
            grant,
            uncertain: false,
        };
        if fresh {
            client.apply(header, Durability::Strict, vec![notes::load_span()], vec![])?;
        }
        Ok(client)
    }

    pub fn submit(&mut self, op: Op) -> Result<Handle, Error> {
        self.check_authority()?;
        if self.tail.0 - self.header.decided == RUN_LIMIT as u64 {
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
        };
        let item = Submission::new(
            handle.number,
            wire::write_id(handle.installation, handle.number),
            self.tail.1,
            &edit,
        )?;
        let mut encoded = Vec::new();
        item.encode(&mut encoded)?;
        let mut row = self.record(edit.id())?;
        row.predict(&edit);
        let next = Header {
            certified: self.header.decided,
            ..self.header
        };
        // @ref LLP 3000.043#5-a-user-action — the handle becomes saved after the strict commit.
        self.apply(
            next,
            Durability::Strict,
            vec![row.delta(edit.id().to_owned())],
            vec![Operation::Put(journal::intent_key(item.number), encoded)],
        )?;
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
            run: journal::load(self.engine.store(), self.header)?,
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
        let log = journal::load(self.engine.store(), self.header)?;
        // @ref LLP 3000.043#4-the-wire-a-response-says-what-it-includes — no image or retirement crosses an unmatched frontier.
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

        let mut rows: BTreeMap<_, _> = response
            .images
            .into_iter()
            .map(|image| (image.id, Record::confirmed(image.title)))
            .collect();
        let mut records = Vec::new();
        let mut strict = false;
        let mut outcomes = response.outcomes.into_iter().peekable();
        for item in &log[..retiring] {
            let edit = item.edit()?;
            let id = edit.id();
            while outcomes
                .peek()
                .is_some_and(|(number, _)| *number < item.number)
            {
                outcomes.next();
            }
            let Some((number, outcome)) = outcomes.next() else {
                return Err(Error::InvalidResponse);
            };
            if number != item.number || outcome == Outcome::Decided {
                return Err(Error::InvalidResponse);
            }
            // A successful write's current image is always in the change set,
            // even if a later write at the same cut undid it.
            if let std::collections::btree_map::Entry::Vacant(entry) = rows.entry(id.to_owned()) {
                if outcome == (Outcome::Accepted { wrote: true }) {
                    return Err(Error::InvalidResponse);
                }
                entry.insert(Record::confirmed(self.record(id)?.confirmed));
            }
            records.push(Operation::Delete(journal::intent_key(item.number)));
            if let Outcome::Refused(reason) = outcome {
                strict = true;
                records.push(Operation::Put(
                    journal::refusal_key(item.number),
                    vec![reason as u8],
                ));
            }
        }
        for item in &log[retiring..] {
            let edit = item.edit()?;
            if let Some(row) = rows.get_mut(edit.id()) {
                row.predict(&edit);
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
        let deltas = rows.into_iter().map(|(id, row)| row.delta(id)).collect();
        // @ref LLP 3000.043#7-installing-what-the-server-sends — publish refusals only after their strict install returns.
        self.apply(next, durability, deltas, records)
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
        let status = match self
            .engine
            .store()
            .get(&journal::refusal_key(handle.number))?
            .as_deref()
        {
            None => Status::Decided,
            Some([reason]) => Status::Refused(wire::Refusal::from_byte(*reason)?),
            Some(_) => return Err(Error::DamagedJournal),
        };
        Ok(status)
    }

    pub fn window(&mut self) -> Result<Vec<Note>, Error> {
        self.check_authority()?;
        let receipt = self.engine.open_for(self.grant, notes::demand())?;
        let result = if receipt.high.state == EdgeState::End {
            self.engine
                .current(receipt.lease)?
                .rows()
                .map(|row| notes::present(&row.row))
                .filter_map(Result::transpose)
                .collect()
        } else {
            Err(Error::WindowLimit)
        };
        self.engine.close(receipt.lease)?;
        result
    }

    fn record(&self, id: &str) -> Result<Record, Error> {
        self.engine
            .lookup(notes::collection(), &notes::key(id))?
            .as_ref()
            .map(Record::decode)
            .transpose()
            .map(Option::unwrap_or_default)
    }

    fn check_authority(&self) -> Result<(), Error> {
        if self.uncertain {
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
            durability: durability.clone(),
            deltas,
        };
        match self.engine.source_grant(self.grant).apply(&batch) {
            ApplyReply::Accepted(_) => {}
            ApplyReply::Refused(error) => return Err(error.into()),
            ApplyReply::Repeated(_) => return Err(Error::LostAuthority),
        }
        if !records.is_empty() {
            let staged = store::Batch::new(records)?;
            let mut store = self.engine.store().clone();
            let class = match durability {
                Durability::Strict => store::Durability::Strict,
                Durability::Relaxed => store::Durability::Relaxed,
            };
            if let Err(error) = store.commit(&staged, class) {
                self.uncertain = true;
                return Err(error.into());
            }
        }
        self.seq = seq;
        self.header = next;
        Ok(())
    }
}
