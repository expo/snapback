use std::rc::Rc;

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
}

impl Commit {
    pub(crate) const ALL: [Self; 3] = [Self::Known, Self::UnknownPresent, Self::UnknownAbsent];

    pub(crate) fn known(self) -> bool {
        self == Self::Known
    }
}

/// Each image is the result of one atomic batch of typed keys. The suffix
/// models which batches can disappear, including whole batches with cursors.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Store<T> {
    strict: Rc<T>,
    relaxed: Vec<Rc<T>>,
}

impl<T> Store<T> {
    pub(crate) fn new(initial: T) -> Self {
        Self {
            strict: Rc::new(initial),
            relaxed: vec![],
        }
    }

    pub(crate) fn current(&self) -> &T {
        self.relaxed.last().unwrap_or(&self.strict)
    }

    pub(crate) fn durable(&self) -> &T {
        &self.strict
    }

    pub(crate) fn commit(&mut self, batch: T, durability: Durability, outcome: Commit) {
        if outcome == Commit::UnknownAbsent {
            return;
        }
        match durability {
            Durability::Relaxed => self.relaxed.push(Rc::new(batch)),
            Durability::Strict => {
                self.strict = Rc::new(batch);
                self.relaxed.clear();
            }
        }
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
