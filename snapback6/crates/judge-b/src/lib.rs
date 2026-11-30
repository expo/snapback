//! A judge of the server's door of `WIRE.md`, written from that text alone.
//!
//! The suite shows the judge everything it can see of a server, in the order it happened:
//! the installations the server was told of, each request's bytes with what came back,
//! each change by another writer with what came back, and each restart. After each step
//! the judge says whether `WIRE.md` allows what the server did.

mod judge;
mod model;
mod other;
mod packet;

#[cfg(test)]
mod tests_bounds;
#[cfg(test)]
mod tests_dishonest;
#[cfg(test)]
mod tests_dishonest2;
#[cfg(test)]
mod tests_fuzz;
#[cfg(test)]
mod tests_rules;
#[cfg(test)]
mod testutil;

/// What came back from the server for one request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Seen<'a> {
    /// A response packet, as bytes.
    Response(&'a [u8]),
    /// The exchange refused the request without a response packet.
    Refused(Refusal),
    /// The server stopped before anything came back. The suite knows nothing more.
    Stopped,
}

/// A refusal the in-process exchange returns outside a response packet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    PacketError,
    WrongPeer,
    WrongBase,
    TooManyChanges,
}

/// What came back from the server for one change by another writer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OtherSeen {
    /// The change was taken.
    Done,
    /// The change was refused as a packet error.
    PacketError,
    /// The change was refused with this reason of `WIRE.md`'s list.
    Refused(u8),
    /// The server stopped before anything came back.
    Stopped,
}

/// The judge's record of one server's visible history.
pub struct Judge {
    inner: judge::Inner,
}

impl Judge {
    /// A fresh server of this incarnation, at cut 0, told of no installation.
    pub fn new(incarnation: u64) -> Self {
        Judge {
            inner: judge::Inner::new(incarnation),
        }
    }

    /// The server was told of this installation.
    pub fn register(&mut self, installation: [u8; 16]) {
        self.inner.register(installation);
    }

    /// These request bytes were delivered and `seen` came back. `Ok` when the rules allow
    /// it; otherwise the rule that does not, by its number, and why.
    pub fn request(&mut self, bytes: &[u8], seen: Seen<'_>) -> Result<(), String> {
        self.inner.request(bytes, seen)
    }

    /// Another writer asked for this change, given as the bytes of an Operation record,
    /// and `seen` came back. `Ok` when the rules allow it.
    pub fn other(&mut self, operation: &[u8], seen: OtherSeen) -> Result<(), String> {
        self.inner.other(operation, seen)
    }

    /// The server process restarted.
    pub fn restart(&mut self) {
        self.inner.restart();
    }
}
