use crate::{stub, wire};
use notes_reference::{Edit, ServerError, Turn};

/// The driver can deliver bytes, apply an independent edit or restart the server.
pub(crate) trait Doors {
    fn respond(&mut self, request: &[u8]) -> Result<Vec<u8>, ServerError>;
    fn other(&mut self, edit: &Edit) -> Result<(), ServerError>;
    fn restart(&mut self);

    fn stops(&mut self) -> Option<&mut dyn Stops> {
        None
    }
}

pub(crate) trait Stops {
    fn respond_at(&mut self, request: &[u8], turn: Turn) -> Result<Vec<u8>, ServerError>;
}

impl Doors for stub::Server {
    fn respond(&mut self, request: &[u8]) -> Result<Vec<u8>, ServerError> {
        Self::respond(self, request).map_err(server_error)
    }

    fn other(&mut self, edit: &Edit) -> Result<(), ServerError> {
        Self::other(self, wire_edit(edit)).map_err(server_error)
    }

    fn restart(&mut self) {
        // A completed stub decision is durable and there are no in-flight tasks.
    }

    fn stops(&mut self) -> Option<&mut dyn Stops> {
        Some(self)
    }
}

impl Stops for stub::Server {
    fn respond_at(&mut self, request: &[u8], turn: Turn) -> Result<Vec<u8>, ServerError> {
        let site = match turn {
            Turn::Complete => stub::Turn::Complete,
            Turn::BeforeAcknowledgement => stub::Turn::BeforeAcknowledgement,
            Turn::AfterAcknowledgement => stub::Turn::AfterAcknowledgement,
            Turn::BetweenDecisions(after) => stub::Turn::BetweenDecisions(after),
            Turn::AfterDecision => stub::Turn::AfterDecision,
            Turn::OtherBeforeSnapshot(edit) => stub::Turn::OtherBeforeSnapshot(wire_edit(&edit)),
            Turn::AfterSnapshot => stub::Turn::AfterSnapshot,
            Turn::BeforeExposure => stub::Turn::BeforeExposure,
        };
        Self::respond_at(self, request, site).map_err(server_error)
    }
}

pub(crate) struct Plain(pub stub::Server);

impl Doors for Plain {
    fn respond(&mut self, request: &[u8]) -> Result<Vec<u8>, ServerError> {
        Doors::respond(&mut self.0, request)
    }

    fn other(&mut self, edit: &Edit) -> Result<(), ServerError> {
        Doors::other(&mut self.0, edit)
    }

    fn restart(&mut self) {
        Doors::restart(&mut self.0);
    }
}

fn server_error(error: stub::Error) -> ServerError {
    match error {
        stub::Error::InvalidPacket => ServerError::InvalidPacket,
        stub::Error::WrongPeer => ServerError::WrongPeer,
        stub::Error::WrongBase => ServerError::WrongBase,
        stub::Error::TooManyChanges => ServerError::TooManyChanges,
        stub::Error::Exhausted => ServerError::Exhausted,
        stub::Error::OtherWriterRefused(reason) => ServerError::OtherWriterRefused(reason as u8),
        stub::Error::InterruptedTurn => ServerError::Interrupted,
    }
}

fn wire_edit(edit: &Edit) -> wire::Edit {
    match edit {
        Edit::Add(id, title) => wire::Edit::Add {
            id: id.clone(),
            title: title.clone(),
        },
        Edit::Replace(id, title) => wire::Edit::Replace {
            id: id.clone(),
            title: title.clone(),
        },
        Edit::Remove(id) => wire::Edit::Remove { id: id.clone() },
        Edit::Append(id, text) => wire::Edit::Append {
            id: id.clone(),
            text: text.clone(),
        },
    }
}
