use crate::data::{Action, Decision, Mutation, Number, Part, Rows, VersionId, WriteId};
use crate::protocol::Form;
use crate::server::Server;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub(crate) type ReadAt = usize;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct ServerEvent {
    pub(crate) incarnation: u32,
    pub(crate) head: u32,
    pub(crate) decided: u32,
    pub(crate) rows: [Rows; 2],
    pub(crate) decision: Option<Decision>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct History {
    events: Arc<Vec<ServerEvent>>,
    pub(crate) saved: BTreeMap<WriteId, Action>,
    pub(crate) admission_writes: BTreeMap<WriteId, [bool; 2]>,
    exposed: Arc<BTreeMap<Number, Decision>>,
    pub(crate) acknowledged: Number,
}

impl History {
    pub(crate) fn new(server: &Server) -> Self {
        let mut history = Self {
            events: Arc::default(),
            saved: BTreeMap::new(),
            admission_writes: BTreeMap::new(),
            exposed: Arc::default(),
            acknowledged: 0,
        };
        history.record(server, None);
        history
    }

    pub(crate) fn record(&mut self, server: &Server, decision: Option<Decision>) {
        self.record_event(ServerEvent {
            incarnation: server.incarnation,
            head: server.head(),
            decided: server.decided(),
            rows: server.truth().clone(),
            decision,
        });
    }

    pub(crate) fn record_event(&mut self, event: ServerEvent) {
        Arc::make_mut(&mut self.events).push(event);
    }

    pub(crate) fn decisions_through(&self, at: ReadAt) -> impl Iterator<Item = Decision> + '_ {
        self.events[..=at].iter().filter_map(|event| event.decision)
    }

    pub(crate) fn last(&self) -> ReadAt {
        self.events.len() - 1
    }

    pub(crate) fn at(&self, read: ReadAt) -> &ServerEvent {
        &self.events[read]
    }

    pub(crate) fn contains_rows(&self, rows: &[Rows; 2]) -> bool {
        self.events.iter().any(|event| &event.rows == rows)
    }

    pub(crate) fn decision(&self, action: Action) -> Option<Decision> {
        self.events
            .iter()
            .rev()
            .find_map(|event| event.decision.filter(|d| d.action == action))
    }

    pub(crate) fn decision_at(&self, action: Action, read: ReadAt, form: Form) -> Option<Decision> {
        self.decisions_through(read).find(|d| {
            let decided = d.action;
            (decided.number == action.number || form == Form::S)
                && decided.id == action.id
                && decided.mutation == action.mutation
                && decided.pinned == action.pinned
        })
    }

    pub(crate) fn admission_prediction(
        &self,
        action: Action,
        observation: &Observation,
        cursor: Option<Number>,
    ) -> [bool; 2] {
        if cursor.is_some() {
            return action.mutation.writes();
        }
        let rows = self.view_form(Form::O2, observation, None).0;
        predicted_writes(&rows, action)
    }

    pub(crate) fn execution_writes(&self, action: Action) -> Option<[bool; 2]> {
        self.events.windows(2).find_map(|pair| {
            let decision = pair[1].decision.filter(|d| d.action == action)?;
            Some(if decision.outcome == crate::data::Outcome::Refused {
                [false; 2]
            } else {
                predicted_writes(&pair[0].rows, action)
            })
        })
    }

    pub(crate) fn needed(&self, action: Action, form: Form) -> [bool; 2] {
        match form {
            Form::S => action.mutation.writes(),
            Form::O2 => {
                let predicted = self
                    .admission_writes
                    .get(&action.id)
                    .copied()
                    .unwrap_or_else(|| action.mutation.writes());
                let executed = self.execution_writes(action).unwrap_or([false; 2]);
                [predicted[0] || executed[0], predicted[1] || executed[1]]
            }
            _ => [true; 2],
        }
    }

    pub(crate) fn view_form(
        &self,
        form: Form,
        observation: &Observation,
        cursor: Option<Number>,
    ) -> ([Rows; 2], bool) {
        let mut rows = Part::BOTH
            .map(|part| self.at(observation.images[part.index()]).rows[part.index()].clone());
        let mut pending = false;
        for action in self.saved.values().copied() {
            let writes = action.mutation.writes();
            let uncovered = Part::BOTH.map(|part| {
                self.decision_at(action, observation.images[part.index()], form)
                    .is_none()
            });
            let needed = self.needed(action, form);
            let needs_overlay_record = Part::BOTH.into_iter().any(|part| {
                let index = part.index();
                needed[index] && uncovered[index]
            });
            pending |= needs_overlay_record;
            // A completed footprint cannot predict a new write after retirement.
            if form == Form::O2 && !needs_overlay_record && self.execution_writes(action).is_some()
            {
                continue;
            }
            if cursor.is_none_or(|checked| action.number <= checked)
                && !observation.refused.contains(&action.id)
            {
                let include = Part::BOTH.map(|p| writes[p.index()] && uncovered[p.index()]);
                if include.contains(&true) {
                    let mut replayed = rows.clone();
                    replay(&mut replayed, action);
                    for (index, row) in replayed.into_iter().enumerate() {
                        if include[index] {
                            rows[index] = row;
                        }
                    }
                }
            }
        }
        (rows, pending)
    }

    pub(crate) fn exposed_decisions(&self) -> &BTreeMap<Number, Decision> {
        &self.exposed
    }

    pub(crate) fn expose(&mut self, through: Number) {
        let seen = self
            .exposed
            .last_key_value()
            .map_or(0, |(&number, _)| number);
        if through <= seen {
            return;
        }
        let exposed = Arc::make_mut(&mut self.exposed);
        for decision in self.events.iter().rev().filter_map(|event| event.decision) {
            let number = decision.action.number;
            if number > seen && number <= through {
                exposed.entry(number).or_insert(decision);
            }
        }
    }

    // @ref LLP 3000.043#6-predictions — each action reads the assembled prefix of the replay.
    pub(crate) fn view(
        &self,
        observation: &Observation,
        cursor: Option<Number>,
    ) -> ([Rows; 2], bool) {
        let cuts = observation.images.map(|read| self.at(read));
        let mut rows = Part::BOTH.map(|part| cuts[part.index()].rows[part.index()].clone());
        let mut pending = false;
        for action in self.saved.values().copied() {
            pending |= cuts.iter().any(|cut| cut.decided < action.number);
            let target = match action.mutation {
                Mutation::Increment(part)
                | Mutation::Capped { part, .. }
                | Mutation::Send(part, _)
                | Mutation::Edit(part, _, _)
                | Mutation::EditFrom(part, _, _)
                | Mutation::Upload(part, _)
                | Mutation::Delete(part, _) => part,
                Mutation::Dependent => Part::B,
                Mutation::Pair | Mutation::ConditionalPair => Part::A,
            };
            if cursor.is_none_or(|checked| action.number <= checked)
                && action.number > cuts[target.index()].decided
                && !observation.refused.contains(&action.id)
            {
                replay(&mut rows, action);
            }
        }
        (rows, pending)
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Observation {
    pub(crate) images: [ReadAt; 2],
    pub(crate) versions: [VersionId; 2],
    pub(crate) refused: BTreeSet<WriteId>,
}

impl Default for Observation {
    fn default() -> Self {
        Self {
            images: [0; 2],
            versions: [1, 2],
            refused: BTreeSet::new(),
        }
    }
}

fn predicted_writes(rows: &[Rows; 2], action: Action) -> [bool; 2] {
    let mut replayed = rows.clone();
    if !replay_outcome(&mut replayed, action) {
        return [false; 2];
    }
    if action.mutation == Mutation::ConditionalPair {
        return [true, rows[Part::A.index()].counter >= 11];
    }
    action.mutation.writes()
}

pub(crate) fn replay(rows: &mut [Rows; 2], action: Action) {
    let _ = replay_outcome(rows, action);
}

// Keep the reference evaluator independent of data::evaluate and its cached deltas.
pub(crate) fn replay_outcome(rows: &mut [Rows; 2], action: Action) -> bool {
    match action.mutation {
        Mutation::Increment(part) => rows[part.index()].counter += 1,
        Mutation::Capped { part, cap } => {
            let counter = &mut rows[part.index()].counter;
            if *counter < cap {
                *counter += 1;
            } else {
                return false;
            }
        }
        Mutation::Dependent => rows[1].counter = rows[0].counter + 1,
        Mutation::Send(part, _) | Mutation::Upload(part, _) => {
            let rows = &mut rows[part.index()];
            let tag = if matches!(action.mutation, Mutation::Upload(..)) {
                action.pinned.body_tag | crate::data::ASSET_PENDING
            } else {
                action.pinned.body_tag
            };
            rows.messages.insert(action.pinned.message_id, tag);
            rows.count = i32::try_from(rows.messages.len()).unwrap();
        }
        Mutation::Edit(part, id, body) => {
            let Some(existing) = rows[part.index()].messages.get_mut(&id) else {
                return false;
            };
            *existing = body;
        }
        Mutation::EditFrom(part, id, source) => {
            let Some(input) = rows[part.other().index()].messages.get(&source).copied() else {
                return false;
            };
            let Some(existing) = rows[part.index()].messages.get_mut(&id) else {
                return false;
            };
            *existing = input;
        }
        Mutation::Pair | Mutation::ConditionalPair => {
            if action.mutation == Mutation::Pair || rows[0].counter >= 11 {
                rows[1].counter += 1;
            }
            rows[0].counter += 1;
        }
        Mutation::Delete(part, id) => {
            let rows = &mut rows[part.index()];
            rows.messages.remove(&id);
            rows.count = i32::try_from(rows.messages.len()).unwrap();
        }
    }
    true
}
