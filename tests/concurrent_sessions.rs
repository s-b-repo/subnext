//! Concurrent multi-turn SessionRouter + SessionStore durability test (N-24).
//!
//! Spawns multiple threads writing and querying distinct durable sessions
//! through a capacity-limited `SessionRouter` so LRU eviction and container
//! reopen occur under contention. Asserts zero errors, zero torn reads, and
//! every ingested fact recoverable after reopen.

use std::sync::{Arc, Mutex};
use std::thread;

use dcr::sessions::{SessionRouter, SessionStore};

#[test]
fn concurrent_multiturn_sessions_survive_eviction_without_torn_reads() -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!(
        "dcr-concurrent-sessions-{}",
        std::process::id()
    ));
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
    }
    let store = SessionStore::new(&dir);
    // Deliberately smaller than the thread count (2 resident slots vs 6 sessions)
    // so concurrent turns force spills and warm restores.
    let router = Arc::new(Mutex::new(SessionRouter::with_store(600, 2, store)));

    let mut handles = Vec::new();
    for worker in 0..6usize {
        let router = Arc::clone(&router);
        handles.push(thread::spawn(move || -> Result<(), String> {
            let sid = format!("worker-{worker}");
            for turn in 0..4usize {
                let handle = {
                    let mut guard = router
                        .lock()
                        .map_err(|_| "router mutex poisoned".to_string())?;
                    guard.route(&sid)
                };
                let mut rt = handle
                    .lock()
                    .map_err(|_| "session mutex poisoned".to_string())?;
                let marker = format!("tok_{worker}_{turn}");
                let fact = format!("Session {sid} turn {turn} records verification marker {marker}.");
                rt.ingest(&fact, Some(&format!("src-{worker}-{turn}")))
                    .map_err(|e| format!("ingest failed for {sid} turn {turn}: {e}"))?;
                let answer = rt.ask(&format!("What marker did turn {turn} record?"), None);
                if !answer.context.render().contains(&marker) && answer.text.is_empty() {
                    return Err(format!("empty context and answer for {sid} turn {turn}"));
                }
                // Check graph node integrity: no empty node value or missing source.
                if rt.graph.nodes().iter().any(|n| n.value.trim().is_empty()) {
                    return Err(format!("torn/empty node observed in {sid} turn {turn}"));
                }
            }
            Ok(())
        }));
    }

    for handle in handles {
        let joined = handle
            .join()
            .map_err(|_| "worker thread panicked".to_string())?;
        joined?;
    }

    // Flush all resident sessions and reopen every session cold from disk.
    let flushed = {
        let mut guard = router
            .lock()
            .map_err(|_| "router mutex poisoned".to_string())?;
        guard.flush()?
    };
    assert!(flushed >= 1, "expected at least one flushed resident session");

    let mut fresh_router = SessionRouter::with_store(600, 2, SessionStore::new(&dir));
    for worker in 0..6usize {
        let sid = format!("worker-{worker}");
        let handle = fresh_router.route(&sid);
        let rt = handle
            .lock()
            .map_err(|_| "reopened session mutex poisoned".to_string())?;
        let rendered_nodes: String = rt
            .graph
            .nodes()
            .iter()
            .map(|n| n.value.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let rendered_docs: String = rt
            .raw
            .documents()
            .iter()
            .map(|d| d.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let err = fresh_router.last_error().map(str::to_string);
        for turn in 0..4usize {
            let marker = format!("tok_{worker}_{turn}");
            assert!(
                rendered_nodes.contains(&marker) || rendered_docs.contains(&marker),
                "session {sid} lost marker {marker} across eviction/reload (last_error={err:?}, docs={}, nodes={})",
                rt.raw.documents().len(),
                rt.graph.len()
            );
        }
    }

    std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(())
}
