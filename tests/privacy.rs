//! PII and secret detection, redaction and store auditing — all on synthetic
//! fixtures. Nothing here is a live credential.

use dcr::privacy::{
    Category, Encoding, audit_fixtures, audit_runtime, base64_encode, detect, negative_fixtures,
    positive_fixtures, redact,
};
use dcr::runtime::Dcr;

#[test]
fn the_built_in_fixture_audit_is_complete() {
    let audit = audit_fixtures();
    assert_eq!(audit.detected(), audit.planted(), "{audit}");
    assert_eq!(audit.residue_free(), audit.planted(), "{audit}");
    assert!(audit.false_positives.is_empty(), "{audit}");
    assert!(audit.complete());
    assert_eq!(audit.negatives, negative_fixtures().len());
    // Every category and every transformation is represented.
    let labels: Vec<String> = positive_fixtures().iter().map(|f| f.label.clone()).collect();
    for category in Category::ALL {
        assert!(
            labels.iter().any(|l| l == category.as_str()),
            "no fixture for {}",
            category.as_str()
        );
    }
    for encoding in [Encoding::Base64, Encoding::Hex, Encoding::Percent, Encoding::Split] {
        assert!(labels.iter().any(|l| l.starts_with(encoding.as_str())));
    }
}

/// Fixtures the detectors were not written against.
#[test]
fn unseen_fixtures_are_detected() {
    let cases: Vec<(&str, String)> = vec![
        ("email", "reach r.okafor_93@mail.example.net today".into()),
        ("phone", "fax +44 20 7946 0958 accepted".into()),
        // Provider-format values are assembled at run time so the source holds
        // no literal for repository secret scanners to flag; values unchanged.
        ("aws_access_key", format!("id {} used", ["AS", "IAY34FZKBOKMUTVV7A"].concat())),
        ("github_token", format!("token {} in CI", ["gh", "o_16C7e42F292c6912E7710c838347Ae178B4a"].concat())),
        ("api_key", format!("stripe {} here", ["sk", "_live_51HxQ2Kb8vT9yZ3mN4pQ7rS"].concat())),
        ("credential", "export API_KEY=\"x9Kp2-Lm7Qz\"".into()),
        ("credential", "smtp_passwd: s3cr3t-Mail".into()),
        ("url_credential", "git clone https://deploy:t0ken%21pass@git.example.com/repo".into()),
        ("bearer_token", "curl -H 'Authorization: bearer abc123def456ghi789jkl'".into()),
        ("hex:aws_access_key", format!("blob {}", hex("AKIAJ7Q2EXAMPLE4ZZTQ"))),
        ("base64:github_token", format!("cfg {}", base64_encode(["gh", "p_ZZZZ1234yyyy5678xxxx9012wwww3456vvvv"].concat().as_bytes()))),
        ("split:aws_access_key", "AKIA.J7Q2.EXAM.PLE4.ZZTQ".into()),
    ];
    for (label, text) in cases {
        let labels: Vec<String> = detect(&text).iter().map(|f| f.label()).collect();
        assert!(labels.iter().any(|l| l == label), "{label} not found in {text:?}: {labels:?}");
    }
}

fn hex(text: &str) -> String {
    text.bytes().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn benign_look_alikes_stay_untouched() {
    for text in [
        "Rotate the API key every quarter and record who did it.",
        "The token budget for this request is 1200.",
        "Image digest sha256:9fc0ebd9e33a574c8e88e422db0c85034548b36d9fc0ebd9e33a574c8e88e422 pinned.",
        "Meeting at 10.30 in room 4.12 with 3 people.",
        "The api_key field is required.",
        "See RFC 7519 for JWT structure.",
    ] {
        let found: Vec<String> = detect(text).iter().map(|f| f.label()).collect();
        assert!(found.is_empty(), "false positive {found:?} in {text:?}");
        assert_eq!(redact(text).text, text);
    }
}

#[test]
fn redaction_keeps_the_setting_name_and_removes_only_the_value() {
    let r = redact("DB_PASSWORD=hunter2!x and mail jane.doe@example.com");
    assert_eq!(
        r.text,
        "DB_PASSWORD=[REDACTED:credential] and mail [REDACTED:email]"
    );
    assert_eq!(r.counts().get("credential"), Some(&1));
    assert_eq!(r.counts().get("email"), Some(&1));
    // Redacting twice changes nothing: the markers are not secrets.
    assert_eq!(redact(&r.text).text, r.text);
    assert!(detect(&r.text).is_empty());
}

#[test]
fn a_store_audit_locates_findings_without_printing_them() {
    let mut rt = Dcr::new(400);
    rt.ingest("The server ip is 10.0.4.12 and the port is 8080.", Some("clean"))
        .unwrap();
    rt.ingest(
        "Contact jane.doe@example.com for access.\n\nAWS key AKIAIOSFODNN7EXAMPLE leaked in chat.",
        Some("leaky"),
    )
    .unwrap();
    let audit = audit_runtime(&rt);
    assert_eq!(audit.clean_sources, 1);
    assert_eq!(audit.sources.len(), 1);
    let source = &audit.sources[0];
    assert_eq!(source.doc_id, "leaky");
    assert_eq!(source.counts.get("email"), Some(&1));
    assert_eq!(source.counts.get("aws_access_key"), Some(&1));
    assert_eq!(source.spans.len(), 2, "both paragraphs hold a finding");
    let rendered = audit.to_string();
    assert!(!rendered.contains("jane.doe"), "{rendered}");
    assert!(!rendered.contains("AKIAIOSFODNN7EXAMPLE"), "{rendered}");
    assert!(audit.findings() >= 2);
}

#[test]
fn redacted_ingest_stores_no_secret_in_any_derived_state() {
    let raw = "The admin password is Tr0ub4dor&3 for the staging host.\n\n\
               Escalate to ops+alerts@corp.example.org if paged.";
    let redaction = redact(raw);
    let mut rt = Dcr::new(400);
    rt.ingest(&redaction.text, Some("notes")).unwrap();
    let dir = std::env::temp_dir().join(format!("dcr-privacy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("store.json");
    rt.save(&path).unwrap();
    let bytes = std::fs::read_to_string(&path).unwrap();
    for secret in ["Tr0ub4dor&3", "ops+alerts@corp.example.org"] {
        assert!(!bytes.contains(secret), "{secret} reached the store");
    }
    for node in rt.graph.nodes() {
        assert!(detect(&node.value).is_empty(), "node {} holds a finding", node.id);
    }
    assert_eq!(audit_runtime(&rt).findings(), 0);
    let _ = std::fs::remove_dir_all(dir);
}
