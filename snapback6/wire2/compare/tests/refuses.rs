//! The check of pass two refuses one changed version of `ref-m` of each kind, and takes a version
//! the page allows (a control). The versions are written by
//! `python3 -I compare/scripts/make_patches.py --modules compare/tests/changed notes_reference_compare NAMES`.

#[path = "changed/mod.rs"]
mod changed;

use notes_reference_compare::check::DEFAULT_BUDGET;
use notes_reference_compare::wire::Limits;

#[test]
fn the_check_refuses_one_changed_version_of_each_kind() {
    let mut refused = 0;
    for (name, sentence, holder) in changed::ALL {
        let r = holder(&Limits::PAGE, 1, 60_000);
        if name.starts_with("control-") {
            assert!(r.is_ok(), "{name} ({sentence}) is allowed by the page: {}", r.err().unwrap().decoded);
            continue;
        }
        let f = r.unwrap_err();
        println!(
            "{name}: refused at {:?}, seed {}, call {}; shortened to {} calls; first differing field `{}`",
            (f.limits.run, f.limits.kept, f.limits.rows, f.limits.gone),
            f.seed,
            f.calls_until,
            f.shortened.len(),
            f.field
        );
        assert!(f.calls_until <= DEFAULT_BUDGET);
        refused += 1;
    }
    assert_eq!(refused, changed::ALL.len() - 1);
}

/// Prints the shortened history of each refused version whose name contains `CMP2_SHOW_NAME`.
#[test]
#[ignore]
fn print_refusals() {
    let pick = std::env::var("CMP2_SHOW_NAME").unwrap_or_default();
    for (name, _, holder) in changed::ALL.iter().filter(|(n, _, _)| n.contains(pick.as_str())) {
        if let Err(f) = holder(&Limits::PAGE, 1, 60_000) {
            println!("### {name} at {:?}, seed {}: {} calls\n{}", f.limits, f.seed, f.shortened.len(), f.decoded);
        }
    }
}
