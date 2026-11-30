#[cfg(test)]
use super::Faults;
use super::{
    BTreeMap, Content, Decision, Edit, Error, Hash, Outcome, Refusal, Reply, Request, Submission,
    WriteId,
};
use std::ops::Bound::{Excluded, Unbounded};

#[derive(Clone, Default)]
pub(super) struct Ledger {
    pub history: Vec<Decision>,
    pub outcomes: BTreeMap<u64, Outcome>,
    pub acknowledged: u64,
    repeated: BTreeMap<u64, String>,
}

impl Ledger {
    pub fn frontier(&self) -> u64 {
        self.history.len() as u64
    }

    pub fn chain_at(&self, number: u64, origin: Hash) -> Hash {
        if number == 0 {
            origin
        } else {
            self.history[(number - 1) as usize].chain
        }
    }

    pub fn collect(&mut self, ack: u64, #[cfg(test)] faults: Faults) {
        self.acknowledged = ack;
        #[cfg(test)]
        if faults == Faults::SkipOutcomeCollection {
            return;
        }
        self.outcomes.retain(|number, _| *number > ack);
    }

    pub fn validate_run(
        &self,
        run: &[Submission],
        origin: Hash,
        #[cfg(test)] faults: Faults,
    ) -> Result<Reply, Error> {
        let Some(first) = run.first() else {
            return Ok(Reply::Sync);
        };
        if first.number == 0 {
            return Err(Error::InvalidPacket);
        }
        if first.number - 1 > self.frontier() {
            #[cfg(test)]
            if faults == Faults::DecideGap {
                return Ok(Reply::Sync);
            }
            return Ok(Reply::Gap);
        }
        let mut previous = first.number - 1;
        let mut chain = self.chain_at(previous, origin);
        for item in run {
            if previous.checked_add(1) != Some(item.number) {
                return Ok(Reply::Gap);
            }
            let check_chain = true;
            #[cfg(test)]
            let check_chain = check_chain
                && !(faults == Faults::SkipRetainedChain && item.number <= self.acknowledged);
            let follows = item.follows(chain);
            #[cfg(test)]
            let follows = if matches!(faults, Faults::ChainOnly | Faults::SkipDigest) {
                item.chain == snapback6_core::wire::chain_next(chain, item.digest)
            } else {
                follows
            };
            if check_chain && !follows {
                return Ok(Reply::ChainMismatch);
            }
            if let Some(proof) = self.history.get(previous as usize)
                && ((proof.write_id, proof.digest) != (item.write_id, item.digest)
                    || (check_chain && proof.chain != item.chain))
            {
                return Ok(Reply::ChainMismatch);
            }
            previous = item.number;
            chain = if check_chain {
                item.chain
            } else {
                self.chain_at(item.number, origin)
            };
        }
        Ok(Reply::Sync)
    }

    pub fn repeated_images<'a>(
        &'a self,
        request: &'a Request,
        frontier: u64,
        ack: u64,
    ) -> impl Iterator<Item = &'a String> {
        self.repeated
            .range((Excluded(ack), Unbounded))
            .take_while(move |(number, _)| **number <= frontier)
            .map(|(_, id)| id)
            .chain(
                request
                    .run
                    .iter()
                    .filter(move |item| item.number <= ack.min(frontier))
                    .filter_map(|item| self.repeated.get(&item.number)),
            )
    }

    pub fn evidence(
        &self,
        request: &Request,
        frontier: u64,
        #[cfg(test)] prior: u64,
        #[cfg(test)] faults: Faults,
    ) -> Vec<(u64, Outcome)> {
        let replayed = request
            .run
            .iter()
            .take_while(|item| item.number <= self.acknowledged.min(frontier));
        #[cfg(test)]
        let replayed = replayed.filter(|_| faults != Faults::ForgetCollectedVerdict);
        let evidence = replayed
            .map(|item| {
                (
                    item.number,
                    self.history[(item.number - 1) as usize].verdict,
                )
            })
            .chain(
                self.outcomes
                    .range(..=frontier)
                    .map(|(&number, &verdict)| (number, verdict)),
            );
        #[cfg(test)]
        let evidence = evidence.map(|(number, verdict)| {
            if faults == Faults::InvertReplay
                && number <= prior
                && request.run.iter().any(|entry| entry.number == number)
            {
                let wrong = match verdict {
                    Outcome::Accepted { .. } => Outcome::Refused(Refusal::WriteIdConflict),
                    Outcome::Refused(_) => Outcome::Accepted { wrote: false },
                };
                (number, wrong)
            } else {
                (number, verdict)
            }
        });
        evidence.collect()
    }
}

