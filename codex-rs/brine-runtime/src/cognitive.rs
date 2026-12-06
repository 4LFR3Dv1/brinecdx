//! Native FCD-001 cognitive session observation producer (`creact.cognitive-observation.v1`).
//!
//! Emits strictly bounded, opt-in full JSON snapshots over connectionless Unix datagram
//! sockets (`AF_UNIX`, `SOCK_DGRAM`) to a local FOAD `cognitive.sock` receiver.
//! Observation only: never grants execution authority, never scrapes terminal output,
//! never emits prompts/messages/reasoning/environment/secrets, and never blocks or fails
//! the hosting runtime when the receiver is absent, restarted, or saturated.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering as AtomicOrdering;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use serde::Deserialize;
use serde::Serialize;
use uuid::Uuid;

/// Wire schema version matching `ops/creact/foad/cognitive.py:SCHEMA`.
pub const COGNITIVE_OBSERVATION_SCHEMA: &str = "creact.cognitive-observation.v1";
/// Environment variable enabling opt-in FCD-001 emission to a local Unix datagram socket.
pub const COGNITIVE_SOCKET_ENV: &str = "CREACT_COGNITIVE_SOCKET";
/// Hard datagram byte cap matching `ops/creact/foad/cognitive.py:MAX_PACKET`.
pub const MAX_PACKET_BYTES: usize = 8192;
/// Hard per-instance thread cap matching `ops/creact/foad/cognitive.py:MAX_THREADS`.
pub const MAX_THREADS: usize = 4;
/// Maximum valid epoch timestamp matching `ops/creact/foad/cognitive.py:timestamp`.
pub const MAX_EPOCH_SECONDS: f64 = 253_402_300_799.0;
/// Maximum valid slug length matching `ops/creact/foad/cognitive.py:SLUG` (`1 + 95`).
pub const MAX_SLUG_LEN: usize = 96;
/// Default periodic full-snapshot heartbeat cadence (below receiver `PRESENCE_TTL = 20s`).
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);

/// Stream continuity state matching `ops/creact/foad/cognitive.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamState {
    Connected,
    Disconnected,
    Partial,
}

/// Configured model route fact (`route`). All three keys are always emitted (`null` allowed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedRoute {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub effort: Option<String>,
}

impl ObservedRoute {
    pub fn sanitized(
        model: Option<&str>,
        provider: Option<&str>,
        effort: Option<&str>,
    ) -> Self {
        Self {
            model: sanitize_slug(model),
            provider: sanitize_slug(provider),
            effort: sanitize_slug(effort),
        }
    }
}

/// Active wait flags allowed iff `status.type == "active"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ObservedActiveFlag {
    WaitingOnApproval,
    WaitingOnUserInput,
}

/// Native thread status matching `ops/creact/foad/cognitive.py:status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum ObservedThreadStatus {
    Idle,
    NotLoaded,
    SystemError,
    Active {
        #[serde(rename = "activeFlags")]
        active_flags: Vec<ObservedActiveFlag>,
    },
}

impl ObservedThreadStatus {
    pub fn active(flags: impl IntoIterator<Item = ObservedActiveFlag>) -> Self {
        let mut deduped = Vec::new();
        for flag in flags {
            if !deduped.contains(&flag) && deduped.len() < 2 {
                deduped.push(flag);
            }
        }
        Self::Active {
            active_flags: deduped,
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(self, Self::Active { .. })
    }
}

/// Native turn status matching `ops/creact/foad/cognitive.py:turn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ObservedTurnStatus {
    Completed,
    Interrupted,
    Failed,
    InProgress,
}

/// Native turn lifecycle fact (`turn`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedTurn {
    pub id: String,
    pub status: ObservedTurnStatus,
}

/// Token counter breakdown matching `ops/creact/foad/cognitive.py:breakdown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ObservedTokenBreakdown {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_input_tokens: Option<u64>,
    pub output_tokens: u64,
    pub reasoning_output_tokens: u64,
    pub total_tokens: u64,
}

