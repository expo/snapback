use crate::data::*;
use crate::search::Model;
use crate::server::Answer;
use crate::store::Commit;
use crate::world::{Event, World};

impl World {
    pub(crate) fn check(&self, prior: Option<(&Self, &Event)>) -> Option<String> {
        let disk = self.disk();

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
            && before.submissions[*index].incarnation == before.server.incarnation
            && *number <= before.server.ack()
            && self.replies.last().unwrap().answer != Answer::Decided
        {
            return Some(format!(
                "Retry after acknowledgement: #{number} did not return Decided"
            ));
        }

        if let Some((&id, count)) = self
            .server
            .evaluations
            .iter()
            .find(|&(_, &count)| count > 1)
        {
            return Some(format!(
                "Invariant 3: server evaluated write id {id} {count} times"
            ));
        }

        if let Some(reason) = self.check_versions(prior) {
            return Some(reason);
        }

        for &id in &self.app_refused {
            if !disk
                .refused
                .get(&id)
                .is_some_and(|decision| decision.outcome == Outcome::Refused)
            {
                return Some(format!(
                    "Invariant 10: app was told id {id} was refused but the refusal disappeared"
                ));
            }
        }

        let visible = disk.visible(self.defect);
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
            let (expected, pending) = self.history.view(observed, disk.validation_cursor);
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
            let needs_intent = cuts.iter().any(|cut| cut.decided < action.number);
            let decided =
                self.history.decision(action).is_some() && self.server.decided() >= action.number;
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
                let Some(decision) = self.history.decision(action) else {
                    return Some(format!("Quiet network: saved id {id} has no decision"));
                };
                if self.server.evaluations.get(&id) != Some(&1) {
                    return Some(format!(
                        "Quiet network: saved id {id} was not decided exactly once"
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
                let staged_only = matches!(
                    event,
                    Event::Start(..)
                        | Event::Step(..)
                        | Event::Tail(..)
                        | Event::StartPinned(..)
                        | Event::Abandon(..)
                        | Event::Reclaim(..)
                ) || matches!(event, Event::DeliverSync(..))
                    && old.attempts[index].is_some();
                if staged_only
                    && (disk.current[index] != old.current[index] || active != old.active(part))
                {
                    return Some(format!(
                        "Invariant 6: {part:?} changed before any publication"
                    ));
                }
                let old_cut = old.cut(part);
                if old_cut.incarnation == seal.cut.incarnation
                    && (seal.cut.head < old_cut.head
                        || seal.cut.decided < old_cut.decided
                        || (disk.current[index] == old.current[index]
                            && seal.cut.watermark < old_cut.watermark))
                {
                    return Some(format!(
                        "Invariant 8: {part:?} regressed from head {} / decided_through {} / watermark {} to {} / {} / {}",
                        old_cut.head,
                        old_cut.decided,
                        old_cut.watermark,
                        seal.cut.head,
                        seal.cut.decided,
                        seal.cut.watermark,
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
