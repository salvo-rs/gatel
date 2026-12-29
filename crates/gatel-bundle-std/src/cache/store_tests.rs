use super::*;

fn entry(body: &str, ttl: Duration) -> Entry {
    Entry {
        status: 200,
        headers: http::HeaderMap::new(),
        body: Bytes::from(body.to_string()),
        stored: Instant::now(),
        ttl,
        age_on_arrival: Duration::ZERO,
    }
}

fn key(target: &str) -> Key {
    Key::new(&http::Method::GET, "http", "example.com", target)
}

const MINUTE: Duration = Duration::from_secs(60);

#[test]
fn fast_path_inserts_and_replacements_never_touch_global_publish_lock() {
    let store = Store::new(1024 * 1024);
    // Hold the global publish mutex for the entire test: every fit across all
    // 16 shards (new keys, larger replacements, and shrinking replacements)
    // must complete via per-shard atomic CAS/fetch_sub without blocking.
    let _publish_guard = store.publish.lock().unwrap();
    std::thread::scope(|scope| {
        for worker in 0..16 {
            let store = &store;
            scope.spawn(move || {
                for i in 0..32 {
                    let k = key(&format!("/w{worker}/{i}"));
                    store.put(k.clone(), String::new(), Vec::new(), entry("0123456789", MINUTE));
                    // Grow variant in place (`weight > freed`).
                    store.put(
                        k.clone(),
                        String::new(),
                        Vec::new(),
                        entry("0123456789-grown-payload", MINUTE),
                    );
                    // Shrink variant in place (`weight <= freed`).
                    store.put(k, String::new(), Vec::new(), entry("tiny", MINUTE));
                }
            });
        }
    });
    assert_eq!(store.len(), 16 * 32);
    assert_eq!(store.evictions.load(Ordering::Relaxed), 0);
    let charged: u64 = (0..store.contents.len())
        .map(|i| {
            store
                .lock(i)
                .held
                .values()
                .flatten()
                .map(|copy| copy.weight)
                .sum::<u64>()
        })
        .sum();
    assert_eq!(store.held_bytes(), charged);
}

#[test]
fn slow_path_drops_shard_lock_before_publish_and_revalidates_revision() {
    let weight = entry("seed", MINUTE).weight(&key("/seed"), "", &[]);
    let store = Arc::new(Store::new(weight));
    store.put(key("/seed"), String::new(), Vec::new(), entry("seed", MINUTE));
    assert_eq!(store.held_bytes(), weight);

    let publish_guard = store.publish.lock().unwrap();
    let victim = key("/contended");
    let revision = store.revision(&victim);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let store_writer = Arc::clone(&store);
    let victim_clone = victim.clone();
    // Move `revision` into a writer thread that must fall back to the slow
    // path because `held_bytes() + incoming > max_bytes`.
    let revision_resource = Arc::clone(&revision.resource);
    drop(revision);
    let writer = std::thread::spawn(move || {
        let rev = store_writer.revision(&victim_clone);
        entered_tx.send(()).unwrap();
        store_writer.put_if_current(
            rev,
            victim_clone,
            String::new(),
            Vec::new(),
            entry("incoming", MINUTE),
        )
    });
    drop(revision_resource);
    entered_rx.recv().unwrap();
    // Give the writer thread a moment to block on `store.publish`.
    std::thread::sleep(Duration::from_millis(20));
    // If the slow path had kept the shard lock while waiting on `publish`,
    // this `invalidate` on the same shard would deadlock!
    store.invalidate(&victim);
    drop(publish_guard);
    assert!(
        !writer.join().unwrap(),
        "invalidated slow-path write must be rejected on re-check"
    );
    assert!(store.get(&victim, "").is_none());
    assert_eq!(store.held_bytes(), weight);
}

