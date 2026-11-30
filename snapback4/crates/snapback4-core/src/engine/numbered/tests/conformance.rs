use super::*;
use notes_reference::{
    Verdict, stimulus,
    wire::{Entry, Peer, Reply as JudgeReply, Request as JudgeRequest},
};

mod bounds;
mod fixed;

const ALICE_PEER: Peer = Peer(INCARNATION, ALICE);
const BOB_PEER: Peer = Peer(INCARNATION, BOB);

struct History {
    doors: RealDoors<'static>,
    model: Model,
    _directory: Directory,
}

impl History {
    fn new() -> Self {
        let directory = Directory::new();
        Self {
            doors: RealDoors::at(&directory),
            model: Model::new(INCARNATION, ALICE),
            _directory: directory,
        }
    }

    fn register_bob(&mut self) {
        self.doors.server().register(BOB).unwrap();
        self.model.register_installation(BOB);
    }

    fn restart(&mut self) {
        self.doors.restart();
    }

    fn other(&mut self, edit: &OtherEdit, expected: Result<(), ServerError>) {
        let before = self.doors.changes();
        let judged = self.model.other(edit, || {
            let actual = self.doors.other(edit);
            assert_eq!(actual, expected, "other writer: {edit:?}");
            actual
        });
        judged.unwrap_or_else(|why| panic!("other writer {edit:?}: {why}"));
        if expected.is_err() {
            assert_eq!(self.doors.changes(), before);
        }
    }

    fn exchange(&mut self, context: &str, request: &[u8]) -> Result<JudgeReply, ServerError> {
        let before = self.doors.changes();
        let mut answer = None;
        let judged = self.model.delivered_request(request, Turn::Complete, || {
            let actual = self.doors.respond(request);
            answer = Some(actual.clone());
            actual
        });
        let actual = answer.unwrap();
        let canonical = judged.unwrap_or_else(|why| match &actual {
            Ok(reply) => panic!(
                "{context}: {why}; request {}; reply {}",
                preview(request),
                preview(reply)
            ),
            Err(error) => panic!("{context}: {why}; request {}; {error:?}", preview(request)),
        });
        match actual {
            Ok(bytes) => {
                assert_eq!(canonical.as_deref(), Some(bytes.as_slice()), "{context}");
                let (_, reply) = JudgeReply::decode(&bytes).unwrap();
                if reply.tag != 0 {
                    assert_eq!(self.doors.changes(), before, "{context}");
                }
                Ok(reply)
            }
            Err(error) => {
                assert!(canonical.is_none(), "{context}");
                // Bounds can roll back tentative writes, which SQLite counts
                // even though they did not commit. Check those cases by replay.
                if error != ServerError::TooManyChanges {
                    assert_eq!(self.doors.changes(), before, "{context}");
                }
                Err(error)
            }
        }
    }

    fn sync(&mut self, context: &str, request: &[u8]) -> JudgeReply {
        let reply = self.exchange(context, request).unwrap();
        assert_eq!(reply.tag, 0, "{context}");
        reply
    }

    fn poll(&mut self, peer: Peer, base: u64, ack: u64) -> JudgeReply {
        self.sync("poll", &request(peer, base, ack, []))
    }
}

fn preview(bytes: &[u8]) -> String {
    if bytes.len() <= 384 {
        format!("{bytes:02x?}")
    } else {
        format!("{:02x?} ({} bytes total)", &bytes[..133], bytes.len())
    }
}

fn request(peer: Peer, base: u64, ack: u64, entries: impl Into<Vec<Entry>>) -> Vec<u8> {
    JudgeRequest {
        base,
        ack,
        entries: entries.into(),
    }
    .encode(peer)
}

fn two_adds() -> [Entry; 2] {
    // Event::Add(1) and Event::Add(2) in the walk use these explicit IDs.
    let add = |number: u8, previous| {
        let id = [number; 16];
        Entry::new(
            u64::from(number),
            id,
            &OtherEdit::Add(
                format!("note-{:032x}", u128::from_be_bytes(id)),
                format!("title {number}"),
            ),
            previous,
        )
    };
    let first = add(1, ALICE_PEER.origin());
    let second = add(2, first.chain);
    [first, second]
}

