use crate::data::{Action, Decision, Mutation, Number, Outcome, Part, WriteId, digest};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Form {
    O,
    OPlus,
    O2,
    S,
    H,
}

impl Form {
    pub(crate) const ALL: [Self; 4] = [Self::O, Self::OPlus, Self::S, Self::H];

    pub(crate) fn shared(self) -> bool {
        self != Self::S
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Numbering {
    pub(crate) number: Number,
    pub(crate) chain: u64,
    pub(crate) dependency: Option<Number>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Saved {
    pub(crate) action: Action,
    pub(crate) numbering: Option<Numbering>,
    pub(crate) digest: u64,
}

fn root(incarnation: u32) -> u64 {
    const INSTALLATION: u32 = 1;
    digest(&(incarnation, INSTALLATION))
}

fn extend(chain: u64, submission: u64) -> u64 {
    digest(&(chain, submission))
}

pub(crate) fn submission_digest(action: Action, dependency: Option<Number>) -> u64 {
    digest(&(action.id, action.mutation, action.pinned, dependency))
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Membership {
    Set(BTreeMap<WriteId, u64>),
    Shared {
        chain: u64,
        exceptions: BTreeMap<Number, u64>,
    },
}

impl Membership {
    pub(crate) fn covers(&self, saved: Saved, through: Number, blind: bool) -> bool {
        match self {
            Self::Set(members) => members
                .get(&saved.action.id)
                .is_some_and(|&hash| blind || hash == saved.digest),
            Self::Shared { exceptions, .. } => {
                saved.action.number <= through
                    || exceptions
                        .get(&saved.action.number)
                        .is_some_and(|&hash| blind || hash == saved.digest)
            }
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct LocalLedger {
    pub(crate) form: Form,
    pub(crate) saved: BTreeMap<Number, Saved>,
}

impl LocalLedger {
    pub(crate) fn new(form: Form) -> Self {
        Self {
            form,
            saved: BTreeMap::new(),
        }
    }

    pub(crate) fn chain_at(&self, incarnation: u32, through: Number) -> Option<u64> {
        if through == 0 {
            return Some(root(incarnation));
        }
        self.saved.get(&through)?;
        Some(
            self.saved
                .range(..=through)
                .fold(root(incarnation), |chain, (_, saved)| {
                    extend(chain, saved.digest)
                }),
        )
    }

    pub(crate) fn admit(&mut self, incarnation: u32, action: Action) {
        let dependency = (self.form == Form::H)
            .then(|| {
                self.saved.values().rev().find(|previous| {
                    action.mutation.conflicts_with(
                        action.id,
                        previous.action.mutation,
                        previous.action.id,
                    )
                })
            })
            .flatten()
            .map(|previous| previous.action.number);
        let digest = submission_digest(action, dependency);
        let numbering = self.form.shared().then(|| Numbering {
            number: action.number,
            chain: extend(
                self.chain_at(incarnation, action.number - 1).unwrap(),
                digest,
            ),
            dependency,
        });
        self.saved.insert(
            action.number,
            Saved {
                action,
                digest,
                numbering,
            },
        );
    }

    pub(crate) fn accepts(
        &self,
        membership: &Membership,
        incarnation: u32,
        through: Number,
        blind: bool,
    ) -> bool {
        match membership {
            Membership::Set(_) => self.form == Form::S,
            Membership::Shared { chain, .. } => {
                self.form.shared() && (blind || self.chain_at(incarnation, through) == Some(*chain))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct Token {
    pub(crate) id: WriteId,
    pub(crate) digest: u64,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Receipt {
    digest: u64,
    number: Number,
    writes: [bool; 2],
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Ledger {
    pub(crate) form: Form,
    ids: BTreeMap<WriteId, Receipt>,
    numbers: BTreeMap<Number, WriteId>,
    owed: BTreeMap<WriteId, Decision>,
    through: Number,
}

impl Ledger {
    pub(crate) fn new(form: Form) -> Self {
        Self {
            form,
            ids: BTreeMap::new(),
            numbers: BTreeMap::new(),
            owed: BTreeMap::new(),
            through: 0,
        }
    }

    pub(crate) fn through(&self) -> Number {
        self.through
    }

    pub(crate) fn count(&self) -> usize {
        self.ids.len()
    }

    pub(crate) fn retain_count(&self) -> usize {
        self.owed.len()
    }

    pub(crate) fn refused(&self) -> Vec<Decision> {
        self.owed
            .values()
            .filter(|d| d.outcome == Outcome::Refused)
            .copied()
            .collect()
    }

    pub(crate) fn write_evidence(&self) -> Vec<(Number, [bool; 2])> {
        self.owed
            .values()
            .map(|d| (d.action.number, d.written))
            .collect()
    }

    pub(crate) fn retained(&self, id: WriteId) -> Option<Decision> {
        self.owed.get(&id).copied()
    }

    pub(crate) fn acknowledge(&mut self, prefix: Number, exact: &BTreeSet<Token>) {
        let through = prefix.min(self.through);
        self.owed.retain(|&id, d| {
            (self.form == Form::S || d.action.number > through)
                && !exact.contains(&Token {
                    id,
                    digest: d.digest,
                })
        });
    }

    pub(crate) fn matches(&self, id: WriteId, number: Number, digest: u64) -> Option<bool> {
        self.ids
            .get(&id)
            .map(|receipt| receipt.number == number && receipt.digest == digest)
    }

    pub(crate) fn can_decide(
        &self,
        incarnation: u32,
        numbering: Option<Numbering>,
        digest: u64,
        bypass_order: bool,
    ) -> Result<(), crate::server::Answer> {
        use crate::server::Answer;
        let Some(wire) = numbering else {
            return (self.form == Form::S).then_some(()).ok_or(Answer::Mismatch);
        };
        if self.form == Form::S
            || wire
                .dependency
                .is_some_and(|dep| dep == 0 || dep >= wire.number)
        {
            return Err(Answer::Mismatch);
        }
        if self.numbers.contains_key(&wire.number) {
            return Err(Answer::Mismatch);
        }
        if (self.form != Form::H && !bypass_order && wire.number != self.through + 1)
            || (self.form == Form::H
                && !bypass_order
                && wire
                    .dependency
                    .is_some_and(|dep| !self.numbers.contains_key(&dep)))
        {
            return Err(Answer::Gap);
        }
        if wire.number <= self.through + 1
            && wire.chain != extend(self.chain_at(incarnation, wire.number - 1), digest)
        {
            return Err(Answer::Mismatch);
        }
        Ok(())
    }

    pub(crate) fn decide(&mut self, decision: Decision) {
        let action = decision.action;
        self.ids.insert(
            action.id,
            Receipt {
                digest: decision.digest,
                number: action.number,
                writes: action.mutation.writes(),
            },
        );
        if self.form.shared() {
            self.numbers.insert(action.number, action.id);
            while self.numbers.contains_key(&(self.through + 1)) {
                self.through += 1;
            }
        }
        self.owed.insert(action.id, decision);
    }

    pub(crate) fn chain_at(&self, incarnation: u32, through: Number) -> u64 {
        self.numbers
            .range(..=through)
            .fold(root(incarnation), |chain, (_, id)| {
                extend(chain, self.ids[id].digest)
            })
    }

    pub(crate) fn image(&self, incarnation: u32, part: Part) -> Membership {
        // @ref LLP 3000.043#4-the-wire-a-response-says-what-it-includes — image membership is drawn from the same decision ledger as the cut.
        match self.form {
            Form::S => Membership::Set(
                self.ids
                    .iter()
                    .filter(|(_, receipt)| receipt.writes[part.index()])
                    .map(|(&id, receipt)| (id, receipt.digest))
                    .collect(),
            ),
            _ => Membership::Shared {
                chain: self.chain_at(incarnation, self.through),
                exceptions: self
                    .numbers
                    .range((self.through + 1)..)
                    .map(|(&n, id)| (n, self.ids[id].digest))
                    .collect(),
            },
        }
    }
}

impl Mutation {
    // The model records message keys separately. Sending different rows into the same
    // partition does not serialize them on the derived count.
    pub(crate) fn conflicts_with(self, id: WriteId, previous: Self, previous_id: WriteId) -> bool {
        let earlier = previous.keys(previous_id);
        let current = self.keys(id);
        earlier
            .0
            .iter()
            .flatten()
            .any(|key| current.0.contains(&Some(*key)) || current.1.contains(&Some(*key)))
    }
}