impl ObservedTokenBreakdown {
    /// Builds a validated breakdown from signed native counters, returning `None` if any
    /// required counter is negative (never fabricates zero for invalid signed values).
    pub fn from_signed(
        input_tokens: i64,
        cached_input_tokens: i64,
        cache_write_input_tokens: Option<i64>,
        output_tokens: i64,
        reasoning_output_tokens: i64,
        total_tokens: i64,
    ) -> Option<Self> {
        let cache_write = match cache_write_input_tokens {
            Some(v) => Some(valid_counter(v)?),
            None => None,
        };
        Some(Self {
            input_tokens: valid_counter(input_tokens)?,
            cached_input_tokens: valid_counter(cached_input_tokens)?,
            cache_write_input_tokens: cache_write,
            output_tokens: valid_counter(output_tokens)?,
            reasoning_output_tokens: valid_counter(reasoning_output_tokens)?,
            total_tokens: valid_counter(total_tokens)?,
        })
    }
}

/// Native token usage fact (`usage`) matching `ops/creact/foad/cognitive.py:usage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ObservedUsage {
    pub turn_id: String,
    pub total: ObservedTokenBreakdown,
    pub last: ObservedTokenBreakdown,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_context_window: Option<u64>,
}

/// Timestamped fact wrapper matching `{"observed_at": <epoch>, "value": ...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedFact<T> {
    pub observed_at: f64,
    pub value: T,
}

/// Per-thread observed facts (`route`, `status`, `turn`, `usage`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedThreadFacts {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<ObservedFact<ObservedRoute>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<ObservedFact<ObservedThreadStatus>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn: Option<ObservedFact<ObservedTurn>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<ObservedFact<ObservedUsage>>,
}

/// Thread entry in a full cognitive snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedThreadSnapshot {
    pub thread_id: String,
    pub facts: ObservedThreadFacts,
}

/// Full FCD-001 snapshot matching `ops/creact/foad/cognitive.py:decode`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CognitiveSnapshot {
    pub schema: String,
    pub instance_id: String,
    pub sequence: u64,
    pub observed_at: f64,
    pub stream: StreamState,
    pub threads: Vec<ObservedThreadSnapshot>,
}

/// Delivery statistics exposed for diagnostics and tests (never sent over the wire).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeliveryStats {
    pub sent_count: u64,
    pub dropped_count: u64,
    pub last_sequence: u64,
}

/// Validates exact lowercase hyphenated UUID (`[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}`).
pub fn is_valid_uuid(value: &str) -> bool {
    if value.len() != 36 {
        return false;
    }
    for (idx, b) in value.bytes().enumerate() {
        let is_dash = matches!(idx, 8 | 13 | 18 | 23);
        if is_dash {
            if b != b'-' {
                return false;
            }
        } else if !matches!(b, b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
    }
    true
}

/// Validates a non-negative integer counter within `[0, i64::MAX]`.
pub fn valid_counter(value: i64) -> Option<u64> {
    u64::try_from(value).ok()
}

/// Validates a slug against `^[A-Za-z0-9][A-Za-z0-9._:/-]{0,95}$`.
pub fn sanitize_slug(value: Option<&str>) -> Option<String> {
    let raw = value?.trim();
    if raw.is_empty() || raw.len() > MAX_SLUG_LEN {
        return None;
    }
    let bytes = raw.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return None;
    }
    if bytes.iter().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-')
    }) {
        Some(raw.to_owned())
    } else {
        None
    }
}

/// Validates an epoch timestamp matching `cognitive.py:timestamp`.
pub fn valid_timestamp(value: f64) -> Option<f64> {
    if value.is_finite() && value > 0.0 && value <= MAX_EPOCH_SECONDS {
        Some(value)
    } else {
        None
    }
}

/// Current wall-clock epoch seconds (finite positive float).
pub fn current_epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .ok()
        .and_then(valid_timestamp)
        .unwrap_or(1.0)
}

#[derive(Debug, Clone)]
struct TrackedThread {
    facts: ObservedThreadFacts,
    last_event_at: f64,
}

impl TrackedThread {
    fn is_live_priority(&self) -> bool {
        self.facts
            .status
            .as_ref()
            .is_some_and(|f| f.value.is_active())
            || self
                .facts
                .turn
                .as_ref()
                .is_some_and(|f| f.value.status == ObservedTurnStatus::InProgress)
    }
}

/// Pure, deterministic FCD-001 state machine for one runtime process instance.
///
/// Tracks explicitly observed facts per thread with individual fact timestamps,
/// monotonic sequence numbers, non-decreasing snapshot timestamps, stream continuity,
/// and deterministic `MAX_THREADS` / `MAX_PACKET_BYTES` bounding.
#[derive(Debug, Clone)]
pub struct CognitiveObservationState {
    instance_id: String,
    sequence: u64,
    last_snapshot_at: f64,
    stream: StreamState,
    threads: BTreeMap<String, TrackedThread>,
}

