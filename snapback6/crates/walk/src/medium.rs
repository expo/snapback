use exact_store_faults::{NativeCut, NativeOp};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::MetadataExt,
    path::Path,
};

pub(crate) struct Medium {
    cut: NativeCut,
}

// Log files contain a large zero-filled allocation. Retain its length without
// keeping a separate copy of the zero tail for every torn image.
#[derive(Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct FileImage(BTreeMap<String, (usize, Vec<u8>)>);

impl FileImage {
    fn compact(image: BTreeMap<String, Vec<u8>>) -> Self {
        Self(
            image
                .into_iter()
                .map(|(name, mut bytes)| {
                    let length = bytes.len();
                    bytes.truncate(
                        bytes
                            .iter()
                            .rposition(|&byte| byte != 0)
                            .map_or(0, |at| at + 1),
                    );
                    (name, (length, bytes))
                })
                .collect(),
        )
    }

    pub fn restore(&self, root: &Path) {
        for entry in fs::read_dir(root).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                fs::remove_dir_all(entry.path()).unwrap();
            } else {
                fs::remove_file(entry.path()).unwrap();
            }
        }
        for (name, (length, bytes)) in &self.0 {
            let path = root.join(name);
            if name.ends_with('/') {
                fs::create_dir_all(path).unwrap();
            } else {
                use std::io::Write;
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                let mut file = fs::File::create(path).unwrap();
                file.write_all(bytes).unwrap();
                file.set_len(*length as u64).unwrap();
            }
        }
    }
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

    /// Units a write allocates may hold a previous owner's bytes until it is stable.
    pub fn with_previous_owner(mut self) -> Self {
        self.cut
            .previous_owner((0..1 << 20).map(|at: u32| (at % 251) as u8 | 1).collect());
        self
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
            if picked.is_none() || count <= usize::from(selection) {
                picked = Some(image);
            }
            count += 1;
        });
        FileImage::compact(picked.unwrap()).restore(root);
        count
    }

    pub fn sweep(mut self, root: &Path, ops: &[NativeOp]) -> (Vec<FileImage>, usize) {
        let mut images = BTreeSet::new();
        self.collect(root, &mut images);
        for op in ops {
            self.cut.step(op);
            if op.changes() {
                self.collect(root, &mut images);
            }
        }
        (images.into_iter().collect(), self.cut.sampled())
    }

    fn collect(&self, root: &Path, images: &mut BTreeSet<FileImage>) {
        self.cut.images(root, |image| {
            images.insert(FileImage::compact(image));
        });
    }
}
