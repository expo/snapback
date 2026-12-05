use super::{
    Check, INCARNATION, SECOND_INSTALLATION, World, actions,
    observations::{borrow_error, client_error, examine, handle_key, status},
};
use crate::{
    Client, Handle, Op,
    host::{Host, Kind, Probe},
};
use notes_reference::{Action, Edit, Model, Turn};

pub(super) struct Secondary {
    owner: Client<Probe>,
    host: Host,
    model: Model,
    handles: Vec<Handle>,
}

impl Secondary {
    fn start(kind: Kind) -> Check<Self> {
        let host = Host::new(kind);
        let (probe, stamp) = host.open().map_err(|error| error.to_string())?;
        let owner = Client::open(probe, SECOND_INSTALLATION, INCARNATION, 1);
        let trace = host.take_record();
        let mut model = Model::new(INCARNATION, SECOND_INSTALLATION);
        model.reopen(
            stamp,
            false,
            false,
            &trace,
            owner.as_ref().map(|_| ()).map_err(borrow_error),
            trace.open_fault,
        )?;
        let owner = owner.map_err(|error| format!("second open: {error:?}"))?;
        Ok(Self {
            owner,
            host,
            model,
            handles: vec![],
        })
    }

    fn check(&mut self) -> Check {
        for handle in examine(&mut self.owner, &mut self.model, &self.host, ["a"])? {
            if !self.handles.contains(&handle) {
                self.handles.push(handle);
            }
        }
        for &handle in &self.handles {
            self.model.observe_handle(
                handle_key(handle),
                status(self.owner.poll(handle)),
                &self.host.take_record(),
            )?;
        }
        Ok(())
    }

    fn submit(&mut self, mode: u8) -> Check {
        let (op, action, id) = match mode {
            1 | 3 => {
                let id = if mode == 1 { 121 } else { 1 };
                let title = actions::title(id);
                (
                    Op::Add {
                        title: title.clone(),
                    },
                    Action::Add(title),
                    [id; 16],
                )
            }
            4 => {
                let text = actions::text(2);
                (
                    Op::Append {
                        id: "a".into(),
                        text: text.clone(),
                    },
                    Action::Edit(Edit::Append("a".into(), text)),
                    [2; 16],
                )
            }
            _ => unreachable!("unknown secondary submission"),
        };
        let actual = self.owner.submit_with_write_id(op, id);
        if let Ok(handle) = actual {
            self.handles.push(handle);
        }
        self.model.action(
            Some(id),
            action,
            &self.host.take_record(),
            actual
                .map(|handle| Some(handle_key(handle)))
                .map_err(client_error),
        )
    }
}

impl World {
    pub(super) fn second(&mut self, mode: u8) -> Check {
        let mut second = self
            .second
            .take()
            .map_or_else(|| Secondary::start(self.kind), Ok)?;
        second.host.begin(self.step);
        match mode {
            0 | 2 => {
                let actual = second.owner.request();
                let bytes = second
                    .model
                    .sent_request(
                        actual.as_deref().map_err(borrow_error),
                        &second.host.take_record(),
                        false,
                    )?
                    .ok_or("second client refused to send")?;
                let judged = self
                    .model
                    .delivered_request(&bytes, Turn::Complete, || self.server.respond(&bytes));
                crate::compare::reference(&self.judges, &judged);
                let reply = judged?.ok_or("second client needs a reply")?;
                second.model.delivered_response(&reply, || {
                    let actual = second.owner.install(&reply).map_err(client_error);
                    (second.host.take_record(), actual)
                })?;
            }
            1 | 3 | 4 => second.submit(mode)?,
            5 => {
                for &handle in &self.handles {
                    second.model.observe_handle(
                        handle_key(handle),
                        status(second.owner.poll(handle)),
                        &second.host.take_record(),
                    )?;
                    let actual = second.owner.dismiss(handle).map_err(client_error);
                    second
                        .model
                        .dismiss(handle_key(handle), &second.host.take_record(), actual)?;
                }
                for &handle in &second.handles {
                    self.poll(handle)?;
                    self.dismiss(handle)?;
                }
            }
            _ => return Err(format!("unknown second client action {mode}")),
        }
        second.check()?;
        self.second = Some(second);
        Ok(())
    }
}