#[test]
fn retirement_discards_only_observed_identity_and_cancels_old_fills() {
    let store = Store::new(4096);
    let headers = http::HeaderMap::new();
    store.put(key("/a"), String::new(), vec![], entry("old", MINUTE));
    let observed = store.observe(&key("/a"), &headers);
    // Access changes LRU state, not representation identity.
    assert!(store.get(&key("/a"), "").is_some());
    let revision = store.revision(&key("/a"));
    drop(store.retire_on_drop(observed));
    assert_eq!(store.len(), 0);
    assert_eq!(store.remembered_resources(), 0);
    assert_eq!(store.bytes.load(Ordering::Relaxed), 0);
    assert!(!store.put_if_current(revision, key("/a"), String::new(), vec![], entry("late", MINUTE)));

    store.put(key("/a"), String::new(), vec![], entry("old", MINUTE));
    let observed = store.observe(&key("/a"), &headers);
    store.put(key("/a"), String::new(), vec![], entry("replacement", MINUTE));
    let revision = store.revision(&key("/a"));
    let bytes = store.bytes.load(Ordering::Relaxed);
    drop(store.retire_on_drop(observed));
    assert_eq!(store.get(&key("/a"), "").unwrap().body, "replacement");
    assert_eq!(store.bytes.load(Ordering::Relaxed), bytes);
    assert!(Arc::ptr_eq(
        &store.revision(&key("/a")).resource,
        &revision.resource
    ));

    let vary = vec!["accept-language".to_owned()];
    let mut english = http::HeaderMap::new();
    english.insert("accept-language", "en".parse().unwrap());
    let mut french = http::HeaderMap::new();
    french.insert("accept-language", "fr".parse().unwrap());
    for (headers, body) in [(&english, "English"), (&french, "French")] {
        store.put(
            key("/vary"),
            signature(headers, &vary),
            vary.clone(),
            entry(body, MINUTE),
        );
    }
    let observed = store.observe(&key("/vary"), &english);
    drop(store.retire_on_drop(observed));
    assert!(store.get_matching(&key("/vary"), &english, |_| true).is_none());
    assert_eq!(
        store.get_matching(&key("/vary"), &french, |_| true).unwrap().body,
        "French"
    );
    assert_eq!(store.vary_for(&key("/vary")), Some(vary));
}

#[test]
fn taken_stale_candidate_cannot_overwrite_a_concurrent_replacement_or_invalidation() {
    let store = Store::new(4096);
    store.put(
        key("/a"),
        String::new(),
        Vec::new(),
        entry("stale", Duration::ZERO),
    );
    let (revision, _, _fill) = store.take_stale(&key("/a"), &http::HeaderMap::new()).unwrap();
    assert_eq!(store.held_bytes(), 0);
    store.put(key("/a"), String::new(), Vec::new(), entry("new", MINUTE));
    assert!(!store.put_guarded(
        &revision,
        key("/a"),
        String::new(),
        Vec::new(),
        entry("old304", MINUTE),
        true
    ));
    assert_eq!(store.get(&key("/a"), "").unwrap().body, "new");
    store.invalidate(&key("/a"));
    assert!(!store.put_guarded(
        &revision,
        key("/a"),
        String::new(),
        Vec::new(),
        entry("old304", MINUTE),
        true
    ));
}

#[test]
fn empty_responses_and_large_metadata_cannot_escape_the_budget() {
    let store = Store::new(1024);
    for index in 0..1000 {
        store.put(
            key(&format!("/empty/{index}")),
            String::new(),
            Vec::new(),
            entry("", MINUTE),
        );
        assert!(store.held_bytes() <= 1024);
        assert!(store.len() <= 4);
        assert_eq!(store.remembered_resources(), store.len());
    }
    assert!(store.evictions.load(Ordering::Relaxed) > 0);
    let before = store.held_bytes();
    for (target, signature, vary) in [
        (format!("/{}", "x".repeat(2048)), String::new(), Vec::new()),
        ("/sig".to_owned(), "s".repeat(2048), Vec::new()),
        ("/vary".to_owned(), String::new(), vec!["x".repeat(2048)]),
    ] {
        assert!(!store.put_if_current(
            store.revision(&key(&target)),
            key(&target),
            signature,
            vary,
            entry("", MINUTE)
        ));
        assert_eq!(
            store.held_bytes(),
            before,
            "refused entries must not evict existing data"
        );
    }
}

#[test]
fn http_and_https_entries_and_invalidation_are_isolated() {
    let store = Store::new(1024);
    let http = Key::new(&http::Method::GET, "http", "example.com", "/");
    let https = Key::new(&http::Method::GET, "https", "example.com", "/");
    store.put(http.clone(), String::new(), Vec::new(), entry("plain", MINUTE));
    store.put(https.clone(), String::new(), Vec::new(), entry("secure", MINUTE));
    assert_eq!(store.get(&http, "").unwrap().body, "plain");
    assert_eq!(store.get(&https, "").unwrap().body, "secure");
    store.invalidate(&http);
    assert!(store.get(&http, "").is_none());
    assert_eq!(store.get(&https, "").unwrap().body, "secure");
}

