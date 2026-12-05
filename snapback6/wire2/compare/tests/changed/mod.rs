//! Written by compare/scripts/make_patches.py: each changed version of ref-m as a module.
#![allow(dead_code, unused, clippy::all)]

use notes_reference_compare::check::{Failure, Passed, hold_at};
use notes_reference_compare::wire::Limits;

pub mod row4_removed;
notes_reference_compare::wire_for!(row4_removed);
pub mod rows5_6_swapped;
notes_reference_compare::wire_for!(rows5_6_swapped);
pub mod cmp_row3_ack_ge_first;
notes_reference_compare::wire_for!(cmp_row3_ack_ge_first);
pub mod limit_row8_kept_is_run;
notes_reference_compare::wire_for!(limit_row8_kept_is_run);
pub mod kept_verdict_above_ack_dropped;
notes_reference_compare::wire_for!(kept_verdict_above_ack_dropped);
pub mod floor_moved_on_add_of_removed;
notes_reference_compare::wire_for!(floor_moved_on_add_of_removed);
pub mod resp_base_is_position;
notes_reference_compare::wire_for!(resp_base_is_position);
pub mod add_title_check_removed;
notes_reference_compare::wire_for!(add_title_check_removed);
pub mod position_twice_per_decision;
notes_reference_compare::wire_for!(position_twice_per_decision);
pub mod register_again_resets;
notes_reference_compare::wire_for!(register_again_resets);
pub mod start_position_one_below;
notes_reference_compare::wire_for!(start_position_one_below);
pub mod cmp_row7_ge_max;
notes_reference_compare::wire_for!(cmp_row7_ge_max);
pub mod other_last_answers_0;
notes_reference_compare::wire_for!(other_last_answers_0);
pub mod stop_leading_part_kept;
notes_reference_compare::wire_for!(stop_leading_part_kept);
pub mod stop_other_row_without_position;
notes_reference_compare::wire_for!(stop_other_row_without_position);
pub mod stop_restart_forgets_verdicts;
notes_reference_compare::wire_for!(stop_restart_forgets_verdicts);
pub mod control_stop_made_when_even;
notes_reference_compare::wire_for!(control_stop_made_when_even);

pub type Holder = fn(&[Limits], u64, usize) -> Result<Passed, Box<Failure>>;

pub const ALL: &[(&str, &str, Holder)] = &[
    ("row4-removed", "§5.5 row 4: first number − 1 above frontier: response: gap", hold_at::<row4_removed::Server>),
    ("rows5-6-swapped", "§5.5 The first row that holds decides the reply (row 5 before row 6)", hold_at::<rows5_6_swapped::Server>),
    ("cmp-row3-ack-ge-first", "§5.5 row 3: the request's acknowledged ... above first number − 1", hold_at::<cmp_row3_ack_ge_first::Server>),
    ("limit-row8-kept-is-run", "§5.5 row 8: more than KEPT above", hold_at::<limit_row8_kept_is_run::Server>),
    ("kept-verdict-above-ack-dropped", "§5.5 Deciding: the verdicts at or below it ... are dropped (one early)", hold_at::<kept_verdict_above_ack_dropped::Server>),
    ("floor-moved-on-add-of-removed", "§5.4 An add of a removed key forgets its removal and leaves floor as it was", hold_at::<floor_moved_on_add_of_removed::Server>),
    ("resp-base-is-position", "§5.2 Every response repeats the request's ... base", hold_at::<resp_base_is_position::Server>),
    ("add-title-check-removed", "§5.3 add: title over 64 bytes: refused, title too long (1)", hold_at::<add_title_check_removed::Server>),
    ("position-twice-per-decision", "§5.9 How far apart are positions? One apart: an event each", hold_at::<position_twice_per_decision::Server>),
    ("register-again-resets", "§5.6 Registering one already registered changes nothing", hold_at::<register_again_resets::Server>),
    ("start-position-one-below", "§5.4 position: where the server started (0, or a suite's choice, §5.6) and the count of events since", hold_at::<start_position_one_below::Server>),
    ("cmp-row7-ge-max", "§5.5 row 7: position plus the count of numbers above frontier passes 2^64 − 1", hold_at::<cmp_row7_ge_max::Server>),
    ("other-last-answers-0", "§5.6 At position 2^64 − 1 ... one that would change a row is not made: the door returns 2 with reason 5", hold_at::<other_last_answers_0::Server>),
    ("stop-leading-part-kept", "§5.5 Deciding, as one change that a stop leaves whole or absent (a leading part of the run decided and kept)", hold_at::<stop_leading_part_kept::Server>),
    ("stop-other-row-without-position", "§5.6 Changed: position grows by one and the row or removal takes it (stopped: the row without its position)", hold_at::<stop_other_row_without_position::Server>),
    ("stop-restart-forgets-verdicts", "§5.6 A call stopped inside ... followed by a restart; Restart. Nothing in §5.4 is lost (the kept verdicts lost)", hold_at::<stop_restart_forgets_verdicts::Server>),
    ("control-stop-made-when-even", "§5.6 Which of the two is the server's to say (control: whole when the number is even)", hold_at::<control_stop_made_when_even::Server>),
];
