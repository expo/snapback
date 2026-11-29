use crate::search::Model;
use std::fmt::{self, Display};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Image {
    counter: i32,
    watermark: u8,
    decided: u8,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Tiny {
    use_watermark: bool,
    disk: Image,
    intent: bool,
    server_decided: bool,
    reply: Option<u8>,
    reply_delivered: Option<u8>,
    response: Option<Image>,
    open: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum Event {
    Increment,
    Send,
    Request { watermark: u8 },
    Install,
    Reply,
    Kill,
    Open,
}

impl Tiny {
    pub(crate) fn new(use_watermark: bool) -> Self {
        Self {
            use_watermark,
            disk: Image {
                counter: 10,
                watermark: 0,
                decided: 0,
            },
            intent: false,
            server_decided: false,
            reply: None,
            reply_delivered: None,
            response: None,
            open: true,
        }
    }

    fn view(self) -> i32 {
        self.disk.counter + i32::from(self.intent)
    }
}

impl Model for Tiny {
    type Event = Event;

    fn events(&self) -> Vec<Event> {
        if !self.open {
            return vec![Event::Open];
        }
        let mut events = vec![];
        if !self.intent && !self.server_decided {
            events.push(Event::Increment);
        }
        if self.intent && self.reply.is_none() && self.reply_delivered.is_none() {
            events.push(Event::Send);
        }
        if self.response.is_none() {
            events.push(Event::Request { watermark: 0 });
            if self.server_decided {
                events.push(Event::Request { watermark: 1 });
            }
        }
        if self.response.is_some() {
            events.push(Event::Install);
        }
        if self.reply.is_some() {
            events.push(Event::Reply);
        }
        events.push(Event::Kill);
        events
    }

    fn apply(&mut self, event: &Event) {
        match *event {
            Event::Increment => self.intent = true,
            Event::Send => {
                self.server_decided = true;
                self.reply = Some(1);
            }
            Event::Request { watermark } => {
                self.response = Some(Image {
                    counter: 10 + i32::from(self.server_decided),
                    watermark,
                    decided: u8::from(self.server_decided),
                });
            }
            Event::Install => {
                self.disk = self.response.take().unwrap();
                // @ref LLP 3000.043#4-the-wire-a-response-says-what-it-includes — a reply can arrive after an image that already includes the intent.
                self.settle();
            }
            Event::Reply => {
                self.reply_delivered = self.reply.take();
                self.settle();
            }
            Event::Kill => {
                self.open = false;
                self.reply = None;
                self.reply_delivered = None;
                self.response = None;
            }
            Event::Open => self.open = true,
        }
    }

    fn violation(&self, _: Option<(&Self, &Self::Event)>) -> Option<String> {
        let expected = self.disk.counter + i32::from(self.intent && self.disk.decided == 0);
        (self.view() != expected).then(|| {
            format!(
                "Invariant 4: replay gives {expected}, stored overlay gives {}",
                self.view()
            )
        })
    }

    fn summary(&self) -> String {
        format!(
            "view={} truth={} confirmed={} watermark={} decided_through={} pending={} open={}",
            self.view(),
            10 + i32::from(self.server_decided),
            self.disk.counter,
            self.disk.watermark,
            self.disk.decided,
            self.intent,
            self.open
        )
    }
}

impl Tiny {
    fn settle(&mut self) {
        let included = if self.use_watermark {
            self.reply_delivered
                .is_some_and(|sequence| self.disk.watermark >= sequence)
        } else {
            self.disk.decided == 1
        };
        self.intent &= !included;
    }
}

impl Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Increment => write!(f, "Admit increment #1 (strict)"),
            Self::Send => write!(f, "Deliver submission #1, queue its reply"),
            Self::Request { watermark } => write!(
                f,
                "Send sync, capture head image with watermark {watermark}"
            ),
            Self::Install => write!(f, "Deliver and install sync response (relaxed)"),
            Self::Reply => write!(f, "Deliver submission reply"),
            Self::Kill => write!(f, "Kill client (keep committed batches)"),
            Self::Open => write!(f, "Reopen client"),
        }
    }
}

pub(crate) fn reading(depth: usize) {
    use crate::search::explore;

    for legacy in [true, false] {
        let initial = Tiny::new(legacy);
        let run = explore(initial, depth);
        println!(
            "{}: searched through depth {}, {} distinct states",
            if legacy {
                "Watermark rule"
            } else {
                "decided_through"
            },
            run.depth,
            run.states
        );
        if let Some(failure) = run.failure {
            println!("{failure}");
            if legacy {
                let mut end = initial;
                for event in &failure.trace {
                    end.apply(event);
                }
                end.apply(&Event::Kill);
                println!(
                    "{}. {}\n{}",
                    failure.trace.len() + 1,
                    Event::Kill,
                    end.summary()
                );
                end.apply(&Event::Open);
                println!("After reopen: {}", end.summary());
            }
        } else {
            println!("No violation");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::explore;

    #[test]
    fn first_draft_double_applies_before_reply() {
        let result = explore(Tiny::new(true), 5);
        let failure = result.failure.unwrap();
        println!("{failure}");
        assert_eq!(failure.trace.len(), 4);
        assert!(failure.end.contains("view=12 truth=11"));
    }

    #[test]
    fn decided_through_at_same_depth() {
        let result = explore(Tiny::new(false), 5);
        assert_eq!(result.depth, 5);
        assert!(result.failure.is_none());
    }
}
