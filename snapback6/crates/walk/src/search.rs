use crate::{
    client::Faults as ClientFaults,
    events::{Event, WIDTH},
    generator::{boundary_inputs, generated},
    host::Kind,
    stub::Faults as ServerFaults,
    trace::{Totals, clean, decode, encode, replay},
    world::{Faults, World},
};
use Event::*;

mod conformance;

const DEFAULT_DEPTH: usize = 66;
const MUTATION_BUDGET: u64 = 240;
/// Seeds at and above this name the generator's independent packet and input histories.
const BOUNDARY_SEEDS: u64 = 10_000;

#[test]
fn replay_event_list() {
    let history = [
        Other(0),
        Send,
        Request(2),
        Request(0),
        Response(3),
        Kill,
        Reopen,
        Response(4),
    ];
    let trace = encode(&history);
    assert_eq!(decode(&trace), history);
    clean(0, &decode(&trace), Kind::Memory, &mut Totals::default());
}

#[test]
fn exhaustive_prefixes() {
    let mut alphabet = Vec::new();
    for op in 0..WIDTH {
        let args: &[u8] = match op {
            8 => &[0, 1, 2, 3, 4, 5, 8, 16, 24, 32, 40],
            9 => &[0, 1, 2, 3, 4, 5, 6],
            10 => &[0, 1, 2],
            14 => &[0, 7],
            15 => &[0, 5, 10, 1, 2, 3, 4, 15, 20, 25, 30, 35],
            _ => &[1],
        };
        for &arg in args {
            alphabet.push(Event::from_pair(op, arg).unwrap());
        }
    }
    let mut totals = Totals::default();
    clean(0, &[], Kind::Memory, &mut totals);
    for &first in &alphabet {
        clean(0, &[first], Kind::Memory, &mut totals);
        for &second in &alphabet {
            clean(0, &[first, second], Kind::Memory, &mut totals);
            for &third in &alphabet {
                clean(0, &[first, second, third], Kind::Memory, &mut totals);
            }
        }
    }
    println!("depth 3, {} letters: {totals}", alphabet.len());
}

#[test]
#[ignore = "boundary histories on the file stores"]
fn generated_boundaries_on_files() {
    for kind in [Kind::Native, Kind::Child] {
        let mut totals = Totals::default();
        for (index, history) in boundary_inputs().iter().enumerate() {
            clean(BOUNDARY_SEEDS + index as u64, history, kind, &mut totals);
        }
        assert_eq!(
            totals.unoffered, 0,
            "a packet variation found no target field"
        );
        println!(
            "{}: independent packet and application histories: {totals}",
            kind.name()
        );
    }
}

#[test]
fn generated_boundaries() {
    let mut totals = Totals::default();
    for (index, history) in boundary_inputs().iter().enumerate() {
        clean(
            BOUNDARY_SEEDS + index as u64,
            history,
            Kind::Memory,
            &mut totals,
        );
    }
    assert_eq!(
        totals.unoffered, 0,
        "a packet variation found no target field"
    );
    println!("independent packet and application histories: {totals}");
}

#[test]
fn seeded_walks() {
    for (kind, seeds, depth) in [
        (Kind::Memory, 64, DEFAULT_DEPTH),
        (Kind::Child, 12, 40),
        (Kind::Native, 8, 40),
    ] {
        let mut totals = Totals::default();
        for seed in 0..seeds {
            clean(seed, &generated(seed, depth), kind, &mut totals);
        }
        println!("{} seeds 0..{seeds}, depth {depth}: {totals}", kind.name());
        if kind == Kind::Native {
            assert!(
                totals.refused_rebase_cuts > 0,
                "native walks did not cut after a refused rebase"
            );
            println!(
                "native cuts after a refused first write, leaving its successor pending: {}",
                totals.refused_rebase_cuts
            );
        }
    }
}

#[test]
fn seeded_prefixes_drain() {
    let mut totals = Totals::default();
    for seed in 0..64 {
        let history = generated(seed, DEFAULT_DEPTH);
        for end in 0..history.len() {
            clean(seed, &history[..end], Kind::Memory, &mut totals);
        }
    }
    println!("every shorter prefix of memory seeds 0..64: {totals}");
}

#[test]
fn native_store_call_boundaries() {
    let mut all = Totals::default();
    for site in 0..5 {
        for phase in 3..8 {
            let seed = 5 * phase + site;
            let trigger = if (site + phase) % 2 == 0 {
                seed
            } else {
                seed + 40
            };
            let mut history = vec![
                Other(0),
                Send,
                Request(0),
                Response(0),
                Append(1),
                Send,
                Request(0),
                Response(0),
                Type(2),
            ];
            if site == 1 {
                history.push(Kill);
            }
            history.push(Arm(trigger));
            history.push(match site {
                0 => Save(3),
                1 => Reopen,
                _ => Read,
            });
            history.extend([Reopen, Certify]);
            let before = all.cuts;
            let kind = Kind::Native;
            let mut world = World::new(kind, Faults::default()).unwrap();
            for event in &history {
                world.event(*event).unwrap();
            }
            let fired = world.host.fired();
            assert_eq!(fired, [crate::events::trigger(trigger, true).unwrap().call]);
            let mut drain_events = 0;
            world.drain(|_| drain_events += 1).unwrap();
            all.add(world, history.len() + drain_events);
            assert_eq!(
                all.cuts - before,
                1,
                "store site {site} phase {phase} did not cut"
            );
        }
    }
    println!("native store-call matrix: {all}");
}

