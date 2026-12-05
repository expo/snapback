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
