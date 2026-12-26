use gatel_model::{Hasher, SourceRev};

use super::*;

#[test]
fn file_app_does_not_admit_unregistered_runtime_sources() {
    let app = App::new(PathBuf::from("registration-fixture-not-read")).unwrap();
    let snapshot = Snapshot::new().with(SourceSnapshot::new(
        SourceId::admin(),
        SourceRev(1),
        Hasher::new().finish(),
        vec![],
    ));
    let outcome = app
        .store
        .attempt(&snapshot, &app.registry, |_| panic!("unregistered source"));
    assert!(matches!(outcome, Outcome::Stale(_)));
    assert!(app.store.status().revs.is_empty());
}

#[test]
fn source_read_and_cache_update_share_one_lock_and_failure_retains_previous() {
    let app = App::new(PathBuf::from("observation-fixture-not-read")).unwrap();
    for revision in 1..=2 {
        let result = app
            .observe_source(|previous| {
                // The entire source read/parse/revision assignment runs under the
                // observation lock; a second loader cannot read the old cursor.
                assert!(matches!(
                    app.previous.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                assert_eq!(
                    previous.map(|source| source.rev),
                    if revision == 1 {
                        None
                    } else {
                        Some(SourceRev(revision - 1))
                    }
                );
                let mut content = Hasher::new();
                content.update_u64(revision);
                Ok(SourceSnapshot::new(
                    app.source.clone(),
                    SourceRev(revision),
                    content.finish(),
                    vec![],
                ))
            })
            .unwrap();
        assert_eq!(result.get(&app.source).unwrap().rev, SourceRev(revision));
    }
    assert!(
        app.observe_source(|previous| {
            assert_eq!(previous.unwrap().rev, SourceRev(2));
            Err(Diagnostics::new())
        })
        .is_err()
    );
    assert_eq!(app.previous.lock().unwrap().as_ref().unwrap().rev, SourceRev(2));
}
