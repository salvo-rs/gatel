//! Filesystem predicates share the file terminal's containment and name policy.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gatel_plan::Matcher;
use gatel_plugin_runtime::blocking::Executor;
use salvo_core::routing::{Filter, PathState};
use salvo_core::{Request, async_trait};

#[derive(Clone)]
pub struct FilePredicate {
    root: Arc<PathBuf>,
    directory: bool,
    executor: Executor,
}

impl std::fmt::Debug for FilePredicate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilePredicate")
            .field("directory", &self.directory)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub(super) struct Unavailable;

impl FilePredicate {
    /// Extract the validated filesystem predicate from a route's conditions.
    /// Only the remaining synchronous conditions should run in a filter_fn.
    pub fn prepare(
        conditions: &mut Vec<Matcher>,
        base: &Path,
        executor: &Executor,
    ) -> Result<Option<Self>, String> {
        let Some(i) = conditions
            .iter()
            .position(|m| matches!(m, Matcher::Filesystem { .. }))
        else {
            return Ok(None);
        };
        let Matcher::Filesystem { root, directory } = conditions.remove(i) else {
            unreachable!()
        };
        let root =
            std::fs::canonicalize(base.join(&root)).map_err(|e| format!("invalid match root {root}: {e}"))?;
        if !root.is_dir() {
            return Err(format!("match root {} is not a directory", root.display()));
        }
        Ok(Some(Self {
            root: Arc::new(root),
            directory,
            executor: executor.clone(),
        }))
    }

    pub(super) fn probe(&self, raw: &str) -> bool {
        gatel_plugin_runtime::file_path::public_entry(&self.root, raw)
            .is_some_and(|(_, m)| if self.directory { m.is_dir() } else { m.is_file() })
    }

    pub(super) async fn check(&self, raw: String) -> Result<bool, Unavailable> {
        let filter = self.clone();
        self.executor
            .run_file(Duration::from_millis(100), move || filter.probe(&raw))
            .await
            .map_err(|_| Unavailable)
    }
}

#[async_trait]
impl Filter for FilePredicate {
    async fn filter(&self, req: &mut Request, state: &mut PathState<'_>) -> bool {
        if !state.is_ended() {
            return false;
        }
        // The canonical resolver will check the correct candidate once.
        if super::router::needs_canonical_request(req) {
            return true;
        }
        match self.check(req.uri().path().to_owned()).await {
            Ok(found) => found,
            Err(error) => {
                // Never turn an exhausted file budget into a successful fallback.
                req.extensions_mut().insert(error);
                true
            }
        }
    }
}
