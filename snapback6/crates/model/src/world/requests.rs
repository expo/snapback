use super::{Captured, Event, Request, World};
use crate::client::JoinRule;
use crate::data::{Part, Scope};
use crate::protocol::Form;
use crate::server::{Restore, RunReply, Submission};
use crate::store::Commit;

impl World {
    pub(crate) fn arrived_response(&self, event: &Event) -> Option<&Captured> {
        match *event {
            Event::DeliverSync(index, ..) => Some(&self.responses[index]),
            Event::DeliverRunReply(index, ..) => Some(&self.run_replies[index]),
            Event::DeliverHeld(..) => self.held_sync.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn run_now(&mut self, run: &[Submission]) -> RunReply {
        self.server
            .submit_run(run, self.defect, |server, decision| {
                self.history.record(server, Some(decision));
            })
    }

    pub(super) fn run_events(&self, events: &mut Vec<Event>) {
        for index in 0..self.runs.len() {
            if self.run_replies.len() < Self::IN_FLIGHT {
                events.push(Event::DeliverRun(index));
            }
            events.push(Event::LoseRun(index));
            if self.runs.len() < Self::IN_FLIGHT {
                events.push(Event::DuplicateRun(index));
            }
        }
        for (index, reply) in self.run_replies.iter().enumerate() {
            if self.open && !self.awaiting_certification && self.disk().join.is_none() {
                if !reply.response.refusals.is_empty()
                    || reply.response.segments.iter().any(Option::is_some)
                {
                    events.extend(Commit::ALL.map(|result| Event::DeliverRunReply(index, result)));
                } else {
                    events.push(Event::DeliverRunReply(index, Commit::Known));
                }
            }
            events.push(Event::LoseRunReply(index));
        }
        if self.open
            && !self.awaiting_certification
            && self.disk().has_epoch()
            && self.runs.len() < Self::IN_FLIGHT
        {
            for limit in 1..=Self::PENDING {
                let request = self.make_request(self.run_scope(), false, self.sync_budget, limit);
                if request.run.len() == limit && !self.runs.contains(&request) {
                    events.push(Event::OfferRun(limit));
                }
            }
        }
    }

    pub(super) fn run_scope(&self) -> Scope {
        self.disk().attached_scope().unwrap_or(Scope::Both)
    }

    pub(super) fn make_request(
        &self,
        scope: Scope,
        lag: bool,
        budget: usize,
        limit: usize,
    ) -> Request {
        let durable = self.store.durable();
        let run = if self.server.form() == Some(Form::O2) && self.disk().has_epoch() {
            self.disk().run(limit, self.defect)
        } else {
            vec![]
        };
        Request {
            run,
            scope,
            lag,
            epoch: durable.epoch,
            ack: durable.ack(self.defect),
            exact: durable.exact_acks(self.defect),
            ready: Part::BOTH.map(|part| durable.join_ready(part)),
            bases: Part::BOTH.map(|part| durable.join_base(part)),
            peer_rows: Part::BOTH.map(|part| {
                (self.disk().join_rule == JoinRule::AttachTail
                    && scope.parts().contains(&part)
                    && !durable.behind()[part.index()])
                .then(|| durable.active(part).rows.clone())
            }),
            peer_reads: Part::BOTH.map(|part| {
                (self.disk().join_rule == JoinRule::AttachTail
                    && scope.parts().contains(&part)
                    && !durable.behind()[part.index()])
                .then(|| self.observed.durable().images[part.index()])
            }),
            budget,
        }
    }

    pub(super) fn receive_request(&mut self, request: &Request) -> Captured {
        let run_reply = (self.server.form() == Some(Form::O2)).then(|| self.run_now(&request.run));
        self.expose_current_cut();
        self.server.acknowledge_exact(request.epoch, &request.exact);
        let mut response = self
            .server
            .sync(request.scope, request.epoch, request.ack, request.lag);
        self.server.announce_joins(&mut response, request.ready);
        if self.disk().join_rule == JoinRule::AttachTail {
            let peer_keys: usize = Part::BOTH
                .into_iter()
                .filter_map(|p| {
                    request.peer_rows[p.index()]
                        .as_ref()
                        .map(|base| base.changed_keys(&self.server.truth()[p.index()]))
                })
                .sum();
            self.server.carry_join_tails(
                &mut response,
                request.bases,
                request.budget.saturating_sub(peer_keys),
            );
        }
        if self.restore == Restore::KeepExposed
            && request.epoch == response.cut.incarnation
            && request.ack <= self.history.at(self.history.last()).decided
        {
            self.history.acknowledged = self.history.acknowledged.max(request.ack);
        }
        Captured {
            response,
            read: self.history.last(),
            run_reply,
            request_bases: request.bases,
            peer_reads: request.peer_reads,
            budget: request.budget,
        }
    }

    pub(crate) fn capture_sync(&mut self, scope: Scope, lag: bool, budget: usize) -> Captured {
        let request = self.make_request(scope, lag, budget, Self::PENDING);
        self.receive_request(&request)
    }
}
