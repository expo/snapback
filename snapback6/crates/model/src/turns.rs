use crate::client::Disk;
use crate::data::{Action, Defect, Inputs, Mutation, Part, WriteId};
use crate::oracle::History;
use crate::protocol::Form;
use crate::search::{Model, bounded};
use crate::server::{Answer, Server, Submission};
use std::collections::BTreeMap;
use std::fmt;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Clock {
    pub(crate) server: Server,
    pub(crate) history: History,
    waiting: Vec<Submission>,
    pub(crate) arrivals: BTreeMap<WriteId, usize>,
    pub(crate) decisions: BTreeMap<WriteId, usize>,
    pub(crate) turn: usize,
    defect: Defect,
}

impl Clock {
    pub(crate) fn new(server: Server, defect: Defect) -> Self {
        let history = History::new(&server);
        Self {
            server,
            history,
            waiting: vec![],
            arrivals: BTreeMap::new(),
            decisions: BTreeMap::new(),
            turn: 0,
            defect,
        }
    }

    pub(crate) fn arrive(&mut self, submission: Submission) {
        self.turn += 1;
        assert!(
            self.arrivals
                .insert(submission.action.id, self.turn)
                .is_none()
        );
        if !self.attempt(submission) {
            self.waiting.push(submission);
        }
        self.service_waiters();
    }

    pub(crate) fn finish_upload(&mut self, id: WriteId) {
        self.turn += 1;
        let head = self.server.head();
        self.server.finish_upload(id);
        if self.server.head() != head {
            self.history.record(&self.server, None);
        }
        self.service_waiters();
    }

    pub(crate) fn idle(&mut self) {
        self.turn += 1;
        self.service_waiters();
    }

    fn attempt(&mut self, submission: Submission) -> bool {
        let head = self.server.head();
        let reply = self.server.submit(submission, self.defect);
        if self.server.head() != head {
            let Answer::Outcome(decision) = reply.answer else {
                unreachable!()
            };
            self.history.record(&self.server, Some(decision));
            self.decisions.insert(decision.action.id, self.turn);
        }
        reply.answer != Answer::Gap
    }

    // A turn that unblocks queued work drains it in arrival order. Idle turns
    // with no readiness change may retry every waiter and still make no progress.
    fn service_waiters(&mut self) {
        loop {
            let waiting = std::mem::take(&mut self.waiting);
            let before = waiting.len();
            for submission in waiting {
                if !self.attempt(submission) {
                    self.waiting.push(submission);
                }
            }
            if before == self.waiting.len() {
                break;
            }
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Independence {
    clock: Clock,
    offered: [Submission; 2],
    saved: [Action; 2],
    reorder: bool,
    completed: bool,
}

#[derive(Clone, Copy)]
enum Event {
    Arrive(usize),
    Complete,
    Idle,
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Arrive(0) => write!(f, "Submission 1 arrives with its upload incomplete"),
            Self::Arrive(_) => write!(f, "Independent submission 2 arrives"),
            Self::Complete => write!(f, "The external upload completes"),
            Self::Idle => write!(f, "The server takes a turn without a new packet or upload"),
        }
    }
}

impl Independence {
    fn new(form: Form, defect: Defect, reorder: bool) -> Self {
        let server = Server::new().with_form(form);
        let mut client = Disk::new(&server);
        let saved = [
            Action {
                number: 1,
                id: 1,
                mutation: Mutation::Upload(Part::A, 1),
                pinned: Inputs {
                    message_id: 1,
                    body_tag: 1,
                    generation: 1,
                },
            },
            Action {
                number: 2,
                id: 2,
                mutation: Mutation::Increment(Part::B),
                pinned: Inputs {
                    message_id: 2,
                    body_tag: 1,
                    generation: 1,
                },
            },
        ];
        for action in saved {
            client.admit(action, Defect::None);
        }
        let offered = saved.map(|a| client.packet(a));
        Self {
            clock: Clock::new(server, defect),
            offered,
            saved,
            reorder,
            completed: false,
        }
    }
}

impl Model for Independence {
    type Event = Event;

    fn events(&self) -> Vec<Event> {
        let mut events = vec![Event::Idle];
        let arrived = self.clock.arrivals.contains_key(&1);
        if !arrived {
            events.push(Event::Arrive(0));
        }
        if (arrived || self.reorder) && !self.clock.arrivals.contains_key(&2) {
            events.push(Event::Arrive(1));
        }
        if !self.completed && self.clock.server.pending_uploads().any(|id| id == 1) {
            events.push(Event::Complete);
        }
        events
    }

    fn apply(&mut self, event: &Event) {
        match *event {
            Event::Arrive(index) => self.clock.arrive(self.offered[index]),
            Event::Complete => {
                self.completed = true;
                self.clock.finish_upload(1);
            }
            Event::Idle => self.clock.idle(),
        }
    }

    fn violation(&self, _: Option<(&Self, &Event)>) -> Option<String> {
        let independent = self.saved[1];
        assert!(!independent.mutation.conflicts_with(
            independent.id,
            self.saved[0].mutation,
            self.saved[0].id
        ));
        let form = self.clock.server.form().unwrap();
        (self.clock.arrivals.contains_key(&independent.id)
            && self
                .clock
                .history
                .decision_at(independent, self.clock.history.last(), form)
                .is_none())
        .then(|| "Independence: the eligible arrival ended without a decision".into())
    }

    fn summary(&self) -> String {
        format!(
            "Arrival turns {:?}. Decision turns {:?}. Queued write ids {:?}.",
            self.clock.arrivals,
            self.clock.decisions,
            self.clock
                .waiting
                .iter()
                .map(|s| s.action.id)
                .collect::<Vec<_>>()
        )
    }
}

fn exhibit(form: Form, defect: Defect, reorder: bool) {
    let mut case = Independence::new(form, defect, reorder);
    if !reorder {
        case.apply(&Event::Arrive(0));
    }
    case.apply(&Event::Arrive(1));
    let at_arrival = case.clock.turn;
    if case.violation(None).is_none() {
        assert_eq!(case.clock.decisions[&2], at_arrival);
        println!(
            "{form:?} achieves k=0 with upload still outstanding, {}",
            case.summary()
        );
        return;
    }
    let before = case.clone();
    case.apply(&Event::Idle);
    assert_eq!(case.clock.turn, at_arrival + 1);
    assert_eq!(case.clock.server, before.clock.server);
    assert_eq!(case.clock.waiting, before.clock.waiting);
    assert_eq!(case.clock.history, before.clock.history);
    assert_eq!(case.clock.decisions, before.clock.decisions);
    println!(
        "{form:?} unbounded: {case_summary} Repeating the idle turn preserves server, queue and decision history.",
        case_summary = case.summary()
    );
}

pub(crate) fn reading(form: Form) {
    for (label, defect, reorder, fails) in [
        ("upload arrives first", Defect::None, false, form == Form::O),
        (
            "either packet arrives first",
            Defect::None,
            true,
            matches!(form, Form::O | Form::OPlus),
        ),
        (
            "seed blocks eligible work behind upload",
            Defect::BlockEligible,
            false,
            true,
        ),
    ] {
        let result = bounded(Independence::new(form, defect, reorder), 8, 50_000);
        assert!(result.complete);
        let search = result.search;
        println!(
            "{form:?} independence {label}: depth {}, {} states",
            search.depth, search.states
        );
        assert_eq!(search.failure.is_some(), fails);
        if let Some(failure) = search.failure {
            println!("{failure}");
            if defect == Defect::None {
                exhibit(form, defect, reorder);
            }
        } else if !reorder {
            exhibit(form, defect, reorder);
        }
    }
}
