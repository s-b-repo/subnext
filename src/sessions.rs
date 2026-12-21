//! Session sharding — concurrency across conversations, not within one.
//!
//! `Dcr` is a single-writer facade: one conversation, one runtime, no interior
//! locking. Conversations are naturally independent, so the honest concurrency
//! model is to shard by session and lock at the shard boundary, which gives
//! continuous-batching-style throughput with zero changes to the runtime's
//! internals. `serve` puts that behind a dependency-free TCP protocol so N
//! clients can share one process.
//!
//! # What a session remembers, and where it lives
//!
//! A session used to be *only* an `Arc<Mutex<Dcr>>` in RAM: `capacity` was a
//! memory bound, an evicted conversation restarted cold, and a restart of the
//! process lost every conversation. That is fine for a working set and wrong
//! for a memory — a session that was asked something on Tuesday should still
//! know it on Wednesday.
//!
//! With a [`SessionStore`], the same router keeps the same sharding and the
//! same eviction policy, but a session's history is **durable**: the victim
//! branch writes before it drops, [`SessionRouter::route`] reopens a container
//! that already exists instead of starting cold, and an ingest that would
//! exceed the residency bound *spills* rather than being refused. `capacity`
//! then bounds what is *resident* (the fast path), not what is *remembered*
//! (everything) — which is the whole point of an external-state runtime.
//!
//! Eviction is still reported, because a durable session that reloads from
//! disk is a measurably different turn (a container open, an index rebuild)
//! and the caller is entitled to know that happened. `restored` counts the
//! opposite: a session that came back warm.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::authorization::{valid_label, PolicyEnforcementPoint, SessionPolicy};
use crate::runtime::Dcr;

/// Where a session's durable history lives, and what it costs to touch it.
///
/// A store is a directory holding one `.context` container per session, named
/// for the session id. Ids are restricted the same way `valid_label` restricts
/// them, so an id can never name a path outside the directory.
#[derive(Debug, Clone)]
pub struct SessionStore {
    root: PathBuf,
}

impl SessionStore {
    /// A store rooted at `root` (created on demand by the first write).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The root directory holding one container per session.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The container directory of `session`.
    pub fn container(&self, session: &str) -> PathBuf {
        self.root.join(session)
    }

    /// Does this session already have durable history?
    pub fn has(&self, session: &str) -> bool {
        if !valid_label(session) {
            return false;
        }
        self.container(session).join("manifest").is_file()
    }

    /// Open the session's container, or `None` when it has none yet (or the
    /// container is unreadable — the caller then starts fresh and the error is
    /// surfaced by [`Self::open_error`]'s counterpart path in the router).
    pub fn open(&self, session: &str, budget: usize) -> Option<Result<Dcr, String>> {
        if !self.has(session) {
            return None;
        }
        let path = self.container(session);
        Some(Dcr::open_context(&path, budget).map_err(|e| {
            format!("opening session container '{}': {e}", path.display())
        }))
    }

    /// Write the session's whole state as a new generation of its container.
    ///
    /// A container is content-addressed and chained, so an unchanged session
    /// rewrites nothing: the write is cheap enough to run at the end of every
    /// turn, which is what makes an eviction non-lossy.
    pub fn save(&self, session: &str, runtime: &Dcr) -> Result<(), String> {
        if !valid_label(session) {
            return Err(format!("'{session}' is not a usable session id"));
        }
        let path = self.container(session);
        std::fs::create_dir_all(&path)
            .map_err(|e| format!("creating '{}': {e}", path.display()))?;
        runtime
            .save_context(&path, None)
            .map(|_| ())
            .map_err(|e| format!("saving session '{}': {e}", session))
    }
}

/// One conversation = one runtime, optionally durable. Routing is by session
/// id; resident eviction is LRU, and an evicted or oversized session spills to
/// its [`SessionStore`] container instead of being forgotten.
///
/// Without a store this is exactly the old behaviour: memory is a bound and
/// an evicted conversation restarts cold. With one, `capacity` bounds
/// residency, not memory, and an evicted conversation resumes from its last
/// durable generation. A session mid-request is never evicted (that would
/// split a live conversation across two runtimes), so capacity is exceeded
/// while every slot is in flight.
pub struct SessionRouter {
    budget: usize,
    capacity: usize,
    sessions: HashMap<String, Arc<Mutex<Dcr>>>,
    ingested_bytes: HashMap<String, usize>,
    /// Oldest first, refreshed on touch.
    lru: VecDeque<String>,
    /// Sessions dropped to make room. A rising counter means capacity is too
    /// small for the working set, not that the router is misbehaving.
    pub evicted: u64,
    /// Sessions resumed from a durable container rather than started cold.
    pub restored: u64,
    /// The durable store, when this router has one. `None` is the historical,
    /// RAM-only behaviour.
    store: Option<SessionStore>,
    /// The last spill or restore failure, if any (see [`Self::last_error`]).
    last_spill_error: Option<String>,
    /// The last restore failure, if any.
    last_restore_error: Option<String>,
}

