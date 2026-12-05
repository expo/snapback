use super::{Server, ServerError, Snapshot};
use crate::{Check, Verdict, require, wire::Reply};

impl Server {
    /// Compares the server's answer with the snapshot derived before it ran, and
    /// returns the reply rebuilt from the reference's own rows.
    pub fn judge(
        &mut self,
        expected: Result<Snapshot, ServerError>,
        actual: Result<Vec<u8>, ServerError>,
    ) -> Check<Option<Vec<u8>>> {
        let (want, bytes) = match (expected, actual) {
            (Err(want), Err(got)) if want == got => return Ok(None),
            (Err(want), Err(got)) => {
                return Err(format!("expected server refusal {want:?}, got {got:?}"));
            }
            (Err(want), Ok(_)) => {
                return Err(format!("expected server refusal {want:?}, got a packet"));
            }
            (Ok(_), Err(got)) => {
                return match self.may_refuse.take() {
                    Some((allowed, before)) if allowed == got => {
                        *self = *before;
                        Ok(None)
                    }
                    _ => Err(format!("server refused an answer with {got:?}")),
                };
            }
            (Ok(want), Ok(bytes)) => (want, bytes),
        };
        let (peer, got) = Reply::decode(&bytes).map_err(|why| format!("server response: {why}"))?;
        require(
            peer == want.peer && got.tag == want.tag && got.base == want.base,
            || {
                format!(
                    "server response peer, reply, or base differs: {peer:?}, tag {}, base {}",
                    got.tag, got.base
                )
            },
        )?;
        require(
            got.frontier == want.frontier && got.chain == want.chain,
            || {
                format!(
                    "server snapshot revision {} owes frontier {} and its chain, got frontier {}",
                    want.revision, want.frontier, got.frontier
                )
            },
        )?;
        for number in &want.outcomes {
            require(
                got.outcomes
                    .binary_search_by_key(number, |(n, _)| *n)
                    .is_ok(),
                || {
                    format!(
                        "server omitted outcome {number}; owes {:?}, got {:?}",
                        want.outcomes, got.outcomes
                    )
                },
            )?;
        }
        for (number, supplied) in &got.outcomes {
            let (id, expected, key) = &want.proof[(*number - 1) as usize];
            let valid = match (expected, supplied) {
                (Verdict::Either, Verdict::Unchanged | Verdict::Wrote) => {
                    let wrote = *supplied == Verdict::Wrote;
                    *self.accepted_bits.entry(*id).or_insert(wrote) == wrote
                }
                _ => expected == supplied,
            };
            require(valid, || {
                format!("server outcome {number} expected {expected:?}, got {supplied:?}")
            })?;
            if *supplied == Verdict::Wrote
                && let Some(key) = key
            {
                require(
                    got.images.binary_search_by(|(id, _)| id.cmp(key)).is_ok(),
                    || format!("server outcome {number} omitted image {key}"),
                )?;
            }
        }
        for (id, row) in &got.images {
            require(self.rows.get(id) == row.as_ref(), || {
                format!(
                    "image {id} does not represent snapshot revision {}",
                    want.revision
                )
            })?;
        }
        for id in &want.required {
            require(
                got.images
                    .binary_search_by(|(supplied, _)| supplied.cmp(id))
                    .is_ok(),
                || {
                    format!(
                        "server omitted image {id} at snapshot revision {}",
                        want.revision
                    )
                },
            )?;
        }
        let (low, high) = self.bounds(want.revision);
        require(
            got.cut >= low && high.is_none_or(|high| got.cut <= high),
            || {
                format!(
                    "cut {} cannot name revision {}: its cut lies in {low}..={high:?}",
                    got.cut, want.revision
                )
            },
        )?;
        self.cuts.insert(want.revision, got.cut);
        self.may_refuse = None;
        Ok(Some(
            Reply {
                tag: want.tag,
                base: want.base,
                cut: got.cut,
                frontier: want.frontier,
                chain: want.chain,
                images: got
                    .images
                    .into_iter()
                    .map(|(id, _)| {
                        let row = self.rows.get(&id).cloned();
                        (id, row)
                    })
                    .collect(),
                outcomes: got.outcomes,
            }
            .encode(want.peer),
        ))
    }
}
