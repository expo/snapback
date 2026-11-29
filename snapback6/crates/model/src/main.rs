mod backup;
mod bounds;
mod client;
mod data;
mod delta;
mod form_checks;
mod form_costs;
mod forms;
mod generation;
mod host_reads;
mod invariants;
mod join;
mod o2;
mod one_cut;
mod oracle;
mod parallel;
mod protocol;
mod restore;
mod runs;
mod search;
mod server;
mod store;
mod stream;
mod tiny;
mod turns;
mod visibility;
mod walk;
mod world;

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.as_slice() == ["forms2-part4"] {
        backup::collision::attached::reading();
        return;
    }
    if args.as_slice() == ["forms2-part3"] {
        form_costs::ordered::reading();
        return;
    }
    if args.as_slice() == ["forms2-part2"] {
        o2::settlement::reading();
        form_checks::ordered_repairs();
        return;
    }
    if args.as_slice() == ["forms2-part1"] {
        o2::part1();
        return;
    }
    if args.as_slice() == ["forms-s"] {
        forms::sets();
        return;
    }
    if args.as_slice() == ["forms"] {
        form_checks::reading();
        return;
    }
    if args.as_slice() == ["forms-costs"] {
        form_costs::reading();
        return;
    }
    if args.as_slice() == ["forms-join"] {
        join::alternatives::reading();
        return;
    }
    if let [command, depth, states] = args.as_slice()
        && (command == "full" || command == "full-partitioned")
    {
        let start = if command == "full" {
            world::World::new
        } else {
            world::World::new_partitioned
        };
        parallel::run(
            start(data::Defect::None, server::Restore::KeepDecisions),
            depth.parse().expect("maximum depth"),
            states.parse().expect("maximum states"),
        );
        return;
    }
    if args.as_slice() == ["backup"] {
        backup::reading();
        return;
    }
    if args.as_slice() == ["installations"] {
        backup::installations();
        return;
    }
    if args.as_slice() == ["generation"] {
        generation::reading();
        return;
    }
    if args.as_slice() == ["visibility"] {
        visibility::reading();
        return;
    }
    if args.as_slice() == ["host-reads"] {
        host_reads::reading();
        return;
    }
    if args.as_slice() == ["delta"] {
        delta::reading();
        return;
    }
    if args.as_slice() == ["completion"] {
        stream::completion();
        return;
    }
    if args.as_slice() == ["stream-expiry"] {
        stream::expiry();
        return;
    }
    if args.as_slice() == ["join-fairness"] {
        join::reading();
        return;
    }
    if args.as_slice() == ["restore"] {
        restore::reading();
        return;
    }
    if args.as_slice() == ["multi-restore"] {
        restore::multi_checkpoint();
        return;
    }
    if args.as_slice() == ["bounds"] {
        bounds::run();
        return;
    }
    if args.as_slice() == ["one-cut"] {
        one_cut::reading();
        return;
    }
    if let [command, seed, steps] = args.as_slice()
        && command == "walk"
    {
        let seed = if let Some(hex) = seed.strip_prefix("0x") {
            u64::from_str_radix(hex, 16)
        } else {
            seed.parse()
        }
        .expect("numeric walk seed");
        walk::run(seed, steps.parse().expect("number of walk events"));
        return;
    }
    assert!(
        args.is_empty(),
        "Usage: snapback6-model [forms-s | forms | forms-costs | forms-join | forms2-part1 | forms2-part2 | forms2-part3 | forms2-part4 | full DEPTH STATES | full-partitioned DEPTH STATES | bounds | one-cut | restore | multi-restore | backup | installations | generation | visibility | host-reads | delta | completion | stream-expiry | join-fairness | walk SEED STEPS]"
    );
    tiny::reading(5);
    for defect in data::Defect::ALL {
        runs::seed(defect);
    }
    let run = runs::clean();
    println!(
        "Clean full alphabet: depth {}, {} distinct states",
        run.depth, run.states
    );
    if let Some(failure) = run.failure {
        panic!("{failure}");
    }
    runs::restore_reading();
    walk::run(walk::SEED, walk::STEPS);
}
