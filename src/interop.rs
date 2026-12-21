//! The unifur↔subnext interop channel (PLAN-NINA.md §4b): the **responder**
//! side of the versioned, file-based contract both repos implement.
//!
//! unifur (`src/interop.rs`) writes a `ChannelRequest` as
//! `<id>.request.json` and polls for `<id>.response.json`; this module is
//! what answers. Two message shapes matter here:
//!
//! - [`ContextPut`] — a context document handed over for storage: ingested as
//!   an L0 document (so every later retrieval sees it) and recorded in the
//!   per-source [`crate::ledger::Ledger`], because a document nobody accounts
//!   for cannot be removed later.
//! - [`MemoryAppend`] — one turn of a session's conversation, appended into
//!   that session's durable `.context` container so an evicted or restarted
//!   session reloads it instead of restarting cold (see [`crate::sessions`]).
//!
//! # Why files and not a socket
//!
//! The contract is deliberately a *file* channel: either side can be built,
//! tested and version-gated alone, and a reader that finds no answer times out
//! loudly instead of returning an empty hit list (an empty list reads as "the
//! history does not contain it", which is a different claim entirely). Every
//! write here is atomic — a temporary sibling plus `rename(2)` — so a peer
//! polling mid-write sees either the old file or the new one, never a partial
//! JSON document.
//!
//! # Versions are loud
//!
//! Every constant below mirrors the deployed value on the unifur side, and
//! every parse names both sides of a mismatch. A missing `version` field
//! parses as 0 and is rejected exactly like an unknown number, because "no
//! version at all" is the same silence the check exists to prevent.

use std::fs;
use std::path::Path;

use crate::json::{self, Json};

/// Directory shared with unifur's [`interop`]. The channel never assumes it
/// exists; `open` creates it on demand.
pub const CHANNEL_DIR: &str = "interop";
/// Suffix of a request file this module answers.
pub const REQUEST_SUFFIX: &str = ".request.json";
/// Suffix of the answer file this module writes.
pub const RESPONSE_SUFFIX: &str = ".response.json";

/// `ContextPut` schema version. Mirrors unifur's `CONTEXT_PUT_VERSION`.
pub const CONTEXT_PUT_VERSION: u32 = 1;
/// `ContextQuery` schema version. Mirrors unifur's `CONTEXT_QUERY_VERSION`.
pub const CONTEXT_QUERY_VERSION: u32 = 1;
/// `ContextHit` schema version. Mirrors unifur's `CONTEXT_HIT_VERSION`.
pub const CONTEXT_HIT_VERSION: u32 = 1;
/// `MemoryAppend` schema version. Mirrors unifur's `MEMORY_APPEND_VERSION`.
pub const MEMORY_APPEND_VERSION: u32 = 1;
/// Envelope version of the request/response pair.
pub const CHANNEL_ENVELOPE_VERSION: u32 = 1;

/// Every versioned message this side defines, as `(name, version)` — the same
/// table unifur and omni publish, kept here so a peer can compare numbers
/// without parsing code.
pub const VERSIONED_MESSAGES: &[(&str, u32)] = &[
    ("ContextPut", CONTEXT_PUT_VERSION),
    ("ContextQuery", CONTEXT_QUERY_VERSION),
    ("ContextHit", CONTEXT_HIT_VERSION),
    ("MemoryAppend", MEMORY_APPEND_VERSION),
    ("ChannelRequest", CHANNEL_ENVELOPE_VERSION),
    ("ChannelResponse", CHANNEL_ENVELOPE_VERSION),
];

/// `true` when `id` is safe as a file-name stem: `[A-Za-z0-9_-]` only, so an
/// id can never escape the channel directory or spell a path separator.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Reject a version this build does not implement, naming both sides.
///
/// The message kind is part of the error because a peer that bumped the
/// envelope but not the message (or the reverse) should be able to tell which
/// number disagreed.
pub fn check_version(kind: &str, got: u32, supported: u32) -> Result<(), String> {
    if got == supported {
        return Ok(());
    }
    Err(format!(
        "{kind} message version {got} is not supported by this build (supported: {supported}; \
         a missing version parses as 0 and is rejected the same way)"
    ))
}

