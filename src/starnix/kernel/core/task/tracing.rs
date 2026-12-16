// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::task::{Kernel, PidTable};
use fuchsia_rcu::RcuReadScope;
use starnix_logging::{log_debug, log_error, log_warn};
use starnix_sync::{
    LockDepMutex, LockDepRwLock, LockGuarded, PidToKoidMapInnerLock,
    TracePerformanceEventManagerStateLock,
};
use starnix_uapi::{pid_t, tid_t};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use zx::Koid;

/// Format version for bulk `starnix:meta` `"dump_bulk"` blob payloads.
const BULK_META_FORMAT_VERSION: u16 = 1;

/// Byte size of one serialized [`TaskMapping`] entry in a `"dump_bulk"` payload.
const BULK_META_ENTRY_SIZE: u16 = 24;

/// Byte size of the header at the start of each `"dump_bulk"` payload.
const BULK_META_HEADER_SIZE: usize = 8;

/// Maximum number of entries emitted in a single `"dump_bulk"` blob event.
/// Keeps each record under 25 KiB (`8 + 1024 * 24 = 24,584` bytes, ~3,076 words),
/// staying well below both `TRACE_ENCODED_INLINE_LARGE_RECORD_MAX_SIZE` (256 KiB)
/// and the 12-bit (4,095-word / 32,760-byte) framing limit of Perfetto's
/// `FuchsiaTraceTokenizer` when skipping unknown large-blob records.
const BULK_META_MAX_ENTRIES_PER_BLOB: usize = 1024;

/// A single Linux task-to-Zircon-koid mapping entry emitted in bulk `starnix:meta` dumps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskMapping {
    /// Linux thread-group ID (TGID / process PID).
    pub pid: pid_t,
    /// Linux thread ID (TID).
    pub tid: tid_t,
    /// Backing Zircon process and thread KOIDs.
    pub identity: ZirconIdentity,
}

/// Encodes a slice of [`TaskMapping`] entries into a binary `"dump_bulk"` payload
/// using machine byte order, like the rest of the FXT stream.
///
/// Layout:
/// - 8-byte header: `version: u16`, `entry_size: u16`, `count: u32`
/// - `count` x 24-byte entries: `pid: i32`, `tid: i32`, `thread_koid: u64`, `process_koid: u64`
///
/// Precedence: `"dump_bulk"` is a session-start seed snapshot emitted after the PID-table walk,
/// so concurrent `"new_task"` events may carry earlier timestamps. Consumers maintaining forward
/// `tid -> koid` tables must not overwrite an already-seen `"new_task"` entry with a `"dump_bulk"`
/// entry for the same `tid` (mirroring [`PidKoidMap::extend_from`]).
fn encode_bulk_dump_chunk(entries: &[TaskMapping], out: &mut Vec<u8>) {
    let count = u32::try_from(entries.len()).expect("chunk length fits in u32");
    out.clear();
    out.reserve(BULK_META_HEADER_SIZE + entries.len() * usize::from(BULK_META_ENTRY_SIZE));
    out.extend_from_slice(&BULK_META_FORMAT_VERSION.to_ne_bytes());
    out.extend_from_slice(&BULK_META_ENTRY_SIZE.to_ne_bytes());
    out.extend_from_slice(&count.to_ne_bytes());
    for entry in entries {
        out.extend_from_slice(&entry.pid.to_ne_bytes());
        out.extend_from_slice(&entry.tid.to_ne_bytes());
        out.extend_from_slice(&entry.identity.thread.raw_koid().to_ne_bytes());
        out.extend_from_slice(&entry.identity.process.raw_koid().to_ne_bytes());
    }
}

/// Encodes `entries` in chunks of at most [`BULK_META_MAX_ENTRIES_PER_BLOB`]
/// and passes each encoded payload buffer to `emit`.
fn for_each_bulk_dump_chunk(entries: &[TaskMapping], mut emit: impl FnMut(&[u8])) {
    if entries.is_empty() {
        return;
    }
    let chunk_cap = entries.len().min(BULK_META_MAX_ENTRIES_PER_BLOB);
    let mut buf =
        Vec::with_capacity(BULK_META_HEADER_SIZE + chunk_cap * usize::from(BULK_META_ENTRY_SIZE));
    for chunk in entries.chunks(BULK_META_MAX_ENTRIES_PER_BLOB) {
        encode_bulk_dump_chunk(chunk, &mut buf);
        emit(&buf);
    }
}

/// Sink for emitting task attribution events during tracing.
pub trait TraceEventSink: Send + Sync {
    /// Returns true if the sink will consume a bulk dump of existing tasks.
    fn wants_bulk_dump(&self) -> bool;

    /// Emits a bulk session-start seed snapshot of existing task mappings.
    ///
    /// Because emission happens after `active_sessions` is active and the PID-table scan finishes,
    /// concurrent `"new_task"` events may have earlier timestamps; consumers must treat `"new_task"`
    /// as authoritative over `"dump_bulk"` for the same `tid`.
    fn emit_bulk_associations(&self, entries: &[TaskMapping]);

    /// Emits a single dynamic task mapping (`"new_task"`).
    fn emit_new_task(&self, pid: pid_t, tid: tid_t, identity: ZirconIdentity);

