//! Totality: 10,000 fixed-seed byte strings (random, and valid packets
//! with one byte changed) fed to `request` and `other` with each kind of
//! `Seen`, asserting an answer with no panic — "Every function answers
//! for every input of its type".

use crate::testutil::{INC, RunBuilder, add, append, enc_request, inst, wid};
use crate::{Judge, OtherSeen, Refusal, Seen};

/// xorshift64* with a fixed seed: deterministic across runs and machines.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn byte(&mut self) -> u8 {
        (self.next() >> 32) as u8
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % (n as u64)) as usize
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.byte()).collect()
    }
}

#[test]
fn fuzz_total_no_panic_10000_cases() {
    let mut rng = Rng(0x5EED_0000_1234_5678);
    // A pool of valid packets to mutate.
    let mut b = RunBuilder::new(INC, &inst());
    let s1 = b.sub(wid(1), add("a", "title"));
    let s2 = b.sub(wid(2), append("a", "body text"));
    let valid = [
        enc_request(INC, inst(), 0, 0, &[s1, s2]),
        enc_request(INC, inst(), 0, 0, &[]),
        add("note", "hello"),
        append("note", "more"),
    ];

    let mut judge = Judge::new(INC);
    judge.register(inst());
    judge.register([9u8; 16]);

    for i in 0..10_000usize {
        let input: Vec<u8> = if i % 2 == 0 {
            let n = rng.below(300);
            rng.bytes(n)
        } else {
            let mut v = valid[rng.below(valid.len())].clone();
            if !v.is_empty() {
                let pos = rng.below(v.len());
                let delta = rng.byte().wrapping_add(1);
                v[pos] = v[pos].wrapping_add(delta);
            }
            v
        };
        let resp_len = rng.below(300);
        let resp_bytes = rng.bytes(resp_len);
        // Every kind of Seen, in rotation.
        let request_result = match i % 6 {
            0 => judge.request(&input, Seen::Response(&resp_bytes)),
            1 => judge.request(&input, Seen::Refused(Refusal::PacketError)),
            2 => judge.request(&input, Seen::Refused(Refusal::WrongPeer)),
            3 => judge.request(&input, Seen::Refused(Refusal::WrongBase)),
            4 => judge.request(&input, Seen::Refused(Refusal::TooManyChanges)),
            _ => judge.request(&input, Seen::Stopped),
        };
        let _ = request_result; // any answer is fine; a panic is not
        let other_result = match i % 4 {
            0 => judge.other(&input, OtherSeen::Done),
            1 => judge.other(&input, OtherSeen::PacketError),
            2 => judge.other(&input, OtherSeen::Refused(1 + (i as u8 % 7))),
            _ => judge.other(&input, OtherSeen::Stopped),
        };
        let _ = other_result;
        if i % 997 == 0 {
            judge.restart();
        }
        if i % 2500 == 2499 {
            // Fresh judge mid-stream so later cases also hit young state.
            judge = Judge::new(INC);
            judge.register(inst());
            judge.register([9u8; 16]);
        }
    }
}
