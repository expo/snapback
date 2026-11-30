use super::{Check, INCARNATION, INSTALLATION, World};
use notes_reference::{
    Action, Edit, Turn, stimulus,
    wire::{Peer, Request},
};

impl World {
    pub(super) fn offer_request(&mut self, arg: u8) -> Check {
        let original = self
            .archived
            .last()
            .ok_or("request variation needs a request")?;
        let (_, request) = Request::decode(original)?;
        let first = request
            .entries
            .first()
            .ok_or("request variation needs an entry")?;
        let previous = self
            .model
            .previous_chain(first.number)
            .ok_or("missing prior chain")?;
        let packet = stimulus::request_variant(original, previous, arg)
            .ok_or("request variation needs its target field")?;
        self.deliver_request(&packet, 0)
    }

    pub(super) fn offer_reply(&mut self, arg: u8) -> Check {
        let bytes = self
            .last_response
            .as_ref()
            .ok_or("reply variation needs a response")?;
        let packet =
            stimulus::reply_variant(bytes, arg).ok_or("reply variation needs its target field")?;
        self.deliver_response(&packet)
    }

    pub(super) fn offer_envelope(&mut self, arg: u8) -> Check {
        let (request, packet) = stimulus::envelope(Peer(INCARNATION, INSTALLATION), arg);
        if request {
            self.model
                .delivered_request(&packet, Turn::Complete, || self.server.respond(&packet))?;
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
            _ => Err(format!("unknown application boundary {arg}")),
        }
    }
}
