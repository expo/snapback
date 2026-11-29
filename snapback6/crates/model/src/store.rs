use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Durability {
    Relaxed,
    Strict,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Commit {
    Known,
    UnknownPresent,
    UnknownAbsent,
    Busy,
    Full,
}

impl Commit {
    pub(crate) const ALL: [Self; 5] = [
        Self::Known,
        Self::UnknownPresent,
        Self::UnknownAbsent,
        Self::Busy,
        Self::Full,
    ];

    pub(crate) fn known(self) -> bool {
        self == Self::Known
    }

    pub(crate) fn written(self) -> bool {
        matches!(self, Self::Known | Self::UnknownPresent)
    }

    pub(crate) fn unknown(self) -> bool {
        matches!(self, Self::UnknownPresent | Self::UnknownAbsent)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) enum Recovery {
    #[default]
    DurableOnReopen,
    MayVanish,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Batch<T> {
    image: Arc<T>,
    class: Durability,
}

/// Each image is the result of one atomic batch of typed keys. The suffix
/// models which batches can disappear, including whole batches with cursors.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Store<T> {
    certified: Arc<T>,
    relaxed: Vec<Batch<T>>,
    recovery: Recovery,
}

impl<T> Store<T> {
    pub(crate) fn new(initial: T) -> Self {
        Self {
            certified: Arc::new(initial),
            relaxed: vec![],
            recovery: Recovery::default(),
        }
    }

    pub(crate) fn current(&self) -> &T {
        self.relaxed
            .last()
            .map_or(&self.certified, |batch| &batch.image)
    }

    pub(crate) fn durable(&self) -> &T {
        &self.certified
    }

    pub(crate) fn pin(&self) -> Arc<T> {
        self.relaxed
            .last()
            .map_or_else(|| self.certified.clone(), |batch| batch.image.clone())
    }

    pub(crate) fn with_recovery(mut self, recovery: Recovery) -> Self {
        self.recovery = recovery;
        self
    }

    pub(crate) fn requires_open_certification(&self) -> bool {
        self.recovery == Recovery::MayVanish
    }

    pub(crate) fn maintenance_complete(&mut self) {
        if let Some(last) = self.relaxed.pop() {
            self.certified = last.image;
            self.relaxed.clear();
        }
    }

    pub(crate) fn recovered_strict(&self) -> &T {
        self.relaxed
            .iter()
            .rev()
            .find(|batch| batch.class == Durability::Strict)
            .map_or(&self.certified, |batch| &batch.image)
    }

    pub(crate) fn commit(&mut self, batch: T, class: Durability, outcome: Commit) -> Commit {
        if !outcome.written() {
            return outcome;
        }
        let image = Arc::new(batch);
        let uncertain_barrier =
            outcome == Commit::UnknownPresent && self.recovery == Recovery::MayVanish;
        if class == Durability::Strict && !uncertain_barrier {
            self.certified = image;
            self.relaxed.clear();
        } else {
            self.relaxed.push(Batch { image, class });
        }
        outcome
    }

    pub(crate) fn relaxed_count(&self) -> usize {
        self.relaxed.len()
    }

    pub(crate) fn cut(&mut self, keep: usize) {
        assert!(keep <= self.relaxed.len());
        self.relaxed.truncate(keep);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_cut_selects_suffix_and_strict_covers_earlier_batches() {
        let mut store = Store::new((0, 0));
        store.commit((1, 1), Durability::Relaxed, Commit::Known);
        store.commit((2, 2), Durability::Relaxed, Commit::Known);
        let mut middle = store.clone();
        middle.cut(1);
        assert_eq!(*middle.current(), (1, 1));
        store.commit((2, 3), Durability::Strict, Commit::UnknownPresent);
        store.commit((3, 4), Durability::Strict, Commit::UnknownAbsent);
        store.commit((4, 4), Durability::Relaxed, Commit::UnknownPresent);
        assert_eq!(*store.current(), (4, 4));
        store.cut(0);
        assert_eq!(*store.current(), (2, 3));
    }
}
