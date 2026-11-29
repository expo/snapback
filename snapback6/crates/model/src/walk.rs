use crate::data::*;
use crate::invariants::checked_step;
use crate::runs::selected;
use crate::search::Model;
use crate::server::{Answer, Restore};
use crate::store::Commit;
use crate::world::{Event, World};
use std::collections::{BTreeMap, VecDeque};

pub(crate) const SEED: u64 = 0x0300_0043;
pub(crate) const STEPS: usize = 30_000;

pub(crate) fn run(seed: u64, steps: usize) {
    let mut world = World::new(Defect::None, Restore::KeepDecisions);
    let mut random = seed;
    let mut recent = VecDeque::new();
    let mut coverage = BTreeMap::new();
    let mut quiet = 0;
    let mut published = 0;
    for index in 1..=steps {
        let events = world.events();
        let event = choose(&events, &mut random);
        for label in labels(event).into_iter().flatten() {
            *coverage.entry(label).or_insert(0) += 1;
        }
        recent.push_back((index, event));
        if recent.len() > 24 {
            recent.pop_front();
        }
        let versions = world.disk().current;
        if let Err(reason) = checked_step(&mut world, event) {
            eprintln!("Seed {seed:#x}, event {index} of {steps}");
            for (number, previous) in recent {
                eprintln!("{number}. {previous}");
            }
            panic!("{}\n{reason}", world.summary());
        }
        published +=
            usize::from(matches!(event, Event::Publish(..)) && world.disk().current != versions);
        quiet += usize::from(world.quiet());
    }
    println!(
        "Walk seed {seed:#x}, {steps} events, {quiet} naturally quiet cuts, {published} publications\n{coverage:?}"
    );
    println!("Draining walk with seed {seed:#x}");
    let drain = finish(&mut world);
    println!(
        "Quiescence after {drain} drain events, {} saved actions, {} durable refusals\nview={:?}\ntruth={:?}",
        world.history.saved.len(),
        world.app_refused.len(),
        world.disk().visible(world.defect),
        world.server.truth()
    );
}

fn choose(events: &[Event], random: &mut u64) -> Event {
    let total: u64 = events.iter().map(weight).sum();
    let mut draw = next_random(random) % total;
    for event in events {
        let size = weight(event);
        if draw < size {
            return *event;
        }
        draw -= size;
    }
    unreachable!()
}

fn weight(event: &Event) -> u64 {
    use Event::*;
    if !event.outcome().known() {
        return 1;
    }
    match event {
        Reopen | Publish(..) | Revalidate(..) => 24,
        Step(..) => 16,
        Act(..) | Offer(_) | DeliverSubmission(..) | DeliverReply(..) => 8,
        SendSync(..) | DeliverSync(..) => 6,
        Start(..) | StartPinned(..) | Tail(..) | Other(_) => 3,
        _ => 1,
    }
}

