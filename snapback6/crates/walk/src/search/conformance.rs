use super::*;
use crate::generator::full_log;

#[test]
fn allowed_wire_choices() {
    for faults in [
        Faults {
            client: ClientFaults::OneEntry,
            ..Faults::default()
        },
        Faults {
            client: ClientFaults::ConservativeAck,
            ..Faults::default()
        },
        Faults {
            server: ServerFaults::SparseCuts,
            ..Faults::default()
        },
        Faults {
            server: ServerFaults::ExtraImages,
            ..Faults::default()
        },
        // Cuts the reference is not told about: three apart for another writer.
        Faults {
            server: ServerFaults::IrregularCuts,
            ..Faults::default()
        },
        // K7: further true outcomes, and a clear write bit for an unchanged row.
        Faults {
            server: ServerFaults::ExtraOutcome,
            ..Faults::default()
        },
        Faults {
            server: ServerFaults::SkipUnchangedWrite,
            ..Faults::default()
        },
    ] {
        let mut totals = Totals::default();
        let packets = boundary_inputs()
            .into_iter()
            .enumerate()
            .map(|(index, history)| (BOUNDARY_SEEDS + index as u64, history));
        let walks = (0..64).map(|seed| (seed, generated(seed, DEFAULT_DEPTH)));
        for (seed, history) in packets.chain(walks) {
            replay(seed, &history, Kind::Memory, faults, &mut totals)
                .unwrap_or_else(|finding| panic!("{faults:?}: {finding}"));
        }
        println!("{faults:?}: {totals}");
    }
    replay(
        0,
        &full_log(0),
        Kind::Memory,
        Faults {
            client: ClientFaults::OneEntry,
            ..Faults::default()
        },
        &mut Totals::default(),
    )
    .expect("a one-entry request budget must drain a full log");
    for seed in 0..64 {
        let mut world = World::plain(Kind::Memory).unwrap();
        for step in generated(seed, DEFAULT_DEPTH) {
            world
                .event(step)
                .unwrap_or_else(|why| panic!("doors-only seed {seed}: {why}"));
        }
        world
            .drain(|_| {})
            .unwrap_or_else(|why| panic!("doors-only seed {seed}: {why}"));
    }
    println!("doors-only server: 64 complete walks");
}

#[test]
fn contract_bounds() {
    let mut totals = Totals::default();
    for seed in 0..4 {
        clean(u64::from(seed), &full_log(seed), Kind::Memory, &mut totals);
    }
    for size in [128, 129] {
        let mut world = World::new(Kind::Memory, Faults::default()).unwrap();
        for row in 0..size {
            world.event(NamedOther(row)).unwrap();
        }
        world.event(Append(7)).unwrap(); // The missing key must not consume an image slot.
        for step in [Send, Request(0), Response(0)] {
            world.event(step).unwrap();
        }
        let actual = world.blocked();
        assert_eq!(actual, size == 129);
        world.drain(|_| {}).unwrap();
    }

    let mut world = World::new(
        Kind::Memory,
        Faults {
            client: ClientFaults::ConservativeAck,
            ..Faults::default()
        },
    )
    .unwrap();
    for group in 0..4 {
        let size = if group == 3 { 1 } else { 64 };
        for arg in 0..size {
            world.event(Remove(arg)).unwrap();
        }
        for step in [Send, Request(0), Response(0)] {
            world.event(step).unwrap();
        }
        assert_eq!(world.blocked(), group == 3);
    }
    world.drain(|_| {}).unwrap();
    println!("4 capacity walks and response boundaries at 128/129 images and 192/193 outcomes");
}

#[test]
fn distinct_native_save_images() {
    let mut world = World::new(Kind::Native, Faults::default()).unwrap();
    let (steps, images, sampled) = world.save_images().unwrap();
    assert_eq!(sampled, 0, "the file model sampled a search of the Save");
    // The Save's batch carries no byte of the walk, and units a write allocates may
    // hold a previous owner's bytes. Seventeen images: the Save is in twelve.
    assert_eq!((images, world.saved_images), (17, 12));
    assert!(steps > 1);
    assert_eq!(world.host.cuts, images);
    assert_eq!(world.host.cuts_opened, images);
    println!("Save: {steps} changing file steps, {images} distinct images opened and judged");
}

#[test]
fn provisional_reopen_retracts_before_certification() {
    let mut world = World::new(Kind::Memory, Faults::default()).unwrap();
    world.provisional_reopen().unwrap();
    assert_eq!(world.host.cuts, 1);
}

#[test]
fn maintenance_and_space_reach_the_host_stops() {
    use crate::host::{Boundary, Call, Host, Stop, Trigger};
    use exact_store_api::Store;
    let mut host = Host::new(Kind::Native);
    let (mut probe, _) = host.open().unwrap();
    host.opened_image();
    for call in [Call::Maintain, Call::Space] {
        host.arm(Trigger {
            call,
            skip: 0,
            stop: Stop::Power(Boundary::Return, 1),
        });
        let failed = if call == Call::Maintain {
            probe.maintain().is_err()
        } else {
            probe.space().is_err()
        };
        assert!(failed && host.power_pending());
        drop(probe);
        host.stop();
        (probe, _) = host.open().unwrap();
        host.opened_image();
    }
    assert_eq!(host.fired(), [Call::Maintain, Call::Space]);
}

#[test]
fn certification_cost() {
    // A relaxed install leaves the decided frontier above the certified one, so the
    // reopen owes certification: one strict commit that returned.
    let history = [
        Other(0),
        Add(1),
        Send,
        Request(0),
        Response(0),
        Kill,
        Reopen,
    ];
    for kind in [Kind::Memory, Kind::Child, Kind::Native] {
        let mut world = World::new(kind, Faults::default()).unwrap();
        let fresh = (world.host.boundaries, world.host.syncs);
        let mut reopen = (0, 0);
        for event in history {
            let before = (world.host.boundaries, world.host.syncs);
            world.event(event).unwrap();
            if event == Reopen {
                reopen = (
                    world.host.boundaries - before.0,
                    world.host.syncs - before.1,
                );
            }
        }
        println!(
            "{}: a fresh open made {} file operations and {} syncs; a reopen after a relaxed install {} and {}",
            kind.name(),
            fresh.0,
            fresh.1,
            reopen.0,
            reopen.1
        );
        let (operations, syncs) = (world.host.boundaries, world.host.syncs);
        world.event(Certify).unwrap();
        println!(
            "{}: certification made {} file operations and {} syncs",
            kind.name(),
            world.host.boundaries - operations,
            world.host.syncs - syncs
        );
        world.drain(|_| {}).unwrap();
    }
}
