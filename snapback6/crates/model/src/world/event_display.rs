use super::{Certify, Event};
use crate::server::Answer;
use crate::store::Commit;
use std::fmt::{self, Display};

impl Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Act(mutation, _) => write!(f, "Admit {mutation:?} (strict)")?,
            Self::OfferRun(limit) => write!(f, "Offer a submission prefix of length {limit}")?,
            Self::DeliverRun(index) => write!(f, "Deliver submission run {}", index + 1)?,
            Self::LoseRun(index) => write!(f, "Lose submission run {}", index + 1)?,
            Self::DuplicateRun(index) => write!(f, "Duplicate submission run {}", index + 1)?,
            Self::DeliverRunReply(index, _) => {
                write!(f, "Install reply to submission run {}", index + 1)?
            }
            Self::LoseRunReply(index) => write!(f, "Lose reply to submission run {}", index + 1)?,
            Self::Offer(packet) => write!(
                f,
                "Offer #{} id={} at incarnation {}",
                packet.action.number, packet.action.id, packet.incarnation
            )?,
            Self::DeliverSubmission(slot, number) => {
                write!(f, "Deliver submission #{number} (slot {slot})")?
            }
            Self::DecideWithoutReply(slot, number) => write!(
                f,
                "Decide submission #{number} without sending a reply (slot {slot})"
            )?,
            Self::LoseSubmission(slot, number) => {
                write!(f, "Lose submission #{number} (slot {slot})")?
            }
            Self::DeliverReply(slot, reply, _) => {
                write!(
                    f,
                    "Deliver reply #{} (slot {slot}, incarnation {}): ",
                    reply.number, reply.incarnation
                )?;
                match reply.answer {
                    Answer::Outcome(decision) => write!(f, "{:?}", decision.outcome)?,
                    Answer::GenerationMismatch(original) => {
                        write!(f, "{:?} with a generation mismatch", original.outcome)?
                    }
                    other => write!(f, "{other:?}")?,
                }
            }
            Self::LoseReply(slot, number) => write!(f, "Lose reply #{number} (slot {slot})")?,
            Self::SendSync(scope, lag) => write!(
                f,
                "Send sync for {scope:?}, {} watermark",
                if lag { "lagged" } else { "head" }
            )?,
            Self::DeliverSync(slot, scope, cut, _) => write!(
                f,
                "Deliver sync for {scope:?} (slot {slot}, incarnation {}, head {}, watermark {}, decided_through {})",
                cut.incarnation, cut.head, cut.watermark, cut.decided,
            )?,
            Self::DeliverHeld(scope, cut, _) => {
                write!(f, "Install held sync for {scope:?} at head {}", cut.head)?
            }
            Self::LoseSync(slot, scope, cut) => write!(
                f,
                "Lose sync for {scope:?} (slot {slot}, head {})",
                cut.head
            )?,
            Self::Revalidate(number, _) => write!(f, "Revalidate intent #{number} (relaxed)")?,
            Self::Other(part) => write!(f, "Another user increments {part:?}")?,
            Self::Start(part, _) => write!(f, "Start replacement of {part:?} (strict allocation)")?,
            Self::StartPinned(slot, part, cut, _) => write!(
                f,
                "Start replacement of {part:?} from queued cut {} (slot {slot}, decided_through {})",
                cut.head, cut.decided
            )?,
            Self::Step(part, id, cursor, _) => {
                write!(f, "Stage {part:?} v{id} row step {cursor} (relaxed)")?
            }
            Self::StagePeer(part, id, cursor, _) => write!(
                f,
                "Stage join peer {part:?} v{id} row step {cursor} (relaxed)"
            )?,
            Self::Tail(part, _) => write!(f, "Pin changes since the base cut for {part:?}")?,
            Self::Publish(part, id, cut, _) => write!(
                f,
                "Publish {part:?} v{id} at head {}, decided_through {} (strict)",
                cut.head, cut.decided
            )?,
            Self::Abandon(part, id, _) => write!(f, "Abandon {part:?} v{id}")?,
            Self::Reclaim(part, id, _) => write!(f, "Reclaim one part of {part:?} v{id}")?,
            Self::Kill => write!(f, "Kill client, retaining all committed batches")?,
            Self::PowerCut { keep, drop } => {
                write!(f, "Power cut, keep {keep} and drop {drop} relaxed batches")?
            }
            Self::Restore => write!(f, "Restore server to its previous checkpoint")?,
            Self::RestoreOlder(distance) => write!(f, "Restore server by {distance} checkpoints")?,
            Self::Reopen => write!(f, "Reopen from the store")?,
            Self::CertifyOpen(Certify::Maintenance) => {
                write!(f, "Maintenance reports nothing owed")?
            }
            Self::CertifyOpen(Certify::StrictCommit) => {
                write!(f, "Complete a strict commit after open")?
            }
            Self::Deploy => write!(f, "Deploy the next program generation")?,
            Self::QueueCompletion(part, id) => write!(f, "Queue completion for {part:?} v{id}")?,
            Self::DeliverCompletion(part, id) => {
                write!(f, "Deliver queued completion for {part:?} v{id}")?
            }
            Self::ExpirePin(part, id) => {
                write!(f, "Server expires the stream pin for {part:?} v{id}")?
            }
            Self::FinishUpload(id) => write!(f, "External upload for write id {id} completes")?,
            Self::FinishMembership => write!(f, "Install membership in a second batch")?,
        }
        match self.outcome() {
            Commit::Known => Ok(()),
            Commit::UnknownPresent => write!(f, " [unknown commit, batch present]"),
            Commit::UnknownAbsent => write!(f, " [unknown commit, batch absent]"),
            Commit::Busy => write!(f, " [store busy, no batch written]"),
            Commit::Full => write!(f, " [store full, no batch written]"),
        }
    }
}
