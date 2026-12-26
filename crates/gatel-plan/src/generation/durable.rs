//! Staged publication for hosts with a durable configuration store.
use super::*;
use crate::publication::{PublishGuard, PublishRuntime};

impl<R: PublishRuntime> GenerationStore<R> {
    /// Avoid waiting on a durable writer on an async executor thread.
    pub fn try_seal(&self) -> bool {
        let Ok(_admission) = self.writers.try_lock() else {
            return false;
        };
        let Ok(mut state) = self.state.try_write() else {
            return false;
        };
        state.sealed = true;
        true
    }

    /// Prepare against a private source union. Serialize the persistence
    /// callback with other writers only after preparation, and never hold
    /// a generation lock across I/O. Readers continue to see the old state.
    /// The callback must not reenter any mutation on this store.
    pub fn attempt_durable_if<'a>(
        &self,
        expected: &Version,
        snapshot: impl Into<Submission<'a>>,
        registry: &Registry,
        refresh: bool,
        prepare: impl FnOnce(Preparation<'_, R>) -> Result<R, String>,
        persist: impl FnOnce(&ConfigurationCapture<R>) -> Result<(), SourceWriteError>,
    ) -> Result<Outcome, SourceWriteError> {
        let staged = {
            let base = self.read();
            Self {
                staged: true,
                writers: Default::default(),
                source_limit: self.source_limit,
                allowed_sources: self.allowed_sources.clone(),
                state: RwLock::new(State {
                    sealed: base.sealed,
                    boot_id: base.boot_id,
                    generation: base.generation,
                    current: base.current.clone(),
                    head: base.head.clone(),
                    intent: base.intent.clone(),
                    accepted: base.accepted.clone(),
                    last_failure: base.last_failure.clone(),
                    source_failures: base.source_failures.clone(),
                }),
            }
        };
        let outcome = staged
            .attempt_conditionally(snapshot, registry, Some(expected), refresh, prepare)
            .map_err(SourceWriteError::Conflict)?;
        if matches!(outcome, Outcome::Stale(_)) {
            return Ok(outcome);
        }
        let capture = staged.capture_configuration();
        let next = staged.state.into_inner().unwrap_or_else(|p| p.into_inner());
        let writer = self.writers.lock().unwrap_or_else(|p| p.into_inner());
        // A previous writer can be holding the state lock after releasing
        // admission. This read observes its completed mutation.
        let status = self.status();
        let actual = status.version();
        if &actual != expected {
            return Err(SourceWriteError::Conflict(Conflict { actual }));
        }
        if self.is_sealed() {
            return Ok(Outcome::Stale(StaleReason::Sealed));
        }
        if capture.committed().is_some() {
            persist(&capture)?;
        }
        let publish = capture.committed().filter(|c| c.number != expected.generation);
        let mut live = self.state.write().unwrap_or_else(|p| p.into_inner());
        let publication = publish.map(|c| c.runtime.begin_publication());
        let retired = std::mem::replace(&mut *live, next);
        drop(live);
        publication.published();
        drop(writer);
        if let Some(c) = publish {
            c.runtime.finish_publication();
        }
        drop(retired);
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{prepare_ok, registry, snapshot, store};
    use super::*;

    #[test]
    fn readers_see_old_state_until_persistence_succeeds_and_failure_allows_retry() {
        let live = store();
        let registry = registry();
        live.attempt(&snapshot(1, "old", 8080), &registry, prepare_ok);
        let expected = live.status().version();
        let old = live.current().unwrap();
        for fail in [true, false] {
            let result = live.attempt_durable_if(
                &expected,
                &snapshot(2, "next", 8080),
                &registry,
                false,
                prepare_ok,
                |candidate| {
                    assert_eq!(candidate.committed().unwrap().number.number(), 2);
                    assert_eq!(live.status().version(), expected);
                    assert!(std::sync::Arc::ptr_eq(&old, &live.current().unwrap()));
                    if fail {
                        Err(SourceWriteError::StorageFailure)
                    } else {
                        Ok(())
                    }
                },
            );
            if fail {
                assert!(matches!(result, Err(SourceWriteError::StorageFailure)));
                assert_eq!(live.status().version(), expected);
            } else {
                assert!(matches!(result, Ok(Outcome::Reloaded { .. })));
                assert_eq!(live.status().generation.number(), 2);
            }
        }
    }

    #[test]
    fn concurrent_winner_prevents_stale_disk_write() {
        let live = store();
        let registry = registry();
        let expected = live.status().version();
        let result = live.attempt_durable_if(
            &expected,
            &snapshot(1, "loser", 8080),
            &registry,
            false,
            |prep| {
                live.attempt(&snapshot(2, "winner", 8080), &registry, prepare_ok);
                prepare_ok(prep)
            },
            |_| panic!("stale writer reached disk"),
        );
        assert!(matches!(result, Err(SourceWriteError::Conflict(_))));
    }
}
