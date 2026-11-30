use crate::{
    Check, ClientError, Model, StoreTrace, Verdict,
    image::{Change, CommitResult},
    observations::compare,
    wire::Reply,
};

impl Model {
    pub fn delivered_response(
        &mut self,
        bytes: &[u8],
        observe: impl FnOnce() -> (StoreTrace, Result<(), ClientError>),
    ) -> Check {
        let (image, expected) = match self.writable().and_then(|()| self.install(bytes)) {
            Ok(image) => (image, Ok(())),
            Err(error) => (None, Err(error)),
        };
        let before = self.image();
        let refused_rebase = image.as_ref().is_some_and(|change| {
            let next = &change.image;
            before.pending().len() == 2
                && next.frontier == before.frontier + 1
                && next.refusals.contains_key(&next.frontier)
                && before.confirmed != next.confirmed
        });
        let (store, actual) = observe();
        self.images.apply(image, &store)?;
        self.refused_rebase = refused_rebase
            && store
                .commits
                .iter()
                .any(|call| call.result == CommitResult::Returned);
        let result = self.result_after_store(expected, &store, false);
        compare("install", result, actual)
    }

    fn install(&self, bytes: &[u8]) -> Result<Option<Change>, ClientError> {
        use ClientError::*;
        let (peer, reply) = Reply::decode(bytes).map_err(|_| InvalidWire)?;
        if peer != self.peer {
            return Err(WrongPeer);
        }
        let current = self.image();
        if reply.cut < current.cut {
            return Ok(None);
        }
        if reply.tag == 2
            || reply.frontier < current.frontier
            || current.chain(reply.frontier, self.peer) != Some(reply.chain)
        {
            return Err(ChainMismatch);
        }
        if reply.tag == 1 {
            return Err(Gap);
        }
        if reply.base > current.cut {
            return Err(InvalidResponse);
        }
        if reply.cut == current.cut {
            return if reply.frontier == current.frontier {
                Ok(None)
            } else {
                Err(InvalidResponse)
            };
        }
        let mut next = current.clone();
        let mut strict = false;
        for number in current.frontier + 1..=reply.frontier {
            let (_, verdict) = reply
                .outcomes
                .iter()
                .find(|(n, _)| *n == number)
                .ok_or(InvalidResponse)?;
            let id = next.admissions[(number - 1) as usize].edit.id();
            if *verdict == Verdict::Wrote
                && reply
                    .images
                    .binary_search_by(|(image, _)| image.as_str().cmp(id))
                    .is_err()
            {
                return Err(InvalidResponse);
            }
            if let Verdict::Refused(reason) = verdict {
                strict = true;
                next.refusals.insert(number, *reason);
            }
        }
        for (id, row) in reply.images {
            if let Some(row) = row {
                next.confirmed.insert(id, row);
            } else {
                next.confirmed.remove(&id);
            }
        }
        next.cut = reply.cut;
        next.frontier = reply.frontier;
        Ok(Some(Change {
            image: next,
            strict,
        }))
    }
}
