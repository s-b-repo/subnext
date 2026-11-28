//! Source ledger and verified removal, on synthetic stores.

use std::collections::BTreeMap;
use std::path::PathBuf;

use dcr::ledger::{
    Ledger, LedgerRecord, RecordStatus, fingerprints, files_under, rebuild_without,
    remove_and_verify, select_sources, semantic_sidecar, verify_bytes, verify_memory,
};
use dcr::nodes::Kind;
use dcr::runtime::Dcr;
use dcr::SessionRouter;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dcr-ledger-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

const KEPT: &str = "The server ip is 10.0.4.12 and the port is 8080.\n\nThe owner is team-payments.";
const REMOVED: &str = "The escalation contact is Priya Raman on the vendor bridge.\n\n\
                       The vendor ticket number is VT-99812 for the outage.";

fn record(id: &str, session: Option<&str>, expires_at: Option<u64>) -> LedgerRecord {
    LedgerRecord {
        source_id: id.into(),
        origin: format!("notes/{id}.md"),
        session: session.map(str::to_string),
        allowed_use: "context-read".into(),
        retention_days: expires_at.map(|_| 1),
        expires_at,
        approved_by: Some("reviewer".into()),
        recorded_at: 100,
        redaction_applied: true,
        redaction_policy: Some(dcr::privacy::POLICY_VERSION.into()),
        redaction_counts: BTreeMap::from([("email".to_string(), 1)]),
        content_sha256: "ab".repeat(32),
        status: RecordStatus::Active,
        removed_at: None,
        removal_verified: None,
    }
}

fn runtime() -> Dcr {
    let mut rt = Dcr::new(600);
    rt.ingest_with_source(KEPT, Some("kept"), Some("notes/kept.md".into()))
        .unwrap();
    rt.ingest_with_source(REMOVED, Some("vendor"), Some("notes/vendor.md".into()))
        .unwrap();
    rt
}

