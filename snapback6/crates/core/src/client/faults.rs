use super::{Client, Edit, Error, Hash, Store, Submission};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[allow(dead_code)]
pub(crate) enum Faults {
    #[default]
    None,
    NeverSend,
    LaterOnly,
    RetireWithoutCheckingChain,
    StoreWrongChain,
    AckFromRelaxedHeader,
    SortByWriteId,
    SkipAppendReplay,
    SavedBeforeReturn,
    TellBeforeCertification,
    SplitSave,
    LiveAfterLostInstall,
    UnknownAsInvalidWire,
    AdmitBeforeCertification,
    ConstantDefaultId,
    ZeroDefaultId,
    PollBeforeCertification,

    InstallForeign,
    InstallReportsError,
    UnsafeOpen,
    PollByNumber,
    DoubleAdmission,
    OneEntry,
    ConservativeAck,
    NeverInstall,
    KeepFrontier,
    RefusedAsAccepted,
    RelaxedRefusal,
    DropSecond,
    StaleAfterRefusal,
    PersistRelaxedAck,
    OpenWrongCollection,
    RelaxedOpen,
    ExtraOpenCommit,
    ForeignDecided,
    ForeignNotSaved,
    TruncateMintedId,
    FullRejectsRetry,
    RejectEmptyDraft,
    SpaceForEmptyDraft,
    OversizeDraft,
    FullBeforeDraft,
    TruncateWrites,
    RotateWrites,
    InstallFutureBase,
    MissingOutcomeAccepted,
    MissingWriteImage,
    WindowLimitAsStoreError,
    Accept65Entries,
    Accept129Images,
    Accept193Outcomes,
    UnorderedImages,
    RetryByIdOnly,
    UnknownWithoutCommit,
    DismissByNumber,
}

thread_local! {
    static SELECTED: std::cell::Cell<Faults> = const { std::cell::Cell::new(Faults::None) };
}

pub(crate) fn selected() -> Faults {
    SELECTED.get()
}

#[allow(dead_code)] // Used by the walk, which compiles these sources.
pub(crate) fn with_fault<T>(fault: Faults, act: impl FnOnce() -> T) -> T {
    struct Restore(Faults);
    impl Drop for Restore {
        fn drop(&mut self) {
            SELECTED.set(self.0);
        }
    }
    let _restore = Restore(SELECTED.replace(fault));
    act()
}

impl Faults {
    pub(super) fn open_error(self, error: Error) -> Error {
        match error {
            Error::Descriptor(exact_collection_api::DescriptorError::OpenStore(_, remedy))
                if self == Self::OpenWrongCollection =>
            {
                Error::Descriptor(exact_collection_api::DescriptorError::OpenStore(
                    9999, remedy,
                ))
            }
            error => error,
        }
    }
}

impl<S: Store> Client<S> {
    pub(super) fn during_open(&mut self, fresh: bool) -> Result<(), Error> {
        if self.faults == Faults::UnsafeOpen {
            self.certified_open = true;
        }
        if self.faults == Faults::DropSecond && self.pending_items.len() == 2 {
            let item = self.pending_items.pop().unwrap();
            let name = super::journal::intent_name(item.number);
            self.apply(
                self.header,
                super::Durability::Strict,
                vec![],
                &[super::RecordEdit::Delete { name: &name }],
                &[],
            )?;
            self.pending.pop();
        }
        if fresh && self.faults == Faults::ExtraOpenCommit {
            self.apply(self.header, super::Durability::Strict, vec![], &[], &[])?;
        }
        Ok(())
    }

    pub(super) fn request_parts(
        &self,
        ack: u64,
        mut run: Vec<Submission>,
    ) -> Result<(u64, Vec<Submission>), Error> {
        let ack = match self.faults {
            Faults::NeverSend => return Err(Error::LostAuthority),
            Faults::LaterOnly if run.len() >= 2 => {
                run.remove(0);
                ack
            }
            Faults::AckFromRelaxedHeader => self.header.decided,
            Faults::OneEntry => {
                run.truncate(1);
                ack
            }
            Faults::ConservativeAck if !run.is_empty() => 0,
            _ => ack,
        };
        Ok((ack, run))
    }

    pub(super) fn chain_to_store(&self, mut chain: Hash, retiring: usize) -> Hash {
        if retiring > 0 && self.faults == Faults::StoreWrongChain {
            chain[0] ^= 1;
        }
        chain
    }

    pub(super) fn faulty_projection(&self) -> Result<Option<Vec<Edit>>, Error> {
        if self.faults == Faults::SortByWriteId {
            let mut sorted = self.load_intents()?;
            sorted.sort_by_key(|item| item.write_id);
            return Ok(Some(
                sorted
                    .iter()
                    .map(Submission::edit)
                    .collect::<Result<_, _>>()?,
            ));
        }
        if self.faults == Faults::SkipAppendReplay {
            return Ok(Some(
                self.pending
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| !self.unreplayed.contains(index))
                    .map(|(_, edit)| edit.clone())
                    .collect(),
            ));
        }
        Ok(None)
    }
}
