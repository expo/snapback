//! The judge's record of one possible world: rows by version, per-installation
//! histories, write-ID records, and the cut values learned so far.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::packet::{MAX_BODY_BYTES, MAX_TITLE_BYTES, OpKind, OpParse, SubmissionP, initial_chain};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Row {
    pub title: Vec<u8>,
    pub body: Vec<u8>,
}

pub type Rows = BTreeMap<Vec<u8>, Row>;

/// A recorded verdict. For a refusal, `reasons` holds every reason the text
/// allows for that decision (the chosen one first) until an observed outcome
/// narrows it to the reported reason.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Verdict {
    Accepted { must_write: bool, key: Vec<u8> },
    Refused { reasons: Vec<u8> },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NumberRec {
    pub write_id: [u8; 16],
    pub digest: [u8; 32],
    pub chain: [u8; 32],
    pub verdict: Verdict,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Inst {
    pub frontier: u64,
    pub ack: u64,
    /// Index `number - 1`. Rule 5: "the numbered proofs and verdicts
    /// survive collection", so nothing is ever dropped.
    pub numbers: Vec<NumberRec>,
    pub initial: [u8; 32],
}

impl Inst {
    pub fn new(incarnation: u64, installation: &[u8; 16]) -> Self {
        Inst {
            frontier: 0,
            ack: 0,
            numbers: Vec::new(),
            initial: initial_chain(installation, incarnation),
        }
    }

    /// The recorded chain at `number` (`0` means the initial chain).
    /// Callers ensure `number <= frontier`.
    pub fn chain_at(&self, number: u64) -> [u8; 32] {
        if number == 0 {
            self.initial
        } else {
            self.numbers[(number - 1) as usize].chain
        }
    }

    pub fn chain(&self) -> [u8; 32] {
        self.chain_at(self.frontier)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct World {
    pub incarnation: u64,
    pub insts: HashMap<[u8; 16], Inst>,
    /// Row snapshot per logical version; version 0 is the fresh server.
    pub versions: Vec<Rows>,
    /// Per version, the ID whose image changed at that version, if any.
    pub changed: Vec<Option<Vec<u8>>>,
    /// Cut values learned from replies, mapped to the version they name.
    pub cuts: BTreeMap<u64, usize>,
    /// Rule 6: "A write ID names one operation across numbers and
    /// installations."
    pub write_ids: HashMap<[u8; 16], ([u8; 32], Verdict)>,
}

impl World {
    pub fn new(incarnation: u64) -> Self {
        // Rule 2: "A fresh server is at cut 0."
        let mut cuts = BTreeMap::new();
        cuts.insert(0, 0);
        World {
            incarnation,
            insts: HashMap::new(),
            versions: vec![Rows::new()],
            changed: vec![None],
            cuts,
            write_ids: HashMap::new(),
        }
    }

    pub fn rows(&self) -> &Rows {
        self.versions.last().expect("version 0 always exists")
    }

    pub fn latest_version(&self) -> usize {
        self.versions.len() - 1
    }

    fn push_version(&mut self, rows: Rows, changed: Option<Vec<u8>>) {
        self.versions.push(rows);
        self.changed.push(changed);
    }

    /// Advance the cut with no row change (a refused or replayed decision).
    pub fn advance_unchanged(&mut self) {
        let rows = self.rows().clone();
        self.push_version(rows, None);
    }

    /// Apply an accepted operation; returns whether the key's image changed.
    pub fn apply_accepted(&mut self, key: &[u8], new_row: Option<Row>) -> bool {
        let mut rows = self.rows().clone();
        let before = rows.get(key).cloned();
        match new_row.clone() {
            Some(row) => {
                rows.insert(key.to_vec(), row);
            }
            None => {
                rows.remove(key);
            }
        }
        let changed = before != new_row;
        let changed_key = if changed { Some(key.to_vec()) } else { None };
        self.push_version(rows, changed_key);
        changed
    }

    /// IDs whose image changed in versions `(base_version, upto]`.
    /// UNDECIDED 13: this is the reading of "every ID written after its base".
    pub fn owed_images(&self, base_version: usize, upto: usize) -> BTreeSet<Vec<u8>> {
        let mut out = BTreeSet::new();
        let start = base_version.saturating_add(1);
        let end = upto.min(self.latest_version());
        if start <= end {
            for id in self.changed[start..=end].iter().flatten() {
                out.insert(id.clone());
            }
        }
        out
    }

    fn latest_cut_value(&self) -> Option<u64> {
        let latest = self.latest_version();
        self.cuts
            .iter()
            .filter(|(_, v)| **v == latest)
            .map(|(value, _)| *value)
            .max()
    }

    /// Is `base` above the latest cut? `None` when the latest cut's value
    /// has never been revealed and `base` exceeds every known value:
    /// cut spacing is the server's choice (rule 2), so the visible history
    /// does not decide. UNDECIDED 8.
    pub fn base_above_latest(&self, base: u64) -> Option<bool> {
        if self.cuts.range(base..).next().is_some() {
            return Some(false);
        }
        self.latest_cut_value().map(|latest| base > latest)
    }

    /// The range of versions `base` may name under the threshold reading:
    /// the latest snapshot whose cut value is at most `base`. UNDECIDED 8.
    pub fn base_range(&self, base: u64) -> (usize, usize) {
        if let Some(&v) = self.cuts.get(&base) {
            return (v, v);
        }
        let lo = self
            .cuts
            .range(..base)
            .next_back()
            .map(|(_, v)| *v)
            .unwrap_or(0);
        let hi = self
            .cuts
            .range(base..)
            .next()
            .map(|(_, v)| *v)
            .unwrap_or_else(|| self.latest_version());
        (lo, hi.max(lo))
    }

    /// Record that cut `value` names `version`. Returns false when that
    /// contradicts an earlier observation: rule 2, "a repeated cut names
    /// the same snapshot" and cuts increase with each change.
    pub fn record_cut(&mut self, value: u64, version: usize) -> bool {
        for (known_value, known_version) in &self.cuts {
            match known_version.cmp(&version) {
                std::cmp::Ordering::Less if *known_value >= value => return false,
                std::cmp::Ordering::Greater if *known_value <= value => return false,
                std::cmp::Ordering::Equal if *known_value == value => return true,
                _ => {}
            }
        }
        // UNDECIDED 11: a new value naming an already-named snapshot is allowed.
        self.cuts.insert(value, version);
        true
    }

    /// Decide one fresh submission (its number is the installation's
    /// frontier + 1). Rule 6: "Fresh numbers are decided in number order,
    /// each advancing the cut."
    pub fn decide(&mut self, installation: &[u8; 16], sub: &SubmissionP) {
        let verdict = match self.write_ids.get(&sub.write_id).cloned() {
            Some((digest, recorded)) => {
                // "if the server has decided that write ID before with the
                // same digest, the number gets the recorded verdict ...
                // and nothing is evaluated again; with another digest it
                // is refused as a write ID conflict"
                self.advance_unchanged();
                if digest == sub.digest {
                    recorded
                } else {
                    Verdict::Refused { reasons: vec![5] }
                }
            }
            None => {
                let parsed = crate::packet::parse_operation(&sub.op);
                let verdict = match evaluate(self.rows(), &parsed) {
                    Eval::BadId => {
                        // Inside a submission this is an invalid operation
                        // payload: "decided as a refusal (malformed
                        // operation), not a packet error".
                        self.advance_unchanged();
                        Verdict::Refused { reasons: vec![4] }
                    }
                    Eval::Refused(reasons) => {
                        self.advance_unchanged();
                        Verdict::Refused { reasons }
                    }
                    Eval::Accepted { key, new_row } => {
                        let changed = self.apply_accepted(&key, new_row);
                        Verdict::Accepted {
                            must_write: changed,
                            key,
                        }
                    }
                };
                self.write_ids
                    .insert(sub.write_id, (sub.digest, verdict.clone()));
                verdict
            }
        };
        let inst = self
            .insts
            .get_mut(installation)
            .expect("decide called for a registered installation");
        inst.numbers.push(NumberRec {
            write_id: sub.write_id,
            digest: sub.digest,
            chain: sub.chain,
            verdict,
        });
        inst.frontier += 1;
    }
}

/// The result of evaluating an operation against the rows (rule 6).
pub enum Eval {
    Accepted {
        key: Vec<u8>,
        new_row: Option<Row>,
    },
    Refused(Vec<u8>),
    /// Empty or overlong ID: a packet error for the other writer (rule 7),
    /// malformed inside a submission.
    BadId,
}

/// Evaluate one parsed operation. Refusal reasons follow rule 6:
/// "a reason that depends only on the operation (its sizes and shape)
/// comes before one that depends on the rows, and within each kind the
/// order of the reason list decides." The returned vector lists every
/// reason the text allows here, chosen one first.
pub fn evaluate(rows: &Rows, parsed: &OpParse) -> Eval {
    let op = match parsed {
        OpParse::BadId => return Eval::BadId,
        OpParse::Malformed { title_too_long } => {
            // UNDECIDED 5: a title past the packet bound is both malformed
            // (4) and title too long (1); both are op-only, list order wins.
            return Eval::Refused(if *title_too_long { vec![1, 4] } else { vec![4] });
        }
        OpParse::Good(op) => op,
    };
    // UNDECIDED 15: title too long (1) is a title over the image bound 64 B.
    // It depends only on the operation, so it comes before row reasons.
    if matches!(op.kind, OpKind::Add | OpKind::Replace) && op.text.len() > MAX_TITLE_BYTES {
        return Eval::Refused(vec![1]);
    }
    // UNDECIDED 3: add creates (title, empty body); replace sets the title
    // and keeps the body; append extends the body; remove deletes the row.
    // UNDECIDED 4: replace/remove/append of an absent ID is missing note (2).
    match op.kind {
        OpKind::Add => {
            if rows.contains_key(&op.id) {
                Eval::Refused(vec![3])
            } else {
                Eval::Accepted {
                    key: op.id.clone(),
                    new_row: Some(Row {
                        title: op.text.clone(),
                        body: Vec::new(),
                    }),
                }
            }
        }
        OpKind::Replace => match rows.get(&op.id) {
            None => Eval::Refused(vec![2]),
            Some(row) => Eval::Accepted {
                key: op.id.clone(),
                new_row: Some(Row {
                    title: op.text.clone(),
                    body: row.body.clone(),
                }),
            },
        },
        OpKind::Remove => {
            if rows.contains_key(&op.id) {
                Eval::Accepted {
                    key: op.id.clone(),
                    new_row: None,
                }
            } else {
                Eval::Refused(vec![2])
            }
        }
        OpKind::Append => match rows.get(&op.id) {
            None => {
                // UNDECIDED 5: text alone over 256 B makes body-too-long
                // arguably op-only; accept either 2 or 6 here.
                if op.text.len() > MAX_BODY_BYTES {
                    Eval::Refused(vec![2, 6])
                } else {
                    Eval::Refused(vec![2])
                }
            }
            Some(row) => {
                // "The append limit applies to the resulting body's UTF-8
                // byte length." UNDECIDED 15: the limit is the image
                // body bound, 256 B.
                if row.body.len() + op.text.len() > MAX_BODY_BYTES {
                    Eval::Refused(vec![6])
                } else {
                    let mut body = row.body.clone();
                    body.extend_from_slice(&op.text);
                    Eval::Accepted {
                        key: op.id.clone(),
                        new_row: Some(Row {
                            title: row.title.clone(),
                            body,
                        }),
                    }
                }
            }
        },
    }
}
