use crate::{
    Check, ClientError, Edit, Handle, ServerError, StoreTrace, Turn, WriteId,
    image::{Change, CommitResult, HostFault, Image, Images, Saved},
    observations::{compare, store_error},
    require,
    server::Server,
    wire::{Entry, Peer, Request},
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
    pub(crate) images: Images,
    pub(crate) fenced: bool,
    pub(crate) certified: bool,
    initialized: bool,
    blocked: bool,
    pub(crate) refused_rebase: bool,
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
            initialized: false,
            blocked: false,
            refused_rebase: false,
        }
    }

    pub(crate) fn image(&self) -> &Image {
        self.images.current()
    }

    pub fn reopen(
        &mut self,
        stamp: u64,
        power: bool,
        stable: bool,
        store: &StoreTrace,
        actual: Result<(), ClientError>,
        open_fault: Option<crate::OpenFault>,
    ) -> Check {
        let fresh = !self.initialized;
        let expected_count = if fresh { 2 } else { 0 };
        require(
            store.commits.iter().all(|commit| commit.strict)
                && if store.fault.is_some() {
                    store.commits.len() <= expected_count
                } else {
                    store.commits.len() == expected_count
                },
            || {
                format!(
                    "open owes {expected_count} strict commits on success, got {:?}",
                    store.commits
                )
            },
        )?;
        let expected = match (store.fault, open_fault) {
            (None, _) => Ok(()),
            (Some(fault), Some(crate::OpenFault::Directory)) => Err(ClientError::Store(fault)),
            (Some(fault), Some(crate::OpenFault::Descriptor(collection))) => {
                Err(ClientError::OpenStore {
                    collection,
                    remedy: fault,
                })
            }
            (Some(fault), _) => Err(store_error(fault)),
        };
        let success = expected.is_ok();
        compare("open", expected, actual)?;
        if success {
            self.images.reopen(stamp, power, stable)?;
            let image = self.image();
            self.certified = image.pending().is_empty()
                && image.refusals.is_empty()
                && image.ack == image.frontier;
            self.fenced = false;
            self.initialized = true;
        }
        Ok(())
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
        let explicit = id.is_some();
        let id = id.unwrap_or_else(|| self.peer.write_id(number));
        if matches!(action, Action::Save(note) if !next.drafts.contains_key(note)) {
            return (None, Err(ClientError::MissingDraft));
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
        if let Some(existing) = next
            .pending()
            .iter()
            .chain(
                next.refusals
                    .keys()
                    .map(|number| &next.admissions[(*number - 1) as usize]),
            )
            .find(|saved| saved.entry.id == id)
        {
            let answer = if explicit && existing.entry.digest == entry.digest {
                Ok(Some(self.saved_handle(existing)))
            } else {
                Err(ClientError::WriteIdConflict)
            };
            return (None, answer);
        }
        if next.pending().len() + next.refusals.len() == 64 {
            return (None, Err(ClientError::IntentLimit));
        }
        let saved = Saved { edit, entry };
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

    pub fn previous_chain(&self, number: u64) -> Option<crate::Chain> {
        self.image().chain(number.checked_sub(1)?, self.peer)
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
    ) -> Check<Option<Vec<u8>>> {
        self.images.apply(None, store)?;
        let expected = self.result_after_store(self.writable(), store, false);
        if let Err(expected) = expected {
            return compare("request", Err(expected), actual.map(|_| ())).map(|()| None);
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
        )?;
        Ok(Some(
            Request {
                base: image.cut,
                ack: request.ack,
                entries: pending
                    .iter()
                    .take(request.entries.len())
                    .map(|saved| saved.entry.clone())
                    .collect(),
            }
            .encode(self.peer),
        ))
    }

    pub fn cut_spacing(&mut self, spacing: u64) {
        self.server.cut_spacing(spacing);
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

    pub(crate) fn authority(&self) -> Result<(), ClientError> {
        if self.fenced {
            Err(ClientError::LostAuthority)
        } else {
            Ok(())
        }
    }

    pub(crate) fn writable(&self) -> Result<(), ClientError> {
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
            return Err(ClientError::Collection(
                "store contacted after authority was lost".into(),
            ));
        }
        if let Some(fault) = store.fault {
            self.fenced = true;
            if fault == HostFault::Lost
                && admission
                && store.commits.iter().any(|commit| {
                    matches!(
                        commit.result,
                        CommitResult::Lost { .. } | CommitResult::NeverMade
                    )
                })
            {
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
