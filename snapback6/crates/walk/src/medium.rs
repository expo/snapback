use exact_store_faults::{NativeCut, NativeOp};
use std::{fs, os::unix::fs::MetadataExt, path::Path};

pub(crate) struct Medium {
    cut: NativeCut,
}

impl Medium {
    pub fn at(root: &Path) -> Self {
        let mut cut = NativeCut::default();
        let mut dirs = vec![root.to_owned()];
        while let Some(dir) = dirs.pop() {
            let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(Result::unwrap).collect();
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    cut.folder(path.clone());
                    dirs.push(path);
                } else {
                    cut.existing(
                        path.clone(),
                        entry.metadata().unwrap().ino(),
                        fs::read(path).unwrap(),
                    );
                }
            }
        }
        Self { cut }
    }

    pub fn step(&mut self, operations: &[NativeOp]) {
        for op in operations {
            self.cut.step(op);
        }
    }

    pub fn power_cut(&self, root: &Path, selection: u8) -> usize {
        let mut count = 0;
        let mut picked = None;
        self.cut.images(root, |image| {
            // Index zero tries the earliest enumerated image. Other choices sample
            // further byte, truncate and directory histories from the same prefix.
            if picked.is_none() || count <= usize::from(selection) {
                picked = Some(image);
            }
            count += 1;
        });
        for entry in fs::read_dir(root).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                fs::remove_dir_all(entry.path()).unwrap();
            } else {
                fs::remove_file(entry.path()).unwrap();
            }
        }
        for (name, bytes) in picked.unwrap() {
            let path = root.join(&name);
            if name.ends_with('/') {
                fs::create_dir_all(path).unwrap();
            } else {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, bytes).unwrap();
            }
        }
        count
    }
}