impl CognitiveObservationState {
    pub fn new() -> Self {
        Self::with_instance_id(Uuid::new_v4().hyphenated().to_string())
    }

    pub fn with_instance_id(instance_id: String) -> Self {
        let valid_id = if is_valid_uuid(&instance_id) {
            instance_id
        } else {
            Uuid::new_v4().hyphenated().to_string()
        };
        Self {
            instance_id: valid_id,
            sequence: 0,
            last_snapshot_at: 0.0,
            stream: StreamState::Connected,
            threads: BTreeMap::new(),
        }
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    pub fn stream(&self) -> StreamState {
        self.stream
    }

    pub fn thread_count(&self) -> usize {
        self.threads.len()
    }

    fn normalize_now(&mut self, now: f64) -> f64 {
        let candidate = valid_timestamp(now).unwrap_or_else(current_epoch_seconds);
        let monotonic = if self.last_snapshot_at > 0.0 {
            candidate.max(self.last_snapshot_at)
        } else {
            candidate
        };
        self.last_snapshot_at = monotonic;
        monotonic
    }

    fn upsert_thread(&mut self, thread_id: &str, now: f64) -> Option<(&mut TrackedThread, f64)> {
        if !is_valid_uuid(thread_id) {
            return None;
        }
        let ts = self.normalize_now(now);
        let entry = self
            .threads
            .entry(thread_id.to_owned())
            .or_insert_with(|| TrackedThread {
                facts: ObservedThreadFacts::default(),
                last_event_at: ts,
            });
        entry.last_event_at = entry.last_event_at.max(ts);
        Some((entry, ts))
    }

    /// Registers a thread without fabricating any facts.
    pub fn ensure_thread(&mut self, thread_id: &str, now: f64) -> bool {
        self.upsert_thread(thread_id, now).is_some()
    }

    /// Removes a closed/archived/deleted thread from the active snapshot.
    pub fn remove_thread(&mut self, thread_id: &str) -> bool {
        self.threads.remove(thread_id).is_some()
    }

    /// Records an explicitly observed model/provider/effort route for a thread.
    pub fn update_route(&mut self, thread_id: &str, route: ObservedRoute, now: f64) -> bool {
        let sanitized = ObservedRoute::sanitized(
            route.model.as_deref(),
            route.provider.as_deref(),
            route.effort.as_deref(),
        );
        let Some((entry, ts)) = self.upsert_thread(thread_id, now) else {
            return false;
        };
        entry.facts.route = Some(ObservedFact {
            observed_at: ts,
            value: sanitized,
        });
        true
    }

    /// Records an explicitly observed native thread status (`idle`, `active`, `notLoaded`, `systemError`).
    pub fn update_status(
        &mut self,
        thread_id: &str,
        status: ObservedThreadStatus,
        now: f64,
    ) -> bool {
        let normalized = match status {
            ObservedThreadStatus::Active { active_flags } => {
                ObservedThreadStatus::active(active_flags)
            }
            other => other,
        };
        let Some((entry, ts)) = self.upsert_thread(thread_id, now) else {
            return false;
        };
        entry.facts.status = Some(ObservedFact {
            observed_at: ts,
            value: normalized,
        });
        true
    }

    /// Records an explicitly observed turn transition. Rejects non-UUID thread or turn IDs
    /// rather than fabricating synthetic UUIDs.
    pub fn update_turn(
        &mut self,
        thread_id: &str,
        turn_id: &str,
        status: ObservedTurnStatus,
        now: f64,
    ) -> bool {
        if !is_valid_uuid(turn_id) {
            return false;
        }
        let Some((entry, ts)) = self.upsert_thread(thread_id, now) else {
            return false;
        };
        entry.facts.turn = Some(ObservedFact {
            observed_at: ts,
            value: ObservedTurn {
                id: turn_id.to_owned(),
                status,
            },
        });
        true
    }

    /// Records explicitly observed native token usage for a turn. Rejects non-UUID IDs.
    pub fn update_usage(&mut self, thread_id: &str, usage: ObservedUsage, now: f64) -> bool {
        if !is_valid_uuid(&usage.turn_id) {
            return false;
        }
        if let Some(window) = usage.model_context_window
            && window > i64::MAX as u64
        {
            return false;
        }
        let Some((entry, ts)) = self.upsert_thread(thread_id, now) else {
            return false;
        };
        entry.facts.usage = Some(ObservedFact {
            observed_at: ts,
            value: usage,
        });
        true
    }

    /// Updates stream continuity state. When `stream == StreamState::Disconnected` and
    /// `clear_live_facts` is true, invalidated ephemeral live facts (`status`, `turn`) are
    /// cleared per the FCD-001 specification so stale active states are never misrepresented.
    pub fn set_stream(&mut self, stream: StreamState, clear_live_facts: bool, now: f64) {
        let _ = self.normalize_now(now);
        self.stream = stream;
        if stream == StreamState::Disconnected && clear_live_facts {
            for tracked in self.threads.values_mut() {
                tracked.facts.status = None;
                tracked.facts.turn = None;
            }
        }
    }

    /// Builds the next full snapshot, advancing `sequence` and top-level `observed_at`
    /// while preserving each fact's original `observed_at` (heartbeat never renews facts).
    pub fn build_snapshot(&mut self, now: f64) -> CognitiveSnapshot {
        let snapshot_at = self.normalize_now(now);
        self.sequence = self.sequence.saturating_add(1).max(1);

        let mut ranked: Vec<(&String, &TrackedThread)> = self.threads.iter().collect();
        ranked.sort_by(|(id_a, a), (id_b, b)| {
            b.is_live_priority()
                .cmp(&a.is_live_priority())
                .then_with(|| {
                    b.last_event_at
                        .partial_cmp(&a.last_event_at)
                        .unwrap_or(Ordering::Equal)
                })
                .then_with(|| id_a.cmp(id_b))
        });
        ranked.truncate(MAX_THREADS);

        let threads = ranked
            .into_iter()
            .map(|(thread_id, tracked)| ObservedThreadSnapshot {
                thread_id: thread_id.clone(),
                facts: tracked.facts.clone(),
            })
            .collect();

        CognitiveSnapshot {
            schema: COGNITIVE_OBSERVATION_SCHEMA.to_owned(),
            instance_id: self.instance_id.clone(),
            sequence: self.sequence,
            observed_at: snapshot_at,
            stream: self.stream,
            threads,
        }
    }

    /// Serializes the next snapshot into compact JSON strictly bounded to `<= MAX_PACKET_BYTES`.
    /// If needed, trims lowest-priority threads rather than emitting invalid or oversized packets.
    pub fn encode_snapshot(&mut self, now: f64) -> Option<Vec<u8>> {
        let mut snapshot = self.build_snapshot(now);
        loop {
            let Ok(encoded) = serde_json::to_vec(&snapshot) else {
                return None;
            };
            if encoded.len() <= MAX_PACKET_BYTES {
                return Some(encoded);
            }
            snapshot.threads.pop()?;
        }
    }
}

impl Default for CognitiveObservationState {
    fn default() -> Self {
        Self::new()
    }
}

/// Opt-in thread-safe Unix datagram producer for FCD-001 snapshots.
pub struct CognitiveObservationProducer {
    socket_path: PathBuf,
    inner: Mutex<ProducerInner>,
}

struct ProducerInner {
    state: CognitiveObservationState,
    stats: DeliveryStats,
    #[cfg(unix)]
    socket: Option<std::os::unix::net::UnixDatagram>,
}

impl CognitiveObservationProducer {
    /// Creates a producer only when `CREACT_COGNITIVE_SOCKET` is set to a non-empty absolute path.
    pub fn from_env() -> Option<Arc<Self>> {
        let raw = std::env::var_os(COGNITIVE_SOCKET_ENV)?;
        if raw.is_empty() {
            return None;
        }
        let path = PathBuf::from(raw);
        if !path.is_absolute() {
            return None;
        }
        Some(Arc::new(Self::new(path)))
    }