#[test]
fn invalidation_only_cancels_fills_for_the_effective_uri() {
    let store = Store::new(16_384);
    let old = store.revision(&key("/a"));
    let other = store.revision(&key("/b"));
    let head = Key::new(&http::Method::HEAD, "http", "example.com", "/a");
    let old_head = store.revision(&head);
    store.invalidate(&key("/a"));
    let new = store.revision(&key("/a"));
    let sibling = store.revision(&head);
    drop(old_head);
    drop(sibling);
    assert!(!store.put_if_current(old, key("/a"), String::new(), vec![], entry("old", MINUTE)));
    assert!(store.put_if_current(other, key("/b"), String::new(), vec![], entry("other", MINUTE)));
    assert!(store.put_if_current(new, key("/a"), String::new(), vec![], entry("fresh", MINUTE)));
    assert!((0..store.contents.len()).all(|i| store.lock(i).pending.is_empty()));
}

#[test]
fn a_mixed_batch_only_rejects_the_invalidated_quarter() {
    let store = Store::new(1_000_000);
    let pending: Vec<_> = (0..128)
        .map(|index| {
            let key = key(&format!("/{index}"));
            (store.revision(&key), key)
        })
        .collect();
    for (_, key) in pending.iter().step_by(4) {
        store.invalidate(key);
    }
    for (index, (revision, key)) in pending.into_iter().enumerate() {
        assert_eq!(
            store.put_if_current(revision, key, String::new(), vec![], entry("body", MINUTE)),
            index % 4 != 0
        );
    }
    assert_eq!(store.len(), 96);
    assert!((0..store.contents.len()).all(|i| store.lock(i).pending.is_empty()));
}

#[test]
fn cancelled_fills_and_unseen_invalidations_leave_no_uri_records() {
    let store = Store::new(1024);
    for index in 0..10_000 {
        let uri = key(&format!("/{index}"));
        drop(store.revision(&uri));
        store.invalidate(&uri);
    }
    assert!((0..store.contents.len()).all(|i| store.lock(i).pending.is_empty()));
}

#[test]
fn invalidation_removes_all_methods_and_prevents_old_fills_without_tombstones() {
    let store = Store::new(1024);
    let before = store.revision(&key("/a"));
    store.put(key("/a"), String::new(), Vec::new(), entry("get", MINUTE));
    let head = Key::new(&http::Method::HEAD, "http", "example.com", "/a");
    store.put(head.clone(), String::new(), Vec::new(), entry("head", MINUTE));
    store.put(key("/b"), String::new(), Vec::new(), entry("other", MINUTE));
    store.invalidate(&key("/a"));
    assert!(store.get(&key("/a"), "").is_none());
    assert!(store.get(&head, "").is_none());
    assert_eq!(
        store.held_bytes(),
        entry("other", MINUTE).weight(&key("/b"), "", &[])
    );
    assert_eq!(store.remembered_resources(), 1);
    assert!(!store.put_if_current(
        before,
        key("/a"),
        String::new(),
        Vec::new(),
        entry("stale", MINUTE)
    ));
    let empty_revision = store.revision(&key("/not-yet-stored"));
    store.invalidate(&key("/not-yet-stored"));
    assert!(!store.put_if_current(
        empty_revision,
        key("/not-yet-stored"),
        String::new(),
        Vec::new(),
        entry("stale", MINUTE)
    ));
    assert!(store.put_if_current(
        store.revision(&key("/a")),
        key("/a"),
        String::new(),
        Vec::new(),
        entry("new", MINUTE)
    ));
}

#[test]
fn vary_keys_include_all_raw_values_and_changed_dimensions_replace_old_copies() {
    let vary = vec!["x-variant".to_owned()];
    let mut first = http::HeaderMap::new();
    first.append("x-variant", http::HeaderValue::from_static("common"));
    first.append("x-variant", http::HeaderValue::from_static("one"));
    let mut second = first.clone();
    second.remove("x-variant");
    second.append("x-variant", http::HeaderValue::from_static("common"));
    second.append("x-variant", http::HeaderValue::from_static("two"));
    assert_ne!(signature(&first, &vary), signature(&second, &vary));
    second.insert("x-variant", http::HeaderValue::from_bytes(b"\xff").unwrap());
    assert_ne!(
        signature(&second, &vary),
        signature(&http::HeaderMap::new(), &vary)
    );
    let store = Store::new(1024);
    store.put(
        key("/a"),
        signature(&first, &vary),
        vary,
        entry("private", MINUTE),
    );
    store.put(key("/a"), String::new(), Vec::new(), entry("public", MINUTE));
    assert_eq!(store.len(), 1);
    assert_eq!(
        store.held_bytes(),
        entry("public", MINUTE).weight(&key("/a"), "", &[])
    );
    assert_eq!(
        store.get_matching(&key("/a"), &first, |_| true).unwrap().body,
        "public"
    );
}