    /// Called after an initial dump of running tasks completes.
    fn on_dump_complete(&self);
}

/// Production implementation of [`TraceEventSink`] that writes to Fuchsia tracing.
#[derive(Default)]
pub struct ProductionTraceEventSink;

impl TraceEventSink for ProductionTraceEventSink {
    fn wants_bulk_dump(&self) -> bool {
        fuchsia_trace::category_enabled(c"starnix:meta")
    }

    fn emit_bulk_associations(&self, entries: &[TaskMapping]) {
        if entries.is_empty() || !fuchsia_trace::category_enabled(c"starnix:meta") {
            return;
        }
        // Acquire and release the trace context per chunk so trace-engine can run
        // ServiceBuffers() between chunks and avoid dropping chunks if a rolling
        // half-buffer fills mid-dump.
        for_each_bulk_dump_chunk(entries, |buf| {
            fuchsia_trace::blob!("starnix:meta", "dump_bulk", buf);
        });
    }

    fn emit_new_task(&self, pid: pid_t, tid: tid_t, identity: ZirconIdentity) {
        fuchsia_trace::instant!(
            "starnix:meta",
            "new_task",
            fuchsia_trace::Scope::Process,
            "tid" => tid,
            "pid" => pid,
            "koid" => identity.thread,
            "process_koid" => identity.process
        );
    }

    fn on_dump_complete(&self) {
        if fuchsia_trace::category_enabled(c"starnix:meta") {
            if let Err(status) = fuchsia_trace::flush_buffer() {
                log_warn!("fuchsia_trace::flush_buffer failed with status: {status}");
            }
        }
    }
}

/// The Zircon koids backing one `Task`.
///
/// Throughout this module, "task" means `starnix_core::task::Task`, the Linux sense of
/// the word (one thread of a thread group), never Zircon's task abstraction
/// (job/process/thread).
///
/// Both koids are always present: a task is only recorded once its Zircon thread handle
/// is attached and its thread group has a valid backing process. Tasks for which either
/// half is unavailable (a task observed mid-creation by the initial seed, or a Starnix
/// kernel thread with no backing Zircon process) are not stored; mid-creation tasks
/// record themselves once their thread handle is attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZirconIdentity {
    /// The Zircon process koid.
    pub process: Koid,
    /// The Zircon thread koid.
    pub thread: Koid,
}

/// The Linux identity behind one Zircon koid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxIdentity {
    /// Identifies a specific Linux thread within a process.
    Thread { pid: pid_t, tid: tid_t },
    /// Identifies a Linux process.
    Process { pid: pid_t },
}

/// Bidirectional map between Linux pids/tids and Zircon koids.
///
/// Entries are only added while recording is active; nothing is removed when a thread or
/// process exits so that trace data can be resolved past a `Task`'s lifetime. The whole
/// map is released when the last recording session ends. Additional work may be needed to
/// handle pid reuse (https://fxbug.dev/322874557); currently new mapping information
/// overwrites existing thread mappings.
#[derive(Debug, Default)]
struct PidKoidMap {
    /// Forward table: Linux tid to the koids backing that task.
    tid_to_koid: HashMap<tid_t, ZirconIdentity>,
    /// Forward table: Linux pid to the backing Zircon process koid.
    pid_to_koid: HashMap<pid_t, Koid>,
    /// Reverse table: Zircon koid (thread or process) to its Linux identity.
    koid_to_pid: HashMap<Koid, LinuxIdentity>,
    /// Process-level negative cache: process koids known not to belong to this container.
    ///
    /// System-wide profiling produces many samples from native Fuchsia processes whose
    /// koids can never resolve; by Zircon's task hierarchy (a process that is not a
    /// Starnix process has no Starnix threads), one cached miss per process replaces
    /// two failed lookups per sample. Entries are evicted if a task later records for
    /// that process koid, and the whole set is released with the map.
    unmapped_processes: HashSet<Koid>,
}

impl PidKoidMap {
    fn insert(&mut self, pid: pid_t, tid: tid_t, identity: ZirconIdentity) {
        self.tid_to_koid.insert(tid, identity);
        self.pid_to_koid.entry(pid).or_insert(identity.process);
        self.koid_to_pid.insert(identity.thread, LinuxIdentity::Thread { pid, tid });
        // Threads of the same process all report the same process koid; keep the first
        // entry so the process continues to resolve to the same pid.
        self.koid_to_pid.entry(identity.process).or_insert(LinuxIdentity::Process { pid });
        // Evict a stale negative entry in case a sample was resolved before this task
        // recorded itself.
        self.unmapped_processes.remove(&identity.process);
    }

    fn get_zircon_identity(&self, tid: tid_t) -> Option<&ZirconIdentity> {
        self.tid_to_koid.get(&tid)
    }

    fn get_process_koid(&self, pid: pid_t) -> Option<Koid> {
        self.pid_to_koid.get(&pid).copied()
    }

    fn get_linux_identity(&self, koid: Koid) -> Option<LinuxIdentity> {
        self.koid_to_pid.get(&koid).copied()
    }

