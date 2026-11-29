use crate::data::*;
use crate::search::Model;
use crate::store::Commit;
use crate::world::{Event, World};

impl World {
    pub(crate) fn check(&self, prior: Option<(&Self, &Event)>) -> Option<String> {
        let disk = self.disk();

        for &id in &self.app_saved {
            let Some(local) = disk.local.get(&id) else {
                return Some(format!("Invariant 1: saved id {id} lost its local key"));
            };
            let pending = disk
                .intents
                .get(&local.number)
                .is_some_and(|intent| intent.action.id == id);
            let decided = self
                .server
                .decision(local.number)
                .is_some_and(|decision| decision.action.id == id);
            if !pending && !decided {
                return Some(format!(
                    "Invariant 1: saved id {id} has neither an intent nor a surviving decision"
                ));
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
            let expected = *result != Commit::UnknownAbsent;
            if added_intent != expected || added_key != expected {
                return Some(
                    "Invariant 2: admission did not commit both keys or neither key".into(),
                );
            }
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

        let visible = disk.visible(self.defect);
        let expected = disk.replay();
        if visible != expected {
            return Some(format!(
                "Invariant 4: replay {expected:?} differs from cached view {visible:?}"
            ));
        }
        for part in Part::BOTH {
            let seal = disk.active(part).seal.unwrap();
            if seal.cut.decided != seal.image_decided {
                return Some(format!(
                    "Invariant 4: {part:?} image includes #{}, installed decided_through is #{}",
                    seal.image_decided, seal.cut.decided
                ));
            }
        }

        if disk.intents.is_empty() && visible != disk.confirmed() {
            return Some(
                "Invariant 5: view differs from confirmed data with no pending intents".into(),
            );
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

        if self.quiet() {
            if &visible != self.server.truth() {
                return Some("Quiet network: the view differs from server truth".into());
            }
            for &id in &self.app_saved {
                let number = disk.local[&id].number;
                let Some(decision) = self.server.decision(number) else {
                    return Some(format!("Quiet network: saved id {id} has no decision"));
                };
                if decision.action.id != id || self.server.evaluations.get(&id) != Some(&1) {
                    return Some(format!(
                        "Quiet network: saved id {id} was not decided exactly once"
                    ));
                }
                if decision.outcome == Outcome::Refused && !disk.refused.contains_key(&id) {
                    return Some(format!("Quiet network: refusal of id {id} is missing"));
                }
                if decision.outcome == Outcome::Accepted && self.app_refused.contains(&id) {
                    return Some(format!("Quiet network: refused id {id} was later accepted"));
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
                if matches!(
                    event,
                    Event::Start(..)
                        | Event::Step(..)
                        | Event::Tail(..)
                        | Event::Abandon(..)
                        | Event::Reclaim(..)
                ) && (disk.current[index] != old.current[index] || active != old.active(part))
                {
                    return Some(format!(
                        "Invariant 6: {part:?} changed before any publication"
                    ));
                }
                let old_cut = old.cut(part);
                if old_cut.incarnation == seal.cut.incarnation
                    && (seal.cut.decided < old_cut.decided
                        || (disk.current[index] == old.current[index]
                            && seal.cut.watermark < old_cut.watermark))
                {
                    return Some(format!(
                        "Invariant 8: {part:?} regressed from decided_through {} / watermark {} to {} / {}",
                        old_cut.decided, old_cut.watermark, seal.cut.decided, seal.cut.watermark,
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
