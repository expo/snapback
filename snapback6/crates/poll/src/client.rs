use crate::{
    Draft, Edit, Installation, Note, Op, REQUEST_LIMIT, Refusal, Request, Response, Verdict, Write,
    WriteId,
    journal::{self, Pending},
    notes::{self, SOURCE},
};
use exact_collection::Engine;
use exact_collection_api::{
    Advance, Anchor, ApplyReply, Batch, Delta, Durability, EdgeState, RecordEdit, SourceState,
};
use exact_store_api::{self as store, Store};
use sha2::{Digest, Sha256};
use std::{cell::Cell, sync::Arc};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Handle {
    installation: Installation,
    pub write_id: WriteId,
}

impl Handle {
    pub fn note_id(self) -> String {
        let hash = Sha256::digest([self.installation, self.write_id].concat());
        let id = u128::from_be_bytes(*hash.first_chunk::<16>().expect("hash length"));
        format!("note-{id:032x}")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    /// The strict Save or submit committed and the verdict is still pending.
    Saved,
    Accepted,
    Refused(Refusal),
    Unknown,
}

#[derive(Debug)]
pub enum Error {
    Store(store::Refusal),
    Collection(exact_collection_api::Refusal),
    Descriptor(exact_collection_api::DescriptorError),
    LostAuthority,
    DamagedJournal,
    InvalidEdit,
    DuplicateWrite,
    RequestLimit,
    IncompleteWindow,
    Exhausted,
    MissingDraft,
    WrongFlight,
    WrongVerdict,
    StaleSnapshot,
    IncompleteEvidence,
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

/// Keep this local request context beside the response from transport.
#[derive(Clone)]
pub struct Flight {
    request: Request,
    session: Arc<()>,
}

impl Flight {
    pub fn request(&self) -> &Request {
        &self.request
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Default)]
pub(crate) enum Fault {
    #[default]
    None,
    InstallOlder,
    NeverSend,
}

pub struct Client<S> {
    engine: Engine<'static, S>,
    installation: Installation,
    stamp: u64,
    seq: u64,
    grant: u64,
    session: Arc<()>,
    pending: Vec<Pending>,
    uncertain: Cell<bool>,
    #[cfg(test)]
    fault: Fault,
}

impl<S: Store> Client<S> {
    /// Use a fresh installation id for a new store and exclusive ownership of the store.
    pub fn open(store: S, new_installation: Installation, grant: u64) -> Result<Self, Error> {
        let engine =
            Engine::new_with_local_collections(&notes::SCHEMA, store).map_err(Error::Descriptor)?;
        let resume = engine.resume(SOURCE)?;
        let fresh = resume.head == 0 && resume.tokens.is_empty();
        let (installation, stamp) = if fresh {
            (new_installation, 0)
        } else {
            let Some((installation, stamp)) = resume.tokens.split_first_chunk::<16>() else {
                return Err(Error::DamagedJournal);
            };
            let stamp = stamp.try_into().map_err(|_| Error::DamagedJournal)?;
            (*installation, u64::from_be_bytes(stamp))
        };
        let pending = if fresh {
            vec![]
        } else {
            journal::load(&engine.source_read_grant(SOURCE, grant), resume.head)?
        };
        let mut client = Self {
            engine,
            installation,
            stamp,
            seq: resume.head,
            grant,
            session: Arc::new(()),
            pending,
            uncertain: Cell::new(false),
            #[cfg(test)]
            fault: Fault::default(),
        };
        if fresh {
            let batch = Batch {
                source: SOURCE,
                seq: 1,
                state: SourceState::Advance(Advance {
                    expected: vec![],
                    next: client.token(0),
                }),
                durability: Durability::Strict,
                deltas: vec![notes::load_span()],
            };
            let reply = client.engine.source_grant_for(SOURCE, grant).apply(&batch);
            client.committed(1, reply)?;
        }
        Ok(client)
    }

    #[cfg(test)]
    pub(crate) fn open_with_fault(
        store: S,
        installation: Installation,
        grant: u64,
        fault: Fault,
    ) -> Result<Self, Error> {
        let mut client = Self::open(store, installation, grant)?;
        client.fault = fault;
        Ok(client)
    }

    pub fn draft(&self, note: &str) -> Result<Option<Draft>, Error> {
        self.check_authority()?;
        self.observe(
            self.engine
                .lookup(notes::DRAFTS, &notes::key(note))
                .map_err(Error::from),
        )?
        .map(notes::decode_draft)
        .transpose()
    }