    /// Merges mappings from another map without overwriting existing entries, so a
    /// seeding snapshot cannot clobber a fresher entry recorded by a concurrently
    /// spawning task.
    fn extend_from(&mut self, other: PidKoidMap) {
        for (tid, identity) in other.tid_to_koid {
            self.unmapped_processes.remove(&identity.process);
            self.tid_to_koid.entry(tid).or_insert(identity);
        }
        for (pid, koid) in other.pid_to_koid {
            self.pid_to_koid.entry(pid).or_insert(koid);
        }
        for (koid, identity) in other.koid_to_pid {
            self.koid_to_pid.entry(koid).or_insert(identity);
        }
        self.unmapped_processes.extend(other.unmapped_processes);
    }
}

#[derive(Default)]
struct SessionState;

/// Kernel-wide manager of pid/tid to koid mappings, shared by all recording clients
/// (system tracing and CPU profiling). Stored in `kernel.trace_event_manager`.
///
/// The manager lives for the lifetime of the `Kernel`; whether recording is active is
/// tracked by the session count inside it, not by its presence. Clients start recording
/// by obtaining a [`PidKoidSession`] from [`TracePerformanceEventManager::open`] and stop
/// by dropping it, so overlapping sessions from independent clients compose correctly:
/// the map is seeded when the first session opens and released when the last one drops,
/// and cleanup runs on every exit path because it is driven by `Drop`.
///
/// When no session is active, task creation fast-paths out on a single relaxed atomic
/// load with no locks and no allocations.
pub struct TracePerformanceEventManager {
    /// Weak reference to the enclosing `Kernel`, upgraded only on the 0 -> 1 session
    /// transition to seed the map from `kernel.pids`. Weak because the manager is a field
    /// of the `Kernel` itself (a strong reference would be a cycle).
    weak_kernel: Weak<Kernel>,

    /// Number of live [`PidKoidSession`]s. Maintained exclusively under [`state_lock`] by
    /// [`TracePerformanceEventManager::open`] and [`PidKoidSession::drop`].
    active_sessions: LockGuarded<AtomicUsize, SessionState>,

    /// Serializes session lifecycle transitions (0 -> 1 initialization and 1 -> 0 cleanup).
    state_lock: LockDepMutex<SessionState, TracePerformanceEventManagerStateLock>,

    /// The bidirectional mapping table. Readers take short read locks per lookup; the
    /// only writers are task spawns while recording (one insert each) and the session
    /// seed/release transitions.
    map: LockDepRwLock<PidKoidMap, PidToKoidMapInnerLock>,

    /// Sink for emitting task attribution events during tracing.
    sink: Arc<dyn TraceEventSink>,
}

impl TracePerformanceEventManager {
    /// Creates a new manager holding a weak reference to the enclosing `Kernel`.
    pub fn new(weak_kernel: Weak<Kernel>) -> Self {
        Self::new_with_sink(weak_kernel, Arc::new(ProductionTraceEventSink))
    }

    /// Creates a new manager with a custom event sink.
    pub fn new_with_sink(weak_kernel: Weak<Kernel>, sink: Arc<dyn TraceEventSink>) -> Self {
        Self {
            weak_kernel,
            active_sessions: LockGuarded::new(AtomicUsize::new(0)),
            state_lock: Default::default(),
            map: LockDepRwLock::new(PidKoidMap::default()),
            sink,
        }
    }

    /// Initializes a background observer that listens for Fuchsia trace state changes
    /// and opens/closes a [`PidKoidSession`] accordingly.
    pub fn init_trace_observer(&self, kernel: &Arc<Kernel>) {
        let weak_kernel = Arc::downgrade(kernel);
        kernel.kthreads.spawn_future(
            move || async move {
                let observer = fuchsia_trace_observer::TraceObserver::new();
                let mut session: Option<PidKoidSession> = None;
                if fuchsia_trace::is_enabled() {
                    if let Some(kernel) = weak_kernel.upgrade() {
                        session = Some(kernel.trace_event_manager.open());
                        log_debug!(
                            "trace-meta-observer: session active on startup: {}",
                            session.is_some()
                        );
                    }
                }
                while let Ok(state) = observer.on_state_changed().await {
                    match state {
                        fuchsia_trace::TraceState::Started => {
                            if let Some(kernel) = weak_kernel.upgrade() {
                                session = Some(kernel.trace_event_manager.open());
                                log_debug!(
                                    "trace-meta-observer: session active on trace start: {}",
                                    session.is_some()
                                );
                            }
                        }
                        fuchsia_trace::TraceState::Stopping
                        | fuchsia_trace::TraceState::Stopped => {
                            if session.take().is_some() {
                                log_debug!("trace-meta-observer: session dropped on trace stop");
                            }
                        }
                    }
                }
                log_warn!("trace-meta-observer loop terminated unexpectedly");
            },
            "trace-meta-observer",
        );
    }

    /// Returns true if at least one session is actively recording mappings.
    pub fn is_recording(&self) -> bool {
        self.active_sessions.load(Ordering::Acquire) > 0
    }

    /// Opens a session. When the first session opens, the map is seeded with
    /// all currently running `Task`s; tasks created afterwards record themselves via
    /// `Task::record_pid_koid_mapping`. Recording continues until all active sessions
    /// have been dropped.
    pub fn open(self: &Arc<Self>) -> PidKoidSession {
        self.start_session_internal();
        PidKoidSession { manager: self.clone() }
    }