fn next_random(state: &mut u64) -> u64 {
    // SplitMix64. The seed is sufficient to replay the walk, including seed 0.
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut value = *state;
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

fn labels(event: Event) -> [Option<&'static str>; 2] {
    use Event::*;
    let name = match event {
        Act(Mutation::Edit(..), _) => "edit an existing message",
        Act(Mutation::EditFrom(..), _) => "edit a message from another partition",
        Act(Mutation::Upload(..), _) => "send a message with an asset",
        Act(Mutation::Pair | Mutation::ConditionalPair, _) => "change both partitions",
        Act(Mutation::Increment(_), _) => "admit increment",
        Act(Mutation::Send(..), _) => "admit send",
        Act(Mutation::Delete(..), _) => "admit delete",
        Act(Mutation::Dependent, _) => "admit dependent",
        Act(Mutation::Capped { .. }, _) => "admit capped increment",
        Offer(_) => "offer submission",
        DeliverSubmission(..) => "deliver submission",
        DecideWithoutReply(..) => "decide submission silently",
        LoseSubmission(..) => "lose submission",
        DeliverReply(..) => "deliver reply",
        LoseReply(..) => "lose reply",
        SendSync(..) => "send sync",
        DeliverSync(..) | DeliverHeld(..) => "deliver sync",
        LoseSync(..) => "lose sync",
        Revalidate(..) => "revalidate intent",
        Other(_) => "another user's write",
        Start(..) | StartPinned(..) => "start replacement",
        Step(..) | StagePeer(..) => "stage row",
        Tail(..) => "pin replacement changes",
        Publish(..) => "attempt publication",
        Abandon(..) => "abandon replacement",
        Reclaim(..) => "reclaim old version",
        Kill => "kill",
        PowerCut { drop: 0, .. } => "cut with no dropped batches",
        PowerCut { .. } => "cut dropping batches",
        Restore | RestoreOlder(_) => "restore",
        Reopen => "reopen",
        CertifyOpen(_) => "certify open",
        Deploy => "deploy program",
        QueueCompletion(..) => "queue stream completion",
        DeliverCompletion(..) => "deliver stream completion",
        ExpirePin(..) => "expire stream pin",
        FinishUpload(..) => "finish external upload",
        OfferRun(_) => "offer run",
        DeliverRun(_) => "deliver run",
        LoseRun(_) => "lose run",
        DuplicateRun(_) => "duplicate run",
        DeliverRunReply(..) => "install run response",
        LoseRunReply(_) => "lose run response",
        FinishMembership => "install membership separately",
    };
    let fault = match event.outcome() {
        Commit::Known => None,
        Commit::UnknownPresent => Some("unknown present"),
        Commit::UnknownAbsent => Some("unknown absent"),
        Commit::Busy => Some("store busy"),
        Commit::Full => Some("store full"),
    };
    [Some(name), fault]
}

// Stop admitting traffic, deliver all packets, reconcile the incarnation,
// retry any missing submission in order and get a final current response.
fn finish(world: &mut World) -> usize {
    use Event::*;
    let mut steps = 0;
    macro_rules! step {
        ($pattern:pat $(if $guard:expr)?) => {{
            selected(world, stringify!($pattern), |e| matches!(e, $pattern $(if $guard)?));
            steps += 1;
        }};
    }
    if !world.open {
        step!(Reopen);
    }
    steps += settle_replacements(world);
    while !world.submissions.is_empty() || !world.replies.is_empty() {
        if world.replies.is_empty() {
            step!(DeliverSubmission(0, _));
        }
        step!(DeliverReply(0, _, Commit::Known));
    }
    while !world.responses.is_empty() {
        step!(DeliverSync(0, _, _, Commit::Known));
    }
    if world.held_sync.is_some() {
        step!(DeliverHeld(_, _, Commit::Known));
    }
    steps += settle_replacements(world);
    while world.server.decided() + 1 < world.disk().next_number {
        let next = world.server.decided() + 1;
        step!(Offer(packet) if packet.action.number == next);
        step!(DeliverSubmission(0, number) if *number == next);
        step!(DeliverReply(0, reply, Commit::Known) if matches!(reply.answer, Answer::Outcome(_)));
        assert_eq!(world.server.decided(), next);
    }
    step!(SendSync(Scope::Both, false));
    step!(DeliverSync(0, Scope::Both, _, Commit::Known));
    steps += settle_replacements(world);
    while world.disk().next_validation().is_some() {
        step!(Revalidate(_, Commit::Known));
    }
    assert!(world.quiet(), "{}", world.summary());
    assert!(world.disk().intents.is_empty());
    steps
}

fn settle_replacements(world: &mut World) -> usize {
    use Commit::Known;
    use Event::*;
    let mut steps = 0;
    loop {
        let disk = world.disk();
        let part = disk.next_repair().or_else(|| {
            Part::BOTH.into_iter().find(|&part| {
                disk.attempts[part.index()].is_some()
                    || disk.cut(part).incarnation != world.server.incarnation
            })
        });
        let next = if let Some(join) = disk.join {
            world.events().into_iter().find(|e| {
                matches!(
                    e,
                    Step(p, _, _, Known) | Publish(p, _, _, Known) if *p == join.part
                ) || matches!(e, StagePeer(_, _, _, Known))
            })
        } else if let Some(part) = part {
            world.events().into_iter().find(|e| {
                let stale = disk.attempts[part.index()].is_some_and(|a| a.cut.incarnation != world.server.incarnation);
                if stale {
                    matches!(e, Abandon(p, _, Known) if *p == part)
                } else {
                    matches!(e, Start(p, Known) | Step(p, _, _, Known) | Tail(p, Known) if *p == part)
                }
            })
        } else {
            return steps;
        };
        let event = next.unwrap_or_else(|| {
            panic!(
                "No replacement progress
{}",
                world.summary()
            )
        });
        if let Err(reason) = checked_step(world, event) {
            panic!(
                "{event}
{}
{reason}",
                world.summary()
            );
        }
        steps += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_walk_drains_to_quiescence() {
        run(SEED, STEPS);
    }
}