#[test]
fn concurrent_vary_replacement_and_lookup_keep_metadata_and_body_together() {
    let store = std::sync::Arc::new(Store::new(1024));
    let reader = store.clone();
    let task = std::thread::spawn(move || {
        for _ in 0..2000 {
            if let Some(found) = reader.get_matching(&key("/race"), &http::HeaderMap::new(), |_| true) {
                assert_eq!(found.body, "public");
            }
        }
    });
    for _ in 0..1000 {
        let vary = vec!["x-variant".to_owned()];
        let mut headers = http::HeaderMap::new();
        headers.insert("x-variant", http::HeaderValue::from_static("secret"));
        store.put(
            key("/race"),
            signature(&headers, &vary),
            vary,
            entry("private", MINUTE),
        );
        store.put(key("/race"), String::new(), Vec::new(), entry("public", MINUTE));
    }
    task.join().unwrap();
    assert_eq!(store.remembered_resources(), 1);
    assert_eq!(store.len(), 1);
    assert_eq!(
        store.held_bytes(),
        entry("public", MINUTE).weight(&key("/race"), "", &[])
    );
}

#[test]
fn age_includes_upstream_and_rejected_candidates_are_misses() {
    let mut old = entry("old", MINUTE);
    old.age_on_arrival = Duration::from_secs(60);
    assert!(!old.is_fresh());
    old.age_on_arrival = Duration::MAX;
    assert!(!old.is_fresh());
    let store = Store::new(1024);
    store.put(key("/a"), String::new(), Vec::new(), entry("hello", MINUTE));
    assert!(
        store
            .get_matching(&key("/a"), &http::HeaderMap::new(), |_| false)
            .is_none()
    );
    assert_eq!(store.hits.load(Ordering::Relaxed), 0);
    assert_eq!(store.misses.load(Ordering::Relaxed), 1);
    assert!(store.get(&key("/a"), "").is_some());
}

#[test]
fn what_was_put_comes_back() {
    let store = Store::new(1024);
    store.put(key("/a"), String::new(), Vec::new(), entry("hello", MINUTE));
    assert_eq!(store.get(&key("/a"), "").unwrap().body, "hello");
    assert_eq!(store.hits.load(Ordering::Relaxed), 1);
}

#[test]
fn a_stale_entry_is_dropped_rather_than_served() {
    let store = Store::new(1024);
    store.put(key("/a"), String::new(), Vec::new(), entry("old", Duration::ZERO));
    assert!(store.get(&key("/a"), "").is_none());
    assert_eq!(store.held_bytes(), 0, "and its bytes are given back");
    assert!(store.is_empty());
}

#[test]
fn two_hosts_are_two_entries() {
    let store = Store::new(1024);
    store.put(
        Key::new(&http::Method::GET, "http", "one.example", "/"),
        String::new(),
        Vec::new(),
        entry("one", MINUTE),
    );
    store.put(
        Key::new(&http::Method::GET, "http", "two.example", "/"),
        String::new(),
        Vec::new(),
        entry("two", MINUTE),
    );
    assert_eq!(
        store
            .get(&Key::new(&http::Method::GET, "http", "TWO.EXAMPLE", "/"), "")
            .unwrap()
            .body,
        "two",
        "and a host matches whatever case it was written in"
    );
}

#[test]
fn two_signatures_of_one_resource_are_two_copies() {
    // What `Vary` is for: a gzip copy and a plain copy of one page, each
    // served to the client that asked for it.
    let store = Store::new(1024);
    let vary = vec!["accept-encoding".to_string()];
    store.put(
        key("/a"),
        "gzip".into(),
        vary.clone(),
        entry("compressed", MINUTE),
    );
    store.put(key("/a"), "none".into(), vary.clone(), entry("plain", MINUTE));

    assert_eq!(store.get(&key("/a"), "gzip").unwrap().body, "compressed");
    assert_eq!(store.get(&key("/a"), "none").unwrap().body, "plain");
    assert!(store.get(&key("/a"), "br").is_none());
    assert_eq!(store.vary_for(&key("/a")), Some(vary));
}