#[test]
fn numbered_reference_request_variants_on_decided_run() {
    let expected = [
        Ok(2),
        Err(ServerError::InvalidPacket),
        Ok(0),
        Err(ServerError::WrongBase),
        Err(ServerError::WrongBase),
        Err(ServerError::WrongBase),
        Err(ServerError::WrongPeer),
        Err(ServerError::WrongPeer),
        Err(ServerError::WrongPeer),
        Ok(0),
        Ok(1),
        Ok(1),
        Ok(2),
        Ok(2),
        Ok(2),
        Ok(2),
        Ok(2),
        Err(ServerError::InvalidPacket),
        Err(ServerError::InvalidPacket),
    ];
    assert_eq!(expected.len(), usize::from(stimulus::REQUEST_VARIANTS));
    for (variant, expected) in (0..stimulus::REQUEST_VARIANTS).zip(expected) {
        let mut history = History::new();
        history.other(&OtherEdit::Add("a".into(), "note".into()), Ok(()));
        let [first, second] = two_adds();
        let chain = second.chain;
        let archived = request(ALICE_PEER, 0, 0, [first, second]);
        let baseline = history.sync("archived run", &archived);
        assert_eq!((baseline.cut, baseline.frontier), (3, 2));
        history.restart();
        let previous = history.model.previous_chain(1).unwrap();
        let packet = stimulus::request_variant(&archived, previous, variant).unwrap();
        let label = format!("decided run variation {variant}");
        let reply = history.exchange(&label, &packet);
        assert_eq!(
            reply.as_ref().map(|reply| reply.tag).map_err(|e| *e),
            expected,
            "{label}"
        );
        if let Ok(reply) = reply {
            assert_eq!((reply.cut, reply.frontier, reply.chain), (3, 2, chain));
            if reply.tag != 0 {
                assert!(reply.images.is_empty() && reply.outcomes.is_empty());
            }
        }
        assert_eq!(history.poll(ALICE_PEER, 0, 0), baseline, "{label}");
    }
}

#[test]
fn numbered_reference_request_variants_before_first_delivery() {
    for variant in [4, 12, 13, 14] {
        let mut history = History::new();
        let baseline = history.poll(ALICE_PEER, 0, 0);
        let archived = request(ALICE_PEER, 0, 0, two_adds());
        history.restart();
        let previous = history.model.previous_chain(1).unwrap();
        let packet = stimulus::request_variant(&archived, previous, variant).unwrap();
        let label = format!("fresh run variation {variant}");
        let answer = history.exchange(&label, &packet);
        match variant {
            4 => assert_eq!(answer, Err(ServerError::WrongBase)),
            12 => {
                let reply = answer.unwrap();
                assert_eq!((reply.tag, reply.cut, reply.frontier), (2, 0, 0));
            }
            13 | 14 => {
                let reply = answer.unwrap();
                let changed = variant == 13;
                let verdict = if changed {
                    Verdict::Wrote
                } else {
                    Verdict::Refused(4)
                };
                assert_eq!((reply.cut, reply.frontier), (2, 2));
                assert_eq!(reply.images.len(), if changed { 2 } else { 1 });
                assert_eq!(reply.outcomes, [(1, verdict), (2, Verdict::Wrote)]);
                assert_eq!(history.poll(ALICE_PEER, 0, 0), reply);
                continue;
            }
            _ => unreachable!(),
        }
        assert_eq!(history.poll(ALICE_PEER, 0, 0), baseline);
    }
}

#[test]
fn numbered_reference_request_envelopes() {
    let mut server_variants = Vec::new();
    for variant in 0..stimulus::ENVELOPES {
        let (server, packet) = stimulus::envelope(ALICE_PEER, variant);
        if !server {
            continue;
        }
        server_variants.push(variant);
        let mut history = History::new();
        let opening = history.poll(ALICE_PEER, 0, 0);
        history.restart();
        let label = format!("request envelope {variant}");
        let answer = history.exchange(&label, &packet);
        if variant == 0 {
            let reply = answer.unwrap();
            assert_eq!((reply.tag, reply.cut, reply.frontier), (0, 64, 64));
            assert!(reply.images.is_empty());
            assert_eq!(
                reply.outcomes,
                (1..=64)
                    .map(|number| (number, Verdict::Unchanged))
                    .collect::<Vec<_>>()
            );
            history.restart();
            assert_eq!(history.sync("replay 64 entries", &packet), reply);
        } else {
            assert_eq!(answer, Err(ServerError::InvalidPacket), "{label}");
            assert_eq!(history.poll(ALICE_PEER, 0, 0), opening);
        }
    }
    assert_eq!(server_variants, [0, 1, 6, 7]);
}
