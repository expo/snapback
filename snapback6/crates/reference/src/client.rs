use crate::{
    Check, ClientError, Edit, Handle, ServerError, StoreTrace, Turn, Verdict, WriteId,
    image::{Change, CommitResult, HostFault, Image, Images, Saved},
    observations::{compare, store_error},
    require,
    server::Server,
    wire::{Entry, Peer, Reply, Request},
};

#[derive(Clone, Debug)]
pub enum Action {
    Add(String),
    Edit(Edit),
    Type(String, String),
    Save(String),
}

#[derive(Clone)]
pub struct Model {
    pub(crate) peer: Peer,
    server: Server,
    images: Images,
    pub(crate) fenced: bool,
    pub(crate) certified: bool,
    grant: Option<u64>,
    blocked: bool,
    refused_rebase: bool,
}

impl Model {
    pub fn new(incarnation: u64, installation: [u8; 16]) -> Self {
        let peer = Peer(incarnation, installation);
        Self {
            peer,
            server: Server::new(peer),
            images: Images::new(),
            fenced: false,
            certified: false,
            grant: None,
            blocked: false,
            refused_rebase: false,
        }
    }

    pub(crate) fn image(&self) -> &Image {
        self.images.current()
    }

    pub fn reopen(&mut self, stamp: u64, power: bool, durable: bool, grant: u64) -> Check {
        self.images.reopen(stamp, power, durable)?;
        self.certified = self.grant.is_none() || durable;
        self.fenced = false;
        self.grant = Some(grant);
        Ok(())
    }

    pub fn observe_open_failure(
        &mut self,
        store: &StoreTrace,
        actual: ClientError,
        host_open: bool,
    ) -> Check {
        self.images.apply(None, store)?;
        let Some(fault) = store.fault else {
            return Err(format!("unexpected open failure: {actual:?}"));
        };
        let expected = if host_open {
            match fault {
                HostFault::Lost => ClientError::Store("HostFailure".into()),
                HostFault::Refused => ClientError::Store("Busy".into()),
                HostFault::Full => ClientError::Store("Full".into()),
            }
        } else {
            if let ClientError::OpenStore { remedy, .. } = &actual {
                let expected = match fault {
                    HostFault::Refused => "retry after the store is available",
                    HostFault::Full => "make room before retrying",
                    HostFault::Lost => {
                        "fence the old writer and recover the head and tokens before reusing a number"
                    }
                };
                return compare("open store failure", expected, remedy.as_str());
            }
            store_error(fault)
        };
        compare("open", expected, actual)
    }

    pub fn certify(&mut self, store: &StoreTrace, actual: Result<(), ClientError>) -> Check {
        let (image, expected) = if self.fenced || (self.certified && !self.needs_final_ack()) {
            (None, self.authority())
        } else {
            (
                Some(Change {
                    image: self.image().clone(),
                    strict: true,
                }),
                Ok(()),
            )
        };
        self.images.apply(image, store)?;
        let result = self.result_after_store(expected, store, false);
        if result.is_ok() {
            self.certified = true;
        }
        compare("certify", result, actual)
    }

    pub fn action(
        &mut self,
        id: Option<WriteId>,
        action: Action,
        store: &StoreTrace,
        actual: Result<Option<Handle>, ClientError>,
    ) -> Check {
        let (image, result) = match self.writable() {
            Err(error) => (None, Err(error)),
            Ok(()) => self.plan(id, &action),
        };
        let admit = image.is_some() && !matches!(action, Action::Type(..));
        self.images.apply(image, store)?;
        let result = self.result_after_store(result, store, admit);
        compare(&format!("{action:?}"), result, actual)
    }