    pub fn type_draft(&mut self, note: &str, text: &str) -> Result<(), Error> {
        self.check_authority()?;
        if !(1..=128).contains(&note.len()) || text.len() > journal::TEXT_LIMIT {
            return Err(Error::InvalidEdit);
        }
        let result = self.engine.apply_local(&[notes::draft_row(note, text)]);
        self.observe(result.map_err(Error::from))
    }

    pub fn save(&mut self, note: &str) -> Result<Handle, Error> {
        let draft = self.draft(note)?.ok_or(Error::MissingDraft)?;
        self.admit(
            Op::Append {
                id: draft.note,
                text: draft.text,
            },
            None,
            &[notes::remove_draft(note)],
        )
    }

    pub fn submit(&mut self, op: Op) -> Result<Handle, Error> {
        self.admit(op, None, &[])
    }

    pub fn submit_with_write_id(&mut self, op: Op, id: WriteId) -> Result<Handle, Error> {
        self.admit(op, Some(id), &[])
    }

    fn admit(&mut self, op: Op, id: Option<WriteId>, local: &[Delta]) -> Result<Handle, Error> {
        self.check_authority()?;
        if self.pending.len() >= REQUEST_LIMIT {
            return Err(Error::RequestLimit);
        }
        // Only the local journal key uses the engine order. Packet order comes from the list.
        let order = self.next_seq()?;
        let handle = self.handle(id.unwrap_or_else(|| self.generated_id(order)));
        if self.status(handle)? != Status::Unknown {
            return Err(Error::DuplicateWrite);
        }
        let edit = match op {
            Op::Add { title } => Edit::Add {
                id: handle.note_id(),
                title,
            },
            Op::Replace { id, title } => Edit::Replace { id, title },
            Op::Remove { id } => Edit::Remove { id },
            Op::Append { id, text } => Edit::Append { id, text },
        };
        let pending = Pending {
            order,
            write: Write {
                id: handle.write_id,
                edit,
            },
            offered: false,
        };
        let name = pending.name();
        let payload = pending.encode()?;
        let records = [RecordEdit::Put {
            name: &name,
            value: &payload,
        }];
        let batch = Batch {
            source: SOURCE,
            seq: order,
            state: SourceState::Keep,
            durability: Durability::Strict,
            deltas: vec![],
        };
        let mut grant = self.engine.source_grant_for(SOURCE, self.grant);
        let reply = if local.is_empty() {
            grant.apply_with_records(&batch, &records)
        } else {
            grant.apply_with_local(&batch, &records, local)
        };
        self.committed(order, reply)?;
        self.pending.push(pending);
        Ok(handle)
    }

    /// Once offered to the caller, a packet can reach the server even if its reply is lost.
    pub fn request(&mut self) -> Result<Option<Flight>, Error> {
        self.check_authority()?;
        #[cfg(test)]
        if matches!(self.fault, Fault::NeverSend) {
            return Ok(None);
        }
        let writes = self
            .pending
            .iter_mut()
            .map(|item| {
                item.offered = true;
                item.write.clone()
            })
            .collect();
        Ok(Some(Flight {
            request: Request {
                installation: self.installation,
                stamp: self.stamp,
                writes,
            },
            session: Arc::clone(&self.session),
        }))
    }

