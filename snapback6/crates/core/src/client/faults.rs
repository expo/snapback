use super::{Client, Edit, Error, Hash, Installation, Store, Submission};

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
    IgnorePollFence,
    InstallForeign,
    InstallReportsError,
    RecoverySaysSaved,
    RecoverByNumber,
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
}

impl<S: Store> Client<S> {
    #[allow(dead_code)]
    pub(crate) fn open_with_faults(
        store: S,
        installation: Installation,
        incarnation: u64,
        grant: u64,
        durable: bool,
        faults: Faults,
    ) -> Result<Self, Error> {
        let mut client = Self::open_inner(store, installation, incarnation, grant, durable)?;
        client.faults = faults;
        if faults == Faults::TellBeforeCertification {
            client.certified_open = true;
        }
        if faults == Faults::DropSecond && client.handles.len() == 2 {
            client.handles.pop();
            client.pending.pop();
        }
        Ok(client)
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