    fn plan(
        &self,
        id: Option<WriteId>,
        action: &Action,
    ) -> (Option<Change>, Result<Option<Handle>, ClientError>) {
        let mut next = self.image().clone();
        if let Action::Type(note, text) = action {
            if !valid_id(note) || text.len() > 4096 {
                return (None, Err(ClientError::InvalidWire));
            }
            next.drafts.insert(note.clone(), text.clone());
            return (
                Some(Change {
                    image: next,
                    strict: true,
                }),
                Ok(None),
            );
        }
        let number = next.admissions.len() as u64 + 1;
        let id = id.unwrap_or_else(|| self.peer.write_id(number));
        if let Some(existing) = next.pending().iter().find(|saved| saved.entry.id == id) {
            return (None, Ok(Some(self.saved_handle(existing))));
        }
        if matches!(action, Action::Save(note) if !next.drafts.contains_key(note)) {
            return (None, Err(ClientError::MissingDraft));
        }
        if next.pending().len() == 64 {
            return (None, Err(ClientError::IntentLimit));
        }
        let edit = match action {
            Action::Add(title) => Edit::Add(
                format!("note-{:032x}", u128::from_be_bytes(id)),
                title.clone(),
            ),
            Action::Edit(edit) => edit.clone(),
            Action::Save(note) => Edit::Append(note.clone(), next.drafts.remove(note).unwrap()),
            Action::Type(..) => unreachable!(),
        };
        if !valid_id(edit.id())
            || matches!(&edit, Edit::Add(_, t) | Edit::Replace(_, t) | Edit::Append(_, t) if t.len() > 4096)
        {
            return (None, Err(ClientError::InvalidWire));
        }
        let entry = Entry::new(
            number,
            id,
            &edit,
            next.chain(number - 1, self.peer).unwrap(),
        );
        let saved = Saved {
            edit,
            entry,
            identity: self.grant.expect("admission requires a successful open"),
        };
        let handle = self.saved_handle(&saved);
        next.admissions.push(saved);
        (
            Some(Change {
                image: next,
                strict: true,
            }),
            Ok(Some(handle)),
        )
    }

    pub fn next_number(&self) -> u64 {
        self.image().admissions.len() as u64 + 1
    }

    pub fn default_id(&self, number: u64) -> WriteId {
        self.peer.write_id(number)
    }

    pub fn pending_count(&self) -> usize {
        self.image().pending().len()
    }

    pub fn live_cut(&self) -> u64 {
        self.image().cut
    }

    pub fn certified(&self) -> bool {
        self.certified
    }

    pub fn fenced(&self) -> bool {
        self.fenced
    }

    pub fn blocked(&self) -> bool {
        self.blocked
    }

    pub fn other(&mut self, edit: &Edit, apply: impl FnOnce() -> Result<(), ServerError>) -> Check {
        let expected = self.server.other(edit);
        compare("other writer", expected, apply())
    }

    pub fn register_installation(&mut self, id: [u8; 16]) {
        self.server.register(id);
    }

    pub fn sent_request(
        &mut self,
        actual: Result<&[u8], ClientError>,
        store: &StoreTrace,
        final_ack: bool,
    ) -> Check {
        self.images.apply(None, store)?;
        let expected = self.result_after_store(self.writable(), store, false);
        if let Err(expected) = expected {
            return compare("request", Err(expected), actual.map(|_| ()));
        }
        let bytes = actual.map_err(|error| format!("request refused: {error:?}"))?;
        let (peer, request) = Request::decode(bytes)?;
        let image = self.image();
        let pending = image.pending();
        require(
            peer == self.peer
                && request.base == image.cut
                && request.ack <= image.ack
                && (!final_ack || request.ack == image.ack),
            || {
                format!(
                    "request owes base {} and ack at {} {}, got base {} ack {}",
                    image.cut,
                    if final_ack { "exactly" } else { "most" },
                    image.ack,
                    request.base,
                    request.ack
                )
            },
        )?;
        require(
            request.entries.is_empty() == pending.is_empty()
                && request.entries.len() <= pending.len()
                && request
                    .entries
                    .iter()
                    .zip(pending)
                    .all(|(actual, saved)| *actual == saved.entry),
            || {
                format!(
                    "request run is not an owed prefix (sent numbers {:?}, owed numbers {:?})",
                    request
                        .entries
                        .iter()
                        .map(|entry| entry.number)
                        .collect::<Vec<_>>(),
                    pending
                        .iter()
                        .map(|saved| saved.entry.number)
                        .collect::<Vec<_>>()
                )
            },
        )
    }

    pub fn delivered_request(
        &mut self,
        packet: &[u8],
        turn: Turn,
        respond: impl FnOnce() -> Result<Vec<u8>, ServerError>,
    ) -> Check<Option<Vec<u8>>> {
        let expected = self.server.expected(packet, turn);
        self.blocked = matches!(expected, Err(ServerError::TooManyChanges));
        let actual = respond();
        self.server.judge(expected, actual)
    }

