#![forbid(unsafe_code)]

use snapback6_poll::{Content, Edit, REQUEST_LIMIT, Refusal, Response, WriteId};
pub use snapback6_poll::{Request, Verdict, Write};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy)]
struct Decision {
    digest: [u8; 32],
    verdict: Verdict,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestError {
    InvalidWriteList,
    Exhausted,
    InvalidEdit(Refusal),
}

#[cfg(test)]
#[derive(Clone, Copy, Default)]
enum Cut {
    #[default]
    Whole,
    RowsBeforeDecision,
    VerdictsBeforeDecision,
}

#[derive(Default)]
pub struct Server {
    rows: BTreeMap<String, Content>,
    decisions: BTreeMap<WriteId, Decision>,
    stamp: u64,
    #[cfg(test)]
    cut: Cut,
}

impl Server {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn with_cut(cut: Cut) -> Self {
        Self {
            cut,
            ..Self::default()
        }
    }

    pub fn rows(&self) -> &BTreeMap<String, Content> {
        &self.rows
    }

    pub fn decision_count(&self) -> usize {
        self.decisions.len()
    }

    pub fn other(&mut self, edit: Edit) -> Result<(), RequestError> {
        let next = self.stamp.checked_add(1).ok_or(RequestError::Exhausted)?;
        if self.apply(&edit).map_err(RequestError::InvalidEdit)? {
            self.stamp = next;
        }
        Ok(())
    }

    pub fn respond(&mut self, request: &Request) -> Result<Response, RequestError> {
        let ids: BTreeSet<_> = request.writes.iter().map(|write| write.id).collect();
        if request.writes.len() > REQUEST_LIMIT || request.writes.len() != ids.len() {
            return Err(RequestError::InvalidWriteList);
        }
        let writes: Vec<_> = request
            .writes
            .iter()
            .map(|write| (write, write.digest()))
            .collect();
        let new = ids
            .iter()
            .filter(|id| !self.decisions.contains_key(*id))
            .count();
        self.stamp
            .checked_add(new as u64)
            .ok_or(RequestError::Exhausted)?;

        #[cfg(test)]
        let early_rows = matches!(self.cut, Cut::RowsBeforeDecision).then(|| self.rows.clone());
        #[cfg(test)]
        let early_verdicts = matches!(self.cut, Cut::VerdictsBeforeDecision).then(|| {
            writes
                .iter()
                .filter_map(|(write, digest)| {
                    self.decisions
                        .get(&write.id)
                        .map(|decision| (write.id, decision.for_digest(digest)))
                })
                .collect()
        });

        // The mutable turn holds decision evidence and the image at the same cut.
        let verdicts = writes
            .into_iter()
            .map(|(write, digest)| {
                let verdict = self.decide(write, digest);
                (write.id, verdict)
            })
            .collect();
        let rows = self.rows.clone();
        #[cfg(test)]
        let rows = early_rows.unwrap_or(rows);
        #[cfg(test)]
        let verdicts = early_verdicts.unwrap_or(verdicts);
        Ok(Response {
            stamp: self.stamp,
            rows,
            verdicts,
        })
    }

    fn decide(&mut self, write: &Write, digest: [u8; 32]) -> Verdict {
        if let Some(decision) = self.decisions.get(&write.id) {
            return decision.for_digest(&digest);
        }
        let verdict = match self.apply(&write.edit) {
            Ok(_) => Verdict::Accepted,
            Err(reason) => Verdict::Refused(reason),
        };
        self.decisions
            .insert(write.id, Decision { digest, verdict });
        self.stamp += 1;
        verdict
    }

    fn apply(&mut self, edit: &Edit) -> Result<bool, Refusal> {
        edit.validate_id()
            .map_err(|_| Refusal::MalformedOperation)?;
        edit.validate_title()?;
        let mut row = self.rows.get(edit.id()).cloned();
        let changed = edit.apply(&mut row)?;
        if let Some(row) = row {
            self.rows.insert(edit.id().to_owned(), row);
        } else {
            self.rows.remove(edit.id());
        }
        Ok(changed)
    }
}

impl Decision {
    fn for_digest(&self, digest: &[u8; 32]) -> Verdict {
        if self.digest == *digest {
            self.verdict
        } else {
            Verdict::Refused(Refusal::WriteIdConflict)
        }
    }
}

#[cfg(test)]
mod tests;
