use super::{Check, Event, World};
use crate::host::{Call, Stop, Trigger};

impl World {
    pub fn save_images(&mut self) -> Check<(usize, usize)> {
        for event in [
            Event::Other(0),
            Event::Send,
            Event::Request(0),
            Event::Response(0),
            Event::Type(1),
            Event::Kill,
            Event::Reopen,
        ] {
            self.event(event)?;
        }
        let baseline = self.host.capture_save();
        self.event(Event::Save(3))?;
        let (steps, images) = self.host.save_images(baseline);
        let saved = self.model.clone();
        let recovery = self.recovery;
        let granted = self.grant;
        let handles = self.handles.clone();
        let count = images.len();
        for (index, image) in images.iter().enumerate() {
            self.kill();
            self.model = saved.clone();
            self.recovery = recovery;
            self.grant = granted;
            self.handles.clone_from(&handles);
            self.host.restore_file_image(image);
            self.power = true;
            self.host.begin(self.step + 1);
            let checked = (|| {
                self.open(false)?;
                if self.owner.is_none() {
                    return Err("power-cut image did not reopen".into());
                }
                self.observe()?;
                self.host.cuts_opened += 1;
                self.certify()?;
                self.observe()?;
                self.send(false)?;
                Ok::<(), String>(())
            })();
            checked.map_err(|reason| format!("Save image {index}/{count}: {reason}"))?;
        }
        Ok((steps, count))
    }

    pub fn provisional_reopen(&mut self) -> Check {
        let prior = self.host.save_memory_image();
        self.host.arm(Trigger {
            call: Call::Commit,
            skip: 0,
            stop: Stop::ProvisionalCommit,
        });
        self.event(Event::Add(129))?;
        self.event(Event::Reopen)?;
        self.event(Event::Read)?;

        // A readable open may lose its provisional tail before certification.
        self.kill();
        self.host.restore_memory_image(&prior);
        self.recover_cut()?;
        self.event(Event::Certify)?;
        self.event(Event::Add(129))?;
        self.drain(|_| {})
    }
}