#[test]
fn ledger_records_round_trip_and_track_retention() {
    let dir = scratch("roundtrip");
    let store = dir.join("mem.json");
    let path = Ledger::path_for(&store);
    assert_eq!(path, dir.join("mem.json.ledger.json"));
    let mut ledger = Ledger::default();
    ledger.record(record("kept", None, None));
    ledger.record(record("vendor", Some("s-1"), Some(50)));
    ledger.save(&path).unwrap();
    let loaded = Ledger::load(&path).unwrap();
    assert_eq!(loaded, ledger);
    assert_eq!(loaded.expired(49).len(), 0);
    assert_eq!(loaded.expired(50).len(), 1);
    // Re-recording replaces the active record instead of duplicating it.
    ledger.record(record("kept", None, None));
    assert_eq!(ledger.records.len(), 2);
    assert!(Ledger::load(&dir.join("missing.json")).unwrap().records.is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn sources_are_selected_by_id_origin_session_or_expiry() {
    let rt = runtime();
    let mut ledger = Ledger::default();
    ledger.record(record("kept", None, None));
    ledger.record(record("vendor", Some("s-1"), Some(50)));
    assert_eq!(select_sources(&rt, &ledger, &["vendor".into()], None, None), ["vendor"]);
    assert_eq!(
        select_sources(&rt, &ledger, &["notes/vendor.md".into()], None, None),
        ["vendor"]
    );
    assert_eq!(select_sources(&rt, &ledger, &[], Some("s-1"), None), ["vendor"]);
    assert_eq!(select_sources(&rt, &ledger, &[], None, Some(60)), ["vendor"]);
    assert!(select_sources(&rt, &ledger, &[], None, Some(10)).is_empty());
    assert!(select_sources(&rt, &ledger, &[], Some("s-2"), None).is_empty());
    assert_eq!(ledger.unrecorded(&rt), Vec::<String>::new());
}

#[test]
fn the_verification_checks_fire_on_a_store_that_still_holds_the_source() {
    // Positive control: the same checks run against the store *before*
    // removal must fail, or a passing verification proves nothing.
    let dir = scratch("control");
    let store = dir.join("mem.json");
    let rt = runtime();
    rt.save(&store).unwrap();
    let ids = vec!["vendor".to_string()];
    let fp = fingerprints(&rt, &ids);
    assert!(fp.sentences.len() >= 2);
    let failed: Vec<&str> = verify_memory(&rt, &fp)
        .iter()
        .filter(|c| !c.ok)
        .map(|c| c.name)
        .collect();
    for name in ["raw store: documents", "raw store: spans", "graph: provenance", "retrieval index"] {
        assert!(failed.contains(&name), "{name} did not fire: {failed:?}");
    }
    assert!(!verify_bytes(&files_under(&store), &fp).ok);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn removal_rebuilds_derived_state_carries_survivors_and_verifies_from_disk() {
    let dir = scratch("json");
    let store = dir.join("mem.json");
    let mut rt = runtime();
    rt.add_skill("triage", "incident triage helper", "sha256:abc123")
        .unwrap();
    let kept_span = rt.raw.spans_for("kept")[0].id.clone();
    let removed_span = rt.raw.spans_for("vendor")[0].id.clone();
    rt.commit_fact("payments ingress is healthy", Some("ingress.status"), &[kept_span], &[], 0.8, Kind::Claim)
        .unwrap();
    let doomed = rt
        .commit_fact("vendor bridge is the escalation path", Some("escalation.path"), &[removed_span], &[], 0.8, Kind::Claim)
        .unwrap();
    let doomed = rt.graph.node(doomed).id.clone();
    let removed_spans: Vec<String> = rt.raw.spans_for("vendor").iter().map(|s| s.id.clone()).collect();
    // Materialise an evidence node for the removed source, as context-read does.
    rt.plan_evidence("who is the escalation contact?", Some(64)).unwrap();
    rt.save(&store).unwrap();
    std::fs::write(semantic_sidecar(&store), b"derived").unwrap();

    let report = remove_and_verify(&rt, &["vendor".to_string()], &store, None).unwrap();
    assert!(report.verified(), "{report}");
    assert_eq!(report.stats.removed_docs, ["vendor"]);
    assert_eq!(report.stats.kept_docs, 1);
    assert_eq!(report.stats.carried_nodes, 2, "skill + surviving commitment");
    assert!(report.stats.dropped_nodes.contains(&doomed), "the commitment citing the removed span");
    for id in &report.stats.dropped_nodes {
        let node = rt.graph.node(rt.graph.idx_of(id).unwrap());
        assert!(
            node.source_spans.iter().any(|s| removed_spans.contains(s)),
            "{id} was dropped without citing removed material"
        );
    }
    assert!(!semantic_sidecar(&store).exists());

    let bytes = std::fs::read_to_string(&store).unwrap();
    assert!(!bytes.contains("Priya Raman"));
    assert!(!bytes.contains("VT-99812"));
    assert!(bytes.contains("team-payments"));
    let reloaded = Dcr::load(&store, 600).unwrap();
    assert!(reloaded.graph.nodes().iter().any(|n| n.kind == Kind::Skill));
    assert!(reloaded
        .graph
        .nodes()
        .iter()
        .any(|n| n.value == "payments ingress is healthy"));
    assert!(reloaded.raw.documents().iter().all(|d| d.id != "vendor"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_correction_from_a_removed_source_stops_superseding() {
    // Rebuilding from L0 recomputes supersession: once the correcting source
    // is gone, the value it replaced is live again rather than stuck as
    // superseded by a node that no longer exists.
    let mut rt = Dcr::new(600);
    rt.ingest("The server ip is 10.0.4.12.", Some("first")).unwrap();
    rt.ingest("Correction: the server ip is 10.0.9.7.", Some("second"))
        .unwrap();
    let (rebuilt, _) = rebuild_without(&rt, &["second".to_string()]).unwrap();
    let live: Vec<String> = rebuilt
        .graph
        .by_key("server.ip", true)
        .into_iter()
        .map(|i| rebuilt.graph.node(i).value.clone())
        .collect();
    assert!(live.iter().any(|v| v.contains("10.0.4.12")), "{live:?}");
    assert!(live.iter().all(|v| !v.contains("10.0.9.7")), "{live:?}");
}

#[test]
fn a_container_is_rewritten_to_a_new_container_and_verified() {
    let dir = scratch("container");
    let old = dir.join("memory");
    let new = dir.join("memory-after");
    let rt = runtime();
    rt.save_context(&old, None).unwrap();
    let opened = Dcr::open_context(&old, 600).unwrap();
    let report = remove_and_verify(&opened, &["vendor".to_string()], &old, Some(&new)).unwrap();
    assert!(report.verified(), "{report}");
    let store = dcr::ContextStore::open(&new).unwrap();
    assert!(store.verify(None).ok());
    // The old container is untouched: its history still holds the source.
    let old_bytes: String = files_under(&old)
        .iter()
        .map(|p| String::from_utf8_lossy(&std::fs::read(p).unwrap()).into_owned())
        .collect();
    assert!(old_bytes.contains("Priya Raman"));
    // Refuses to overwrite an existing target.
    assert!(remove_and_verify(&opened, &["vendor".to_string()], &old, Some(&new)).is_err());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_served_session_can_be_forgotten_unless_it_is_mid_request() {
    let mut router = SessionRouter::new(400, 4);
    let held = router.route("ws/alice");
    held.lock().unwrap().ingest("The api port is 9090.", None).unwrap();
    router.route("ws/bob");
    // In flight: refuse rather than split the session.
    assert!(!router.forget("ws/alice"));
    assert!(router.contains("ws/alice"));
    drop(held);
    assert!(router.forget("ws/alice"));
    assert!(!router.contains("ws/alice"));
    assert!(router.contains("ws/bob"));
    // Coming back starts cold: nothing of the forgotten session survives.
    let fresh = router.route("ws/alice");
    assert!(fresh.lock().unwrap().raw.documents().is_empty());
    assert!(router.forget("ws/unknown"));
}