    /// Records the mapping for one `Task` if recording is active. Called from `Task`
    /// creation, after the task's Zircon thread handle is attached, so the identity is
    /// always complete.
    pub fn record(&self, pid: pid_t, tid: tid_t, identity: ZirconIdentity) {
        if self.active_sessions.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut map = self.map.write();
        if self.active_sessions.load(Ordering::Acquire) == 0 {
            return;
        }
        map.insert(pid, tid, identity);
        self.sink.emit_new_task(pid, tid, identity);
    }

    /// Looks up the Zircon koids recorded for a Linux tid.
    pub(crate) fn get_zircon_identity(&self, tid: tid_t) -> Option<ZirconIdentity> {
        self.map.read().get_zircon_identity(tid).copied()
    }

    /// Looks up the Zircon process koid recorded for a Linux pid.
    pub(crate) fn get_process_koid(&self, pid: pid_t) -> Option<Koid> {
        self.map.read().get_process_koid(pid)
    }

    /// Reverse resolution: maps sampled (process koid, thread koid) to Linux identity,
    /// with negative caching for native Fuchsia processes.
    fn resolve_koids(&self, pkoid: Koid, tkoid: Koid) -> Option<LinuxIdentity> {
        {
            let map = self.map.read();
            if map.unmapped_processes.contains(&pkoid) {
                return None;
            }
            if let Some(identity) = map.get_linux_identity(tkoid) {
                return Some(identity);
            }
            // If `pkoid` is already a known Starnix process, the write-lock slow path
            // below (`if !map.koid_to_pid.contains_key(&pkoid)`) will not insert it into
            // `unmapped_processes`. Return `None` here under the read lock so an unmapped
            // thread in a known process does not fall through and acquire the exclusive
            // write lock on every subsequent sample for a guaranteed no-op.
            if map.koid_to_pid.contains_key(&pkoid) {
                return None;
            }
        }

        // Unknown process (`pkoid` not in `koid_to_pid` or `unmapped_processes`): record
        // it in the negative cache under the write lock, re-checking first in case a
        // concurrent `record()` populated it meanwhile.
        let mut map = self.map.write();
        if let Some(identity) = map.get_linux_identity(tkoid) {
            return Some(identity);
        }
        if !map.koid_to_pid.contains_key(&pkoid) {
            map.unmapped_processes.insert(pkoid);
        }
        None
    }

    /// Increments the session count, seeding the map from the kernel pid table when this
    /// is the first session.
    fn start_session_internal(&self) {
        let guard = self.state_lock.lock();
        let current = self.active_sessions.write(&guard).fetch_add(1, Ordering::AcqRel);
        if current == 0 {
            if let Some(kernel) = self.weak_kernel.upgrade() {
                let snapshot = Self::snapshot_existing_tasks(&kernel.pids, &*self.sink);
                self.map.write().extend_from(snapshot);
                self.sink.on_dump_complete();
            } else {
                log_warn!("Kernel is shutting down, unable to snapshot running tasks");
            }
        }
    }

    /// Decrements the session count, releasing the map when the last session drops.
    fn stop_session_internal(&self) {
        let guard = self.state_lock.lock();
        if self.active_sessions.load(Ordering::Acquire) == 0 {
            log_error!("session stopped without an active session");
            return;
        }
        let current = self.active_sessions.write(&guard).fetch_sub(1, Ordering::AcqRel);
        if current == 1 {
            *self.map.write() = PidKoidMap::default();
        }
    }

    /// Builds a map of all currently running `Task`s from the kernel pid table.
    ///
    /// A task is captured only if its identity is complete. A task observed mid-creation,
    /// before its Zircon thread handle is attached, is skipped: it records itself moments
    /// later (the executor attaches the thread handle and then calls
    /// `Task::record_pid_koid_mapping` while this session is already active), and during
    /// the gap its tid cannot appear in any trace data because its creator's syscall has
    /// not yet returned. Starnix kernel threads, which have no backing Zircon process,
    /// are intentionally excluded.
    fn snapshot_existing_tasks(pid_table: &PidTable, sink: &dyn TraceEventSink) -> PidKoidMap {
        let mut pid_map = PidKoidMap::default();
        let collect_bulk = sink.wants_bulk_dump();
        let mut bulk_entries =
            if collect_bulk { Vec::with_capacity(pid_table.num_tasks()) } else { Vec::new() };

        let mut count = 0;
        {
            let scope = RcuReadScope::new();
            for pid in pid_table.running_task_ids(&scope) {
                count += 1;
                // Running `Task`s may exit at any time. Record one only if a snapshot of its
                // running state can be obtained.
                let Ok(task) = pid.get_task() else {
                    continue;
                };
                if let Some(identity) = task.get_zircon_identity() {
                    let pid_val = task.get_pid();
                    pid_map.insert(pid_val, pid.id, identity);
                    if collect_bulk {
                        bulk_entries.push(TaskMapping { pid: pid_val, tid: pid.id, identity });
                    }
                }
            }
        }

        if !bulk_entries.is_empty() {
            sink.emit_bulk_associations(&bulk_entries);
        }

        log_debug!("Initialized {} pid mappings. From {} ids", pid_map.tid_to_koid.len(), count);
        pid_map
    }
}