impl SessionRouter {
    pub fn new(budget: usize, capacity: usize) -> Self {
        Self {
            budget,
            capacity: capacity.max(1),
            sessions: HashMap::new(),
            ingested_bytes: HashMap::new(),
            lru: VecDeque::new(),
            evicted: 0,
            restored: 0,
            store: None,
            last_spill_error: None,
            last_restore_error: None,
        }
    }

    /// A router whose sessions also persist to `store`, so an evicted or
    /// oversized session spills and a later route reloads it.
    pub fn with_store(budget: usize, capacity: usize, store: SessionStore) -> Self {
        let mut router = Self::new(budget, capacity);
        router.store = Some(store);
        router
    }

    /// The durable store this router spills to, when it has one.
    pub fn store(&self) -> Option<&SessionStore> {
        self.store.as_ref()
    }

    /// Spill `session`'s runtime to its container. A no-op for a RAM-only
    /// router, and an error is returned rather than swallowed: a router that
    /// reports an eviction as safe when the write failed is lying.
    fn spill(&self, session: &str, runtime: &Dcr) -> Result<(), String> {
        match self.store.as_ref() {
            Some(store) => store.save(session, runtime),
            None => Ok(()),
        }
    }

    pub fn route(&mut self, session: &str) -> Arc<Mutex<Dcr>> {
        if !self.sessions.contains_key(session) {
            if self.sessions.len() >= self.capacity {
                // Evict the least-recently-used session that is not in flight.
                // An entry another thread is mid-request on (strong_count > 1)
                // must not be dropped from the map: the next request for that
                // id would spawn a second, cold runtime and split the
                // conversation's state across two runtimes.
                let victim = self
                    .lru
                    .iter()
                    .position(|id| {
                        id != session
                            && self
                                .sessions
                                .get(id)
                                .is_some_and(|d| Arc::strong_count(d) == 1)
                    })
                    .map(|pos| self.lru.remove(pos).unwrap());
                if let Some(oldest) = victim {
                    // Durable before dropped: with a store, eviction is a
                    // residency event, not a forgetting one. Without one, the
                    // spill is a no-op and this is the historical behaviour.
                    let runtime = self.sessions.get(&oldest).map(Arc::clone);
                    let spilled = runtime.as_ref().map_or(Ok(()), |runtime| {
                        self.spill(&oldest, &lock(runtime))
                    });
                    self.sessions.remove(&oldest);
                    self.ingested_bytes.remove(&oldest);
                    if spilled.is_err() {
                        // The write failed, so the session *is* lost. Report it
                        // as an eviction and keep the reason, rather than
                        // claiming a durability this router did not deliver.
                        self.last_spill_error = spilled.err();
                    }
                    self.evicted += 1;
                }
                // If every session is in flight, capacity is exceeded rather
                // than splitting a live conversation — a soft, reported-only
                // bound beats corrupting state.
            }
            // A session with durable history resumes from its container
            // instead of starting cold; one without is created fresh.
            let fresh = match self.store.as_ref().and_then(|store| store.open(session, self.budget))
            {
                Some(Ok(runtime)) => {
                    self.restored += 1;
                    runtime
                }
                Some(Err(error)) => {
                    // An unreadable container is reported, not silently
                    // replaced: a session that "lost its memory" without
                    // saying so is the failure this reports instead.
                    self.last_restore_error = Some(error);
                    Dcr::new(self.budget)
                }
                None => Dcr::new(self.budget),
            };
            self.sessions
                .insert(session.to_string(), Arc::new(Mutex::new(fresh)));
        }
        self.lru.retain(|id| id != session);
        self.lru.push_back(session.to_string());
        self.sessions[session].clone()
    }

