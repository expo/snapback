use crate::search::{Failure, Model};
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

const WORKERS: usize = 8;
const SHARDS: usize = 128;

struct Search<M: Model> {
    shards: [Mutex<HashMap<M, usize>>; SHARDS],
    picker: RandomState,
    count: AtomicUsize,
    stopped: AtomicBool,
    failure: Mutex<Option<Failure<M::Event>>>,
    deadline: Instant,
    capacity: usize,
}

impl<M: Model + Send + Sync> Search<M>
where
    M::Event: Send + Sync,
{
    fn new(deadline: Instant, capacity: usize) -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::default()),
            picker: RandomState::new(),
            count: AtomicUsize::new(0),
            stopped: AtomicBool::new(false),
            failure: Mutex::new(None),
            deadline,
            capacity,
        }
    }

    fn visit(&self, state: &M, remaining: usize) -> bool {
        let shard = self.picker.hash_one(state) as usize % SHARDS;
        let mut seen = self.shards[shard].lock().unwrap();
        if let Some(previous) = seen.get_mut(state) {
            if *previous >= remaining {
                return false;
            }
            *previous = remaining;
            return true;
        }
        if self
            .count
            .fetch_update(Relaxed, Relaxed, |count| {
                (count < self.capacity).then_some(count + 1)
            })
            .is_err()
        {
            self.stopped.store(true, Relaxed);
            return false;
        }
        seen.insert(state.clone(), remaining);
        true
    }

    fn must_stop(&self) -> bool {
        if !self.stopped.load(Relaxed) && Instant::now() >= self.deadline {
            self.stopped.store(true, Relaxed);
        }
        self.stopped.load(Relaxed)
    }

    fn edge(&self, from: &M, event: M::Event, remaining: usize, trace: &mut Vec<M::Event>) {
        if self.must_stop() {
            return;
        }
        let mut next = from.clone();
        next.apply(&event);
        trace.push(event);
        if let Some(reason) = next.violation(Some((from, trace.last().unwrap()))) {
            let mut failure = self.failure.lock().unwrap();
            if failure.is_none() {
                self.visit(&next, remaining);
                *failure = Some(Failure {
                    trace: trace.clone(),
                    reason,
                    end: next.summary(),
                });
            }
            self.stopped.store(true, Relaxed);
        } else if self.visit(&next, remaining) && remaining > 0 {
            for event in next.events() {
                self.edge(&next, event, remaining - 1, trace);
                if self.stopped.load(Relaxed) {
                    break;
                }
            }
        }
        trace.pop();
    }

    fn depth(&self, initial: &M, depth: usize, begins: &[M::Event]) {
        self.visit(initial, depth);
        if depth == 0 {
            return;
        }
        let index = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..WORKERS.min(begins.len()) {
                scope.spawn(|| {
                    let mut trace = Vec::with_capacity(depth);
                    while let Some(event) = begins.get(index.fetch_add(1, Relaxed)) {
                        if self.must_stop() {
                            break;
                        }
                        self.edge(initial, event.clone(), depth - 1, &mut trace);
                    }
                });
            }
        });
    }
}

pub(crate) fn run<M: Model + Send + Sync>(initial: M, max: usize, capacity: usize)
where
    M::Event: Send + Sync,
{
    let start = Instant::now();
    let search = Search::<M>::new(start + Duration::from_secs(20 * 60), capacity);
    if let Some(reason) = initial.violation(None) {
        panic!("Initial state: {reason}\n{}", initial.summary());
    }
    let begins = initial.events();
    for depth in 0..=max {
        search.depth(&initial, depth, &begins);
        let states = search.count.load(Relaxed);
        let elapsed = start.elapsed().as_secs_f64();
        if let Some(failure) = search.failure.lock().unwrap().take() {
            panic!(
                "Clean full alphabet failed at depth {depth}, {states} states visited ({elapsed:.2}s)\n{failure}"
            );
        }
        if search.stopped.load(Relaxed) {
            let reason = if states == capacity {
                "state cap"
            } else {
                "time cap"
            };
            println!("Incomplete depth {depth}, {states} states visited ({elapsed:.2}s, {reason})");
            return;
        }
        println!("Clean full alphabet: depth {depth}, {states} distinct states ({elapsed:.2}s)");
    }
}

#[cfg(test)]
mod tests {
    use super::Search;
    use crate::search::{self, Model};
    use crate::tiny;
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::{Duration, Instant};

    #[test]
    fn parallel_and_serial_search_reach_the_same_states() {
        let initial = tiny::Tiny::new(false);
        let search = Search::new(Instant::now() + Duration::from_secs(30), 1_000_000);
        let begins = initial.events();
        for depth in 0..=5 {
            let serial = search::explore(initial, depth);
            search.depth(&initial, depth, &begins);
            assert!(serial.failure.is_none());
            assert!(search.failure.lock().unwrap().is_none());
            assert_eq!(search.count.load(Relaxed), serial.states);
        }
    }
}
