//! Durable sessions: an evicted, oversized or restarted conversation resumes
//! from its container instead of restarting cold.
//!
//! These are the properties that make `capacity` a residency bound rather than
//! a memory bound. The RAM-only behaviour is asserted in `tests/sessions.rs`
//! and must stay byte-for-byte the same for a router without a store, so each
//! test below states which of the two it is checking.

use std::sync::Arc;

use dcr::sessions::SessionStore;
use dcr::SessionRouter;

/// Scratch directory unique to this process and test.
fn scratch(stem: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("dcr-durable-{stem}-{}", std::process::id()));
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => panic!("cleaning scratch dir: {err}"),
    }
    dir
}

/// Ingest a fact, then ask a resident runtime about it.
fn ingest_and_ask(router: &mut SessionRouter, session: &str, text: &str, question: &str) -> String {
    let runtime = router.route(session);
    {
        let mut runtime = runtime.lock().unwrap_or_else(|p| p.into_inner());
        runtime.ingest(text, None).expect("ingest");
    }
    ask(router, session, question)
}

/// Ask a resident runtime a question, ingesting nothing.
fn ask(router: &mut SessionRouter, session: &str, question: &str) -> String {
    let runtime = router.route(session);
    let mut runtime = runtime.lock().unwrap_or_else(|p| p.into_inner());
    runtime.ask(question, None).text
}

/// The core promise: a session evicted from RAM is not a session forgotten.
#[test]
fn an_evicted_session_resumes_from_its_container() {
    let root = scratch("evicted");
    let store = SessionStore::new(&root);
    let mut router = SessionRouter::with_store(800, 1, store.clone());
    let answer = ingest_and_ask(&mut router, "ops", "the server ip is 10.0.4.12", "what is the server ip?");
    assert!(answer.contains("10.0.4.12"), "no answer: {answer}");
    let first = router.route("ops");
    drop(first);

    // Evict it by filling capacity, then flush the victims through spill.
    router.route("other");
    let spilled = router.flush().expect("flush");
    assert_eq!(spilled, 1, "the resident session must be written out");
    assert!(store.has("ops"), "ops must have durable history");

    // Back to a fresh router (a process restart, in effect): the session must
    // resume rather than restart cold.
    let mut restarted = SessionRouter::with_store(800, 1, store.clone());
    let resumed = ask(&mut restarted, "ops", "what is the server ip?");
    assert!(
        resumed.contains("10.0.4.12"),
        "the session forgot its history: {resumed}"
    );
    assert_eq!(restarted.restored, 1, "the resume must be reported, not silent");
    std::fs::remove_dir_all(&root).expect("clean fixture");
}

/// Without a store, eviction is still a forgetting: the historical behaviour
/// is preserved exactly for a RAM-only router.
#[test]
fn a_ram_only_router_still_restarts_cold() {
    let mut router = SessionRouter::new(800, 1);
    let answer = ingest_and_ask(&mut router, "ops", "the server ip is 10.0.4.12", "what is the server ip?");
    assert!(answer.contains("10.0.4.12"), "no answer: {answer}");
    drop(router.route("ops"));
    router.route("other");
    assert_eq!(router.evicted, 1);
    let cold = ask(&mut router, "ops", "what is the server ip?");
    assert!(
        !cold.contains("10.0.4.12"),
        "a RAM-only router must restart cold, got: {cold}"
    );
}

/// A session bigger than the residency bound spills and keeps going, instead
/// of being refused — which is what "unlimited session memory" means.
#[test]
fn an_oversized_session_spills_instead_of_being_refused() {
    let root = scratch("oversized");
    let store = SessionStore::new(&root);
    let mut router = SessionRouter::with_store(800, 4, store.clone());
    // One ingest larger than the 16 MiB residency cap, fed through the store
    // path directly (the wire cap still refuses an oversized *single* body,
    // which is a transport limit, not a memory one).
    let runtime = router.route("big");
    {
        let mut runtime = runtime.lock().unwrap_or_else(|p| p.into_inner());
        let mut text = String::new();
        text.push_str("the server ip is 10.0.4.12 and the gateway is 10.0.0.1. ");
        // 17 MiB of history: past the residency bound, nowhere near a limit
        // the store cares about.
        while text.len() < 17 * 1024 * 1024 {
            text.push_str("padding paragraph that carries no new fact. ");
        }
        runtime.ingest(&text, None).expect("ingest");
    }
    router.flush().expect("flush");
    assert!(store.has("big"), "the oversized session must have spilled");

    let mut restarted = SessionRouter::with_store(800, 4, store);
    let resumed = ask(&mut restarted, "big", "what is the server ip?");
    assert!(
        resumed.contains("10.0.4.12"),
        "the spilled session lost its facts: {resumed}"
    );
    std::fs::remove_dir_all(&root).expect("clean fixture");
}

