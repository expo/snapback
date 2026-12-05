use std::collections::HashMap;
use std::fmt::Display;
use std::hash::Hash;

pub(crate) trait Model: Clone + Eq + Hash {
    type Event: Clone + Display;

    fn events(&self) -> Vec<Self::Event>;
    fn apply(&mut self, event: &Self::Event);
    fn violation(&self, previous: Option<(&Self, &Self::Event)>) -> Option<String>;
    fn summary(&self) -> String;
}

pub(crate) struct Search<E> {
    pub(crate) depth: usize,
    pub(crate) states: usize,
    pub(crate) failure: Option<Failure<E>>,
}

pub(crate) struct Bounded<E> {
    pub(crate) search: Search<E>,
    pub(crate) complete: bool,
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
    explore_where(initial, max_depth, |_| true)
}

pub(crate) fn explore_where<M: Model>(
    initial: M,
    max_depth: usize,
    enabled: impl Fn(&M::Event) -> bool,
) -> Search<M::Event> {
    bounded_where(initial, max_depth, usize::MAX, enabled).search
}

pub(crate) fn bounded<M: Model>(initial: M, depth: usize, states: usize) -> Bounded<M::Event> {
    bounded_where(initial, depth, states, |_| true)
}

pub(crate) fn check_clean<M: Model>(label: &str, initial: M, depth: usize) {
    let run = bounded(initial, depth, 200_000);
    let search = run.search;
    if let Some(failure) = search.failure {
        panic!(
            "Unseeded {label} failed at depth {}, {} states\n{failure}",
            search.depth, search.states
        );
    }
    assert!(
        run.complete,
        "{label} hit the state cap at depth {}",
        search.depth
    );
    println!(
        "Clean {label}: depth {}, {} states",
        search.depth, search.states
    );
}

pub(crate) fn check_seed<M: Model>(label: &str, initial: M, depth: usize, check: &str) {
    let search = bounded(initial, depth, 200_000).search;
    let failure = search.failure.expect("seed escaped its focused alphabet");
    println!(
        "Seed {label}: depth {}, {} states\n{failure}",
        search.depth, search.states
    );
    assert!(failure.reason.starts_with(check), "{failure}");
}

pub(crate) fn bounded_where<M: Model>(
    initial: M,
    max_depth: usize,
    max_states: usize,
    enabled: impl Fn(&M::Event) -> bool,
) -> Bounded<M::Event> {
    assert!(max_states > 0);
    let mut visited = HashMap::new();
    if let Some(reason) = initial.violation(None) {
        return Bounded {
            complete: true,
            search: Search {
                depth: 0,
                states: 1,
                failure: Some(Failure {
                    trace: vec![],
                    reason,
                    end: initial.summary(),
                }),
            },
        };
    }
    for depth in 0..=max_depth {
        let visit = dfs(
            &initial,
            depth,
            &mut visited,
            &mut vec![],
            &enabled,
            max_states,
        );
        if !matches!(visit, Visit::Finished) || depth == max_depth {
            return Bounded {
                complete: !matches!(visit, Visit::Capped),
                search: Search {
                    depth: if matches!(visit, Visit::Capped) {
                        depth - 1
                    } else {
                        depth
                    },
                    states: visited.len(),
                    failure: match visit {
                        Visit::Failed(failure) => Some(failure),
                        _ => None,
                    },
                },
            };
        }
    }
    unreachable!()
}

enum Visit<E> {
    Finished,
    Failed(Failure<E>),
    Capped,
}

fn dfs<M: Model>(
    state: &M,
    remaining: usize,
    visited: &mut HashMap<M, usize>,
    trace: &mut Vec<M::Event>,
    enabled: &impl Fn(&M::Event) -> bool,
    max_states: usize,
) -> Visit<M::Event> {
    if visited.get(state).is_some_and(|&prior| prior >= remaining) {
        return Visit::Finished;
    }
    if visited.len() == max_states && !visited.contains_key(state) {
        return Visit::Capped;
    }
    visited.insert(state.clone(), remaining);
    if remaining == 0 {
        return Visit::Finished;
    }
    for event in state.events().into_iter().filter(enabled) {
        let mut next = state.clone();
        next.apply(&event);
        if let Some(reason) = next.violation(Some((state, &event))) {
            trace.push(event);
            if visited.len() < max_states {
                visited.entry(next.clone()).or_insert(remaining - 1);
            }
            return Visit::Failed(Failure {
                trace: trace.clone(),
                reason,
                end: next.summary(),
            });
        }
        trace.push(event);
        let result = dfs(&next, remaining - 1, visited, trace, enabled, max_states);
        if !matches!(result, Visit::Finished) {
            return result;
        }
        trace.pop();
    }
    Visit::Finished
}