#[test]
fn storing_the_same_copy_twice_replaces_it_rather_than_growing() {
    let store = Store::new(1024);
    store.put(key("/a"), String::new(), Vec::new(), entry("first", MINUTE));
    let after_one = store.held_bytes();
    store.put(key("/a"), String::new(), Vec::new(), entry("secnd", MINUTE));

    assert_eq!(store.get(&key("/a"), "").unwrap().body, "secnd");
    assert_eq!(store.held_bytes(), after_one, "one copy, not two");
    assert_eq!(store.len(), 1);
}

#[test]
fn the_budget_is_in_bytes_and_is_kept() {
    let store = Store::new(1024);
    for index in 0..20 {
        store.put(
            key(&format!("/{index}")),
            String::new(),
            Vec::new(),
            entry("0123456789", MINUTE),
        );
    }
    assert!(
        store.held_bytes() <= 1024,
        "held {} against a budget of 1024",
        store.held_bytes()
    );
    assert!(store.evictions.load(Ordering::Relaxed) > 0);
}

#[test]
fn what_is_used_survives_what_is_not() {
    let budget = 4 * entry("0123456789", MINUTE).weight(&key("/filler0"), "", &[]);
    let store = Store::new(budget);
    store.put(
        key("/keep"),
        String::new(),
        Vec::new(),
        entry("0123456789", MINUTE),
    );
    store.put(
        key("/drop"),
        String::new(),
        Vec::new(),
        entry("0123456789", MINUTE),
    );
    // Touching one makes the other the least recently used.
    assert!(store.get(&key("/keep"), "").is_some());

    // The budget holds four of these, so filling it to five forces
    // exactly one eviction — which is what makes this a test of *which*
    // one rather than of how many.
    for index in 0..3 {
        store.put(
            key(&format!("/filler{index}")),
            String::new(),
            Vec::new(),
            entry("0123456789", MINUTE),
        );
    }
    assert!(
        store.get(&key("/keep"), "").is_some(),
        "the one that was being used should have survived"
    );
    assert!(
        store.get(&key("/drop"), "").is_none(),
        "and the one that was not should be the one that went"
    );
}

#[test]
fn something_larger_than_the_whole_budget_is_refused() {
    // Making room for it would empty the cache for one response.
    let store = Store::new(16);
    store.put(
        key("/big"),
        String::new(),
        Vec::new(),
        entry(&"x".repeat(100), MINUTE),
    );
    assert!(store.is_empty());
    assert_eq!(store.held_bytes(), 0);
}

#[test]
fn a_header_that_is_absent_does_not_collide_with_one_that_is_present() {
    let vary = vec!["accept-encoding".to_string()];
    let mut with = http::HeaderMap::new();
    with.insert("accept-encoding", http::HeaderValue::from_static("gzip"));
    assert_ne!(signature(&with, &vary), signature(&http::HeaderMap::new(), &vary));
}

#[test]
fn nothing_is_remembered_about_a_resource_that_is_gone() {
    // The `Vary` map is keyed by resource and written on every store. If
    // it is not cleared when the last copy goes, a gateway serving pages
    // that expire accumulates one entry per URL it has ever seen, for as
    // long as the process runs — a leak that no byte budget bounds,
    // because the budget only counts bodies.
    let store = Store::new(1024);
    for index in 0..200 {
        let key = Key::new(&http::Method::GET, "http", "example.com", &format!("/{index}"));
        store.put(
            key.clone(),
            String::new(),
            vec!["accept-encoding".to_string()],
            Entry {
                status: 200,
                headers: http::HeaderMap::new(),
                body: Bytes::from_static(b"x"),
                stored: Instant::now(),
                ttl: Duration::ZERO,
                age_on_arrival: Duration::ZERO,
            },
        );
        // Reading it is what discovers it is stale and drops it.
        assert!(store.get(&key, "").is_none());
    }
    assert!(store.is_empty(), "no bodies are held");
    assert_eq!(
        store.remembered_resources(),
        0,
        "and nothing is remembered about them either"
    );
}
