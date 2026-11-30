use exact_store_api::{Batch, Durability, Range, Refusal, Space, Store, Value};

pub(super) struct StoreCalls<S> {
    inner: S,
    pub unknown_commit: bool,
}

impl<S> StoreCalls<S> {
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            unknown_commit: false,
        }
    }
}

impl<S: Store> Store for StoreCalls<S> {
    fn get(&self, key: &[u8]) -> Result<Option<Value>, Refusal> {
        self.inner.get(key)
    }

    fn get_many(&self, keys: &[&[u8]]) -> Result<Vec<Option<Value>>, Refusal> {
        self.inner.get_many(keys)
    }

    fn range(
        &self,
        range: Range<'_>,
        visit: &mut dyn FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<(), Refusal> {
        self.inner.range(range, visit)
    }

    fn commit(&mut self, batch: &Batch, durability: Durability) -> Result<(), Refusal> {
        let result = self.inner.commit(batch, durability);
        self.unknown_commit = matches!(result, Err(Refusal::HostFailure(_)));
        result
    }

    fn maintain(&mut self) -> Result<bool, Refusal> {
        self.inner.maintain()
    }

    fn space(&self) -> Result<Space, Refusal> {
        self.inner.space()
    }
}