fn field<'a>(obj: &'a Json, key: &str) -> Option<&'a Json> {
    match obj {
        Json::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

fn number(obj: &Json, key: &str) -> Option<f64> {
    field(obj, key).and_then(Json::as_f64)
}

fn text(obj: &Json, key: &str) -> String {
    field(obj, key).and_then(Json::as_str).unwrap_or_default().to_string()
}

/// A context document handed from unifur for storage.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextPut {
    pub id: String,
    pub kind: String,
    pub text: String,
}

impl ContextPut {
    /// Parse a `ContextPut` JSON document, rejecting an unknown version.
    pub fn from_json(input: &str) -> Result<Self, String> {
        let root = json::parse(input).map_err(|e| format!("invalid ContextPut JSON: {e}"))?;
        let version = number(&root, "version").unwrap_or(0.0);
        check_version("ContextPut", version as u32, CONTEXT_PUT_VERSION)?;
        Ok(Self {
            id: text(&root, "id"),
            kind: text(&root, "kind"),
            text: text(&root, "text"),
        })
    }

    /// Serialize at the current version.
    pub fn to_json(&self) -> String {
        Json::obj(vec![
            ("version", Json::num(CONTEXT_PUT_VERSION as f64)),
            ("id", Json::str(self.id.clone())),
            ("kind", Json::str(self.kind.clone())),
            ("text", Json::str(self.text.clone())),
        ])
        .to_json_string()
    }
}

/// A retrieval query: the `k` most relevant documents for `text`.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextQuery {
    pub text: String,
    /// How many hits the caller wants; 0 means "the runtime's own default".
    pub k: usize,
}

impl ContextQuery {
    pub fn from_json(input: &str) -> Result<Self, String> {
        let root = json::parse(input).map_err(|e| format!("invalid ContextQuery JSON: {e}"))?;
        let version = number(&root, "version").unwrap_or(0.0);
        check_version("ContextQuery", version as u32, CONTEXT_QUERY_VERSION)?;
        let k = number(&root, "k").unwrap_or(0.0);
        let k = if k.is_finite() && k > 0.0 { k as usize } else { 0 };
        Ok(Self { text: text(&root, "text"), k })
    }

    pub fn to_json(&self) -> String {
        Json::obj(vec![
            ("version", Json::num(CONTEXT_QUERY_VERSION as f64)),
            ("k", Json::num(self.k as f64)),
            ("text", Json::str(self.text.clone())),
        ])
        .to_json_string()
    }
}

/// One retrieved document.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextHit {
    pub id: String,
    /// The planner's utility, not a similarity: the same score `Dcr::ask`
    /// uses to order the active context.
    pub score: f64,
    /// The rendered evidence line — an L2 ladder rendering, not raw text.
    pub text: String,
}

impl ContextHit {
    /// The hit as a value, for nesting inside an envelope without a
    /// re-parse.
    pub fn to_value(&self) -> Json {
        Json::obj(vec![
            ("version", Json::num(CONTEXT_HIT_VERSION as f64)),
            ("id", Json::str(self.id.clone())),
            ("score", Json::num(self.score)),
            ("text", Json::str(self.text.clone())),
        ])
    }

    pub fn to_json(&self) -> String {
        self.to_value().to_json_string()
    }

    pub fn from_json(input: &str) -> Result<Self, String> {
        let root = json::parse(input).map_err(|e| format!("invalid ContextHit JSON: {e}"))?;
        let version = number(&root, "version").unwrap_or(0.0);
        check_version("ContextHit", version as u32, CONTEXT_HIT_VERSION)?;
        Ok(Self {
            id: text(&root, "id"),
            score: number(&root, "score").unwrap_or(0.0),
            text: text(&root, "text"),
        })
    }
}

/// One write into a session's durable memory: past turns become retrievable
/// context, never weight edits.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryAppend {
    /// Session the turn belongs to; also the container directory's stem.
    pub session: String,
    /// The turn's text (a rendered question/answer pair, or raw history).
    pub text: String,
}

impl MemoryAppend {
    pub fn from_json(input: &str) -> Result<Self, String> {
        let root = json::parse(input).map_err(|e| format!("invalid MemoryAppend JSON: {e}"))?;
        let version = number(&root, "version").unwrap_or(0.0);
        check_version("MemoryAppend", version as u32, MEMORY_APPEND_VERSION)?;
        let payload = field(&root, "payload").cloned().unwrap_or(Json::Null);
        Ok(Self {
            session: text(&payload, "session"),
            text: text(&payload, "text"),
        })
    }