/// A reader's session and query interface for pid/koid mappings. Recording in the
/// kernel stays active while at least one session is held across any client; dropping
/// the session ends this client's interest. When all active sessions have been dropped,
/// the shared map is released and recording ceases.
///
/// Resolution queries are only reachable through a session, which enforces at compile
/// time that lookups happen while recording is active.
#[must_use = "Recording stops when this guard is dropped"]
pub struct PidKoidSession {
    manager: Arc<TracePerformanceEventManager>,
}

impl PidKoidSession {
    /// Forward resolution: maps a Linux tid to its thread koid, returning None on a miss.
    pub fn resolve_tid_to_koid(&self, tid: tid_t) -> Option<Koid> {
        if tid == 0 {
            return Some(Koid::from_raw(0));
        }
        self.manager.get_zircon_identity(tid).map(|id| id.thread)
    }

    /// Forward resolution: maps a Linux pid to its process koid, returning None on a miss.
    pub fn resolve_pid_to_koid(&self, pid: pid_t) -> Option<Koid> {
        if pid == 0 {
            return Some(Koid::from_raw(0));
        }
        self.manager.get_process_koid(pid)
    }

    /// Reverse resolution: maps sampled (process koid, thread koid) to Linux identity,
    /// with negative caching for native Fuchsia processes. See
    /// [`TracePerformanceEventManager::resolve_koids`].
    pub fn resolve_koids(&self, pkoid: Koid, tkoid: Koid) -> Option<LinuxIdentity> {
        self.manager.resolve_koids(pkoid, tkoid)
    }
}

