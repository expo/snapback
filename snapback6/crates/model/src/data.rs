use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};

pub(crate) type Number = u32;
pub(crate) type WriteId = u32;
pub(crate) type VersionId = u32;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum Part {
    A,
    B,
}

impl Part {
    pub(crate) const BOTH: [Self; 2] = [Self::A, Self::B];

    pub(crate) const fn index(self) -> usize {
        self as usize
    }

    pub(crate) fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) struct Rows {
    pub(crate) counter: i32,
    pub(crate) messages: BTreeMap<WriteId, u8>,
    pub(crate) count: i32,
}

impl Rows {
    pub(crate) fn initial() -> [Self; 2] {
        [
            Self {
                counter: 10,
                ..Self::default()
            },
            Self {
                counter: 20,
                ..Self::default()
            },
        ]
    }

    pub(crate) fn row_count(&self) -> usize {
        self.messages.len() + 2
    }

    pub(crate) fn changed_keys(&self, next: &Self) -> usize {
        usize::from(self.counter != next.counter)
            + usize::from(self.count != next.count)
            + self
                .messages
                .iter()
                .filter(|(id, tag)| next.messages.get(id) != Some(tag))
                .count()
            + next
                .messages
                .keys()
                .filter(|id| !self.messages.contains_key(id))
                .count()
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Mutation {
    Increment(Part),
    Send(Part, u8),
    Edit(Part, WriteId, u8),
    EditFrom(Part, WriteId, WriteId),
    Upload(Part, u8),
    Pair,
    ConditionalPair,
    Delete(Part, WriteId),
    Dependent,
    Capped { part: Part, cap: i32 },
}

impl Mutation {
    pub(crate) fn target(self) -> Part {
        match self {
            Self::Increment(part)
            | Self::Send(part, _)
            | Self::Edit(part, _, _)
            | Self::EditFrom(part, _, _)
            | Self::Upload(part, _)
            | Self::Delete(part, _)
            | Self::Capped { part, .. } => part,
            Self::Dependent => Part::B,
            Self::Pair | Self::ConditionalPair => Part::A,
        }
    }

    pub(crate) fn writes(self) -> [bool; 2] {
        Part::BOTH
            .map(|part| matches!(self, Self::Pair | Self::ConditionalPair) || part == self.target())
    }

    pub(crate) fn keys(
        self,
        id: WriteId,
    ) -> ([Option<DependencyKey>; 2], [Option<DependencyKey>; 2]) {
        use DependencyKey::{Counter, Message};
        let target = self.target();
        match self {
            Self::Pair | Self::ConditionalPair => {
                let both = [Some(Counter(Part::A)), Some(Counter(Part::B))];
                (both, both)
            }
            Self::Dependent => (
                [Some(Counter(Part::B)), None],
                [Some(Counter(Part::A)), None],
            ),
            Self::Increment(_) | Self::Capped { .. } => {
                let key = [Some(Counter(target)), None];
                (key, key)
            }
            Self::Send(..) | Self::Upload(..) => {
                let key = [Some(Message(target, id)), None];
                (key, key)
            }
            Self::Delete(_, row) | Self::Edit(_, row, _) => {
                let key = [Some(Message(target, row)), None];
                (key, key)
            }
            Self::EditFrom(_, row, source) => (
                [Some(Message(target, row)), None],
                [
                    Some(Message(target, row)),
                    Some(Message(target.other(), source)),
                ],
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum DependencyKey {
    Counter(Part),
    Message(Part, WriteId),
}

pub(crate) const ASSET_PENDING: u8 = 0b1000_0000;
pub(crate) const ASSET_READY: u8 = 0b0100_0000;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Action {
    pub(crate) number: Number,
    pub(crate) id: WriteId,
    pub(crate) mutation: Mutation,
    pub(crate) pinned: Inputs,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Inputs {
    pub(crate) message_id: WriteId,
    pub(crate) body_tag: u8,
    pub(crate) generation: u32,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Read {
    Counter(Part, i32),
    Message(Part, WriteId, Option<u8>),
    Counters([i32; 2]),
    Messages(Part, [(WriteId, Option<u8>); 2]),
}

impl Read {
    pub(crate) fn matches(self, view: &[Rows; 2]) -> bool {
        match self {
            Self::Counter(part, value) => view[part.index()].counter == value,
            Self::Message(part, id, body) => view[part.index()].messages.get(&id).copied() == body,
            Self::Counters(counters) => {
                Part::BOTH.map(|part| view[part.index()].counter) == counters
            }
            Self::Messages(part, [(dest, old), (source, input)]) => {
                view[part.index()].messages.get(&dest).copied() == old
                    && view[part.other().index()].messages.get(&source).copied() == input
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Delta {
    Counter(i32),
    Message {
        id: WriteId,
        body: Option<u8>,
        count_delta: i32,
    },
}

impl Delta {
    pub(crate) fn apply(self, rows: &mut Rows) {
        match self {
            Self::Counter(value) => rows.counter = value,
            Self::Message {
                id,
                body,
                count_delta,
            } => {
                match body {
                    Some(tag) => {
                        rows.messages.insert(id, tag);
                    }
                    None => {
                        rows.messages.remove(&id);
                    }
                }
                rows.count += count_delta;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Evaluation {
    pub(crate) read: Read,
    pub(crate) delta: Option<Delta>,
    pub(crate) companion: Option<Delta>,
    pub(crate) refused: bool,
}

impl Evaluation {
    pub(crate) fn written(self, target: Part) -> [bool; 2] {
        Part::BOTH.map(|part| {
            if part == target {
                self.delta.is_some()
            } else {
                self.companion.is_some()
            }
        })
    }

    pub(crate) fn apply(self, rows: &mut [Rows; 2], target: Part, include: [bool; 2]) {
        for (part, delta) in [(target, self.delta), (target.other(), self.companion)] {
            if include[part.index()]
                && let Some(delta) = delta
            {
                delta.apply(&mut rows[part.index()]);
            }
        }
    }
}

pub(crate) fn evaluate(view: &[Rows; 2], action: Action) -> Evaluation {
    let part = action.mutation.target();
    let rows = &view[part.index()];
    match action.mutation {
        Mutation::Increment(_) | Mutation::Capped { .. } | Mutation::Dependent => {
            let input = if action.mutation == Mutation::Dependent {
                Part::A
            } else {
                part
            };
            let previous = view[input.index()].counter;
            let refused =
                matches!(action.mutation, Mutation::Capped { cap, .. } if previous >= cap);
            Evaluation {
                read: Read::Counter(input, previous),
                delta: (!refused).then_some(Delta::Counter(previous + 1)),
                companion: None,
                refused,
            }
        }
        Mutation::Pair | Mutation::ConditionalPair => Evaluation {
            read: Read::Counters([view[0].counter, view[1].counter]),
            delta: Some(Delta::Counter(view[0].counter + 1)),
            companion: (action.mutation == Mutation::Pair || view[0].counter >= 11)
                .then_some(Delta::Counter(view[1].counter + 1)),
            refused: false,
        },
        Mutation::EditFrom(_, id, source) => {
            let old = rows.messages.get(&id).copied();
            let input = view[part.other().index()].messages.get(&source).copied();
            let refused = old.is_none() || input.is_none();
            Evaluation {
                read: Read::Messages(part, [(id, old), (source, input)]),
                delta: (!refused).then_some(Delta::Message {
                    id,
                    body: input,
                    count_delta: 0,
                }),
                companion: None,
                refused,
            }
        }
        Mutation::Send(..) | Mutation::Edit(..) | Mutation::Delete(..) | Mutation::Upload(..) => {
            let (id, body) = match action.mutation {
                Mutation::Send(_, _) => (action.pinned.message_id, Some(action.pinned.body_tag)),
                Mutation::Upload(_, _) => (
                    action.pinned.message_id,
                    Some(action.pinned.body_tag | ASSET_PENDING),
                ),
                Mutation::Edit(_, id, body) => (id, Some(body)),
                Mutation::Delete(_, id) => (id, None),
                _ => unreachable!(),
            };
            let previous = rows.messages.get(&id).copied();
            let refused = matches!(action.mutation, Mutation::Edit(..)) && previous.is_none();
            Evaluation {
                read: Read::Message(part, id, previous),
                delta: (!refused).then_some(Delta::Message {
                    id,
                    body,
                    count_delta: i32::from(body.is_some()) - i32::from(previous.is_some()),
                }),
                companion: None,
                refused,
            }
        }
    }
}

pub(crate) fn digest(value: &impl Hash) -> u64 {
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    hash.finish()
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Outcome {
    Accepted,
    Refused,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Decision {
    pub(crate) action: Action,
    pub(crate) digest: u64,
    pub(crate) outcome: Outcome,
    pub(crate) sequence: u32,
    pub(crate) written: [bool; 2],
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Cut {
    pub(crate) incarnation: u32,
    pub(crate) generation: u32,
    pub(crate) head: u32,
    pub(crate) watermark: u32,
    pub(crate) decided: Number,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Image {
    pub(crate) cut: Cut,
    pub(crate) rows: Rows,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Scope {
    One(Part),
    Both,
}

impl Scope {
    pub(crate) const ALL: [Self; 3] = [Self::One(Part::A), Self::One(Part::B), Self::Both];

    pub(crate) fn parts(self) -> &'static [Part] {
        match self {
            Self::One(Part::A) => &[Part::A],
            Self::One(Part::B) => &[Part::B],
            Self::Both => &Part::BOTH,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Defect {
    None,
    Watermark,
    MissingDecided,
    RelaxedRefusal,
    ReuseVersion,
    LowerDecided,
    RestoreWithoutIncarnation,
    SkipRevalidation,
    RetireAny,
    TornDecided,
    DoubleIncrement,
    ReplyOnlyCompletion,
    LocalWithoutIntent,
    RowWithoutCount,
    ThirdStale,
    SecondStale,
    WrongAckRetry,
    FourthMessage,
    HideBehind,
    MinAck,
    OutrunJoin,
    ForgetRepair,
    ForgetExposure,
    ReportBeforeCertification,
    HideGenerationMismatch,
    FailGenerationMismatch,
    DropMismatchedIntent,
    IgnoreCompletionVersion,
    UseExpiredPin,
    ForgetRestoredOutcomes,
    IgnoreSettlementDigest,
    IgnoreDependencies,
    BlockEligible,
    LateMembership,
    LaterRun,
    RestoreReservation,
    ApplyWrongJoinBase,
    RetirePredictedOnly,
    ReleaseUncertifiedAbandon,
}

impl Defect {
    pub(crate) const ALL: [Self; 13] = [
        Self::Watermark,
        Self::MissingDecided,
        Self::RelaxedRefusal,
        Self::ReuseVersion,
        Self::LowerDecided,
        Self::RestoreWithoutIncarnation,
        Self::SkipRevalidation,
        Self::RetireAny,
        Self::TornDecided,
        Self::DoubleIncrement,
        Self::ReplyOnlyCompletion,
        Self::LocalWithoutIntent,
        Self::RowWithoutCount,
    ];
}