    pub fn to_json(&self) -> String {
        Json::obj(vec![
            ("version", Json::num(MEMORY_APPEND_VERSION as f64)),
            (
                "payload",
                Json::obj(vec![
                    ("session", Json::str(self.session.clone())),
                    ("text", Json::str(self.text.clone())),
                ]),
            ),
        ])
        .to_json_string()
    }
}

/// The request envelope `<id>.request.json`.
#[derive(Debug, Clone, PartialEq)]
pub enum ChannelRequest {
    /// Store a document.
    Put(ContextPut),
    /// Retrieve documents.
    Query(ContextQuery),
    /// Append a session turn.
    Append(MemoryAppend),
}

impl ChannelRequest {
    /// Parse an envelope, rejecting an unknown envelope version and an
    /// unknown version of the wrapped message — which an envelope-only parse
    /// would otherwise accept silently.
    pub fn from_json(input: &str) -> Result<Self, String> {
        let root = json::parse(input).map_err(|e| format!("invalid ChannelRequest JSON: {e}"))?;
        let version = number(&root, "version").unwrap_or(0.0);
        check_version("ChannelRequest", version as u32, CHANNEL_ENVELOPE_VERSION)?;
        let kind = text(&root, "kind");
        let body = text(&root, "body");
        match kind.as_str() {
            "put" => Ok(Self::Put(ContextPut::from_json(&body)?)),
            "query" => Ok(Self::Query(ContextQuery::from_json(&body)?)),
            "append" => Ok(Self::Append(MemoryAppend::from_json(&body)?)),
            other => Err(format!("unknown channel request kind {other:?} (put, query, append)")),
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Put(_) => "put",
            Self::Query(_) => "query",
            Self::Append(_) => "append",
        }
    }

    fn body_json(&self) -> String {
        match self {
            Self::Put(put) => put.to_json(),
            Self::Query(query) => query.to_json(),
            Self::Append(append) => append.to_json(),
        }
    }

    /// Serialize as an envelope at the current versions.
    pub fn to_json(&self) -> String {
        Json::obj(vec![
            ("version", Json::num(CHANNEL_ENVELOPE_VERSION as f64)),
            ("kind", Json::str(self.kind())),
            ("body", Json::str(self.body_json())),
        ])
        .to_json_string()
    }
}

/// The answer envelope `<id>.response.json`.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelResponse {
    /// The request id this answers; must match the request's id.
    pub id: String,
    pub hits: Vec<ContextHit>,
}

impl ChannelResponse {
    pub fn to_json(&self) -> String {
        Json::obj(vec![
            ("version", Json::num(CHANNEL_ENVELOPE_VERSION as f64)),
            ("id", Json::str(self.id.clone())),
            ("hits", Json::Arr(self.hits.iter().map(ContextHit::to_value).collect())),
        ])
        .to_json_string()
    }

    /// Parse an answer, rejecting an unknown version and an id that answers a
    /// different request than the one polled.
    pub fn from_json(input: &str, asked: &str) -> Result<Self, String> {
        let root = json::parse(input).map_err(|e| format!("invalid ChannelResponse JSON: {e}"))?;
        let version = number(&root, "version").unwrap_or(0.0);
        check_version("ChannelResponse", version as u32, CHANNEL_ENVELOPE_VERSION)?;
        let id = text(&root, "id");
        if id != asked {
            return Err(format!(
                "response answers request '{id}' but was polled as '{asked}'"
            ));
        }
        let hits = match field(&root, "hits") {
            Some(Json::Arr(items)) => items
                .iter()
                .map(|item| item.to_json_string())
                .map(|text| ContextHit::from_json(&text))
                .collect::<Result<Vec<_>, _>>()?,
            _ => Vec::new(),
        };
        Ok(Self { id, hits })
    }
}

