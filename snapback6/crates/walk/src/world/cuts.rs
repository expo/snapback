use super::{Check, Event, World};
use crate::host::{Call, Stop, Trigger};

impl World {
    /// Returns the changing file steps, the distinct images opened, and the
    /// searches the file model sampled rather than enumerated.
    pub fn save_images(&mut self) -> Check<(usize, usize, usize)> {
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
        let (steps, images, sampled) = self.host.save_images(baseline);
        // No byte of the walk is in the Save's batch, so an image is placed before
        // or after the Save by the app's own reads; the listing then judges it.
        self.save_sides = Some(("a".into(), self.step));
        let saved = self.model.clone();
        let granted = self.grant;
        let handles = self.handles.clone();
        let count = images.len();
        for (index, image) in images.iter().enumerate() {
            self.kill();
            self.model = saved.clone();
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
        self.save_sides = None;
        Ok((steps, count, sampled))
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