#[derive(Clone)]
pub(super) struct Data {
    pub cut: u64,
    pub stride: u64,
    pub rows: BTreeMap<String, (u64, Option<Content>)>,
    pub writes: BTreeMap<WriteId, Decision>,
    pub evaluations: u64,
    #[cfg(test)]
    pub faults: Faults,
    #[cfg(test)]
    pub previous: BTreeMap<String, (u64, Option<Content>)>,
}

impl Default for Data {
    fn default() -> Self {
        Self {
            cut: 0,
            stride: 1,
            rows: BTreeMap::new(),
            writes: BTreeMap::new(),
            evaluations: 0,
            #[cfg(test)]
            faults: Faults::None,
            #[cfg(test)]
            previous: BTreeMap::new(),
        }
    }
}

impl Data {
    pub fn other(&mut self, edit: Edit) -> Result<(), Error> {
        edit.validate_id()?;
        edit.validate_title().map_err(Error::OtherWriterRefused)?;
        let cut = self.cut.checked_add(self.stride).ok_or(Error::Exhausted)?;
        self.execute(edit, cut).map_err(Error::OtherWriterRefused)?;
        self.cut = cut;
        Ok(())
    }

    pub fn decide(&mut self, item: &Submission, ledger: &mut Ledger) {
        self.cut += self.stride;
        let prior = self.writes.get(&item.write_id);
        #[cfg(test)]
        let prior = prior
            .filter(|old| self.faults != Faults::ExecuteSameWrite || old.digest != item.digest);
        let verdict = if let Some(prior) = prior {
            #[cfg(test)]
            let compatible = prior.digest == item.digest && self.faults != Faults::RefuseSameWrite;
            #[cfg(not(test))]
            let compatible = prior.digest == item.digest;
            if compatible {
                // Returning the recorded write bit can require a current image of a key
                // with no new change in this turn.
                if prior.verdict == (Outcome::Accepted { wrote: true })
                    && let Ok(edit) = item.edit()
                {
                    ledger.repeated.insert(item.number, edit.id().to_owned());
                }
                prior.verdict
            } else {
                #[cfg(test)]
                if self.faults == Faults::ConflictAccepted {
                    self.record(item, ledger, Outcome::Accepted { wrote: false });
                    return;
                }
                Outcome::Refused(Refusal::WriteIdConflict)
            }
        } else {
            let result = item.edit().map_err(|_| Refusal::MalformedOperation).and_then(|edit| {
                self.evaluations += 1;
                #[cfg(test)]
                if self.faults == Faults::ExclusiveTitleLimit
                    && matches!(&edit, Edit::Add { title, .. } | Edit::Replace { title, .. } if title.len() == 64)
                {
                    return Err(Refusal::TitleTooLong);
                }
                edit.validate_title()?;
                self.execute(edit, self.cut)
            });
            match result {
                Ok(wrote) => Outcome::Accepted { wrote },
                Err(reason) => Outcome::Refused(reason),
            }
        };
        self.record(item, ledger, verdict);
    }

    fn record(&mut self, item: &Submission, ledger: &mut Ledger, verdict: Outcome) {
        let decision = Decision {
            write_id: item.write_id,
            number: item.number,
            digest: item.digest,
            chain: item.chain,
            verdict,
        };
        self.writes
            .entry(item.write_id)
            .or_insert_with(|| decision.clone());
        ledger.history.push(decision);
        ledger.outcomes.insert(item.number, verdict);
    }

    fn execute(&mut self, edit: Edit, cut: u64) -> Result<bool, Refusal> {
        let key = edit.id();
        #[cfg(test)]
        let key = if self.faults == Faults::TruncateNoteId {
            &key[..key.char_indices().nth(1).map_or(key.len(), |(at, _)| at)]
        } else {
            key
        };
        let mut row = self.rows.get(key).and_then(|(_, row)| row.clone());
        let wrote = edit.apply(&mut row)?;
        if wrote {
            #[cfg(test)]
            if self.faults == Faults::HistoricalRow
                && let Some(previous) = self.rows.get(edit.id())
            {
                self.previous.insert(edit.id().to_owned(), previous.clone());
            }
            self.rows.insert(edit.id().to_owned(), (cut, row));
        }
        Ok(wrote)
    }

    pub fn changed(&self, base: u64) -> impl Iterator<Item = (&str, Option<&Content>)> + '_ {
        self.rows
            .iter()
            .filter(move |(_, (at, _))| *at > base)
            .map(|(id, (_, row))| (id.as_str(), row.as_ref()))
    }
}