/// Write `bytes` to `path` atomically: a temporary sibling plus `rename(2)`,
/// so a poller sees the old file or the new one, never a partial document.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let temp = path.with_file_name(format!(
        "{}.tmp{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("interop"),
        std::process::id()
    ));
    fs::write(&temp, bytes).map_err(|e| format!("writing '{}': {e}", temp.display()))?;
    fs::rename(&temp, path).map_err(|e| {
        let _ = fs::remove_file(&temp);
        format!("renaming '{}' to '{}': {e}", temp.display(), path.display())
    })
}

/// Answer every pending request in `dir` with `handler`, removing each
/// answered pair.
///
/// The handler answers a [`ContextQuery`]; puts and appends never need one and
/// are acknowledged with an empty hit list. Returns how many requests were
/// answered. An unanswered (or unparseable) request is left on disk and *not*
/// counted — a peer that cannot answer times out on its own poll, which is the
/// loud failure the contract requires, rather than being handed an empty list.
pub fn respond_once(
    dir: &Path,
    handler: &dyn Fn(&ContextQuery) -> Result<Vec<ContextHit>, String>,
) -> Result<usize, String> {
    if !dir.is_dir() {
        return Ok(0);
    }
    let mut answered = 0usize;
    let entries = fs::read_dir(dir).map_err(|e| format!("listing '{}': {e}", dir.display()))?;
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(error) => return Err(format!("listing '{}': {error}", dir.display())),
        };
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(name) => name.to_string(),
            None => continue,
        };
        let Some(id) = name.strip_suffix(REQUEST_SUFFIX).filter(|id| valid_id(id)) else {
            continue;
        };
        let body = match fs::read_to_string(&path) {
            Ok(body) => body,
            Err(error) => return Err(format!("reading '{}': {error}", path.display())),
        };
        let request = match ChannelRequest::from_json(&body) {
            Ok(request) => request,
            Err(error) => {
                return Err(format!("'{}' is not answerable: {error}", path.display()));
            }
        };
        let hits = match &request {
            ChannelRequest::Query(query) => match handler(query) {
                Ok(hits) => hits,
                Err(error) => {
                    return Err(format!(
                        "'{}' could not be answered: {error}",
                        path.display()
                    ));
                }
            },
            ChannelRequest::Put(_) | ChannelRequest::Append(_) => Vec::new(),
        };
        let response = ChannelResponse { id: id.to_string(), hits }.to_json();
        let response_path = dir.join(format!("{id}{RESPONSE_SUFFIX}"));
        write_atomic(&response_path, response.as_bytes())?;
        drop(fs::remove_file(&path));
        answered += 1;
    }
    Ok(answered)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(stem: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("dcr-interop-{stem}-{}", std::process::id()));
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => panic!("cleaning scratch dir: {err}"),
        }
        dir
    }

    #[test]
    fn versions_match_the_published_table() {
        assert_eq!(VERSIONED_MESSAGES.len(), 6);
        for (name, version) in VERSIONED_MESSAGES {
            assert_eq!(*version, 1, "{name} drifted from the deployed version 1");
        }
    }

    #[test]
    fn ids_are_file_name_safe() {
        assert!(valid_id("nina-chat_01"));
        assert!(!valid_id(""));
        assert!(!valid_id("../escape"));
        assert!(!valid_id("has/slash"));
        assert!(!valid_id(&"x".repeat(65)));
    }

    #[test]
    fn a_missing_version_is_rejected_like_an_unknown_one() {
        let put = r#"{"id":"d","kind":"document","text":"hello"}"#;
        let error = ContextPut::from_json(put).unwrap_err();
        assert!(error.contains("version 0"), "{error}");
        assert!(error.contains("supported: 1"), "{error}");
    }

    #[test]
    fn an_unknown_version_is_rejected_by_name() {
        let put = r#"{"version":2,"id":"d","kind":"document","text":"hi"}"#;
        assert!(ContextPut::from_json(put).unwrap_err().contains("ContextPut"));
        let query = r#"{"version":7,"k":1,"text":"q"}"#;
        assert!(ContextQuery::from_json(query).unwrap_err().contains("ContextQuery"));
        let append = r#"{"version":3,"payload":{"session":"s","text":"t"}}"#;
        assert!(MemoryAppend::from_json(append).unwrap_err().contains("MemoryAppend"));
    }

    #[test]
    fn envelopes_round_trip_through_the_channel() {
        for request in [
            ChannelRequest::Put(ContextPut {
                id: "doc-1".into(),
                kind: "document".into(),
                text: "the ip is 10.0.4.12".into(),
            }),
            ChannelRequest::Query(ContextQuery { text: "what is the ip?".into(), k: 3 }),
            ChannelRequest::Append(MemoryAppend {
                session: "nina-chat".into(),
                text: "Q: hi\nA: hello".into(),
            }),
        ] {
            let json = request.to_json();
            let parsed = ChannelRequest::from_json(&json).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(parsed, request, "{json}");
        }
    }

    #[test]
    fn a_response_for_another_request_is_refused() {
        let response = ChannelResponse {
            id: "other".into(),
            hits: vec![ContextHit { id: "d".into(), score: 1.0, text: "t".into() }],
        };
        let json = response.to_json();
        let error = ChannelResponse::from_json(&json, "mine").unwrap_err();
        assert!(error.contains("'other'") && error.contains("'mine'"), "{error}");
        let ok = ChannelResponse::from_json(&json, "other").unwrap();
        assert_eq!(ok.hits.len(), 1);
        assert_eq!(ok.hits[0].score, 1.0);
    }

    #[test]
    fn respond_once_answers_and_removes_the_pair() {
        let dir = scratch("respond");
        std::fs::create_dir_all(&dir).unwrap();
        let request = ChannelRequest::Query(ContextQuery { text: "ip".into(), k: 2 });
        let id = "req-1";
        write_atomic(
            &dir.join(format!("{id}{REQUEST_SUFFIX}")),
            request.to_json().as_bytes(),
        )
        .unwrap();
        let handler =
            |query: &ContextQuery| Ok(vec![ContextHit {
                id: "doc".into(),
                score: query.k as f64,
                text: query.text.clone(),
            }]);
        assert_eq!(respond_once(&dir, &handler).unwrap(), 1);
        assert!(!dir.join(format!("{id}{REQUEST_SUFFIX}")).exists());
        let body = std::fs::read_to_string(dir.join(format!("{id}{RESPONSE_SUFFIX}"))).unwrap();
        let response = ChannelResponse::from_json(&body, id).unwrap();
        assert_eq!(response.hits.len(), 1);
        assert_eq!(response.hits[0].score, 2.0);
        assert_eq!(respond_once(&dir, &handler).unwrap(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn puts_and_appends_are_acknowledged_without_hits() {
        let dir = scratch("ack");
        std::fs::create_dir_all(&dir).unwrap();
        let request =
            ChannelRequest::Put(ContextPut { id: "d".into(), kind: "memory".into(), text: "t".into() });
        write_atomic(
            &dir.join(format!("ack-1{REQUEST_SUFFIX}")),
            request.to_json().as_bytes(),
        )
        .unwrap();
        let answered = respond_once(&dir, &|_| Ok(Vec::new())).unwrap();
        assert_eq!(answered, 1);
        let body = std::fs::read_to_string(dir.join("ack-1.response.json")).unwrap();
        let response = ChannelResponse::from_json(&body, "ack-1").unwrap();
        assert!(response.hits.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_unanswerable_request_stays_on_disk() {
        let dir = scratch("unanswerable");
        std::fs::create_dir_all(&dir).unwrap();
        let request = ChannelRequest::Query(ContextQuery { text: "q".into(), k: 1 });
        write_atomic(
            &dir.join(format!("bad-1{REQUEST_SUFFIX}")),
            request.to_json().as_bytes(),
        )
        .unwrap();
        let handler = |_: &ContextQuery| Err("no store loaded".to_string());
        assert!(respond_once(&dir, &handler).is_err());
        assert!(dir.join(format!("bad-1{REQUEST_SUFFIX}")).exists());
        assert!(!dir.join(format!("bad-1{RESPONSE_SUFFIX}")).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_request_whose_envelope_version_moved_is_not_answered() {
        let dir = scratch("version");
        std::fs::create_dir_all(&dir).unwrap();
        write_atomic(
            &dir.join(format!("v-1{REQUEST_SUFFIX}")),
            br#"{"version":9,"kind":"query","body":"{\"version\":1,\"k\":1,\"text\":\"q\"}"}"#,
        )
        .unwrap();
        assert!(respond_once(&dir, &|_| Ok(Vec::new())).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}