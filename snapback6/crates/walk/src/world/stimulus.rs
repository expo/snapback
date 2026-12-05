use super::{Check, INCARNATION, INSTALLATION, World};
use notes_reference::{
    Action, Edit, Turn, stimulus,
    wire::{Peer, Request},
};

impl World {
    /// A variation whose target field is absent in this history is counted, not offered.
    pub(super) fn offer_request(&mut self, arg: u8) -> Check {
        let packet = self.archived.last().and_then(|original| {
            let (_, request) = Request::decode(original).ok()?;
            let first = request.entries.first()?;
            let previous = self.model.previous_chain(first.number)?;
            stimulus::request_variant(original, previous, arg)
        });
        match packet {
            Some(packet) => self.deliver_request(&packet, 0),
            None => {
                self.unoffered += 1;
                Ok(())
            }
        }
    }

    pub(super) fn offer_reply(&mut self, arg: u8) -> Check {
        let packet = self
            .last_response
            .as_ref()
            .and_then(|bytes| stimulus::reply_variant(bytes, arg));
        match packet {
            Some(packet) => {
                self.deliver_response(&packet)?;
                // A client cannot tell a moved cut or frontier from a true one; once
                // it has installed one, the walk cannot drain against the server.
                self.forged |=
                    self.last_installed && packet != *self.last_response.as_ref().unwrap();
                Ok(())
            }
            None => {
                self.unoffered += 1;
                Ok(())
            }
        }
    }

    pub(super) fn offer_envelope(&mut self, arg: u8) -> Check {
        let (request, packet) = stimulus::envelope(Peer(INCARNATION, INSTALLATION), arg);
        if request {
            let judged = self
                .model
                .delivered_request(&packet, Turn::Complete, || self.server.respond(&packet));
            crate::compare::reference(&self.judges, &judged);
            judged?;
            Ok(())
        } else {
            self.deliver_response(&packet)
        }
    }

    pub(super) fn boundary(&mut self, arg: u8) -> Check {
        let mut early = [0; 16];
        early[0] = 1;
        let mut late = [0; 16];
        late[15] = 1;
        match arg {
            0 => self.action(None, Action::Type("a".into(), String::new())),
            1 => self.action(None, Action::Type("a".into(), "x".repeat(4096))),
            2 => self.action(None, Action::Type("a".into(), "x".repeat(4097))),
            3 => self.action(Some([0; 16]), Action::Add(String::new())),
            4 => self.action(Some(late), Action::Add("late byte".into())),
            5 => self.action(Some(early), Action::Add("early byte".into())),
            6 => {
                let id = self.model.default_id(self.model.next_number() + 1);
                self.action(Some(id), Action::Add("explicit".into()))
            }
            7 => self.action(None, Action::Add("allocated".into())),
            8 => self.other(&Edit::Add(String::new(), "empty id".into())),
            9 => self.other(&Edit::Add("x".repeat(129), "long id".into())),
            10..=12 => {
                let mut id = "x".repeat(128);
                match arg {
                    11 => id.replace_range(127.., "y"),
                    12 => id.replace_range(..1, "z"),
                    _ => {}
                }
                self.other(&Edit::Add(id, format!("row {arg}")))
            }
            13..=15 => {
                let mut id = "x".repeat(128);
                match arg {
                    14 => id.replace_range(127.., "y"),
                    15 => id.replace_range(..1, "z"),
                    _ => {}
                }
                self.action(
                    None,
                    Action::Edit(Edit::Replace(id, format!("changed {arg}"))),
                )
            }
            // A title too long for a note that is missing: the operation's reason wins.
            16 => self.action(
                None,
                Action::Edit(Edit::Replace("absent".into(), "x".repeat(65))),
            ),
            17 => self.other(&Edit::Replace("absent".into(), "x".repeat(65))),
            _ => Err(format!("unknown application boundary {arg}")),
        }
    }
}