    fn route_request(&mut self, session: &str, bytes: usize) -> Option<Arc<Mutex<Dcr>>> {
        if !self.sessions.contains_key(session) && self.sessions.len() >= self.capacity
            && self.sessions.values().all(|runtime| Arc::strong_count(runtime) > 1) {
            return None;
        }
        // With a store the per-session ingest total is a *residency* bound,
        // not a memory one: an oversized session spills and keeps going, so
        // "capacity reached" no longer means "conversation over". Without a
        // store the old refusal stands.
        let used = self.ingested_bytes.get(session).copied().unwrap_or(0);
        let total = used.checked_add(bytes)?;
        if total > MAX_INGEST_BODY {
// No store, no spill: the historical refusal stands — a RAM-only router's
            // session byte total is a memory bound, and an oversized one is
            // refused rather than spilled.
            self.store.as_ref()?;
            let runtime = self.route(session);
            let spilled = {
                let guard = lock(&runtime);
                self.spill(session, &guard)
            };
            match spilled {
                Ok(()) => {
                    // Spilled, so the resident counter resets: the bytes live
                    // in the container now, and the next turns start from
                    // there. The session keeps its slot.
                    self.ingested_bytes.insert(session.to_string(), bytes);
                    return Some(runtime);
                }
                Err(error) => {
                    self.last_spill_error = Some(error);
                    return None;
                }
            }
        }
        let runtime = self.route(session);
        self.ingested_bytes.insert(session.to_string(), total);
        Some(runtime)
    }

    /// The last error from spilling or restoring a session, kept so a caller
    /// can read it after the turn it happened in. Both are reported rather
    /// than swallowed: a silent failure here is silent data loss.
    pub fn last_error(&self) -> Option<&str> {
        self.last_spill_error
            .as_deref()
            .or(self.last_restore_error.as_deref())
    }

    /// Persist every resident session. The durability boundary a caller can
    /// invoke on shutdown, and the one a turn handler uses after each ingest.
    /// Returns how many sessions were written; an error names the first
    /// session that could not be.
    pub fn flush(&mut self) -> Result<usize, String> {
        if self.store.is_none() {
            return Ok(0);
        }
        let ids: Vec<String> = self.sessions.keys().cloned().collect();
        let mut written = 0usize;
        for id in ids {
            let runtime = match self.sessions.get(&id) {
                Some(runtime) => Arc::clone(runtime),
                None => continue,
            };
            self.spill(&id, &lock(&runtime))?;
            written += 1;
        }
        Ok(written)
    }

    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Is a runtime held for this session?
    pub fn contains(&self, session: &str) -> bool {
        self.sessions.contains_key(session)
    }

    /// Delete one session's memory: its runtime, its ingest accounting, its LRU
    /// slot and, with a store, its durable container. Returns `false` and
    /// removes nothing while a request holds the session — dropping it then
    /// would leave the in-flight request writing to a runtime nobody can reach.
    /// An unknown session is already gone and returns `true`.
    ///
    /// Deleting the container is what makes this a *removal* rather than a
    /// reset: a forgotten session must not answer the next request out of its
    /// Tuesday history. A container that cannot be deleted is reported through
    /// [`Self::last_error`] and the router still forgets the resident side —
    /// leaving a durable copy behind while claiming the session is gone would
    /// be the worse of the two errors.
    pub fn forget(&mut self, session: &str) -> bool {
        if self
            .sessions
            .get(session)
            .is_some_and(|runtime| Arc::strong_count(runtime) > 1)
        {
            return false;
        }
        self.sessions.remove(session);
        self.ingested_bytes.remove(session);
        self.lru.retain(|id| id != session);
        if let Some(store) = self.store.as_ref() {
            if valid_label(session) {
                let path = store.container(session);
                if path.exists() {
                    let removed = std::fs::remove_dir_all(&path).map_err(|e| {
                        format!("removing session container '{}': {e}", path.display())
                    });
                    if let Err(error) = removed {
                        self.last_spill_error = Some(error);
                    }
                }
            }
        }
        true
    }
}

/// A poisoned lock is a panicked turn, not corrupt state — the runtime is
/// single-writer, so the last completed write is intact. Recover rather than
/// kill the connection.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