#[test]
fn relaxed_acceptance_can_revert() {
    let history = [
        Other(0),
        Send,
        Request(0),
        Response(0),
        Append(1),
        Send,
        Request(0),
        Response(0),
        Power(0),
        Reopen,
    ];
    let mut totals = Totals::default();
    clean(0, &history, Kind::Native, &mut totals);
    assert_eq!(totals.reaccepted, 1);
    assert!(totals.images > 1);
    println!("acceptance reversal: {totals}");
}

const CLIENT_MUTATIONS: &[ClientFaults] = &[
    ClientFaults::NeverSend,
    ClientFaults::LaterOnly,
    ClientFaults::RetireWithoutCheckingChain,
    ClientFaults::StoreWrongChain,
    ClientFaults::AckFromRelaxedHeader,
    ClientFaults::SortByWriteId,
    ClientFaults::SkipAppendReplay,
    ClientFaults::SavedBeforeReturn,
    ClientFaults::TellBeforeCertification,
    ClientFaults::SplitSave,
    ClientFaults::LiveAfterLostInstall,
    ClientFaults::UnknownAsInvalidWire,
    ClientFaults::AdmitBeforeCertification,
    ClientFaults::ConstantDefaultId,
    ClientFaults::ZeroDefaultId,
    ClientFaults::PollBeforeCertification,
    ClientFaults::InstallForeign,
    ClientFaults::InstallReportsError,
    ClientFaults::UnsafeOpen,
    ClientFaults::DoubleAdmission,
    ClientFaults::NeverInstall,
    ClientFaults::KeepFrontier,
    ClientFaults::RefusedAsAccepted,
    ClientFaults::RelaxedRefusal,
    ClientFaults::DropSecond,
    ClientFaults::StaleAfterRefusal,
    ClientFaults::PersistRelaxedAck,
    ClientFaults::OpenWrongCollection,
    ClientFaults::RelaxedOpen,
    ClientFaults::ExtraOpenCommit,
    ClientFaults::ForeignDecided,
    ClientFaults::ForeignNotSaved,
    ClientFaults::TruncateMintedId,
    ClientFaults::FullRejectsRetry,
    ClientFaults::RejectEmptyDraft,
    ClientFaults::SpaceForEmptyDraft,
    ClientFaults::OversizeDraft,
    ClientFaults::FullBeforeDraft,
    ClientFaults::TruncateWrites,
    ClientFaults::RotateWrites,
    ClientFaults::InstallFutureBase,
    ClientFaults::MissingOutcomeAccepted,
    ClientFaults::MissingWriteImage,
    ClientFaults::WindowLimitAsStoreError,
    ClientFaults::Accept65Entries,
    ClientFaults::Accept129Images,
    ClientFaults::Accept193Outcomes,
    ClientFaults::UnorderedImages,
    ClientFaults::RetryByIdOnly,
    ClientFaults::UnknownWithoutCommit,
    ClientFaults::DismissByNumber,
];
const SERVER_MUTATIONS: &[ServerFaults] = &[
    ServerFaults::DecideGap,
    ServerFaults::ExecuteTwice,
    ServerFaults::SkipOutcomeCollection,
    ServerFaults::ForgetCollectedVerdict,
    ServerFaults::ReadFrontierBeforeDeciding,
    ServerFaults::SkipRetainedChain,
    ServerFaults::AdoptIncarnation,
    ServerFaults::IgnorePeer,
    ServerFaults::SkipDigest,
    ServerFaults::TruncateNoteId,
    ServerFaults::ExclusiveTitleLimit,
    ServerFaults::SortByWriteId,
    ServerFaults::InvertReplay,
    ServerFaults::ConflictAccepted,
    ServerFaults::RefuseSameWrite,
    ServerFaults::ExecuteSameWrite,
    ServerFaults::HistoricalRow,
    ServerFaults::IgnoreRecordedProof,
    ServerFaults::FutureAck,
    ServerFaults::OtherInvalidId,
    ServerFaults::ReevaluateBodyRefusal,
    ServerFaults::OverwriteVerdict,
    ServerFaults::SecondaryNumberOne,
    ServerFaults::SecondaryZeroBase,
    ServerFaults::RejectFullRequest,
    ServerFaults::RestartLosesDecisions,
    ServerFaults::RowReasonFirst,
    ServerFaults::StaleCut,
];