impl Drop for PidKoidSession {
    fn drop(&mut self) {
        self.manager.stop_session_internal();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::ZirconThread;
    use crate::testing::{create_task, spawn_kernel_and_run};
    use futures::channel::oneshot;
    use std::sync::Mutex;

    impl PidKoidMap {
        fn is_empty(&self) -> bool {
            self.tid_to_koid.is_empty() && self.pid_to_koid.is_empty()
        }
    }

    struct TestTraceEventSink {
        bulk_dumps: Arc<Mutex<Vec<Vec<TaskMapping>>>>,
        new_tasks: Arc<Mutex<Vec<TaskMapping>>>,
        dump_completed: Arc<Mutex<bool>>,
    }

    impl TestTraceEventSink {
        fn new()
        -> (Self, Arc<Mutex<Vec<Vec<TaskMapping>>>>, Arc<Mutex<Vec<TaskMapping>>>, Arc<Mutex<bool>>)
        {
            let bulk_dumps = Arc::new(Mutex::new(Vec::new()));
            let new_tasks = Arc::new(Mutex::new(Vec::new()));
            let dump_completed = Arc::new(Mutex::new(false));
            (
                Self {
                    bulk_dumps: Arc::clone(&bulk_dumps),
                    new_tasks: Arc::clone(&new_tasks),
                    dump_completed: Arc::clone(&dump_completed),
                },
                bulk_dumps,
                new_tasks,
                dump_completed,
            )
        }
    }

    impl TraceEventSink for TestTraceEventSink {
        fn wants_bulk_dump(&self) -> bool {
            true
        }

        fn emit_bulk_associations(&self, entries: &[TaskMapping]) {
            self.bulk_dumps.lock().unwrap().push(entries.to_vec());
        }

        fn emit_new_task(&self, pid: pid_t, tid: tid_t, identity: ZirconIdentity) {
            self.new_tasks.lock().unwrap().push(TaskMapping { pid, tid, identity });
        }

        fn on_dump_complete(&self) {
            *self.dump_completed.lock().unwrap() = true;
        }
    }

    impl TracePerformanceEventManager {
        fn new_for_testing() -> Self {
            Self::new(Weak::new())
        }
    }

    fn identity(process: u64, thread: u64) -> ZirconIdentity {
        ZirconIdentity { process: Koid::from_raw(process), thread: Koid::from_raw(thread) }
    }

    #[fuchsia::test]
    async fn test_snapshot_existing_tasks() {
        let (sender, receiver) = oneshot::channel();
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let pid = current_task.task.get_pid();
            let tid = current_task.task.get_tid();
            let identity = current_task.task.get_zircon_identity().unwrap();

            // A task without an attached Zircon thread must be skipped by the seed.
            let _another_current = create_task(&kernel, "another-task");

            let session = kernel.trace_event_manager.open();

            assert_eq!(session.resolve_tid_to_koid(tid), Some(identity.thread));
            assert_eq!(session.resolve_pid_to_koid(pid), Some(identity.process));
            assert_eq!(kernel.trace_event_manager.map.read().tid_to_koid.len(), 1);
            assert_eq!(kernel.trace_event_manager.map.read().pid_to_koid.len(), 1);

            sender.send(()).unwrap();
        })
        .await;
        receiver.await.unwrap();
    }

    #[fuchsia::test]
    fn test_forward_resolution() {
        let manager = Arc::new(TracePerformanceEventManager::new_for_testing());
        let session = manager.open();

        manager.record(10, 10, identity(1001, 2001));
        manager.record(10, 11, identity(1001, 2002));

        // Worker thread whose leader (pid 20) never recorded a tid == 20 entry.
        manager.record(20, 201, identity(2001, 3001));

        // Zero resolves to zero.
        assert_eq!(session.resolve_tid_to_koid(0), Some(Koid::from_raw(0)));
        assert_eq!(session.resolve_pid_to_koid(0), Some(Koid::from_raw(0)));

        // Mapped values.
        assert_eq!(session.resolve_tid_to_koid(10), Some(Koid::from_raw(2001)));
        assert_eq!(session.resolve_tid_to_koid(11), Some(Koid::from_raw(2002)));
        assert_eq!(session.resolve_pid_to_koid(10), Some(Koid::from_raw(1001)));

        // Process PID resolves even when leader TID is not mapped.
        assert_eq!(session.resolve_pid_to_koid(20), Some(Koid::from_raw(2001)));
        assert_eq!(session.resolve_tid_to_koid(201), Some(Koid::from_raw(3001)));
        assert_eq!(session.resolve_tid_to_koid(20), None);

        // Unmapped values return None.
        assert_eq!(session.resolve_tid_to_koid(999), None);
        assert_eq!(session.resolve_pid_to_koid(999), None);
    }

    #[fuchsia::test]
    fn test_reverse_table_maintained() {
        let manager = Arc::new(TracePerformanceEventManager::new_for_testing());
        let _session = manager.open();
        manager.record(10, 100, identity(1000, 2000));

        assert_eq!(
            manager.map.read().get_linux_identity(Koid::from_raw(2000)),
            Some(LinuxIdentity::Thread { pid: 10, tid: 100 })
        );
        assert_eq!(
            manager.map.read().get_linux_identity(Koid::from_raw(1000)),
            Some(LinuxIdentity::Process { pid: 10 })
        );
        assert_eq!(manager.get_zircon_identity(100), Some(identity(1000, 2000)));
    }

    #[fuchsia::test]
    fn test_seed_does_not_overwrite_fresh_record() {
        let manager = Arc::new(TracePerformanceEventManager::new_for_testing());
        let _session = manager.open();

        // A task records a fresh entry, then a stale snapshot arrives with an outdated
        // entry for the same tid: the fresh entry must win.
        manager.record(1, 1, identity(101, 201));
        let mut stale = PidKoidMap::default();
        stale.insert(1, 1, identity(101, 999));
        manager.map.write().extend_from(stale);

        assert_eq!(manager.get_zircon_identity(1).map(|id| id.thread), Some(Koid::from_raw(201)));
    }

    #[fuchsia::test]
    fn test_reverse_resolution() {
        let manager = Arc::new(TracePerformanceEventManager::new_for_testing());
        let session = manager.open();
        manager.record(10, 100, identity(1000, 2000));

        // Known thread koid resolves to its pid/tid.
        assert_eq!(
            session.resolve_koids(Koid::from_raw(1000), Koid::from_raw(2000)),
            Some(LinuxIdentity::Thread { pid: 10, tid: 100 })
        );

        // Unknown thread koid under a known process returns None without negatively caching the process.
        assert_eq!(session.resolve_koids(Koid::from_raw(1000), Koid::from_raw(9999)), None);
        assert!(!manager.map.read().unmapped_processes.contains(&Koid::from_raw(1000)));

        // Native Fuchsia process: returns None and the process lands in the negative cache.
        assert_eq!(session.resolve_koids(Koid::from_raw(8), Koid::from_raw(7)), None);
        assert!(manager.map.read().unmapped_processes.contains(&Koid::from_raw(8)));

        // A task recording for a negatively cached process evicts the stale entry and
        // resolves afterwards.
        manager.record(30, 300, identity(8, 9));
        assert!(!manager.map.read().unmapped_processes.contains(&Koid::from_raw(8)));
        assert_eq!(
            session.resolve_koids(Koid::from_raw(8), Koid::from_raw(9)),
            Some(LinuxIdentity::Thread { pid: 30, tid: 300 })
        );

        // After the last session drops, the map and negative cache are released, so
        // resolution returns None.
        drop(session);
        assert_eq!(manager.resolve_koids(Koid::from_raw(1000), Koid::from_raw(2000)), None);
    }

    #[fuchsia::test]
    async fn test_overlapping_sessions() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let manager = &kernel.trace_event_manager;
            assert!(!manager.is_recording());

            // Two independent clients open overlapping sessions.
            let session_a = manager.open();
            let session_b = manager.open();
            assert!(manager.is_recording());

            manager.record(99, 999, identity(9900, 9901));
            assert_eq!(session_b.resolve_tid_to_koid(999), Some(Koid::from_raw(9901)));

            // Dropping one session must not disturb the other.
            drop(session_a);
            assert!(manager.is_recording());
            assert_eq!(session_b.resolve_tid_to_koid(999), Some(Koid::from_raw(9901)));

            // Dropping the last session releases the map and stops recording; the
            // manager itself stays on the kernel.
            drop(session_b);
            assert!(!manager.is_recording());
            assert!(manager.map.read().is_empty());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_lifecycle() {
        let (sender, receiver) = oneshot::channel();
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let session = kernel.trace_event_manager.open();

            assert_eq!(kernel.trace_event_manager.map.read().tid_to_koid.len(), 1);

            // Associate a thread with a new task.
            let another_current = create_task(&kernel, "another-task");
            let test_thread = another_current
                .thread_group()
                .process
                .create_thread(b"my-new-test-thread")
                .expect("test thread");

            {
                another_current
                    .running_state()
                    .thread
                    .set(ZirconThread::new(Arc::new(test_thread)))
                    .expect("test thread set");
            }

            assert_eq!(kernel.trace_event_manager.map.read().tid_to_koid.len(), 1);

            // This is called by the task when it is all ready to run.
            another_current.record_pid_koid_mapping();

            // Now expect 2 mappings.
            assert_eq!(kernel.trace_event_manager.map.read().tid_to_koid.len(), 2);
            assert!(
                kernel
                    .trace_event_manager
                    .get_zircon_identity(another_current.task.get_tid())
                    .is_some()
            );

            drop(session);

            // After the last session drops, record_pid_koid_mapping is a no-op.
            another_current.record_pid_koid_mapping();
            assert!(kernel.trace_event_manager.map.read().is_empty());
            sender.send(()).unwrap();
        })
        .await;
        receiver.await.unwrap();
    }

    #[fuchsia::test]
    fn test_resolve_koids_avoids_write_lock_for_known_process() {
        let manager = Arc::new(TracePerformanceEventManager::new_for_testing());
        let _session = manager.open();
        manager.record(10, 100, identity(1000, 2000));

        // Hold a read lock on `map`. A query for an unmapped thread (9999) belonging to an
        // already-known process (1000) must return `None` under the read lock without
        // attempting to acquire the exclusive write lock (which would deadlock/block against
        // `read_guard`).
        let read_guard = manager.map.read();
        let (sender, receiver) = std::sync::mpsc::channel();
        let manager_clone = manager.clone();

        std::thread::spawn(move || {
            let res = manager_clone.resolve_koids(Koid::from_raw(1000), Koid::from_raw(9999));
            let _ = sender.send(res);
        });

        let result = receiver.recv_timeout(std::time::Duration::from_millis(500));
        drop(read_guard);
        assert_eq!(result, Ok(None), "resolve_koids blocked on write lock for known process");
    }

    #[fuchsia::test]
    fn test_encode_bulk_dump_chunk() {
        let entries = vec![
            TaskMapping { pid: 1, tid: 1, identity: identity(100, 200) },
            TaskMapping { pid: 42, tid: 43, identity: identity(0x0102_0304_0506_0708, 999) },
        ];
        let mut buf = Vec::new();
        encode_bulk_dump_chunk(&entries, &mut buf);

        assert_eq!(buf.len(), 56);
        assert_eq!(u16::from_ne_bytes(buf[0..2].try_into().unwrap()), 1);
        assert_eq!(u16::from_ne_bytes(buf[2..4].try_into().unwrap()), 24);
        assert_eq!(u32::from_ne_bytes(buf[4..8].try_into().unwrap()), 2);

        let e0 = &buf[8..32];
        assert_eq!(i32::from_ne_bytes(e0[0..4].try_into().unwrap()), 1);
        assert_eq!(i32::from_ne_bytes(e0[4..8].try_into().unwrap()), 1);
        assert_eq!(u64::from_ne_bytes(e0[8..16].try_into().unwrap()), 200);
        assert_eq!(u64::from_ne_bytes(e0[16..24].try_into().unwrap()), 100);

        let e1 = &buf[32..56];
        assert_eq!(i32::from_ne_bytes(e1[0..4].try_into().unwrap()), 42);
        assert_eq!(i32::from_ne_bytes(e1[4..8].try_into().unwrap()), 43);
        assert_eq!(u64::from_ne_bytes(e1[8..16].try_into().unwrap()), 999);
        assert_eq!(u64::from_ne_bytes(e1[16..24].try_into().unwrap()), 0x0102_0304_0506_0708);
    }

    #[fuchsia::test]
    fn test_for_each_bulk_dump_chunk_splits_large_batches() {
        let mut empty_chunks = 0;
        for_each_bulk_dump_chunk(&[], |_| empty_chunks += 1);
        assert_eq!(empty_chunks, 0);

        let total = BULK_META_MAX_ENTRIES_PER_BLOB + 5;
        let entries: Vec<TaskMapping> = (0..total)
            .map(|i| TaskMapping {
                pid: (i / 4) as pid_t + 1,
                tid: i as tid_t + 1,
                identity: identity(10_000 + (i / 4) as u64, 20_000 + i as u64),
            })
            .collect();

        let assert_entry = |chunk: &[u8], idx: usize, expected: &TaskMapping| {
            let offset = 8 + idx * 24;
            let raw = &chunk[offset..offset + 24];
            assert_eq!(i32::from_ne_bytes(raw[0..4].try_into().unwrap()), expected.pid);
            assert_eq!(i32::from_ne_bytes(raw[4..8].try_into().unwrap()), expected.tid);
            assert_eq!(
                u64::from_ne_bytes(raw[8..16].try_into().unwrap()),
                expected.identity.thread.raw_koid()
            );
            assert_eq!(
                u64::from_ne_bytes(raw[16..24].try_into().unwrap()),
                expected.identity.process.raw_koid()
            );
        };

        // Exact chunk capacity must emit a single full chunk well under Perfetto's 32,760-byte
        // 12-bit FXT record framing limit.
        let mut exact_chunks = Vec::new();
        for_each_bulk_dump_chunk(&entries[..BULK_META_MAX_ENTRIES_PER_BLOB], |buf| {
            exact_chunks.push(buf.to_vec());
        });
        assert_eq!(exact_chunks.len(), 1);
        assert_eq!(exact_chunks[0].len(), 24_584);
        assert!(exact_chunks[0].len() < 32_760);
        assert_eq!(u32::from_ne_bytes(exact_chunks[0][4..8].try_into().unwrap()), 1024);
        assert_entry(&exact_chunks[0], 0, &entries[0]);
        assert_entry(&exact_chunks[0], 1023, &entries[1023]);

        let mut chunks = Vec::new();
        for_each_bulk_dump_chunk(&entries, |buf| chunks.push(buf.to_vec()));

        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 24_584);
        assert_eq!(u32::from_ne_bytes(chunks[0][4..8].try_into().unwrap()), 1024);
        assert_eq!(chunks[1].len(), 128);
        assert_eq!(u32::from_ne_bytes(chunks[1][4..8].try_into().unwrap()), 5);

        assert_entry(&chunks[0], 0, &entries[0]);
        assert_entry(&chunks[0], 1023, &entries[1023]);
        assert_entry(&chunks[1], 0, &entries[1024]);
        assert_entry(&chunks[1], 4, entries.last().unwrap());
    }

    struct DisabledBulkSink {
        bulk_called: Arc<Mutex<bool>>,
    }

    impl TraceEventSink for DisabledBulkSink {
        fn wants_bulk_dump(&self) -> bool {
            false
        }

        fn emit_bulk_associations(&self, _entries: &[TaskMapping]) {
            *self.bulk_called.lock().unwrap() = true;
        }

        fn emit_new_task(&self, _pid: pid_t, _tid: tid_t, _identity: ZirconIdentity) {}

        fn on_dump_complete(&self) {}
    }

    #[fuchsia::test]
    async fn test_snapshot_skips_bulk_emit_when_disabled() {
        let (sender, receiver) = oneshot::channel();
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let tid = current_task.task.get_tid();
            let expected_identity = current_task.task.get_zircon_identity().unwrap();

            let bulk_called = Arc::new(Mutex::new(false));
            let manager = Arc::new(TracePerformanceEventManager::new_with_sink(
                Arc::downgrade(&kernel),
                Arc::new(DisabledBulkSink { bulk_called: Arc::clone(&bulk_called) }),
            ));

            let session = manager.open();
            assert!(!*bulk_called.lock().unwrap());
            assert_eq!(session.resolve_tid_to_koid(tid), Some(expected_identity.thread));
            drop(session);
            sender.send(()).unwrap();
        })
        .await;
        receiver.await.unwrap();
    }

    #[fuchsia::test]
    async fn test_trace_sink_emits_dump_and_new_task() {
        let (sender, receiver) = oneshot::channel();
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let pid = current_task.task.get_pid();
            let tid = current_task.task.get_tid();
            let identity = current_task.task.get_zircon_identity().unwrap();

            let (sink, bulk_dumps, new_tasks, dump_completed) = TestTraceEventSink::new();
            let manager = Arc::new(TracePerformanceEventManager::new_with_sink(
                Arc::downgrade(&kernel),
                Arc::new(sink),
            ));

            let session = manager.open();

            // Initial dump should be completed as a single bulk call including current_task.
            assert!(*dump_completed.lock().unwrap());
            {
                let dumped = bulk_dumps.lock().unwrap().clone();
                assert_eq!(dumped.len(), 1);
                assert_eq!(dumped[0], vec![TaskMapping { pid, tid, identity }]);
                assert!(new_tasks.lock().unwrap().is_empty());
            }

            // Create a new task and associate a thread with it.
            let another_current = create_task(&kernel, "another-task");
            let test_thread = another_current
                .thread_group()
                .process
                .create_thread(b"another-thread")
                .expect("test thread");
            let thread_koid = test_thread.koid().unwrap();
            let process_koid = another_current.thread_group().process.koid().unwrap();
            let another_identity = ZirconIdentity { process: process_koid, thread: thread_koid };

            another_current
                .running_state()
                .thread
                .set(ZirconThread::new(Arc::new(test_thread)))
                .expect("test thread set");

            let another_pid = another_current.task.get_pid();
            let another_tid = another_current.task.get_tid();

            manager.record(another_pid, another_tid, another_identity);

            {
                let recorded = new_tasks.lock().unwrap().clone();
                assert_eq!(recorded.len(), 1);
                assert_eq!(
                    recorded[0],
                    TaskMapping { pid: another_pid, tid: another_tid, identity: another_identity }
                );
            }

            drop(session);
            sender.send(()).unwrap();
        })
        .await;
        receiver.await.unwrap();
    }
}
