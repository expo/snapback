use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::hash::Hash;

pub(crate) trait Model: Clone + Eq + Hash {
    type Event: Clone + Display;

    fn events(&self) -> Vec<Self::Event>;
    fn apply(&mut self, event: &Self::Event);
    fn violation(&self, previous: Option<&Self>) -> Option<String>;
    fn summary(&self) -> String;
}

pub(crate) struct Search<E> {
    pub(crate) depth: usize,
    pub(crate) states: usize,
    pub(crate) failure: Option<Failure<E>>,
}

pub(crate) struct Failure<E> {
    pub(crate) trace: Vec<E>,
    pub(crate) reason: String,
    pub(crate) end: String,
}

impl<E: Display> Display for Failure<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, event) in self.trace.iter().enumerate() {
            writeln!(f, "{}. {event}", index + 1)?;
        }
        writeln!(f, "{}", self.end)?;
        write!(f, "{}", self.reason)
    }
}

// Iterative deepening DFS proves minimal event count without keeping a frontier.
// A state reached with more steps left can cover every shorter revisit.
pub(crate) fn explore<M: Model>(initial: M, max_depth: usize) -> Search<M::Event> {
    let mut distinct = HashSet::new();
    if let Some(reason) = initial.violation(None) {
        return Search {
            depth: 0,
            states: 1,
            failure: Some(Failure {
                trace: vec![],
                reason,
                end: initial.summary(),
            }),
        };
    }
    for depth in 0..=max_depth {
        let mut visited = HashMap::new();
        let failure = dfs(&initial, depth, &mut visited, &mut vec![]);
        if failure.is_some() || depth == max_depth {
            distinct.extend(visited.into_keys());
            return Search {
                depth,
                states: distinct.len(),
                failure,
            };
        }
    }
    unreachable!()
}

fn dfs<M: Model>(
    state: &M,
    remaining: usize,
    visited: &mut HashMap<M, usize>,
    trace: &mut Vec<M::Event>,
) -> Option<Failure<M::Event>> {
    if visited.get(state).is_some_and(|&prior| prior >= remaining) {
        return None;
    }
    visited.insert(state.clone(), remaining);
    if remaining == 0 {
        return None;
    }
    for event in state.events() {
        let mut next = state.clone();
        next.apply(&event);
        trace.push(event);
        if let Some(reason) = next.violation(Some(state)) {
            visited.entry(next.clone()).or_insert(remaining - 1);
            return Some(Failure {
                trace: trace.clone(),
                reason,
                end: next.summary(),
            });
        }
        let result = dfs(&next, remaining - 1, visited, trace);
        if result.is_some() {
            return result;
        }
        trace.pop();
    }
    None
}