fn mutations() -> impl Iterator<Item = Faults> {
    CLIENT_MUTATIONS
        .iter()
        .map(|&client| Faults {
            client,
            ..Faults::default()
        })
        .chain(SERVER_MUTATIONS.iter().map(|&server| Faults {
            server,
            ..Faults::default()
        }))
}

#[test]
fn rejects_mutations() {
    let mut missing = Vec::new();
    for faults in mutations() {
        let mut totals = Totals::default();
        let mut caught = None;
        let packets = boundary_inputs()
            .into_iter()
            .enumerate()
            .map(|(index, history)| (BOUNDARY_SEEDS + index as u64, history));
        let walks = (0..MUTATION_BUDGET).map(|seed| (seed, generated(seed, DEFAULT_DEPTH)));
        for (seed, history) in packets.chain(walks) {
            if let Err(finding) = replay(seed, &history, Kind::Memory, faults, &mut totals) {
                clean(seed, &history, Kind::Memory, &mut Totals::default());
                caught = Some(finding);
                break;
            }
        }
        if let Some(finding) = caught {
            println!("{faults:?} | {finding}");
        } else {
            println!("{faults:?} | NOT CAUGHT ({totals})");
            missing.push(faults);
        }
    }
    assert!(missing.is_empty(), "mutations escaped: {missing:?}");
}

#[test]
#[ignore = "supply a recorded trace on stdin"]
fn replay_from_stdin() {
    if !std::env::args().any(|arg| arg == "--skip=stdin_replay") {
        return;
    }
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    let mut fields = line.split_whitespace();
    let kind = match fields.next().unwrap() {
        "memory" => Kind::Memory,
        "sqlite" => Kind::Child,
        "native" => Kind::Native,
        other => panic!("unknown backend {other}"),
    };
    let mut num = || fields.next().unwrap().parse::<usize>().unwrap();
    let seed = num() as u64;
    let client = num();
    let server = num();
    let faults = Faults {
        client: if client == 0 {
            ClientFaults::None
        } else {
            CLIENT_MUTATIONS[client - 1]
        },
        server: if server == 0 {
            ServerFaults::None
        } else {
            SERVER_MUTATIONS[server - 1]
        },
    };
    let history = decode(fields.next().unwrap());
    let mut totals = Totals::default();
    if let Err(finding) = replay(seed, &history, kind, faults, &mut totals) {
        panic!("{kind:?} {faults:?}: {finding}");
    }
    println!("{totals}");
}

#[test]
#[ignore = "long deterministic soak"]
fn soak() {
    let mut totals = Totals::default();
    for seed in 1000..1512 {
        println!("soak seed {seed}");
        clean(seed, &generated(seed, 150), Kind::Memory, &mut totals);
    }
    println!("memory: {totals}");
    let mut totals = Totals::default();
    for seed in 2000..2024 {
        println!("native soak seed {seed}");
        clean(seed, &generated(seed, 80), Kind::Native, &mut totals);
    }
    println!("native: {totals}");
    let mut totals = Totals::default();
    for seed in 3000..3024 {
        println!("sqlite soak seed {seed}");
        clean(seed, &generated(seed, 80), Kind::Child, &mut totals);
    }
    println!("{totals}");
}

#[test]
#[ignore = "measure every fault on the default schedules for each store"]
fn mutation_margins() {
    println!("fault\tfirst catch\tpackets\tmemory\tsqlite\tnative\truns\tdistinct event lists");
    for faults in mutations() {
        let mut first = None;
        let mut counts = [0; 4];
        let mut lists = std::collections::BTreeSet::new();
        let packets = boundary_inputs()
            .into_iter()
            .enumerate()
            .map(|(index, history)| (Kind::Memory, BOUNDARY_SEEDS + index as u64, history));
        let walks = [
            (Kind::Memory, 64, DEFAULT_DEPTH),
            (Kind::Child, 12, 40),
            (Kind::Native, 8, 40),
        ]
        .into_iter()
        .flat_map(|(kind, limit, depth)| {
            (0..limit).map(move |seed| (kind, seed, generated(seed, depth)))
        });
        for (kind, seed, history) in packets.chain(walks) {
            let column = match kind {
                _ if seed >= BOUNDARY_SEEDS => 0,
                Kind::Memory => 1,
                Kind::Child => 2,
                Kind::Native => 3,
            };
            if let Err(finding) = replay(seed, &history, kind, faults, &mut Totals::default()) {
                counts[column] += 1;
                lists.insert(finding.events());
                let (seed, depth, event) = finding.coordinates();
                first.get_or_insert_with(|| format!("{}/{seed}/{depth}/{event}", kind.name()));
            }
        }
        let fault = if faults.client != ClientFaults::None {
            format!("client.{:?}", faults.client)
        } else {
            format!("server.{:?}", faults.server)
        };
        println!(
            "{fault}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            first.as_deref().unwrap_or("-"),
            counts[0],
            counts[1],
            counts[2],
            counts[3],
            counts.iter().sum::<usize>(),
            lists.len()
        );
    }
}
