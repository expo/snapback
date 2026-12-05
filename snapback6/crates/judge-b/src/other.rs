//! Rule 7: the other writer's door.

use crate::OtherSeen;
use crate::model::{Eval, World, evaluate};
use crate::packet::{OpParse, parse_operation};

pub fn process_other(
    world: &World,
    operation: &[u8],
    seen: OtherSeen,
) -> Result<Vec<World>, String> {
    let parsed = parse_operation(operation);
    // Rule 7: "A change by another writer with an empty or overlong ID is
    // a packet error"
    if matches!(parsed, OpParse::BadId) {
        return match seen {
            OtherSeen::PacketError | OtherSeen::Stopped => Ok(vec![world.clone()]),
            _ => Err("rule 7: empty or overlong ID is a packet error".to_string()),
        };
    }
    let structural = matches!(parsed, OpParse::Malformed { .. });
    match evaluate(world.rows(), &parsed) {
        // BadId is handled above; keep an answer rather than a panic.
        Eval::BadId => Err("rule 7: empty or overlong ID is a packet error".to_string()),
        Eval::Refused(reasons) => match seen {
            OtherSeen::Stopped => Ok(vec![world.clone()]),
            OtherSeen::Refused(r) if reasons.contains(&r) => Ok(vec![world.clone()]),
            // UNDECIDED 10: structurally broken operations may also be
            // answered as a packet error.
            OtherSeen::PacketError if structural => Ok(vec![world.clone()]),
            _ => Err("rule 7 (with rule 6): untrue answer for another writer".to_string()),
        },
        Eval::Accepted { key, new_row } => match seen {
            OtherSeen::Done => {
                let mut next = world.clone();
                // "A change that is not refused advances the cut, even
                // when it changes no row."
                next.apply_accepted(&key, new_row);
                Ok(vec![next])
            }
            OtherSeen::Stopped => {
                let mut applied = world.clone();
                applied.apply_accepted(&key, new_row);
                Ok(vec![world.clone(), applied])
            }
            _ => Err("rule 7: the change was acceptable".to_string()),
        },
    }
}
