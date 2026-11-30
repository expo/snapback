#[cfg(test)]
use super::Faults;
use super::{Client, Durability, Error, Header, RecordEdit, Store, journal, notes};
use crate::wire::{Outcome, Reply, Response};

impl<S: Store> Client<S> {
    pub fn install(&mut self, bytes: &[u8]) -> Result<(), Error> {
        #[cfg(test)]
        if self.faults == Faults::NeverInstall {
            return Ok(());
        }
        self.check_writable()?;
        let response = Response::decode(bytes)?;
        let foreign = response.incarnation != self.header.incarnation
            || response.installation != self.header.installation;
        #[cfg(test)]
        let foreign = foreign && self.faults != Faults::InstallForeign;
        if foreign {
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
        let mismatch = response.chain != chain;
        #[cfg(test)]
        let mismatch =
            mismatch && !(retiring > 0 && self.faults == Faults::RetireWithoutCheckingChain);
        if mismatch {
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

        let mut retirements = Vec::new();
        let strict = response
            .outcomes
            .iter()
            .any(|(_, outcome)| matches!(outcome, Outcome::Refused(_)));
        let mut outcomes = response.outcomes.into_iter().peekable();
        for (item, handle) in log[..retiring].iter().zip(&self.handles) {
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
            let reason = if let Outcome::Refused(reason) = outcome {
                Some(reason)
            } else {
                None
            };
            let receipt = journal::encode_receipt(item.write_id, handle.identity, reason);
            retirements.push((
                journal::intent_name(item.number),
                journal::receipt_name(item.number),
                receipt,
            ));
        }
        let records: Vec<_> = retirements
            .iter()
            .flat_map(|(intent, receipt, value)| {
                [
                    RecordEdit::Delete { name: intent },
                    RecordEdit::Put {
                        name: receipt,
                        value,
                    },
                ]
            })
            .collect();
        #[cfg(test)]
        let chain = self.chain_to_store(chain, retiring);
        let decided = response.decided_through;
        #[cfg(test)]
        let decided = if self.faults == Faults::KeepFrontier {
            self.header.decided
        } else {
            decided
        };
        let next = Header {
            cut: response.cut,
            decided,
            chain,
            certified: if strict {
                response.decided_through
            } else {
                self.header.certified
            },
            ..self.header
        };
        #[cfg(test)]
        let strict = strict && self.faults != Faults::RelaxedRefusal;
        let durability = if strict {
            Durability::Strict
        } else {
            Durability::Relaxed
        };
        #[cfg(test)]
        let changed: Vec<_> = response
            .images
            .iter()
            .map(|image| image.id.clone())
            .collect();
        let deltas = response.images.into_iter().map(notes::delta).collect();
        // A refusal must survive loss of a relaxed suffix once the app can see it.
        #[cfg(test)]
        let previous = if strict && self.faults == Faults::StaleAfterRefusal {
            Some(self.window()?)
        } else {
            None
        };
        let applied = self.apply(next, durability, deltas, &records, &[]);
        #[cfg(test)]
        if self.faults == Faults::LiveAfterLostInstall && applied.is_err() && self.uncertain.get() {
            self.header.certified = next.decided;
            self.uncertain.set(false);
        }
        applied?;
        #[cfg(test)]
        {
            self.previous_window = previous;
        }
        self.handles.drain(..retiring);
        self.pending.drain(..retiring);
        #[cfg(test)]
        if self.faults == Faults::InstallReportsError {
            return Err(Error::InvalidResponse);
        }
        #[cfg(test)]
        if self.faults == Faults::SkipAppendReplay {
            self.unreplayed = self
                .pending
                .iter()
                .enumerate()
                .filter_map(|(index, edit)| match edit {
                    crate::wire::Edit::Append { id, .. } if changed.contains(id) => Some(index),
                    _ => None,
                })
                .collect();
        }
        Ok(())
    }
}
