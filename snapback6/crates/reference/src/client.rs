use crate::{
    Check, Edit, Row, Rows, Turn, Verdict, WriteId, require,
    server::Server,
    wire::{Entry, Peer, Reply, Request},
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug)]
pub enum Action {
    Add(String),
    Edit(Edit),
    Type(String, String),
    Save(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Commit {
    NoCall,
    Refused,
    Returned { image: u64, strict: bool },
    Lost { image: u64, barrier: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Unknown,
    NotSaved,
    Pending,
    Accepted,
    Refused(u8),
}

#[derive(Debug, Eq, PartialEq)]
pub struct ViewRow {
    pub id: String,
    pub row: Row,
    pub pending: bool,
}

#[derive(Clone)]
struct Saved {
    attempt: u64,
    edit: Edit,
    entry: Entry,
}

#[derive(Clone, Default)]
struct Image {
    cut: u64,
    frontier: u64,
    ack: u64,
    confirmed: Rows,
    drafts: BTreeMap<String, String>,
    admissions: Vec<Saved>,
    verdicts: BTreeMap<u64, Verdict>,
}

impl Image {
    fn pending(&self) -> &[Saved] {
        &self.admissions[self.frontier as usize..]
    }

    fn chain(&self, frontier: u64, peer: Peer) -> Option<crate::Chain> {
        if frontier == 0 {
            Some(peer.origin())
        } else {
            self.admissions
                .get((frontier - 1) as usize)
                .map(|saved| saved.entry.chain)
        }
    }

    fn window(&self) -> Vec<ViewRow> {
        let mut shown = self.confirmed.clone();
        let mut pending = BTreeSet::new();
        for saved in self.pending() {
            if saved.edit.apply(&mut shown, false) == Verdict::Wrote {
                pending.insert(saved.edit.id());
            }
        }
        shown
            .into_iter()
            .map(|(id, row)| ViewRow {
                pending: pending.contains(id.as_str()),
                id,
                row,
            })
            .collect()
    }
}

pub struct Model {
    peer: Peer,
    server: Server,
    packets: BTreeMap<Vec<u8>, Reply>,
    images: Vec<(u64, Image)>,
    durable: usize,
    uncertain_image: bool,
    attempts: Vec<u64>,
    candidate: Option<u64>,
}

impl Model {
    pub fn new(incarnation: u64, installation: [u8; 16]) -> Self {
        Self {
            peer: Peer(incarnation, installation),
            server: Server::new(),
            packets: BTreeMap::new(),
            images: vec![(0, Image::default())],
            durable: 0,
            uncertain_image: false,
            attempts: vec![],
            candidate: None,
        }
    }

    fn image(&self) -> &Image {
        &self.images.last().unwrap().1
    }

    pub fn action(&mut self, attempt: u64, id: WriteId, action: Action, result: Commit) -> Check {
        let mut next = self.image().clone();
        let number = next.admissions.len() as u64 + 1;
        let edit = match action {
            Action::Type(note, text) => {
                next.drafts.insert(note, text);
                return self.commit(Some((next, true)), result);
            }
            Action::Add(title) => Edit::Add(format!("note-{number:016x}"), title),
            Action::Edit(edit) => edit,
            Action::Save(note) => {
                let Some(text) = next.drafts.remove(&note) else {
                    self.attempts.push(attempt);
                    if matches!(result, Commit::Lost { .. }) {
                        self.candidate = Some(attempt);
                        return Ok(());
                    }
                    return self.commit(None, result);
                };
                Edit::Append(note, text)
            }
        };
        self.attempts.push(attempt);
        if matches!(result, Commit::Lost { .. }) {
            self.candidate = Some(attempt);
        }
        let previous = next.chain(number - 1, self.peer).unwrap();
        let entry = Entry::new(number, id, &edit, previous);
        next.admissions.push(Saved {
            attempt,
            edit,
            entry,
        });
        self.commit(Some((next, true)), result)
    }

    pub fn other(&mut self, edit: &Edit) -> bool {
        !matches!(self.server.other(edit), Verdict::Refused(_))
    }

    pub fn sent_request(&self, actual: Option<&[u8]>) -> Check {
        let image = self.image();
        let expected = Request {
            base: image.cut,
            ack: image.ack,
            entries: image
                .pending()
                .iter()
                .map(|saved| saved.entry.clone())
                .collect(),
        };
        require(
            actual == Some(expected.encode(self.peer).as_slice()),
            || {
                let got = actual.map(|bytes| Request::decode(bytes, self.peer));
                format!(
                    "request owed base {} ack {} run {:?}, got {:?}",
                    expected.base,
                    expected.ack,
                    expected
                        .entries
                        .iter()
                        .map(|item| item.number)
                        .collect::<Vec<_>>(),
                    got.map(|decoded| decoded.map(|r| (
                        r.base,
                        r.ack,
                        r.entries.iter().map(|i| i.number).collect::<Vec<_>>()
                    )))
                )
            },
        )
    }

    pub fn delivered_request(
        &mut self,
        packet: &[u8],
        turn: Turn,
        respond: impl FnOnce() -> Option<Vec<u8>>,
    ) -> Check<Option<Vec<u8>>> {
        let expected = self.server.reply(self.peer, packet, turn);
        let actual = respond();
        match (expected, actual) {
            (Err(_) | Ok(None), None) => Ok(None),
            (Ok(Some(reply)), Some(bytes)) if bytes == reply.encode(self.peer) => {
                self.packets.insert(bytes.clone(), reply);
                Ok(Some(bytes))
            }
            (expected, actual) => Err(format!(
                "server response differs: expected {}, got {}",
                expected.map_or_else(
                    |error| error,
                    |reply| super::wire::describe(
                        reply.as_ref().map(|r| r.encode(self.peer)).as_deref()
                    )
                ),
                super::wire::describe(actual.as_deref())
            )),
        }
    }

    pub fn delivered_response(&mut self, bytes: &[u8], result: Commit) -> Check {
        let next = self
            .packets
            .get(bytes)
            .and_then(|reply| self.install(reply));
        self.commit(next, result)
    }

    fn install(&self, reply: &Reply) -> Option<(Image, bool)> {
        let mut image = self.image().clone();
        if reply.tag != 0
            || reply.cut <= image.cut
            || reply.base > image.cut
            || reply.frontier < image.frontier
            || image.chain(reply.frontier, self.peer) != Some(reply.chain)
        {
            return None;
        }
        for (id, row) in &reply.images {
            if let Some(row) = row {
                image.confirmed.insert(id.clone(), row.clone());
            } else {
                image.confirmed.remove(id);
            }
        }
        let mut strict = false;
        for number in image.frontier + 1..=reply.frontier {
            let (_, verdict) = reply.outcomes.iter().find(|(n, _)| *n == number)?;
            image.verdicts.insert(number, *verdict);
            strict |= matches!(verdict, Verdict::Refused(_));
        }
        image.cut = reply.cut;
        image.frontier = reply.frontier;
        Some((image, strict))
    }

    fn commit(&mut self, next: Option<(Image, bool)>, host: Commit) -> Check {
        let Some((mut next, strict)) = next else {
            return require(matches!(host, Commit::NoCall | Commit::Refused), || {
                format!("unexpected store commit {host:?}")
            });
        };
        if host == Commit::Refused {
            return Ok(());
        }
        if strict {
            next.ack = next.frontier;
        }
        let stamp = match host {
            Commit::Returned {
                image,
                strict: actual,
            } => {
                require(strict == actual, || {
                    format!("expected strict={strict} at store boundary {image}, got {actual}")
                })?;
                image
            }
            Commit::Lost { image, .. } => image,
            _ => return Err("required store commit did not occur".into()),
        };
        self.images.push((stamp, next));
        self.uncertain_image = matches!(host, Commit::Lost { .. });
        if strict
            && matches!(
                host,
                Commit::Returned { .. } | Commit::Lost { barrier: true, .. }
            )
        {
            self.durable = self.images.len() - 1;
        }
        Ok(())
    }

    pub fn reopen(&mut self, stamp: u64, power: bool) -> Check {
        let Some(index) = self.images.iter().position(|(id, _)| *id == stamp) else {
            return Err(format!("store recovered unknown boundary {stamp}"));
        };
        let readable = self.images.len() - 1 - usize::from(self.uncertain_image);
        require(
            index >= self.durable && (power || index >= readable),
            || format!("store recovered boundary {stamp} before its durable or readable prefix"),
        )?;
        self.images.truncate(index + 1);
        self.uncertain_image = false;
        // A successful native reopen certifies its physical image. It does not change
        // the logical acknowledgement in the recovered protocol header.
        self.durable = index;
        Ok(())
    }

    pub fn certify(&mut self) {
        self.candidate = None;
    }

    pub fn check_admission(&self, attempt: u64, got_handle: bool, host: Commit) -> Check {
        let saved = matches!(host, Commit::Returned { .. });
        require(saved == got_handle, || {
            format!("attempt {attempt} returned saved={got_handle} after {host:?}")
        })
    }

    fn expected(&self, attempt: u64) -> Status {
        if self.candidate == Some(attempt) {
            return Status::Unknown;
        }
        let image = self.image();
        let Some(saved) = image
            .admissions
            .iter()
            .find(|saved| saved.attempt == attempt)
        else {
            return Status::NotSaved;
        };
        match image.verdicts.get(&saved.entry.number) {
            None => Status::Pending,
            Some(Verdict::Refused(reason)) => Status::Refused(*reason),
            Some(_) => Status::Accepted,
        }
    }

    pub fn observe_window(&self, notes: &[ViewRow]) -> Check {
        let expected = self.image().window();
        require(notes == expected, || {
            format!("window expected {expected:?}, got {notes:?}")
        })
    }

    pub fn observe_draft(&self, note: &str, text: Option<&str>) -> Check {
        let expected = self.image().drafts.get(note).map(String::as_str);
        require(text == expected, || {
            format!("draft {note} expected {expected:?}, got {text:?}")
        })
    }

    pub fn observe_handle(&self, attempt: u64, actual: Status) -> Check {
        let expected = self.expected(attempt);
        require(actual == expected, || {
            format!("handle {attempt} expected {expected:?}, got {actual:?}")
        })
    }

    pub fn quiet(&self) -> Check {
        let image = self.image();
        require(
            image.confirmed == self.server.rows
                && image.cut == self.server.cut
                && image.pending().is_empty()
                && self.candidate.is_none()
                && self.attempts.iter().all(|&attempt| {
                    !matches!(self.expected(attempt), Status::Unknown | Status::Pending)
                }),
            || {
                format!(
                    "drain left pending work or divergent rows at client/server cuts {}/{}",
                    image.cut, self.server.cut
                )
            },
        )
    }
}