    pub fn delivered_response(
        &mut self,
        bytes: &[u8],
        observe: impl FnOnce() -> (StoreTrace, Result<(), ClientError>),
    ) -> Check {
        let (image, expected) = match self.writable().and_then(|()| self.install(bytes)) {
            Ok(image) => (image, Ok(())),
            Err(error) => (None, Err(error)),
        };
        let before = self.image();
        let refused_rebase = image.as_ref().is_some_and(|change| {
            let next = &change.image;
            before.pending().len() == 2
                && next.frontier == before.frontier + 1
                && next
                    .verdicts
                    .get(&next.frontier)
                    .is_some_and(|verdict| matches!(verdict, Verdict::Refused(_)))
                && before.confirmed != next.confirmed
        });
        let (store, actual) = observe();
        self.images.apply(image, &store)?;
        self.refused_rebase = refused_rebase
            && store
                .commits
                .iter()
                .any(|call| call.result == CommitResult::Returned);
        let result = self.result_after_store(expected, &store, false);
        compare("install", result, actual)
    }

    fn install(&self, bytes: &[u8]) -> Result<Option<Change>, ClientError> {
        use ClientError::*;
        let (peer, reply) = Reply::decode(bytes).map_err(|_| InvalidWire)?;
        if peer != self.peer {
            return Err(WrongPeer);
        }
        let current = self.image();
        if reply.cut < current.cut {
            return Ok(None);
        }
        if reply.tag == 2
            || reply.frontier < current.frontier
            || current.chain(reply.frontier, self.peer) != Some(reply.chain)
        {
            return Err(ChainMismatch);
        }
        if reply.tag == 1 {
            return Err(Gap);
        }
        if reply.base > current.cut {
            return Err(InvalidResponse);
        }
        if reply.cut == current.cut {
            return if reply.frontier == current.frontier {
                Ok(None)
            } else {
                Err(InvalidResponse)
            };
        }
        let mut next = current.clone();
        let strict = reply
            .outcomes
            .iter()
            .any(|(_, verdict)| matches!(verdict, Verdict::Refused(_)));
        for number in current.frontier + 1..=reply.frontier {
            let (_, verdict) = reply
                .outcomes
                .iter()
                .find(|(n, _)| *n == number)
                .ok_or(InvalidResponse)?;
            let id = next.admissions[(number - 1) as usize].edit.id();
            if *verdict == Verdict::Wrote
                && reply
                    .images
                    .binary_search_by(|(image, _)| image.as_str().cmp(id))
                    .is_err()
            {
                return Err(InvalidResponse);
            }
            next.verdicts.insert(number, *verdict);
        }
        for (id, row) in reply.images {
            if let Some(row) = row {
                next.confirmed.insert(id, row);
            } else {
                next.confirmed.remove(&id);
            }
        }
        next.cut = reply.cut;
        next.frontier = reply.frontier;
        Ok(Some(Change {
            image: next,
            strict,
        }))
    }

    pub(crate) fn authority(&self) -> Result<(), ClientError> {
        if self.fenced {
            Err(ClientError::LostAuthority)
        } else {
            Ok(())
        }
    }

    fn writable(&self) -> Result<(), ClientError> {
        self.authority()?;
        if self.certified {
            Ok(())
        } else {
            Err(ClientError::AwaitingCertification)
        }
    }

    pub(crate) fn result_after_store<T>(
        &mut self,
        result: Result<T, ClientError>,
        store: &StoreTrace,
        admission: bool,
    ) -> Result<T, ClientError> {
        if self.fenced && store.io != 0 {
            return Err(ClientError::Store(
                "store contacted after authority was lost".into(),
            ));
        }
        if let Some(fault) = store.fault {
            self.fenced |= fault == HostFault::Lost;
            if fault == HostFault::Lost && admission && !store.commits.is_empty() {
                return Err(ClientError::AdmissionUnknown);
            }
            return Err(store_error(fault));
        }
        result
    }

    pub fn needs_final_ack(&self) -> bool {
        self.image().ack < self.image().frontier
    }

    pub fn quiet(&self) -> Check {
        let image = self.image();
        require(
            image.confirmed == self.server.rows
                && self.server.is_at(image.cut)
                && image.pending().is_empty()
                && self.certified
                && !self.fenced,
            || {
                format!(
                    "drain left pending work or divergent rows at client cut {}",
                    image.cut
                )
            },
        )
    }

    pub fn refused_rebase(&self) -> bool {
        self.refused_rebase
    }

    pub fn settled(&self) -> bool {
        let image = self.image();
        image.pending().is_empty() && self.server.is_at(image.cut)
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128
}
