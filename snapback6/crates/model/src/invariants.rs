use crate::data::*;
use crate::protocol::{Form, Membership};
use crate::search::Model;
use crate::server::{Answer, Restore};
use crate::store::Commit;
use crate::world::{Event, World};

impl World {
    pub(crate) fn check(&self, prior: Option<(&Self, &Event)>) -> Option<String> {
        if let Some((_, Event::DeliverCompletion(_, expected))) = prior
            && let Some(published) = self.completed_publication
            && published != *expected
        {
            return Some(
                "Invariant 6: old completion published a different replacement attempt".into(),
            );
        }
        if let Some((
            before,
            Event::Step(_, id, _, Commit::Known) | Event::Publish(_, id, _, Commit::Known),
        )) = prior
            && before.expired_pins.contains(id)
        {
            return Some("Invariant 6: stream work succeeded using an expired pin".into());
        }
        let disk = self.disk();
        if let Some((before, Event::DeliverSubmission(index, _))) = prior {
            let packet = before.submissions[*index];
            if packet.incarnation == before.server.incarnation
                && packet.action.number > before.server.ack()
                && let Some(original) = before.history.decision(packet.action)
                && original.action.pinned.generation != before.server.generation
                && self.replies.last().unwrap().answer != Answer::GenerationMismatch(original)
            {
                return Some(
                    "Generation retry did not return its original decision with a mismatch".into(),
                );
            }
        }
        if let Some((_, Event::DeliverReply(_, reply, _))) = prior
            && let Answer::GenerationMismatch(original) = reply.answer
            && reply.incarnation == self.server.incarnation
        {
            let id = original.action.id;
            if self.app_generation_mismatches.get(&id) != Some(&original)
                || (self.app_refused.contains(&id) && original.outcome == Outcome::Accepted)
            {
                return Some(
                    "Generation mismatch was hidden or reported as an action failure".into(),
                );
            }
        }

        for (&number, intent) in &disk.intents {
            if !disk.local.get(&intent.action.id).is_some_and(|local| {
                local.number == number
                    && number == intent.action.number
                    && local.tag == intent.action.pinned.body_tag
            }) {
                return Some(format!(
                    "Invariant 2: intent #{number} and its local key disagree"
                ));
            }
        }
        if let Some((before, Event::Act(_, result))) = prior {
            let added_intent = disk.intents.len() == before.disk().intents.len() + 1;
            let added_key = disk.local.len() == before.disk().local.len() + 1;
            let expected = result.written();
            if added_intent != expected || added_key != expected {
                return Some(
                    "Invariant 2: admission did not commit both keys or neither key".into(),
                );
            }
        }

        if let Some((before, Event::Act(_, result @ (Commit::Busy | Commit::Full)))) = prior
            && (!self.open
                || disk != before.disk()
                || self.app_not_saved != Some((before.next_write_id(), *result)))
        {
            return Some(
                "Known admission failure changed the store or failed to tell the app".into(),
            );
        }

        if let Some((before, Event::DeliverSubmission(index, number))) = prior
            && before.server.form().is_none()
            && before.submissions[*index].incarnation == before.server.incarnation
            && *number <= before.server.ack()
            && self.replies.last().unwrap().answer != Answer::Decided
        {
            return Some(format!(
                "Retry after acknowledgement: #{number} did not return Decided"
            ));
        }

        if let Some((&id, count)) = self.server.effects().iter().find(|&(_, &count)| count > 1) {
            return Some(format!(
                "Invariant 3: write id {id} has {count} effects in surviving history"
            ));
        }
        if self.server.form().is_some() {
            let mut ids = std::collections::BTreeSet::new();
            if self
                .history
                .decisions_through(self.history.last())
                .any(|d| !ids.insert(d.action.id))
            {
                return Some("Invariant 3: server decided a write id twice".into());
            }
        }
        if self.restore == Restore::KeepExposed
            && let Some((_, Event::Restore | Event::RestoreOlder(_))) = prior
        {
            for (&number, &decision) in self.history.exposed_decisions() {
                if number > self.server.decided()
                    || (decision.outcome == Outcome::Accepted
                        && self.server.effects().get(&decision.action.id) != Some(&1))
                {
                    return Some("Restore removed an exposed decision".into());
                }
                if number > self.history.acknowledged
                    && self.server.retained_decision(number) != Some(decision)
                {
                    return Some("Restore lost an exposed outcome still owed".into());
                }
            }
        }
        if (self.strict_evaluations || self.defect == Defect::RestoreWithoutIncarnation)
            && let Some((&id, count)) = self
                .server
                .evaluations
                .iter()
                .find(|&(_, &count)| count > 1)
        {
            return Some(format!(
                "Invariant 3 (strict evaluations): server evaluated write id {id} {count} times"
            ));
        }

        if let Some(reason) = self.check_versions(prior) {
            return Some(reason);
        }

        for &id in &self.app_refused {
            if !disk.local.get(&id).is_some_and(|key| key.refused) {
                return Some(format!(
                    "Invariant 10: app was told id {id} was refused but the refusal disappeared"
                ));
            }
        }

        let read = disk.read(self.defect);
        let visible = read.rows;
        // There are no secondary indexes in this scope. Counts are maintained
        // rows, so check them against the corresponding message collections.
        for rows in visible
            .iter()
            .chain(self.server.truth())
            .chain(Part::BOTH.iter().map(|&part| &disk.active(part).rows))
        {
            if usize::try_from(rows.count).ok() != Some(rows.messages.len()) {
                return Some(format!(
                    "Invariant 11 (rows/counts): count disagrees with messages in {rows:?}"
                ));
            }
        }

        let observed = self.observed.current();
        let cuts = observed.images.map(|read| self.history.at(read));
        if self.open {
            for part in Part::BOTH {
                if disk.active(part).rows != cuts[part.index()].rows[part.index()] {
                    return Some(format!(
                        "Invariant 7: {part:?} confirmed rows differ from the server read at head {} in incarnation {}",
                        cuts[part.index()].head,
                        cuts[part.index()].incarnation,
                    ));
                }
            }
        }
        if self.open && !self.awaiting_certification {
            let form = disk.form();
            let (expected, pending) = if let Some(form) = form {
                self.history
                    .view_form(form, observed, disk.validation_cursor)
            } else {
                self.history.view(observed, disk.validation_cursor)
            };
            if !pending && visible != expected {
                return Some(
                    "Invariant 5: view differs from the server images with no pending intents"
                        .into(),
                );
            }
            if visible != expected {
                return Some(format!(
                    "Invariant 4: history replay {expected:?} differs from cached view {visible:?}"
                ));
            }
            if form == Some(Form::S) && read.mixed != (observed.images[0] != observed.images[1]) {
                return Some("Mixed marker disagrees with the physical server captures".into());
            }
            let settled_scope = form == Some(Form::S) || !read.behind.contains(&true);
            if form.is_some()
                && settled_scope
                && !pending
                && !self.history.contains_rows(&visible)
                && !read.mixed
            {
                return Some("Settled read: server never held these rows together".into());
            }
        }

        if let Some(shared) = disk.shared {
            if self.open && disk.next_repair().is_some() && self.scheduled_repair().is_none() {
                return Some("Behind partition has no scheduled replacement".into());
            }
            if self
                .join_steps_left()
                .is_some_and(|left| left > World::JOIN_STEPS)
            {
                return Some(
                    "The final pin reserves more than the bounded publication work".into(),
                );
            }
            if read.behind != shared.behind {
                return Some("Attached read omitted a behind partition's flag".into());
            }
            for part in Part::BOTH {
                let index = part.index();
                let retained = disk.active(part).seal.unwrap().cut;
                if retained.is_some() != shared.behind[index] {
                    return Some(
                        "Attached and behind partitions have the wrong cut ownership".into(),
                    );
                }
                if !shared.behind[index] {
                    let cut = cuts[index];
                    if (cut.incarnation, cut.head, cut.decided)
                        != (shared.cut.incarnation, shared.cut.head, shared.cut.decided)
                    {
                        return Some("Attached read is not from the shared server cut".into());
                    }
                }
            }
            if read.behind == [false; 2] && observed.images[0] != observed.images[1] {
                return Some("Attached read spans two physical server snapshots".into());
            }
            if let Some((before, event)) = prior {
                let durable = before.store.durable();
                if matches!(event, Event::SendSync(..))
                    && disk.form() != Some(Form::O2)
                    && durable.epoch == self.server.incarnation
                    && let Some(header) = durable.shared
                    && header.cut.incarnation == durable.epoch
                    && self.server.ack() < header.cut.decided
                {
                    return Some("Acknowledgement fell behind the durable attached header".into());
                }
                if let Some(join) = before.disk().join {
                    let pinned = before.disk().attempts[join.part.index()].unwrap().cut;
                    if self.disk().join.is_some()
                        && (shared.cut.incarnation, shared.cut.head)
                            > (pinned.incarnation, pinned.head)
                    {
                        return Some("Ordinary install advanced beyond the final join pin".into());
                    }
                    if matches!(
                        event,
                        Event::Step(..) | Event::StagePeer(..) | Event::Publish(..)
                    ) && event.outcome().known()
                        && self.join_steps_left().unwrap_or_default() + 1
                            != before.join_steps_left().unwrap()
                    {
                        return Some(
                            "Successful join step failed to reduce remaining publication work"
                                .into(),
                        );
                    }
                }
            }
        }

        for (&id, &action) in &self.history.saved {
            if !disk
                .local
                .get(&id)
                .is_some_and(|key| key.number == action.number && key.tag == action.pinned.body_tag)
            {
                return Some(format!("Invariant 1: saved id {id} lost its local key"));
            }
            let pending = disk
                .intents
                .get(&action.number)
                .is_some_and(|intent| intent.action == action);
            let (needs_intent, decided) = if let Some(form) = disk.form() {
                let needed = self.history.needed(action, form);
                let needs = observed.images.into_iter().enumerate().any(|(index, at)| {
                    needed[index] && self.history.decision_at(action, at, form).is_none()
                });
                if form == Form::O2
                    && let Some(decision) =
                        self.history.decision_at(action, self.history.last(), form)
                {
                    if self.history.execution_writes(action) != Some(decision.written) {
                        return Some("D: decision omitted a partition written by execution".into());
                    }
                    let certified = self.observed.durable();
                    if !self.server.retains_outcome(id)
                        && certified.images.into_iter().enumerate().any(|(index, at)| {
                            needed[index] && self.history.decision_at(action, at, form).is_none()
                        })
                    {
                        return Some(format!(
                            "D: outcome #{}, id {id}, was acknowledged before its needed partitions were certified",
                            action.number
                        ));
                    }
                }
                (
                    needs,
                    self.history
                        .decision_at(action, self.history.last(), form)
                        .is_some(),
                )
            } else {
                (
                    cuts.iter().any(|cut| cut.decided < action.number),
                    self.history.decision(action).is_some()
                        && self.server.decided() >= action.number,
                )
            };
            if !pending && (needs_intent || !decided) {
                return Some(format!(
                    "Invariant 1: saved id {id} was lost before every partition covered its decision"
                ));
            }
        }

        if self.quiet() {
            if &visible != self.server.truth() {
                return Some("Quiet network: the view differs from server truth".into());
            }
            for (&id, &action) in &self.history.saved {
                let found = if let Some(form) = disk.form() {
                    self.history.decision_at(action, self.history.last(), form)
                } else {
                    self.history.decision(action)
                };
                let Some(decision) = found else {
                    return Some(format!("Quiet network: saved id {id} has no decision"));
                };
                let effects = self.server.effects().get(&id).copied().unwrap_or_default();
                if effects != u32::from(decision.outcome == Outcome::Accepted) {
                    return Some(format!(
                        "Quiet network: saved id {id} has the wrong number of surviving effects"
                    ));
                }
                let (accepted, refused) = (
                    self.app_accepted.contains(&id),
                    self.app_refused.contains(&id),
                );
                if !accepted && !refused {
                    return Some(format!(
                        "Quiet network: saved id {id} was never told accepted or refused"
                    ));
                }
                if accepted != (decision.outcome == Outcome::Accepted)
                    || refused != (decision.outcome == Outcome::Refused)
                {
                    return Some(format!(
                        "Quiet network: wrong completion told for saved id {id}"
                    ));
                }
            }
        }

        None
    }