/// Serve scoped sessions over loopback. Authenticate each connection using
/// `AUTH <credential>`, then address sessions as `<workspace>/<session>`.
/// The operator policy is re-read before each operation.
pub fn serve(listener: TcpListener, router: Arc<Mutex<SessionRouter>>, policy: SessionPolicy) -> std::io::Result<()> {
    if !listener.local_addr()?.ip().is_loopback() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "session listener must bind to loopback"));
    }
    listener.set_nonblocking(true)?;
    let connections = Arc::new(());
    while policy.running() {
        match listener.accept() {
            Ok((stream, _)) => {
                if Arc::strong_count(&connections) > 32 || stream.set_nonblocking(false).is_err() {
                    continue;
                }
                let router = Arc::clone(&router);
                let policy = policy.clone();
                let slot = Arc::clone(&connections);
                std::thread::spawn(move || {
                    let _slot = slot;
                    handle(stream, router, &policy);
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(25)),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

const MAX_INGEST_BODY: usize = 16 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_FRAME: u64 = 16_384;

fn respond(stream: &mut TcpStream, text: &str) {
    drop(stream.write_all(text.as_bytes()));
}

fn read_frame(reader: &mut impl BufRead) -> Option<String> {
    let mut line = String::new();
    let size = reader.take(MAX_FRAME + 1).read_line(&mut line).ok()? as u64;
    (size <= MAX_FRAME && line.ends_with('\n')).then(|| line.trim_end_matches(['\r', '\n']).to_string())
}

fn handle(mut stream: TcpStream, router: Arc<Mutex<SessionRouter>>, policy: &SessionPolicy) {
    let Ok(read_half) = stream.try_clone() else { return; };
    if read_half.set_read_timeout(Some(READ_TIMEOUT)).is_err() || stream.set_write_timeout(Some(READ_TIMEOUT)).is_err() { return; }
    let mut reader = BufReader::new(read_half);
    let login = read_frame(&mut reader);
    let Some(credential) = login.as_deref().and_then(|line| line.strip_prefix("AUTH ")) else {
        respond(&mut stream, "ERR authentication required\n");
        return;
    };
    if policy.authenticate(credential).is_none() {
        respond(&mut stream, "ERR authentication required\n");
        return;
    }
    respond(&mut stream, "OK\n");
    let mut gate = PolicyEnforcementPoint::default();
    for _ in 0..128 {
        let Some(line) = read_frame(&mut reader) else { return; };
        let mut parts = line.splitn(3, ' ');
        let (Some(command), Some(target), Some(argument)) = (parts.next(), parts.next(), parts.next()) else { return; };
        let Some((workspace, session)) = target.split_once('/') else { return; };
        let operation = match command { "ASK" => "ask", "INGEST" => "ingest", _ => return };
        let identity = policy.authenticate(credential);
        if !valid_label(session) || !gate.enforce(identity.as_ref(), operation, workspace) {
            respond(&mut stream, "ERR session access denied\n");
            return;
        }

        let body = if operation == "ingest" {
            let Some(length) = argument.trim().parse::<usize>().ok().filter(|n| *n <= MAX_INGEST_BODY) else {
                respond(&mut stream, "ERR invalid ingest length\n");
                return;
            };
            let mut body = vec![0u8; length];
            if reader.read_exact(&mut body).is_err() { return; }
            Some(body)
        } else {
            None
        };
        let Some(runtime) = lock(&router).route_request(target, body.as_ref().map_or(0, Vec::len)) else {
            respond(&mut stream, "ERR session capacity reached\n");
            continue;
        };
        let mut runtime = lock(&runtime);
        let identity = policy.authenticate(credential);
        if !gate.enforce(identity.as_ref(), operation, workspace) { return; }
        match body {
            Some(body) => {
                let result = runtime.ingest(&String::from_utf8_lossy(&body), None);
                // The turn boundary: spill the session so an eviction, a
                // restart or a process exit does not lose what was just
                // handed over. An ingest that succeeded but could not be
                // persisted is an error on the wire, not a silent OK.
                let flushed = lock(&router).flush();
                match (result, flushed) {
                    (Ok(_), Ok(_)) => respond(&mut stream, "OK\n"),
                    (Err(e), _) => respond(&mut stream, &format!("ERR {e}\n")),
                    (Ok(_), Err(e)) => respond(&mut stream, &format!("ERR {e}\n")),
                }
            }
            None => {
                let answer = runtime.ask(argument, None);
                // Reads spill too: an answer's own working-set changes are
                // part of the session's state, and a container is
                // content-addressed, so an unchanged session costs nothing.
                drop(lock(&router).flush());
                respond(&mut stream, &format!("OK {}\n{}", answer.text.len(), answer.text));
            }
        }
    }
}
