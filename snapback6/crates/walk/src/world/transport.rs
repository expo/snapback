use super::{Check, SECOND_INSTALLATION, World};
use crate::wire;
use notes_reference::{Edit, Turn};
use std::collections::VecDeque;

pub(super) type Packet = Vec<u8>;

#[derive(Default)]
pub(super) struct Queue {
    pub ready: VecDeque<Packet>,
    pub late: VecDeque<Packet>,
}

impl Queue {
    pub fn event(&mut self, arg: u8) -> Option<Packet> {
        match (arg % 8) % 6 {
            0 => self.ready.pop_front(),
            1 => {
                self.ready.pop_front();
                None
            }
            2 => {
                let copy = self.ready.front()?.clone();
                self.ready.push_back(copy);
                None
            }
            3 => {
                let packet = self.ready.pop_front()?;
                self.late.push_back(packet);
                None
            }
            4 => self.late.pop_front(),
            _ => self.ready.pop_back(),
        }
    }
}

impl World {
    pub(super) fn send(&mut self, final_ack: bool) -> Check {
        let packet = self.owner.as_ref().unwrap().request();
        self.model.sent_request(
            packet
                .as_ref()
                .map(Vec::as_slice)
                .map_err(super::observations::borrow_error),
            &self.host.take_record(),
            final_ack,
        )?;
        if let Ok(packet) = packet {
            self.archived.push(packet.clone());
            self.requests.ready.push_back(packet);
        }
        Ok(())
    }

    pub(super) fn replay_packet(&mut self, arg: u8) {
        let variant = self
            .archived
            .iter()
            .rev()
            .filter_map(|bytes| request_variant(bytes, arg % 16))
            .nth(usize::from(arg / 16));
        if let Some(packet) = variant {
            self.requests.ready.push_back(packet);
        }
    }

    pub(super) fn deliver_request(&mut self, packet: &[u8], stop: u8) -> Check {
        let turn = match stop % 8 {
            0 => Turn::Complete,
            1 => Turn::BeforeAcknowledgement,
            2 => Turn::AfterAcknowledgement,
            3 => Turn::AfterDecision,
            4 => Turn::AfterSnapshot,
            5 => Turn::BeforeExposure,
            6 => Turn::BetweenDecisions(1),
            _ => Turn::OtherBeforeSnapshot(Edit::Replace(
                "a".into(),
                "other between decisions and snapshot".into(),
            )),
        };
        let result = match self.server.stops() {
            Some(stops) => self
                .model
                .delivered_request(packet, turn.clone(), || stops.respond_at(packet, turn))?,
            None => self
                .model
                .delivered_request(packet, Turn::Complete, || self.server.respond(packet))?,
        };
        if let Some(reply) = result {
            if wire::Response::decode(&reply)
                .is_ok_and(|response| response.installation != super::INSTALLATION)
            {
                return Ok(());
            }
            self.last_response = Some(reply.clone());
            self.responses.ready.push_back(reply);
        }
        Ok(())
    }

    pub(super) fn deliver_response(&mut self, packet: &[u8]) -> Check {
        let owner = self.owner.as_mut().unwrap();
        self.model.delivered_response(packet, || {
            let result = owner.install(packet).map_err(super::client_error);
            (self.host.take_record(), result)
        })?;
        if self.model.refused_rebase() {
            self.refused_rebase = Some(self.model.live_cut());
        }
        Ok(())
    }

    pub(super) fn corrupt_response(&mut self, variant: u8) {
        if let Some(packet) = self.responses.ready.front() {
            let mut packet = packet.clone();
            match variant % 4 {
                0 => packet[50] ^= 1,
                1 => packet[10] ^= 1,
                2 => packet[9] ^= 1,
                _ => {
                    packet.pop();
                }
            }
            self.responses.ready.push_front(packet);
        }
    }
}

// Transport variation preserves the original digest and chain for the changed operation.
fn request_variant(packet: &[u8], variant: u8) -> Option<Vec<u8>> {
    let mut request = wire::Request::decode(packet).ok()?;
    match variant {
        0 if request.run.len() >= 2 => {
            request.run.remove(0);
        }
        0 => return None,
        1 => request.run.first_mut()?.chain[0] ^= 1,
        2 => {}
        3 if !request.run.is_empty() => {}
        3 => return None,
        4 => {
            let operation = &mut request.run.first_mut()?.operation;
            let changed = operation
                .iter_mut()
                .skip(3)
                .rev()
                .find(|byte| byte.is_ascii_alphabetic())?;
            *changed = if *changed == b'x' { b'y' } else { b'x' };
        }
        5 => request.installation[0] ^= 1,
        6 => request.incarnation ^= 1,
        8 => {
            if request.run.is_empty() {
                return None;
            }
            request.run.truncate(1);
        }
        7 | 9 => {
            request.installation = SECOND_INSTALLATION;
            request.base = 0;
            request.ack = 0;
            request.run.truncate(1);
            let item = request.run.first_mut()?;
            item.number = 1;
            if variant == 9 {
                let changed = item
                    .operation
                    .iter_mut()
                    .skip(3)
                    .rev()
                    .find(|byte| byte.is_ascii_alphabetic())?;
                *changed = if *changed == b'x' { b'y' } else { b'x' };
                item.digest = wire::submission_digest(item.write_id, &item.operation);
            }
            item.chain = wire::chain_next(
                wire::chain_start(request.installation, request.incarnation),
                item.digest,
            );
        }
        _ => return None,
    }
    request.encode().ok()
}