    pub fn new(socket_path: PathBuf) -> Self {
        Self::with_instance_id(socket_path, Uuid::new_v4().hyphenated().to_string())
    }

    pub fn with_instance_id(socket_path: PathBuf, instance_id: String) -> Self {
        Self {
            socket_path,
            inner: Mutex::new(ProducerInner {
                state: CognitiveObservationState::with_instance_id(instance_id),
                stats: DeliveryStats::default(),
                #[cfg(unix)]
                socket: None,
            }),
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn instance_id(&self) -> String {
        self.lock_inner().state.instance_id().to_owned()
    }

    pub fn stats(&self) -> DeliveryStats {
        self.lock_inner().stats.clone()
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, ProducerInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Mutates the cognitive observation state and emits an updated full snapshot.
    pub fn update_and_emit<F>(&self, now: f64, mutate: F) -> bool
    where
        F: FnOnce(&mut CognitiveObservationState, f64) -> bool,
    {
        let mut inner = self.lock_inner();
        if !mutate(&mut inner.state, now) {
            return false;
        }
        self.send_locked(&mut inner, now)
    }

    /// Re-emits the current full snapshot as a presence heartbeat without altering fact times.
    pub fn heartbeat(&self, now: f64) -> bool {
        let mut inner = self.lock_inner();
        self.send_locked(&mut inner, now)
    }

    /// Transitions stream state (e.g. `Disconnected` / `Partial` / `Connected`) and emits.
    pub fn set_stream(&self, stream: StreamState, clear_live_facts: bool, now: f64) -> bool {
        let mut inner = self.lock_inner();
        inner.state.set_stream(stream, clear_live_facts, now);
        self.send_locked(&mut inner, now)
    }

    /// Marks stream disconnected, clears invalidated live facts, and emits one final snapshot.
    pub fn disconnect(&self) -> bool {
        self.set_stream(StreamState::Disconnected, true, current_epoch_seconds())
    }

    /// Spawns a lightweight background heartbeat thread that stops cleanly on drop.
    pub fn spawn_heartbeat_thread(self: &Arc<Self>, interval: Duration) -> HeartbeatGuard {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let producer = Arc::clone(self);
        let tick = interval.max(Duration::from_millis(20));
        let step = Duration::from_millis(25).min(tick);
        let handle = thread::Builder::new()
            .name("fcd-cognitive-heartbeat".to_owned())
            .spawn(move || {
                let mut elapsed = Duration::ZERO;
                while !stop_flag.load(AtomicOrdering::Acquire) {
                    thread::sleep(step);
                    elapsed = elapsed.saturating_add(step);
                    if elapsed >= tick && !stop_flag.load(AtomicOrdering::Acquire) {
                        elapsed = Duration::ZERO;
                        let _ = producer.heartbeat(current_epoch_seconds());
                    }
                }
            })
            .ok();
        HeartbeatGuard { stop, handle }
    }

    #[cfg(unix)]
    fn send_locked(&self, inner: &mut ProducerInner, now: f64) -> bool {
        let Some(payload) = inner.state.encode_snapshot(now) else {
            inner.stats.dropped_count = inner.stats.dropped_count.saturating_add(1);
            return false;
        };
        inner.stats.last_sequence = inner.state.sequence();
        if !verify_local_socket_target(&self.socket_path) {
            inner.stats.dropped_count = inner.stats.dropped_count.saturating_add(1);
            return false;
        }
        if inner.socket.is_none() {
            match std::os::unix::net::UnixDatagram::unbound() {
                Ok(sock) => {
                    if sock.set_nonblocking(true).is_ok() {
                        inner.socket = Some(sock);
                    }
                }
                Err(_) => {
                    inner.stats.dropped_count = inner.stats.dropped_count.saturating_add(1);
                    return false;
                }
            }
        }
        let Some(sock) = inner.socket.as_ref() else {
            inner.stats.dropped_count = inner.stats.dropped_count.saturating_add(1);
            return false;
        };
        match sock.send_to(&payload, &self.socket_path) {
            Ok(written) if written == payload.len() => {
                inner.stats.sent_count = inner.stats.sent_count.saturating_add(1);
                true
            }
            Ok(_) | Err(_) => {
                // Connectionless send_to automatically targets a re-bound receiver on later sends,
                // while clearing the handle recovers from transient local socket errors.
                inner.socket = None;
                inner.stats.dropped_count = inner.stats.dropped_count.saturating_add(1);
                false
            }
        }
    }

    #[cfg(not(unix))]
    fn send_locked(&self, inner: &mut ProducerInner, now: f64) -> bool {
        let _ = inner.state.encode_snapshot(now);
        inner.stats.last_sequence = inner.state.sequence();
        inner.stats.dropped_count = inner.stats.dropped_count.saturating_add(1);
        false
    }
}

/// RAII handle that cleanly terminates a background FCD-001 heartbeat thread.
pub struct HeartbeatGuard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HeartbeatGuard {
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, AtomicOrdering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for HeartbeatGuard {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

#[cfg(unix)]
fn verify_local_socket_target(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::fs::MetadataExt;

    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return false;
    }
    // SAFETY: `libc::geteuid` has no preconditions and returns the effective UID of this process.
    let current_uid = unsafe { libc::geteuid() };
    meta.uid() == current_uid
}