    pub(crate) fn atomic_membership(&self) -> Option<String> {
        let disk = self.disk();
        let observed = self.observed.current();
        for part in Part::BOTH {
            let index = part.index();
            let at = observed.images[index];
            let decisions = self.history.decisions_through(at);
            let matches = match disk.membership[index].as_deref() {
                Some(Membership::Set(members)) => {
                    let expected: std::collections::BTreeMap<_, _> = decisions
                        .filter(|d| d.action.mutation.writes()[index])
                        .map(|d| (d.action.id, d.digest))
                        .collect();
                    *members == expected
                }
                Some(Membership::Shared { exceptions, .. }) => {
                    let all: std::collections::BTreeMap<_, _> =
                        decisions.map(|d| (d.action.number, d.digest)).collect();
                    let through = (1..).find(|n| !all.contains_key(n)).unwrap() - 1;
                    let expected = all
                        .range((through + 1)..)
                        .map(|(&n, &hash)| (n, hash))
                        .collect();
                    disk.cut(part).decided == through && *exceptions == expected
                }
                None => true,
            };
            if !matches {
                return Some(format!(
                    "Set and image: {part:?} at cut {} has different membership from the server capture",
                    self.history.at(at).head
                ));
            }
        }
        None
    }

    fn check_versions(&self, prior: Option<(&Self, &Event)>) -> Option<String> {
        let disk = self.disk();
        if let Some(id) = self.duplicate_version {
            return Some(format!("Invariant 6: allocated version id {id} was reused"));
        }
        if disk.overlay_stamp != disk.stamp() {
            return Some(
                "Invariant 6: current pointers and overlay do not match the committed stamp".into(),
            );
        }
        for part in Part::BOTH {
            let index = part.index();
            let active = disk.active(part);
            let seal = active.seal.unwrap();
            if active.rows.row_count() != seal.count || digest(&active.rows) != seal.hash {
                return Some(format!(
                    "Invariant 6: {part:?} current rows differ from the sealed rows"
                ));
            }

            if let Some(attempt) = disk.attempts[index] {
                let Some(pin) = &self.pins[index] else {
                    return Some(format!(
                        "Invariant 6: {part:?} has a cursor without a pinned stream"
                    ));
                };
                if attempt.version == disk.current[index] || attempt.version != pin.version {
                    return Some(format!(
                        "Invariant 6: {part:?} staging aliases another version"
                    ));
                }
                let (segment, mut expected) = if attempt.tail {
                    (pin.tail.as_ref().unwrap(), pin.base.image.rows.clone())
                } else {
                    (&pin.base, Rows::default())
                };
                if attempt.cut != segment.image.cut || attempt.cursor > segment.writes.len() {
                    return Some(format!(
                        "Invariant 6: {part:?} staging cursor disagrees with its cut"
                    ));
                }
                for write in &segment.writes[..attempt.cursor] {
                    write.apply(&mut expected);
                }
                if disk.versions[&(part, attempt.version)].rows != expected {
                    return Some(format!(
                        "Invariant 6: {part:?} staging rows disagree with the recovered cursor"
                    ));
                }
            }

            if let Some((before, event)) = prior {
                let old = if matches!(event, Event::PowerCut { .. }) {
                    before.store.durable()
                } else {
                    before.disk()
                };
                let joined_in_response = before.arrived_response(event).is_some_and(|packet| {
                    packet.response.tails[index].is_some()
                        && old.behind()[index]
                        && !disk.behind()[index]
                });
                if joined_in_response {
                    let base =
                        before.arrived_response(event).unwrap().request_bases[index].unwrap();
                    let observation = before.observed.current();
                    let at = before.history.at(observation.images[index]);
                    if observation.versions[index] != base.version
                        || (at.incarnation, at.head, at.decided)
                            != (base.cut.incarnation, base.cut.head, base.cut.decided)
                    {
                        return Some("Invariant 6: attaching delta used a version or cut other than its stated base".into());
                    }
                }
                let staged_only = matches!(
                    event,
                    Event::Start(..)
                        | Event::Step(..)
                        | Event::Tail(..)
                        | Event::StagePeer(..)
                        | Event::StartPinned(..)
                        | Event::Abandon(..)
                        | Event::Reclaim(..)
                ) || before.arrived_response(event).is_some()
                    && old.attempts[index].is_some()
                    && !joined_in_response
                    && (old.form() != Some(Form::O2) || old.behind()[index]);
                if staged_only
                    && (disk.current[index] != old.current[index]
                        || active.rows != old.active(part).rows
                        || disk.cut(part) != old.cut(part))
                {
                    return Some(format!(
                        "Invariant 6: {part:?} changed before any publication"
                    ));
                }
                let old_cut = old.cut(part);
                let new_cut = disk.cut(part);
                if old_cut.incarnation == new_cut.incarnation
                    && (new_cut.head < old_cut.head
                        || new_cut.decided < old_cut.decided
                        || (disk.current[index] == old.current[index]
                            && new_cut.watermark < old_cut.watermark))
                {
                    return Some(format!(
                        "Invariant 8: {part:?} regressed from head {} / decided_through {} / watermark {} to {} / {} / {}",
                        old_cut.head,
                        old_cut.decided,
                        old_cut.watermark,
                        new_cut.head,
                        new_cut.decided,
                        new_cut.watermark,
                    ));
                }
            }
        }

        None
    }
}

pub(crate) fn checked_step(world: &mut World, event: Event) -> Result<(), String> {
    let prior = world.clone();
    world.apply(&event);
    if let Some(reason) = world.violation(Some((&prior, &event))) {
        Err(reason)
    } else {
        Ok(())
    }
}
