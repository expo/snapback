use crate::{
    Chain, Check, Edit, Rows, Verdict, require,
    wire::{Entry, Peer},
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommitResult {
    Returned,
    Refused,
    NeverMade,
    Lost { barrier: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Commit {
    pub image: u64,
    pub strict: bool,
    pub result: CommitResult,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostFault {
    Refused,
    Full,
    Lost,
}

#[derive(Default, Debug)]
pub struct StoreTrace {
    pub commits: Vec<Commit>,
    pub io: usize,
    pub fault: Option<HostFault>,
    pub open_fault: Option<crate::OpenFault>,
}

#[derive(Clone)]
pub(crate) struct Saved {
    pub edit: Edit,
    pub entry: Entry,
}

#[derive(Clone, Default)]
pub(crate) struct Image {
    pub cut: u64,
    pub frontier: u64,
    pub ack: u64,
    pub confirmed: Rows,
    pub drafts: BTreeMap<String, String>,
    pub admissions: Vec<Saved>,
    pub refusals: BTreeMap<u64, u8>,
}

impl Image {
    pub fn pending(&self) -> &[Saved] {
        &self.admissions[self.frontier as usize..]
    }

    pub fn chain(&self, frontier: u64, peer: Peer) -> Option<Chain> {
        if frontier == 0 {
            Some(peer.origin())
        } else {
            self.admissions
                .get((frontier - 1) as usize)
                .map(|saved| saved.entry.chain)
        }
    }

    pub fn window(&self) -> Vec<crate::ViewRow> {
        let mut shown = self.confirmed.clone();
        let mut pending = BTreeSet::new();
        for saved in self.pending() {
            if saved.edit.apply(&mut shown, false) == Verdict::Wrote {
                pending.insert(saved.edit.id());
            }
        }
        shown
            .into_iter()
            .map(|(id, row)| crate::ViewRow {
                pending: pending.contains(id.as_str()),
                id,
                row,
            })
            .collect()
    }
}

pub(crate) struct Change {
    pub image: Image,
    pub strict: bool,
}

#[derive(Clone)]
pub(crate) struct Images {
    history: Vec<(u64, Image)>,
    current: usize,
    durable: usize,
}

impl Images {
    pub fn new() -> Self {
        Self {
            history: vec![(0, Image::default())],
            current: 0,
            durable: 0,
        }
    }

    pub fn current(&self) -> &Image {
        &self.history[self.current].1
    }

    pub fn apply(&mut self, next: Option<Change>, store: &StoreTrace) -> Check {
        let Some(Change { mut image, strict }) = next else {
            return require(store.commits.is_empty(), || {
                format!("unexpected commits: {:?}", store.commits)
            });
        };
        let call = match store.commits.as_slice() {
            [call] => call,
            [] if store.fault.is_some() => return Ok(()),
            calls => return Err(format!("expected one commit, got {calls:?}")),
        };
        require(call.strict == strict, || {
            format!("expected strict={strict}, got {call:?}")
        })?;
        if matches!(call.result, CommitResult::Refused | CommitResult::NeverMade) {
            return Ok(());
        }
        if strict {
            image.ack = image.frontier;
        }
        self.history.push((call.image, image));
        let at = self.history.len() - 1;
        if call.result == CommitResult::Returned {
            self.current = at;
        }
        if strict
            && matches!(
                call.result,
                CommitResult::Returned | CommitResult::Lost { barrier: true }
            )
        {
            self.durable = at;
        }
        Ok(())
    }

    pub fn reopen(&mut self, stamp: u64, power: bool, durable_open: bool) -> Check {
        let Some(index) = self.history.iter().position(|(id, _)| *id == stamp) else {
            return Err(format!("store recovered unknown boundary {stamp}"));
        };
        require(
            index >= self.durable && (power || index >= self.current),
            || {
                format!(
                    "store recovered boundary {stamp} before its durable or readable prefix (power={power}, current={}, durable={})",
                    self.current, self.durable
                )
            },
        )?;
        self.history.truncate(index + 1);
        self.current = index;
        if durable_open || power {
            self.durable = index;
        }
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn only_a_made_call_can_leave_a_recoverable_image() {
    for (result, recoverable) in [
        (CommitResult::NeverMade, false),
        (CommitResult::Refused, false),
        (CommitResult::Lost { barrier: false }, true),
        (CommitResult::Returned, true),
    ] {
        let mut images = Images::new();
        let store = StoreTrace {
            commits: vec![Commit {
                image: 1,
                strict: true,
                result,
            }],
            ..StoreTrace::default()
        };
        images
            .apply(
                Some(Change {
                    image: Image::default(),
                    strict: true,
                }),
                &store,
            )
            .unwrap();
        assert_eq!(images.reopen(1, true, false).is_ok(), recoverable);
    }
}