/// Forgetting a durable session deletes the container too, so the next route
/// does not answer out of the deleted history.
#[test]
fn a_forgotten_durable_session_is_removed_from_disk() {
    let root = scratch("forget");
    let store = SessionStore::new(&root);
    let mut router = SessionRouter::with_store(800, 4, store.clone());
    ingest_and_ask(&mut router, "ops", "the server ip is 10.0.4.12", "what is the server ip?");
    router.flush().expect("flush");
    assert!(store.has("ops"));

    // Drop the resident handle first: `forget` refuses while a request holds
    // the session, exactly as it always has.
    drop(router.route("ops"));
    assert!(router.forget("ops"), "forget must report the removal");
    assert!(!store.has("ops"), "the container must be gone, not just the runtime");

    let mut restarted = SessionRouter::with_store(800, 4, store);
    let after = ask(&mut restarted, "ops", "what is the server ip?");
    assert!(
        !after.contains("10.0.4.12"),
        "a forgotten session answered out of deleted history: {after}"
    );
    assert_eq!(restarted.restored, 0, "nothing should have been restored");
    std::fs::remove_dir_all(&root).expect("clean fixture");
}

/// An unreadable container is reported, not silently replaced: a session that
/// "lost its memory" without saying so is the failure this reports instead.
#[test]
fn a_corrupt_container_is_reported() {
    let root = scratch("corrupt");
    let store = SessionStore::new(&root);
    let mut router = SessionRouter::with_store(800, 4, store.clone());
    ingest_and_ask(&mut router, "ops", "the server ip is 10.0.4.12", "what is the server ip?");
    router.flush().expect("flush");
    drop(router.route("ops"));

    // Corrupt the container's manifest, which `open` verifies.
    let manifest = store.container("ops").join("manifest");
    std::fs::write(&manifest, b"{ not a manifest }").expect("corrupt");

    let mut restarted = SessionRouter::with_store(800, 4, store);
    let answer = ask(&mut restarted, "ops", "what is the server ip?");
    let error = restarted
        .last_error()
        .unwrap_or_default()
        .to_string();
    assert!(
        error.contains("ops"),
        "a corrupt container must be reported, got no error"
    );
    assert!(
        Arc::strong_count(&restarted.route("ops")) >= 2,
        "the router must still serve after reporting: {answer}"
    );
    std::fs::remove_dir_all(&root).expect("clean fixture");
}

/// Two sessions in one store do not leak into each other — the durable
/// equivalent of the in-process isolation test.
#[test]
fn two_durable_sessions_do_not_leak() {
    let root = scratch("isolation");
    let store = SessionStore::new(&root);
    let mut router = SessionRouter::with_store(800, 8, store.clone());
    ingest_and_ask(&mut router, "alpha", "the server ip is 10.0.4.12", "what is the server ip?");
    let beta = ask(&mut router, "beta", "what is the server ip?");
    assert!(
        !beta.contains("10.0.4.12"),
        "the store leaked across sessions: {beta}"
    );
    router.flush().expect("flush");

    let mut restarted = SessionRouter::with_store(800, 8, store);
    let alpha = ask(&mut restarted, "alpha", "what is the server ip?");
    assert!(alpha.contains("10.0.4.12"), "alpha lost its history: {alpha}");
    let beta = ask(&mut restarted, "beta", "what is the server ip?");
    assert!(
        !beta.contains("10.0.4.12"),
        "the durable store leaked across sessions: {beta}"
    );
    std::fs::remove_dir_all(&root).expect("clean fixture");
}