    /// Pass the flight that actually produced this response.
    pub fn install(&mut self, flight: &Flight, response: Response) -> Result<(), Error> {
        self.check_authority()?;
        if !Arc::ptr_eq(&self.session, &flight.session) {
            return Err(Error::WrongFlight);
        }
        let reject_old = true;
        #[cfg(test)]
        let reject_old = reject_old && !matches!(self.fault, Fault::InstallOlder);
        if reject_old && response.stamp < self.stamp {
            return Err(Error::StaleSnapshot);
        }

        let included = |id: &WriteId| flight.request.writes.iter().any(|item| &item.id == id);
        if !response.verdicts.keys().all(included) {
            return Err(Error::WrongVerdict);
        }
        // An older request can omit a write whose effect a newer request already produced.
        if self
            .pending
            .iter()
            .any(|item| item.offered && !included(&item.write.id))
        {
            return Err(Error::IncompleteEvidence);
        }

        let mut retirements = vec![];
        let mut durability = Durability::Relaxed;
        for item in &self.pending {
            if let Some(&verdict) = response.verdicts.get(&item.write.id) {
                let value = match verdict {
                    Verdict::Accepted => 0,
                    Verdict::Refused(reason) => {
                        durability = Durability::Strict;
                        reason as u8
                    }
                };
                retirements.push((item.name(), journal::receipt_name(item.write.id), [value]));
            }
        }
        if response.stamp == self.stamp && retirements.is_empty() {
            return Ok(());
        }
        let records: Vec<_> = retirements
            .iter()
            .flat_map(|(intent, name, value)| {
                [
                    RecordEdit::Delete { name: intent },
                    RecordEdit::Put { name, value },
                ]
            })
            .collect();
        let seq = self.next_seq()?;
        let state = if response.stamp == self.stamp {
            SourceState::Keep
        } else {
            SourceState::Advance(Advance {
                expected: self.token(self.stamp),
                next: self.token(response.stamp),
            })
        };
        let mut grant = self.engine.source_grant_for(SOURCE, self.grant);
        let ticket = grant.begin_page(notes::NOTES, notes::span());
        let ticket = self.observe(ticket.map_err(Error::from))?;
        let batch = Batch {
            source: SOURCE,
            seq,
            state,
            durability,
            deltas: vec![notes::replacement(ticket.clone(), response.rows)],
        };
        let mut grant = self.engine.source_grant_for(SOURCE, self.grant);
        let reply = grant.apply_with_records(&batch, &records);
        if !matches!(reply, ApplyReply::Accepted(_)) {
            // An uncertain commit can already have invalidated every ticket.
            let _ = grant.cancel_page(&ticket);
        }
        self.committed(seq, reply)?;
        self.stamp = response.stamp;
        self.pending
            .retain(|item| !response.verdicts.contains_key(&item.write.id));
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn pending_is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn handle(&self, write_id: WriteId) -> Handle {
        Handle {
            installation: self.installation,
            write_id,
        }
    }

    pub fn status(&self, handle: Handle) -> Result<Status, Error> {
        self.check_authority()?;
        if handle.installation != self.installation {
            return Ok(Status::Unknown);
        }
        if self
            .pending
            .iter()
            .any(|item| item.write.id == handle.write_id)
        {
            return Ok(Status::Saved);
        }
        let verdict = self.observe(journal::receipt(
            &self.engine.source_read_grant(SOURCE, self.grant),
            handle.write_id,
        ))?;
        Ok(match verdict {
            Some(Verdict::Accepted) => Status::Accepted,
            Some(Verdict::Refused(reason)) => Status::Refused(reason),
            None => Status::Unknown,
        })
    }

    pub fn window(&mut self) -> Result<Vec<Note>, Error> {
        self.check_authority()?;
        let mut demand = notes::demand();
        let mut confirmed = notes::Rows::new();
        loop {
            let receipt = self.engine.open_for(self.grant, demand.clone());
            let receipt = self.observe(receipt.map_err(Error::from))?;
            // The exclusive owner holds the same confirmed cut across the anchored windows.
            let page = self
                .engine
                .current(receipt.lease)
                .map_err(Error::from)
                .and_then(|view| {
                    let mut last = None;
                    for row in view.rows() {
                        let (id, content) = notes::decode_note(&row.row)?;
                        confirmed.insert(id, (Some(content), false));
                        last = Some(row.at.clone());
                    }
                    Ok(last)
                });
            let close = self.engine.close(receipt.lease).map_err(Error::from);
            self.observe(close)?;
            let last = self.observe(page)?;
            if receipt.high.state == EdgeState::End {
                break;
            }
            let next = last.map(Anchor::At).ok_or(Error::IncompleteWindow)?;
            if next == demand.anchor
                || !matches!(receipt.high.state, EdgeState::Loaded | EdgeState::Filling)
            {
                return Err(Error::IncompleteWindow);
            }
            demand.anchor = next;
        }
        Ok(notes::project(
            confirmed,
            self.pending.iter().map(|item| &item.write.edit),
        ))
    }

    fn generated_id(&self, order: u64) -> WriteId {
        let hash = Sha256::digest([self.installation.as_slice(), &order.to_be_bytes()].concat());
        *hash.first_chunk::<16>().expect("hash length")
    }

    fn token(&self, stamp: u64) -> Vec<u8> {
        [self.installation.as_slice(), &stamp.to_be_bytes()].concat()
    }

    fn next_seq(&self) -> Result<u64, Error> {
        self.seq.checked_add(1).ok_or(Error::Exhausted)
    }

    fn committed(&mut self, seq: u64, reply: ApplyReply) -> Result<(), Error> {
        self.observe(match reply {
            ApplyReply::Accepted(_) => Ok(()),
            ApplyReply::Refused(error) => Err(error.into()),
            ApplyReply::Repeated(_) => Err(Error::LostAuthority),
        })?;
        self.seq = seq;
        Ok(())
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
}
