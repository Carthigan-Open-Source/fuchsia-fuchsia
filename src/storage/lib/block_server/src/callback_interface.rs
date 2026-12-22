// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::verifier::Verifier;
use crate::{
    ActiveRequests, DecodedRequest, DeviceInfo, HandleRequestResult, IntoOrchestrator, KeyRegistry,
    OffsetMap, Operation, RequestId, SessionHelper, TraceFlowId, WriteFlags,
};
use anyhow::Error;
use block_protocol::{BlockFifoRequest, BlockFifoResponse};
use fidl_fuchsia_storage_block as fblock;
use fuchsia_sync::oneshot::Oneshot;
use fuchsia_sync::{Condvar, Mutex};
use futures::TryStreamExt as _;
use futures::channel::oneshot as async_oneshot;
use futures::future::BoxFuture;
use futures::stream::{AbortHandle, Abortable};
use mapping::reader::BlockService;
use std::borrow::{Borrow, Cow};
use std::collections::{HashMap, VecDeque};
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::task::{Context, Poll};
use std::time::Duration;
use storage_device::buffer::OwnedBuffer;

pub mod block_service;
pub use block_service::DefaultCallbackBlockService;

/// An in-flight request.
#[derive(Clone, Debug)]
pub struct Request {
    /// The ID that a request is associated with, for later completion in
    /// [`SessionManager::complete_request`].  Note that this is not necessarily a unique
    /// identifier, and multiple Requests may have the same request_id (e.g. due to request
    /// splitting).  The library internally reference-counts requests which use this ID.
    pub request_id: RequestId,
    pub operation: Operation,
    pub trace_flow_id: TraceFlowId,
    /// `vmo` is always Some for Operation::Read or Operation::Write, and None otherwise.
    pub vmo: Option<Arc<zx::Vmo>>,
}

pub trait Interface: Send + Sync + Unpin + 'static {
    type Orchestrator: Borrow<SessionManager<Self>> + Send + Sync;

    /// Called to get block/partition information.
    fn get_info(&self) -> Cow<'_, DeviceInfo>;

    /// Start running a new session.  The interface must ensure that [`Session::run`] is called
    /// on a different thread.
    fn spawn_session(&self, session: Arc<Session<Self>>);

    /// Starts a batch of requests.  The implementation may block if there are too many in-flight
    /// requests, providing pushback.  The interface is responsible for eventually calling
    /// [`SessionManager::complete_request`] for each request (even during server shutdown).
    ///
    /// Implementations are responsible for checking that request block ranges fall within valid
    /// device/partition bounds, and completing with `zx::Status::OUT_OF_RANGE` if out of bounds.
    fn on_requests(&self, requests: &[Request]);

    /// Returns the BlockService implementation for this interface.
    ///
    /// By default, returns the fallback [`DefaultCallbackBlockService`].
    ///
    /// # Panics
    ///
    /// The default implementation panics under the same conditions as
    /// [`DefaultCallbackBlockService::new`] (for example, outside an active `fuchsia_async`
    /// executor).
    fn into_block_service(
        self: Arc<Self>,
        orchestrator: &Arc<Self::Orchestrator>,
    ) -> Arc<dyn BlockService> {
        Arc::new(DefaultCallbackBlockService::<Self>::new(orchestrator))
    }

    /// Returns `true` if this interface supports `fuchsia.storage.block.Mapper`.
    fn supports_mapper(&self) -> bool {
        true
    }

    /// Called when a new mapper session is opened.
    /// Returns the [`Verifier`] for page delivery.
    fn on_open_mapper_session(
        &self,
        _mapping_vmo: &zx::Vmo,
        delivery_queue: zx::Vmo,
    ) -> Result<Verifier, zx::Status> {
        Verifier::new(delivery_queue)
    }

    /// Logs a warning diagnostic message. By default, emits via `log::warn!`.
    ///
    /// Implementations without a Rust `log` logger (such as C++ drivers) override this to forward
    /// warnings through their host logger.
    fn log_warn(&self, message: &str) {
        log::warn!("{message}");
    }
}

/// A bit flag set on [`RequestId`] values for internal requests issued by the server (such as
/// [`DefaultCallbackBlockService`] reads) rather than external client sessions. This allows
/// [`SessionManager::complete_request`] to distinguish internal requests and route completions
/// to internal callback handlers instead of client session FIFOs.
const INTERNAL_REQUEST_FLAG: usize = 1 << 63;

#[derive(Default)]
struct InflightRequests {
    /// Completion callbacks for internal requests (e.g. from `DefaultCallbackBlockService` or
    /// simulated barrier/FUA operations).
    callbacks: HashMap<RequestId, Box<dyn FnOnce(Result<(), zx::Status>) + Send>>,
    /// Monotonically increasing counter for allocating internal request IDs.
    next_internal_id: usize,
}

enum OpenSession<I: Interface + ?Sized> {
    Fifo(Weak<Session<I>>),
    Mapper(Weak<MapperSession<I>>),
}

enum ActiveSession<I: Interface + ?Sized> {
    Fifo(Arc<Session<I>>),
    Mapper(Arc<MapperSession<I>>),
}

impl<I: Interface + ?Sized> OpenSession<I> {
    fn upgrade(&self) -> Option<ActiveSession<I>> {
        match self {
            Self::Fifo(session) => session.upgrade().map(ActiveSession::Fifo),
            Self::Mapper(session) => session.upgrade().map(ActiveSession::Mapper),
        }
    }
}

impl<I: Interface + ?Sized> ActiveSession<I> {
    fn terminate_async(&self) {
        match self {
            Self::Fifo(session) => session.terminate_async(),
            Self::Mapper(session) => session.terminate_async(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShutdownState {
    Running,
    ShuttingDown,
    Shutdown,
}

struct SessionManagerInner<I: Interface + ?Sized> {
    state: ShutdownState,
    open_sessions: HashMap<usize, OpenSession<I>>,
}

// The signals used on the session's FIFO.

/// Signalled on the session's FIFO to wake up the FIFO loop.
const FIFO_WAKE_SIGNAL: zx::Signals = zx::Signals::USER_0;

/// Signalled on the session's FIFO to terminate the FIFO loop.
const SHUTDOWN_SIGNAL: zx::Signals = zx::Signals::USER_1;

pub struct SessionManager<I: Interface + ?Sized> {
    interface: Arc<I>,
    block_size: u32,
    // These represent active *client* requests, which correspond to one or more in-flight requests.
    active_requests: ActiveRequests<Arc<Session<I>>>,
    key_registry: KeyRegistry,
    inflight_requests: Mutex<InflightRequests>,
    inner: Mutex<SessionManagerInner<I>>,
    is_shutdown: AtomicBool,
    no_open_sessions_condvar: Condvar,
    block_service: OnceLock<Arc<dyn BlockService>>,
}

impl<I: Interface + ?Sized> super::SessionManager for SessionManager<I> {
    const SUPPORTS_DECOMPRESSION: bool = false;

    type Orchestrator = I::Orchestrator;
    type Session = Arc<Session<I>>;

    fn session_eq(a: &Arc<Session<I>>, b: &Arc<Session<I>>) -> bool {
        Arc::ptr_eq(a, b)
    }

    async fn on_attach_vmo(
        _orchestrator: Arc<Self::Orchestrator>,
        _vmo: &Arc<zx::Vmo>,
    ) -> Result<(), zx::Status> {
        Ok(())
    }

    /// Called when a new session request stream is opened. Constructs a `SessionHelper` with the
    /// client-provided `offset_map` and device constraints, spawns the session runner via
    /// `I::spawn_session`, and processes FIFO requests until the session channel is closed or
    /// aborted.
    async fn open_session(
        orchestrator: Arc<Self::Orchestrator>,
        mut stream: fblock::SessionRequestStream,
        offset_map: OffsetMap,
        block_size: u32,
        read_only: bool,
    ) -> Result<(), Error> {
        let sm: &SessionManager<I> = orchestrator.as_ref().borrow();
        let max_blocks = sm.get_info().max_transfer_blocks();
        let (helper, fifo) = SessionHelper::new(
            orchestrator.clone(),
            offset_map,
            max_blocks,
            block_size,
            read_only,
        )?;
        let (abort_handle, registration) = AbortHandle::new_pair();
        let (dropped_tx, dropped_rx) = async_oneshot::channel();
        let session = Arc::new(Session {
            helper,
            fifo,
            queue: Mutex::default(),
            terminated: AtomicBool::new(false),
            abort_handle,
            _dropped: dropped_tx,
        });
        let sm = orchestrator.as_ref().borrow();
        {
            let mut inner = sm.inner.lock();
            if inner.state != ShutdownState::Running {
                return Err(zx::Status::CANCELED.into());
            }
            inner.open_sessions.insert(
                Arc::as_ptr(&session) as usize,
                OpenSession::Fifo(Arc::downgrade(&session)),
            );
        }

        sm.interface.spawn_session(session.clone());

        let mut close_callback = None;
        let result = Abortable::new(
            async {
                while let Some(request) = stream.try_next().await? {
                    match session.helper.handle_request(request).await? {
                        HandleRequestResult::Ok => {}
                        HandleRequestResult::Closed(callback) => {
                            close_callback = Some(callback);
                            break;
                        }
                    }
                }
                Ok(())
            },
            registration,
        )
        .await
        .unwrap_or_else(|e| Err(e.into()));

        session.terminate_async();
        drop(session);
        let _ = dropped_rx.await;
        if let Some(callback) = close_callback {
            callback();
        }
        result
    }

    fn supports_mapper(&self) -> bool {
        self.interface.supports_mapper()
    }

    fn open_mapper_session(
        orchestrator: Arc<Self::Orchestrator>,
        session: fidl::endpoints::ServerEnd<fblock::MapperSessionMarker>,
        mapping_vmo: zx::Vmo,
        _block_size: u32,
        port: Option<zx::Port>,
        delivery_queue: Option<zx::Vmo>,
    ) -> Result<impl Future<Output = Result<(), Error>> + Send, zx::Status> {
        let sm: &SessionManager<I> = orchestrator.as_ref().borrow();
        if !sm.interface.supports_mapper() {
            return Err(zx::Status::NOT_SUPPORTED);
        }
        let (abort_handle, registration) = AbortHandle::new_pair();
        let mapper_session = Arc::new(MapperSession {
            orchestrator: orchestrator.clone(),
            terminated: AtomicBool::new(false),
            abort_handle,
        });
        {
            let mut inner = sm.inner.lock();
            if inner.state != ShutdownState::Running {
                return Err(zx::Status::CANCELED);
            }
            inner.open_sessions.insert(
                Arc::as_ptr(&mapper_session) as usize,
                OpenSession::Mapper(Arc::downgrade(&mapper_session)),
            );
        }
        let service = Arc::new(GuardedMapperService {
            inner: sm.into_block_service(&orchestrator),
            session: mapper_session.clone(),
        });
        let interface = sm.interface.clone();
        let fut = crate::mapper::serve_mapper_session(
            Arc::new(move |mapping_vmo: &zx::Vmo, dq: zx::Vmo| {
                interface.on_open_mapper_session(mapping_vmo, dq)
            }),
            service,
            session,
            mapping_vmo,
            port,
            delivery_queue,
        )?;
        Ok(MapperSessionFuture { session: mapper_session, fut: Abortable::new(fut, registration) })
    }

    fn get_info(&self) -> Cow<'_, super::DeviceInfo> {
        self.interface.get_info()
    }

    fn active_requests(&self) -> &ActiveRequests<Arc<Session<I>>> {
        &self.active_requests
    }

    fn key_registry(&self) -> &KeyRegistry {
        &self.key_registry
    }
}

impl<I: Interface + ?Sized> SessionManager<I> {
    /// Returns the memoized [`BlockService`] for this session manager.
    ///
    /// # Panics
    ///
    /// Panics on first initialization if [`Interface::into_block_service`] panics (for example,
    /// when using the default [`DefaultCallbackBlockService`] outside an active `fuchsia_async`
    /// executor).
    pub fn into_block_service(&self, orchestrator: &Arc<I::Orchestrator>) -> Arc<dyn BlockService> {
        self.block_service
            .get_or_init(|| self.interface.clone().into_block_service(orchestrator))
            .clone()
    }
}

impl<I: Interface + ?Sized> SessionManager<I> {
    pub fn new(interface: Arc<I>, block_size: u32) -> Self
    where
        I: Sized,
    {
        Self {
            interface,
            block_size,
            active_requests: ActiveRequests::default(),
            key_registry: KeyRegistry::default(),
            inflight_requests: Mutex::new(InflightRequests::default()),
            inner: Mutex::new(SessionManagerInner {
                state: ShutdownState::Running,
                open_sessions: HashMap::new(),
            }),
            is_shutdown: AtomicBool::new(false),
            no_open_sessions_condvar: Condvar::new(),
            block_service: OnceLock::new(),
        }
    }

    pub fn block_size(&self) -> u32 {
        self.block_size
    }

    pub fn interface(&self) -> &Arc<I> {
        &self.interface
    }

    /// Transitions the session manager out of `Running`, rejecting any new sessions and closing
    /// the key registry so future key registrations fail with `ZX_ERR_CANCELED`.
    pub fn begin_shutdown(&self) {
        {
            let mut inner = self.inner.lock();
            if inner.state == ShutdownState::Running {
                inner.state = ShutdownState::ShuttingDown;
            }
        }
        self.key_registry.close();
    }

    /// Reports the given task as complete with a given status.
    ///
    /// # Panics
    ///
    /// Panics if called after [`Self::terminate`] has finished shutting down this server.
    pub fn complete_request(&self, request_id: RequestId, status: Result<(), zx::Status>) {
        assert!(
            !self.is_shutdown.load(Ordering::Acquire),
            "complete_request called after BlockServer shutdown completed (request_id={request_id:?})"
        );
        if request_id.0 & INTERNAL_REQUEST_FLAG != 0 {
            let callback = self.inflight_requests.lock().callbacks.remove(&request_id);
            if let Some(callback) = callback {
                callback(status);
            }
        } else {
            self.complete_unsubmitted_request(request_id, status);
        }
    }

    fn submit_internal_request(
        &self,
        make_request: impl FnOnce(RequestId) -> Request,
        callback: Box<dyn FnOnce(Result<(), zx::Status>) + Send>,
    ) {
        let req = {
            let mut inflight = self.inflight_requests.lock();
            let req_id = RequestId(inflight.next_internal_id | INTERNAL_REQUEST_FLAG);
            inflight.next_internal_id += 1;
            inflight.callbacks.insert(req_id, callback);
            make_request(req_id)
        };
        self.interface.on_requests(&[req]);
    }

    fn submit_requests(&self, requests: &[Request]) {
        self.interface.on_requests(requests);
    }

    /// Called instead of `[Self::complete_request]` when a request is completed before it was
    /// actually submitted.
    fn complete_unsubmitted_request(&self, request_id: RequestId, status: Result<(), zx::Status>) {
        if let Some((session, response)) =
            self.active_requests.complete_and_take_response(request_id, status)
        {
            session.send_response(response);
        }
    }

    fn remove_session(&self, key: usize) {
        let notify = {
            let mut inner = self.inner.lock();
            inner.open_sessions.remove(&key).is_some() && inner.open_sessions.is_empty()
        };
        if notify {
            self.no_open_sessions_condvar.notify_all();
        }
    }

    const SHUTDOWN_WAIT_WARN_INTERVAL: Duration = Duration::from_secs(10);

    /// Asynchronously begins shutting down the session manager, closes the key registry, and
    /// signals all open sessions to terminate without blocking on their exit.
    ///
    /// Unlike [`Self::terminate`], this does not mark shutdown complete or wait for in-flight
    /// requests to finish, so in-flight requests may still call [`Self::complete_request`].
    ///
    /// Racing calls to [`Interface::on_requests`] (for example, from an already-running FIFO batch,
    /// including simulated `PRE_BARRIER`/`FORCE_ACCESS` steps, or a concurrent mapper read) and
    /// [`Interface::spawn_session`] (for a session registered just before this call) may still
    /// arrive after `terminate_async` returns.  Implementations must still complete every submitted
    /// request via [`Self::complete_request`]; dropping a request without completing it retains
    /// strong references to the session and [`SessionManager`], leaking them and stalling any FIFO
    /// thread waiting in simulated barrier/FUA handling or a subsequent [`Self::terminate`].
    pub fn terminate_async(&self) {
        let terminated_sessions = {
            let mut inner = self.inner.lock();
            if inner.state == ShutdownState::Shutdown {
                return;
            }
            if inner.state == ShutdownState::Running {
                inner.state = ShutdownState::ShuttingDown;
            }
            // Collect strong references so we can terminate and drop them outside the
            // `open_sessions` lock (`Session::drop` acquires that same lock).
            inner.open_sessions.values().filter_map(|session| session.upgrade()).collect::<Vec<_>>()
        };
        self.key_registry.close();
        for session in &terminated_sessions {
            session.terminate_async();
        }
        drop(terminated_sessions);
    }

    /// Terminates the session manager.  Blocks until all sessions have terminated.
    ///
    /// This method is idempotent: once shutdown completes, subsequent calls return immediately.
    pub fn terminate(&self) {
        self.terminate_with_warn_interval(Self::SHUTDOWN_WAIT_WARN_INTERVAL);
    }

    pub(crate) fn terminate_with_warn_interval(&self, warn_interval: Duration) {
        self.terminate_async();

        let mut guard = self.inner.lock();
        if guard.state == ShutdownState::Shutdown {
            return;
        }
        while !guard.open_sessions.is_empty() {
            if self.no_open_sessions_condvar.wait_for(&mut guard, warn_interval).timed_out()
                && !guard.open_sessions.is_empty()
            {
                let message = format!(
                    "Still waiting for block sessions to terminate during shutdown \
                     (open_sessions={})",
                    guard.open_sessions.len(),
                );
                // Release `inner` before invoking the host logger callback to avoid holding
                // internal mutexes across external FFI code.
                drop(guard);
                self.interface.log_warn(&message);
                guard = self.inner.lock();
            }
        }
        guard.state = ShutdownState::Shutdown;
        self.is_shutdown.store(true, Ordering::Release);
    }
}

pub struct Session<I: Interface + ?Sized> {
    helper: SessionHelper<SessionManager<I>>,
    fifo: zx::Fifo<BlockFifoRequest, BlockFifoResponse>,
    queue: Mutex<SessionQueue>,
    terminated: AtomicBool,
    abort_handle: AbortHandle,

    // Must remain the last field so all preceding fields, notably `helper` (releasing attached
    // VMOs and `peer_fifo`) and `fifo` (closing the server FIFO handle), are dropped before
    // `_dropped` wakes `open_session` to invoke `close_callback`.
    _dropped: async_oneshot::Sender<()>,
}

#[derive(Default)]
struct SessionQueue {
    responses: VecDeque<BlockFifoResponse>,
}

pub const MAX_REQUESTS: usize = super::FIFO_MAX_REQUESTS;

struct DecodedRequests {
    requests: [MaybeUninit<Request>; MAX_REQUESTS],
    count: usize,
}

impl Default for DecodedRequests {
    fn default() -> Self {
        Self { requests: [const { MaybeUninit::uninit() }; MAX_REQUESTS], count: 0 }
    }
}

impl DecodedRequests {
    fn push(&mut self, request: Request) {
        assert!(self.count < MAX_REQUESTS);
        // To ensure drop runs, we must initialize each element at most once.
        // As long as we only go via this function, that's satisfied.
        self.requests[self.count].write(request);
        self.count += 1;
    }

    fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn is_full(&self) -> bool {
        self.count == MAX_REQUESTS
    }

    fn clear(&mut self) {
        for i in 0..self.count {
            // SAFETY: We initialized `count` elements via [`Self::push`].
            unsafe { self.requests[i].assume_init_drop() };
        }
        self.count = 0;
    }
}

impl Drop for DecodedRequests {
    fn drop(&mut self) {
        self.clear();
    }
}

impl std::ops::Deref for DecodedRequests {
    type Target = [Request];

    fn deref(&self) -> &Self::Target {
        // SAFETY: We wrote the request in [`Self::push`].
        unsafe { std::slice::from_raw_parts(self.requests[0].as_ptr(), self.count) }
    }
}

impl std::ops::DerefMut for DecodedRequests {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: We wrote the request in [`Self::push`].
        unsafe { std::slice::from_raw_parts_mut(self.requests[0].as_mut_ptr(), self.count) }
    }
}

impl<I: Interface + ?Sized> Session<I> {
    /// Begins processing the session's FIFO.  Blocks until completion (either because of
    /// termination, or due to unrecoverable error).
    pub fn run(self: &Arc<Self>) {
        self.fifo_loop();
        self.abort_handle.abort();
        // NB: We cannot call [`drop_active_requests`] here, because requests which have already
        // been submitted are no longer in control by this thread, and will be later completed by
        // another thread.  If we dropped them here, then they would be completed twice.
        self.helper.close_active_groups(|s| Arc::ptr_eq(s, self));
    }

    fn fifo_loop(self: &Arc<Self>) {
        let mut requests = [MaybeUninit::uninit(); MAX_REQUESTS];

        loop {
            // Send queued responses.
            let queued_responses = {
                let mut queue = self.queue.lock();
                while !queue.responses.is_empty() {
                    let (front, _) = queue.responses.as_slices();
                    match self.fifo.write(front) {
                        Ok(count) => {
                            let full = count.get() < front.len();
                            queue.responses.drain(..count.get());
                            if full {
                                break;
                            }
                        }
                        Err(zx::Status::SHOULD_WAIT) => break,
                        Err(_) => return,
                    }
                }
                queue.responses.len()
            };

            if self.terminated.load(Ordering::Acquire) {
                return;
            }

            // Apply backpressure once `MAX_REQUESTS` responses are queued so a client that stops
            // draining responses cannot grow `queue.responses` without bound.
            let read_budget = MAX_REQUESTS.saturating_sub(queued_responses);
            let read_result = if read_budget > 0 {
                self.fifo.read_uninit(&mut requests[..read_budget])
            } else {
                Err(zx::Status::SHOULD_WAIT)
            };

            // Process pending reads.
            match read_result {
                Ok(valid_requests) => self.handle_requests(valid_requests.iter_mut()),
                Err(zx::Status::SHOULD_WAIT) => {
                    let mut signals = SHUTDOWN_SIGNAL | FIFO_WAKE_SIGNAL;
                    if read_budget > 0 {
                        signals |= zx::Signals::OBJECT_READABLE;
                    }
                    if queued_responses > 0 {
                        signals |= zx::Signals::OBJECT_WRITABLE;
                    }
                    let Ok(signals) =
                        self.fifo.wait_one(signals, zx::MonotonicInstant::INFINITE).to_result()
                    else {
                        return;
                    };
                    if signals.contains(SHUTDOWN_SIGNAL) {
                        return;
                    }

                    // Clear FIFO_WAKE_SIGNAL if it's set.
                    if signals.contains(FIFO_WAKE_SIGNAL) {
                        let _ = self.fifo.signal(FIFO_WAKE_SIGNAL, zx::Signals::empty());
                    }
                }
                Err(_) => return,
            }
        }
    }

    /// Synchronously performs a device flush before submitting a `PRE_BARRIER` write.
    fn pre_flush(
        self: &Arc<Self>,
        request_id: RequestId,
        decoded_requests: &mut DecodedRequests,
    ) -> Result<(), zx::Status> {
        if !decoded_requests.is_empty() {
            self.helper.session_manager().submit_requests(decoded_requests);
            decoded_requests.clear();
        }
        let trace_flow_id = {
            let request = self.helper.session_manager().active_requests.request(request_id);
            if let Some(id) = request.trace_flow_id {
                fuchsia_trace::async_instant!(
                    fuchsia_trace::Id::from(id.get()),
                    c"storage",
                    c"block_server::SimulatedBarrier",
                    "request_id" => request_id.0
                );
            }
            request.trace_flow_id
        };
        let mut done = std::pin::pin!(Oneshot::new());
        let (tx, rx) = done.as_mut().split();
        // Retain `Arc<Session>` until after `tx.send(status)` returns so `Session::drop()`
        // (and `SessionManager::terminate()`) cannot complete while this callback is running.
        let session = self.clone();
        self.helper.session_manager().submit_internal_request(
            |internal_id| Request {
                request_id: internal_id,
                operation: Operation::Flush,
                trace_flow_id,
                vmo: None,
            },
            Box::new(move |status| {
                let _session = session;
                let _ = tx.send(status);
            }),
        );
        match rx.recv().unwrap() {
            Ok(()) => Ok(()),
            Err(status) => {
                // Respond for the unsubmitted request too.
                self.helper.session_manager().complete_unsubmitted_request(request_id, Err(status));
                Err(status)
            }
        }
    }

    /// Simulates a `FORCE_ACCESS` write by submitting `decoded_requests`, mapping and submitting
    /// `request`'s write chunks via internal requests, waiting for them to complete, and queueing a
    /// post-flush into `decoded_requests`.
    fn force_access(
        self: &Arc<Self>,
        mut request: DecodedRequest,
        decoded_requests: &mut DecodedRequests,
    ) {
        let manager = &self.helper.session_manager();
        let request_id = request.request_id;
        if !decoded_requests.is_empty() {
            manager.submit_requests(decoded_requests);
            decoded_requests.clear();
        }
        // Account for the post-flush request that will be queued once all write chunks for this
        // request complete.
        manager.active_requests.request(request_id).count += 1;
        let waiter = Arc::new((Mutex::new(0usize), Condvar::new()));

        loop {
            let result =
                self.helper.map_request(request, &mut manager.active_requests.request(request_id));
            match result {
                Ok((DecodedRequest { request_id, operation, vmo, trace_flow_id }, remainder)) => {
                    *waiter.0.lock() += 1;
                    let session = self.clone();
                    let waiter = waiter.clone();
                    manager.submit_internal_request(
                        |internal_id| Request {
                            request_id: internal_id,
                            operation,
                            trace_flow_id,
                            vmo,
                        },
                        Box::new(move |status| {
                            session
                                .helper
                                .session_manager()
                                .complete_unsubmitted_request(request_id, status);
                            let (lock, cvar) = &*waiter;
                            let mut rem = lock.lock();
                            *rem -= 1;
                            if *rem == 0 {
                                cvar.notify_one();
                            }
                        }),
                    );

                    if let Some(r) = remainder {
                        request = r;
                    } else {
                        break;
                    }
                }
                Err(status) => {
                    manager.complete_unsubmitted_request(request_id, Err(status));
                    break;
                }
            }
        }

        let (lock, cvar) = &*waiter;
        let mut remaining = lock.lock();
        cvar.wait_while(&mut remaining, |rem| *rem > 0);
        drop(remaining);
        let request = manager.active_requests.request(request_id);
        match request.status {
            Ok(()) => {
                let trace_flow_id = request.trace_flow_id;
                drop(request);
                if let Some(id) = trace_flow_id {
                    fuchsia_trace::async_instant!(
                        fuchsia_trace::Id::from(id.get()),
                        c"storage",
                        c"block_server::SimulatedFUA",
                        "request_id" => request_id.0
                    );
                }
                decoded_requests.push(Request {
                    request_id,
                    operation: Operation::Flush,
                    trace_flow_id,
                    vmo: None,
                });
            }
            Err(status) => {
                drop(request);
                manager.complete_unsubmitted_request(request_id, Err(status));
            }
        }
    }

    fn handle_requests<'a>(
        self: &Arc<Self>,
        requests: impl Iterator<Item = &'a mut BlockFifoRequest>,
    ) {
        let manager = &self.helper.session_manager();
        let mut decoded_requests = DecodedRequests::default();

        for request in requests {
            match self.helper.decode_fifo_request(self.clone(), request) {
                Ok(DecodedRequest { operation: Operation::CloseVmo, request_id, .. }) => {
                    manager.complete_unsubmitted_request(request_id, Ok(()));
                }
                Ok(mut request) => {
                    let request_id = request.request_id;

                    // Strip the PRE_BARRIER flag if we don't support it, and simulate the barrier
                    // with a pre-flush.
                    if !manager
                        .interface
                        .get_info()
                        .device_flags()
                        .contains(fblock::DeviceFlag::BARRIER_SUPPORT)
                        && request.operation.take_write_flag(WriteFlags::PRE_BARRIER)
                        && self.pre_flush(request_id, &mut decoded_requests).is_err()
                    {
                        continue;
                    }
                    // Strip the FORCE_ACCESS flag if we don't support it, and simulate the FUA with
                    // a post-flush.
                    if !manager
                        .interface
                        .get_info()
                        .device_flags()
                        .contains(fblock::DeviceFlag::FUA_SUPPORT)
                        && request.operation.take_write_flag(WriteFlags::FORCE_ACCESS)
                    {
                        self.force_access(request, &mut decoded_requests);
                        continue;
                    }

                    loop {
                        let result = self
                            .helper
                            .map_request(request, &mut manager.active_requests.request(request_id));
                        match result {
                            Ok((
                                DecodedRequest { request_id, operation, vmo, trace_flow_id },
                                remainder,
                            )) => {
                                decoded_requests.push(Request {
                                    request_id,
                                    operation,
                                    trace_flow_id,
                                    vmo,
                                });

                                if decoded_requests.is_full() {
                                    manager.submit_requests(&*decoded_requests);
                                    decoded_requests.clear();
                                }

                                if let Some(r) = remainder {
                                    request = r;
                                } else {
                                    break;
                                }
                            }
                            Err(status) => {
                                manager.complete_unsubmitted_request(request_id, Err(status));
                                break;
                            }
                        }
                    }
                }
                Err(None) => {}
                Err(Some(response)) => self.send_response(response),
            }
        }

        if !decoded_requests.is_empty() {
            manager.submit_requests(&decoded_requests);
        }
    }

    fn send_response(&self, response: BlockFifoResponse) {
        let mut queue = self.queue.lock();
        if queue.responses.is_empty() {
            match self.fifo.write_one(&response) {
                Ok(()) => {
                    return;
                }
                Err(_) => {
                    // Wake the FIFO loop up so that we can send the response later.
                    let _ = self.fifo.signal(zx::Signals::empty(), FIFO_WAKE_SIGNAL);
                }
            }
        }
        queue.responses.push_back(response);
    }

    /// Asynchronously request to terminate the Session.  The session's thread will eventually stop
    /// running.
    pub fn terminate_async(&self) {
        self.terminated.store(true, Ordering::Release);
        let _ = self.fifo.signal(zx::Signals::empty(), SHUTDOWN_SIGNAL);
        self.abort_handle.abort();
    }
}

impl<I: Interface + ?Sized> Drop for Session<I> {
    fn drop(&mut self) {
        self.helper.session_manager().remove_session(self as *const _ as usize);
    }
}

struct MapperSession<I: Interface + ?Sized> {
    orchestrator: Arc<I::Orchestrator>,
    terminated: AtomicBool,
    abort_handle: AbortHandle,
}

impl<I: Interface + ?Sized> MapperSession<I> {
    fn terminate_async(&self) {
        self.terminated.store(true, Ordering::Release);
        self.abort_handle.abort();
    }
}

impl<I: Interface + ?Sized> Drop for MapperSession<I> {
    fn drop(&mut self) {
        let sm: &SessionManager<I> = self.orchestrator.as_ref().borrow();
        sm.remove_session(self as *const _ as usize);
    }
}

/// Wraps a [`BlockService`] to tie a mapper session's lifetime in `SessionManager::open_sessions`
/// to both in-flight reads and detached worker threads (`PagerThread` / `MapperVmoThread`,
/// including child sessions), which retain `Arc<Files>` -> `Arc<GuardedMapperService>` until they
/// exit. Because `SessionManager::terminate()` blocks until `open_sessions` is empty, it waits
/// for all detached threads and callbacks to finish without needing a separate drop signal.
struct GuardedMapperService<I: Interface + ?Sized> {
    inner: Arc<dyn BlockService>,
    // Must remain the last field so `inner` drops before `MapperSession::drop` removes the
    // session and wakes `SessionManager::terminate()`.
    session: Arc<MapperSession<I>>,
}

impl<I: Interface + ?Sized> BlockService for GuardedMapperService<I> {
    fn allocate_buffer(&self, max_len: usize) -> Result<OwnedBuffer, Error> {
        if self.session.terminated.load(Ordering::Acquire) {
            return Err(zx::Status::CANCELED.into());
        }
        self.inner.allocate_buffer(max_len)
    }

    fn read_blocks(
        &self,
        device_offset: u64,
        dest_buffer: OwnedBuffer,
        on_complete: Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>,
    ) -> Result<(), Error> {
        if self.session.terminated.load(Ordering::Acquire) {
            return Err(zx::Status::CANCELED.into());
        }
        // Keep `MapperSession` alive in `SessionManager::open_sessions` until the read completes
        // and `on_complete` returns (or unwinds). Because `SessionManager::terminate()` blocks
        // until `open_sessions` is empty, this ensures teardown waits for all in-flight mapper
        // reads and their completion callbacks using the same mechanism as FIFO sessions.
        let session = self.session.clone();
        self.inner.read_blocks(
            device_offset,
            dest_buffer,
            Box::new(move |res| {
                // Bind `_session` before calling `on_complete` so the `Arc` is dropped only after
                // `on_complete` finishes (or unwinds).
                let _session = session;
                on_complete(res);
            }),
        )
    }
}

struct MapperSessionFuture<I: Interface + ?Sized> {
    session: Arc<MapperSession<I>>,
    fut: Abortable<BoxFuture<'static, Result<(), Error>>>,
}

impl<I: Interface + ?Sized> Drop for MapperSessionFuture<I> {
    fn drop(&mut self) {
        // Runs before `fut` drops and signals `PagerThread` / `MapperVmoThread` to stop, so any
        // remaining queued requests fail fast with `CANCELED` even if dropped before poll.
        self.session.terminated.store(true, Ordering::Release);
    }
}

impl<I: Interface + ?Sized> Future for MapperSessionFuture<I> {
    type Output = Result<(), Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match Pin::new(&mut self.fut).poll(cx) {
            Poll::Ready(Ok(res)) => Poll::Ready(res),
            Poll::Ready(Err(_)) => Poll::Ready(Ok(())),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<I: Interface + ?Sized> Drop for SessionManager<I> {
    fn drop(&mut self) {
        self.terminate();
    }
}

impl<I: Interface<Orchestrator = SessionManager<I>>> IntoOrchestrator for Arc<SessionManager<I>> {
    type SM = SessionManager<I>;

    fn into_orchestrator(self) -> Arc<I::Orchestrator> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BlockInfo;
    use crate::testing::{MockInterface, open_mapped_vmo};
    use block_protocol::{BlockFifoCommand, BlockFifoRequest, BlockFifoResponse};
    use fidl::endpoints::{create_proxy, create_proxy_and_stream};
    use fidl_fuchsia_storage_block as fblock;
    use fuchsia_async as fasync;
    use futures::FutureExt as _;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::time::Duration;
    use storage_device::buffer_allocator::{BufferAllocator, BufferSource};
    use storage_units::BlockSize;

    const BLOCK_SIZE: u32 = 512;

    #[fuchsia::test]
    async fn test_basic_request() {
        let (tx, rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface.clone(), BLOCK_SIZE));

        let sm_clone = session_manager.clone();
        let (proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let _server_task = fasync::Task::spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            server.handle_requests(stream).await.unwrap();
        })
        .detach();

        let (session_proxy, session_server_end) =
            fidl::endpoints::create_proxy::<fblock::SessionMarker>();
        proxy.open_session(session_server_end).unwrap();

        let fifo_handle = session_proxy.get_fifo().await.unwrap().unwrap();
        let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> = zx::Fifo::from(fifo_handle);

        let vmo = zx::Vmo::create(8192).unwrap();
        let vmo_id = session_proxy
            .attach_vmo(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        let req = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Read.into_primitive(),
                ..Default::default()
            },
            reqid: 123,
            group: 0,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 0,
            dev_offset: 0,
            trace_flow_id: 0,
            ..Default::default()
        };
        fifo.write(&[req]).unwrap();

        let r = rx.recv().unwrap();
        assert_eq!(r.request_id.0, 0);
        assert!(matches!(r.operation, Operation::Read { .. }));

        session_manager.complete_request(r.request_id, Ok(()));

        let signals =
            fifo.wait_one(zx::Signals::FIFO_READABLE, zx::MonotonicInstant::INFINITE).unwrap();
        assert!(signals.contains(zx::Signals::FIFO_READABLE));

        let mut resp = [BlockFifoResponse::default()];
        fifo.read(&mut resp).unwrap();
        assert_eq!(resp[0].reqid, 123);
        assert_eq!(resp[0].status, zx::sys::ZX_OK);

        std::mem::drop(proxy);
    }
    #[fuchsia::test]
    async fn test_write_request() {
        let (tx, rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface.clone(), BLOCK_SIZE));

        let sm_clone = session_manager.clone();
        let (proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let _server_task = fasync::Task::spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            server.handle_requests(stream).await.unwrap();
        })
        .detach();

        let (session_proxy, session_server_end) =
            fidl::endpoints::create_proxy::<fblock::SessionMarker>();
        proxy.open_session(session_server_end).unwrap();

        let fifo_handle = session_proxy.get_fifo().await.unwrap().unwrap();
        let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> = zx::Fifo::from(fifo_handle);

        let vmo = zx::Vmo::create(8192).unwrap();
        let vmo_id = session_proxy
            .attach_vmo(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        let req = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Write.into_primitive(),
                ..Default::default()
            },
            reqid: 124,
            group: 0,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 0,
            dev_offset: 0,
            trace_flow_id: 0,
            ..Default::default()
        };
        fifo.write(&[req]).unwrap();

        let r = rx.recv().unwrap();
        assert_eq!(r.request_id.0, 0);
        assert!(matches!(r.operation, Operation::Write { .. }));

        session_manager.complete_request(r.request_id, Ok(()));

        let signals =
            fifo.wait_one(zx::Signals::FIFO_READABLE, zx::MonotonicInstant::INFINITE).unwrap();
        assert!(signals.contains(zx::Signals::FIFO_READABLE));

        let mut resp = [BlockFifoResponse::default()];
        fifo.read(&mut resp).unwrap();
        assert_eq!(resp[0].reqid, 124);
        assert_eq!(resp[0].status, zx::sys::ZX_OK);
    }

    #[fuchsia::test]
    async fn test_flush_request() {
        let (tx, rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface.clone(), BLOCK_SIZE));

        let sm_clone = session_manager.clone();
        let (proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let _server_task = fasync::Task::spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            server.handle_requests(stream).await.unwrap();
        })
        .detach();

        let (session_proxy, session_server_end) =
            fidl::endpoints::create_proxy::<fblock::SessionMarker>();
        proxy.open_session(session_server_end).unwrap();

        let fifo_handle = session_proxy.get_fifo().await.unwrap().unwrap();
        let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> = zx::Fifo::from(fifo_handle);

        let req = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Flush.into_primitive(),
                ..Default::default()
            },
            reqid: 125,
            group: 0,
            vmoid: fblock::VMOID_INVALID,
            length: 0,
            vmo_offset: 0,
            dev_offset: 0,
            trace_flow_id: 0,
            ..Default::default()
        };
        fifo.write(&[req]).unwrap();

        let r = rx.recv().unwrap();
        assert_eq!(r.request_id.0, 0);
        assert!(matches!(r.operation, Operation::Flush { .. }));

        session_manager.complete_request(r.request_id, Ok(()));

        let signals =
            fifo.wait_one(zx::Signals::FIFO_READABLE, zx::MonotonicInstant::INFINITE).unwrap();
        assert!(signals.contains(zx::Signals::FIFO_READABLE));

        let mut resp = [BlockFifoResponse::default()];
        fifo.read(&mut resp).unwrap();
        assert_eq!(resp[0].reqid, 125);
        assert_eq!(resp[0].status, zx::sys::ZX_OK);
    }

    #[fuchsia::test]
    async fn test_trim_request() {
        let (tx, rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface.clone(), BLOCK_SIZE));

        let sm_clone = session_manager.clone();
        let (proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let _server_task = fasync::Task::spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            server.handle_requests(stream).await.unwrap();
        })
        .detach();

        let (session_proxy, session_server_end) =
            fidl::endpoints::create_proxy::<fblock::SessionMarker>();
        proxy.open_session(session_server_end).unwrap();

        let fifo_handle = session_proxy.get_fifo().await.unwrap().unwrap();
        let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> = zx::Fifo::from(fifo_handle);

        let req = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Trim.into_primitive(),
                ..Default::default()
            },
            reqid: 126,
            group: 0,
            vmoid: fblock::VMOID_INVALID,
            length: 1,
            vmo_offset: 0,
            dev_offset: 0,
            trace_flow_id: 0,
            ..Default::default()
        };
        fifo.write(&[req]).unwrap();

        let r = rx.recv().unwrap();
        assert_eq!(r.request_id.0, 0);
        assert!(matches!(r.operation, Operation::Trim { .. }));

        session_manager.complete_request(r.request_id, Ok(()));

        let signals =
            fifo.wait_one(zx::Signals::FIFO_READABLE, zx::MonotonicInstant::INFINITE).unwrap();
        assert!(signals.contains(zx::Signals::FIFO_READABLE));

        let mut resp = [BlockFifoResponse::default()];
        fifo.read(&mut resp).unwrap();
        assert_eq!(resp[0].reqid, 126);
        assert_eq!(resp[0].status, zx::sys::ZX_OK);
    }

    #[fuchsia::test]
    async fn test_close_vmo() {
        let (tx, rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface.clone(), BLOCK_SIZE));

        let sm_clone = session_manager.clone();
        let (proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let _server_task = fasync::Task::spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            server.handle_requests(stream).await.unwrap();
        })
        .detach();

        let (session_proxy, session_server_end) =
            fidl::endpoints::create_proxy::<fblock::SessionMarker>();
        proxy.open_session(session_server_end).unwrap();

        let fifo_handle = session_proxy.get_fifo().await.unwrap().unwrap();
        let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> = zx::Fifo::from(fifo_handle);

        let vmo = zx::Vmo::create(8192).unwrap();
        let vmo_id = session_proxy
            .attach_vmo(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        let req = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::CloseVmo.into_primitive(),
                ..Default::default()
            },
            reqid: 127,
            group: 0,
            vmoid: vmo_id.id,
            length: 0,
            vmo_offset: 0,
            dev_offset: 0,
            trace_flow_id: 0,
            ..Default::default()
        };
        fifo.write(&[req]).unwrap();

        let signals =
            fifo.wait_one(zx::Signals::FIFO_READABLE, zx::MonotonicInstant::INFINITE).unwrap();
        assert!(signals.contains(zx::Signals::FIFO_READABLE));

        let mut resp = [BlockFifoResponse::default()];
        fifo.read(&mut resp).unwrap();
        assert_eq!(resp[0].reqid, 127);
        assert_eq!(resp[0].status, zx::sys::ZX_OK);

        // CloseVmo is handled automatically. Interface should not receive anything.
        assert!(rx.try_recv().is_err());
    }

    #[fuchsia::test]
    async fn test_error() {
        let (tx, rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface.clone(), BLOCK_SIZE));

        let sm_clone = session_manager.clone();
        let (proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let _server_task = fasync::Task::spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            server.handle_requests(stream).await.unwrap();
        })
        .detach();

        let (session_proxy, session_server_end) =
            fidl::endpoints::create_proxy::<fblock::SessionMarker>();
        proxy.open_session(session_server_end).unwrap();

        let fifo_handle = session_proxy.get_fifo().await.unwrap().unwrap();
        let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> = zx::Fifo::from(fifo_handle);

        let req = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Flush.into_primitive(),
                ..Default::default()
            },
            reqid: 128,
            group: 0,
            vmoid: fblock::VMOID_INVALID,
            length: 0,
            vmo_offset: 0,
            dev_offset: 0,
            trace_flow_id: 0,
            ..Default::default()
        };
        fifo.write(&[req]).unwrap();

        let r = rx.recv().unwrap();
        session_manager.complete_request(r.request_id, Err(zx::Status::IO));

        let signals =
            fifo.wait_one(zx::Signals::FIFO_READABLE, zx::MonotonicInstant::INFINITE).unwrap();
        assert!(signals.contains(zx::Signals::FIFO_READABLE));

        let mut resp = [BlockFifoResponse::default()];
        fifo.read(&mut resp).unwrap();
        assert_eq!(resp[0].reqid, 128);
        assert_eq!(resp[0].status, zx::sys::ZX_ERR_IO);
    }

    #[fuchsia::test]
    async fn test_teardown_with_active_requests() {
        let (tx, rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface.clone(), BLOCK_SIZE));

        let sm_clone = session_manager.clone();
        let (proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let server_task = fasync::Task::spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            server.handle_requests(stream).await.unwrap();
        });

        let (session_proxy, session_server_end) =
            fidl::endpoints::create_proxy::<fblock::SessionMarker>();
        proxy.open_session(session_server_end).unwrap();

        let fifo_handle = session_proxy.get_fifo().await.unwrap().unwrap();
        let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> = zx::Fifo::from(fifo_handle);

        let vmo = zx::Vmo::create(8192).unwrap();
        let vmo_id = session_proxy
            .attach_vmo(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        let req = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Read.into_primitive(),
                ..Default::default()
            },
            reqid: 129,
            group: 0,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 0,
            dev_offset: 0,
            trace_flow_id: 0,
            ..Default::default()
        };
        // Start a request and wait until it's been submitted.
        fifo.write(&[req]).unwrap();
        let r = rx.recv().unwrap();

        // Close the client, which will eventually cause the FIFO loop to exit.
        drop(session_proxy);
        fasync::Timer::new(std::time::Duration::from_millis(50)).await;

        // Complete the request, simulating a completion after the FIFO loop has exited.
        session_manager.complete_request(r.request_id, Ok(()));

        drop(proxy);
        fasync::unblock(move || session_manager.terminate()).await;
        server_task.await;
    }

    #[fuchsia::test]
    async fn test_teardown_with_active_grouped_requests() {
        let (tx, rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface.clone(), BLOCK_SIZE));

        let sm_clone = session_manager.clone();
        let (proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let server_task = fasync::Task::spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            server.handle_requests(stream).await.unwrap();
        });

        let (session_proxy, session_server_end) =
            fidl::endpoints::create_proxy::<fblock::SessionMarker>();
        proxy.open_session(session_server_end).unwrap();

        let fifo_handle = session_proxy.get_fifo().await.unwrap().unwrap();
        let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> = zx::Fifo::from(fifo_handle);

        let vmo = zx::Vmo::create(8192).unwrap();
        let vmo_id = session_proxy
            .attach_vmo(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        let mut req = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Read.into_primitive(),
                flags: fblock::BlockIoFlag::GROUP_ITEM.bits(),
                ..Default::default()
            },
            reqid: 1,
            group: 1,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 0,
            dev_offset: 0,
            trace_flow_id: 0,
            ..Default::default()
        };

        // Start two groups of requests and wait until they're been submitted.
        fifo.write(&[req]).unwrap();
        req.reqid = 2;
        req.group = 2;
        fifo.write(&[req]).unwrap();
        let r1 = rx.recv().unwrap();
        let r2 = rx.recv().unwrap();
        req.reqid = 3;
        req.group = 2;
        fifo.write(&[req]).unwrap();
        let r3 = rx.recv().unwrap();

        // Complete requests 1,2.  This leaves two groups in the following states:
        // - Group 1: 0 active requests, still waiting for END
        // - Group 2: 1 active request, still waiting for END
        // Neither group will be able to complete yet.
        session_manager.complete_request(r1.request_id, Ok(()));
        session_manager.complete_request(r2.request_id, Ok(()));

        // Close the client, which will eventually cause the FIFO loop to exit.
        // Group 1 should complete now.  Group 2 can't yet.
        drop(session_proxy);
        fasync::Timer::new(std::time::Duration::from_millis(50)).await;

        // At some later time, complete request 3, which should complete group 2.
        session_manager.complete_request(r3.request_id, Ok(()));

        drop(proxy);

        fasync::unblock(move || session_manager.terminate()).await;
        server_task.await;
    }

    #[fuchsia::test]
    async fn test_session_close_is_synchronous() {
        let (tx, rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface.clone(), BLOCK_SIZE));

        let sm_clone = session_manager.clone();
        let (proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let server_task = fasync::Task::spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            server.handle_requests(stream).await.unwrap();
        });

        let (session_proxy, session_server_end) =
            fidl::endpoints::create_proxy::<fblock::SessionMarker>();
        proxy.open_session(session_server_end).unwrap();

        let fifo_handle = session_proxy.get_fifo().await.unwrap().unwrap();
        let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> = zx::Fifo::from(fifo_handle);

        let vmo = zx::Vmo::create(8192).unwrap();
        let vmo_id = session_proxy
            .attach_vmo(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        let req = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Read.into_primitive(),
                ..Default::default()
            },
            reqid: 123,
            group: 0,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 0,
            dev_offset: 0,
            trace_flow_id: 0,
            ..Default::default()
        };
        fifo.write(&[req]).unwrap();

        let r = rx.recv().unwrap();

        // The close request shouldn't complete yet because the read is still hanging.
        let mut close_fut = std::pin::pin!(session_proxy.close().fuse());
        let mut timer_fut =
            std::pin::pin!(fasync::Timer::new(std::time::Duration::from_millis(100)).fuse());
        futures::select! {
            res = close_fut => panic!("close completed too early: {res:?}"),
            _ = timer_fut => {}
        }

        session_manager.complete_request(r.request_id, Ok(()));

        // Verify that close() now completes.
        close_fut.await.unwrap().unwrap();

        std::mem::drop(proxy);
        server_task.await;
    }

    #[fuchsia::test]
    async fn test_simulated_barrier_and_fua_do_not_wait_for_unrelated_inflight_requests() {
        let (tx, rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface.clone(), BLOCK_SIZE));

        let sm_clone = session_manager.clone();
        let (proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let server_task = fasync::Task::spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            server.handle_requests(stream).await.unwrap();
        });

        let (session_proxy, session_server_end) =
            fidl::endpoints::create_proxy::<fblock::SessionMarker>();
        proxy.open_session(session_server_end).unwrap();

        let fifo_handle = session_proxy.get_fifo().await.unwrap().unwrap();
        let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> = zx::Fifo::from(fifo_handle);

        let vmo = zx::Vmo::create(8192).unwrap();
        let vmo_id = session_proxy
            .attach_vmo(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        let read_response = |fifo: &zx::Fifo<BlockFifoResponse, BlockFifoRequest>| {
            let signals =
                fifo.wait_one(zx::Signals::FIFO_READABLE, zx::MonotonicInstant::INFINITE).unwrap();
            assert!(signals.contains(zx::Signals::FIFO_READABLE));
            let mut resp = [BlockFifoResponse::default()];
            fifo.read(&mut resp).unwrap();
            resp[0]
        };

        // Submit an internal read request that stays in flight across all barrier/FUA scenarios.
        let (internal_done_tx, internal_done_rx) = futures::channel::oneshot::channel();
        session_manager.submit_internal_request(
            |request_id| Request {
                request_id,
                operation: Operation::Read {
                    device_block_offset: 0,
                    block_count: 1,
                    _unused: 0,
                    vmo_offset: 0,
                    options: block_protocol::ReadOptions::default(),
                },
                trace_flow_id: None,
                vmo: Some(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into()),
            },
            Box::new(move |status| {
                let _ = internal_done_tx.send(status);
            }),
        );
        let internal_req = rx.recv().unwrap();
        assert!(matches!(internal_req.operation, Operation::Read { .. }));

        // 1. Write two requests in a single FIFO batch: a plain write followed by a PRE_BARRIER
        // write. `pre_flush` must submit `write_1` from `decoded_requests` followed immediately by
        // `Flush`, and completing `Flush` alone (while `write_1` and `internal_req` are still in
        // flight) must unblock `pre_flush` and submit `write_2_barrier` with `PRE_BARRIER`
        // stripped.
        let write_1 = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Write.into_primitive(),
                ..Default::default()
            },
            reqid: 1,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 0,
            dev_offset: 0,
            ..Default::default()
        };
        let write_2_barrier = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Write.into_primitive(),
                flags: fblock::BlockIoFlag::PRE_BARRIER.bits(),
                ..Default::default()
            },
            reqid: 2,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 1,
            dev_offset: 1,
            ..Default::default()
        };
        fifo.write(&[write_1, write_2_barrier]).unwrap();

        let submitted_write_1 = rx.recv().unwrap();
        assert!(matches!(
            submitted_write_1.operation,
            Operation::Write { device_block_offset: 0, .. }
        ));
        let submitted_flush = rx.recv().unwrap();
        assert_eq!(submitted_flush.operation, Operation::Flush);

        // Complete `submitted_flush` BEFORE `submitted_write_1`: `pre_flush` only waits for its own
        // `Flush` request, not other in-flight client or internal requests.
        session_manager.complete_request(submitted_flush.request_id, Ok(()));

        let submitted_write_2 = rx.recv().unwrap();
        assert!(matches!(
            submitted_write_2.operation,
            Operation::Write {
                device_block_offset: 1,
                options,
                ..
            } if !options.flags.contains(WriteFlags::PRE_BARRIER)
        ));
        session_manager.complete_request(submitted_write_2.request_id, Ok(()));
        let resp_2 = read_response(&fifo);
        assert_eq!(resp_2.reqid, 2);
        assert_eq!(resp_2.status, zx::sys::ZX_OK);

        session_manager.complete_request(submitted_write_1.request_id, Ok(()));
        let resp_1 = read_response(&fifo);
        assert_eq!(resp_1.reqid, 1);
        assert_eq!(resp_1.status, zx::sys::ZX_OK);

        // 2. A `PRE_BARRIER` write whose pre-flush fails must fail immediately without submitting
        // the write.
        let write_3_barrier_fail = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Write.into_primitive(),
                flags: fblock::BlockIoFlag::PRE_BARRIER.bits(),
                ..Default::default()
            },
            reqid: 3,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 0,
            dev_offset: 2,
            ..Default::default()
        };
        fifo.write(&[write_3_barrier_fail]).unwrap();
        let flush_3 = rx.recv().unwrap();
        assert_eq!(flush_3.operation, Operation::Flush);
        session_manager.complete_request(flush_3.request_id, Err(zx::Status::IO));
        let resp_3 = read_response(&fifo);
        assert_eq!(resp_3.reqid, 3);
        assert_eq!(resp_3.status, zx::sys::ZX_ERR_IO);
        assert!(rx.try_recv().is_err());

        // 3. A `FORCE_ACCESS` write must strip `FORCE_ACCESS`, submit `Flush` upon write
        // completion without waiting for `internal_req`, and complete once `Flush` succeeds.
        let write_4_fua = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Write.into_primitive(),
                flags: fblock::BlockIoFlag::FORCE_ACCESS.bits(),
                ..Default::default()
            },
            reqid: 4,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 0,
            dev_offset: 3,
            ..Default::default()
        };
        fifo.write(&[write_4_fua]).unwrap();
        let submitted_write_4 = rx.recv().unwrap();
        assert!(matches!(
            submitted_write_4.operation,
            Operation::Write {
                device_block_offset: 3,
                options,
                ..
            } if !options.flags.contains(WriteFlags::FORCE_ACCESS)
        ));
        session_manager.complete_request(submitted_write_4.request_id, Ok(()));
        let flush_4 = rx.recv().unwrap();
        assert_eq!(flush_4.operation, Operation::Flush);
        session_manager.complete_request(flush_4.request_id, Ok(()));
        let resp_4 = read_response(&fifo);
        assert_eq!(resp_4.reqid, 4);
        assert_eq!(resp_4.status, zx::sys::ZX_OK);

        // 4. A `FORCE_ACCESS` write whose write fails must fail without issuing a post-flush, and
        // a `FORCE_ACCESS` write whose post-flush fails must propagate the flush error.
        let write_5_fua_write_fail = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Write.into_primitive(),
                flags: fblock::BlockIoFlag::FORCE_ACCESS.bits(),
                ..Default::default()
            },
            reqid: 5,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 0,
            dev_offset: 4,
            ..Default::default()
        };
        fifo.write(&[write_5_fua_write_fail]).unwrap();
        let submitted_write_5 = rx.recv().unwrap();
        session_manager.complete_request(submitted_write_5.request_id, Err(zx::Status::IO));
        let resp_5 = read_response(&fifo);
        assert_eq!(resp_5.reqid, 5);
        assert_eq!(resp_5.status, zx::sys::ZX_ERR_IO);
        assert!(rx.try_recv().is_err());

        let write_6_fua_flush_fail = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Write.into_primitive(),
                flags: fblock::BlockIoFlag::FORCE_ACCESS.bits(),
                ..Default::default()
            },
            reqid: 6,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 0,
            dev_offset: 5,
            ..Default::default()
        };
        fifo.write(&[write_6_fua_flush_fail]).unwrap();
        let submitted_write_6 = rx.recv().unwrap();
        session_manager.complete_request(submitted_write_6.request_id, Ok(()));
        let flush_6 = rx.recv().unwrap();
        assert_eq!(flush_6.operation, Operation::Flush);
        session_manager.complete_request(flush_6.request_id, Err(zx::Status::NO_SPACE));
        let resp_6 = read_response(&fifo);
        assert_eq!(resp_6.reqid, 6);
        assert_eq!(resp_6.status, zx::sys::ZX_ERR_NO_SPACE);

        // 5. A `FORCE_ACCESS` write split across two non-contiguous mappings must issue the
        // post-flush only after both mapped write chunks have completed.
        let (mapped_session_proxy, mapped_session_server_end) =
            fidl::endpoints::create_proxy::<fblock::SessionMarker>();
        proxy
            .open_session_with_options(
                mapped_session_server_end,
                &[
                    fblock::BlockOffsetMapping { target_block_offset: 10, length: 1 },
                    fblock::BlockOffsetMapping { target_block_offset: 20, length: 1 },
                ],
            )
            .unwrap();
        let mapped_fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> =
            zx::Fifo::from(mapped_session_proxy.get_fifo().await.unwrap().unwrap());
        let mapped_vmo_id = mapped_session_proxy
            .attach_vmo(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        let write_7_split_fua = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Write.into_primitive(),
                flags: fblock::BlockIoFlag::FORCE_ACCESS.bits(),
                ..Default::default()
            },
            reqid: 7,
            vmoid: mapped_vmo_id.id,
            length: 2,
            vmo_offset: 0,
            dev_offset: 0,
            ..Default::default()
        };
        mapped_fifo.write(&[write_7_split_fua]).unwrap();
        let chunk_1 = rx.recv().unwrap();
        let chunk_2 = rx.recv().unwrap();
        assert!(matches!(
            chunk_1.operation,
            Operation::Write { device_block_offset: 10, block_count: 1, .. }
        ));
        assert!(matches!(
            chunk_2.operation,
            Operation::Write { device_block_offset: 20, block_count: 1, .. }
        ));

        session_manager.complete_request(chunk_1.request_id, Ok(()));
        assert!(rx.try_recv().is_err());

        session_manager.complete_request(chunk_2.request_id, Ok(()));
        let flush_7 = rx.recv().unwrap();
        assert_eq!(flush_7.operation, Operation::Flush);
        session_manager.complete_request(flush_7.request_id, Ok(()));
        let resp_7 = read_response(&mapped_fifo);
        assert_eq!(resp_7.reqid, 7);
        assert_eq!(resp_7.status, zx::sys::ZX_OK);

        // Now complete the internal request as well.
        session_manager.complete_request(internal_req.request_id, Ok(()));
        assert_eq!(internal_done_rx.await.unwrap(), Ok(()));

        drop(mapped_session_proxy);
        drop(session_proxy);
        drop(proxy);
        fasync::unblock(move || session_manager.terminate()).await;
        server_task.await;
    }

    #[fuchsia::test]
    async fn test_terminate_waits_for_inflight_mapper_read() {
        const PAGE_SIZE: usize = 4096;
        let (tx, rx) = mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));

        let scope = fasync::Scope::new();
        let (mapper_proxy, mapper_stream) = create_proxy_and_stream::<fblock::MapperMarker>();
        let sm_clone = session_manager.clone();
        scope.spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            let _ = server.handle_mapper_requests(mapper_stream).await;
        });

        let (_mapper_session_proxy, paged_vmo) = open_mapped_vmo(&mapper_proxy).await;
        let reader_thread = std::thread::spawn(move || {
            let mut buf = vec![0u8; PAGE_SIZE];
            let res = paged_vmo.read(&mut buf, 0);
            (res, buf)
        });

        let req = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_ne!(req.request_id.0 & INTERNAL_REQUEST_FLAG, 0);
        assert!(matches!(req.operation, Operation::Read { .. }));

        // Cancel the FIDL scope (mirroring `c_interface.rs`), then run `terminate()`.
        scope.cancel().await;
        let (term_done_tx, term_done_rx) = mpsc::channel();
        let sm_for_term = session_manager.clone();
        let term_thread = std::thread::spawn(move || {
            sm_for_term.terminate();
            let _ = term_done_tx.send(());
        });

        // `terminate()` must stay blocked while the mapper read is in flight.
        assert!(term_done_rx.recv_timeout(Duration::from_millis(100)).is_err());

        let expected = vec![0xABu8; PAGE_SIZE];
        if let Operation::Read { vmo_offset, .. } = req.operation {
            req.vmo.as_ref().unwrap().write(&expected, vmo_offset).unwrap();
        }
        session_manager.complete_request(req.request_id, Ok(()));

        term_done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        term_thread.join().unwrap();
        let (read_res, read_buf) = reader_thread.join().unwrap();
        assert_eq!(read_res, Ok(()));
        assert_eq!(read_buf, expected);
    }

    #[fuchsia::test]
    async fn test_terminate_aborts_mapper_session_and_waits_for_inflight_read() {
        const PAGE_SIZE: usize = 4096;
        let (tx, rx) = mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));

        let (mapper_proxy, mapper_stream) = create_proxy_and_stream::<fblock::MapperMarker>();
        let sm_clone = session_manager.clone();
        let server_task = fasync::Task::spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            server.handle_mapper_requests(mapper_stream).await.unwrap();
        });

        let (_mapper_session_proxy, paged_vmo) = open_mapped_vmo(&mapper_proxy).await;
        let reader_thread = std::thread::spawn(move || {
            let mut buf = vec![0u8; PAGE_SIZE];
            paged_vmo.read(&mut buf, 0)
        });

        let req = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_ne!(req.request_id.0 & INTERNAL_REQUEST_FLAG, 0);

        // Call `terminate()` directly without cancelling the FIDL scope first.
        let (term_done_tx, term_done_rx) = mpsc::channel();
        let sm_for_term = session_manager.clone();
        let term_thread = std::thread::spawn(move || {
            sm_for_term.terminate();
            let _ = term_done_tx.send(());
        });

        assert!(term_done_rx.recv_timeout(Duration::from_millis(100)).is_err());

        session_manager.complete_request(req.request_id, Err(zx::Status::IO));

        fasync::unblock(move || {
            term_done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            term_thread.join().unwrap();
        })
        .await;
        assert_eq!(reader_thread.join().unwrap(), Err(zx::Status::IO));

        drop(mapper_proxy);
        server_task.await;
    }

    #[fuchsia::test]
    async fn test_terminate_cancels_new_mapper_reads_while_fifo_barrier_and_fua_drain() {
        const PAGE_SIZE: usize = 4096;
        let (tx, rx) = mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));

        let scope = fasync::Scope::new();
        let (block_proxy, block_stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let sm_clone = session_manager.clone();
        scope.spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            let _ = server.handle_requests(block_stream).await;
        });

        let (mapper_proxy, mapper_server) = create_proxy::<fblock::MapperMarker>();
        block_proxy.connect_mapper(mapper_server).await.unwrap().unwrap();
        let (_mapper_session_proxy, paged_vmo) = open_mapped_vmo(&mapper_proxy).await;

        let (session_proxy, session_server_end) = create_proxy::<fblock::SessionMarker>();
        block_proxy.open_session(session_server_end).unwrap();
        let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> =
            zx::Fifo::from(session_proxy.get_fifo().await.unwrap().unwrap());
        let vmo = zx::Vmo::create(8192).unwrap();
        let vmo_id = session_proxy
            .attach_vmo(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        let write_1 = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Write.into_primitive(),
                ..Default::default()
            },
            reqid: 1,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 0,
            dev_offset: 10,
            ..Default::default()
        };
        let barrier_write_2 = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Write.into_primitive(),
                flags: fblock::BlockIoFlag::PRE_BARRIER.bits(),
                ..Default::default()
            },
            reqid: 2,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 1,
            dev_offset: 11,
            ..Default::default()
        };
        let fua_write_3 = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Write.into_primitive(),
                flags: fblock::BlockIoFlag::FORCE_ACCESS.bits(),
                ..Default::default()
            },
            reqid: 3,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 2,
            dev_offset: 12,
            ..Default::default()
        };
        fifo.write(&[write_1, barrier_write_2, fua_write_3]).unwrap();

        let sub_write_1 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(sub_write_1.operation, Operation::Write { device_block_offset: 10, .. }));
        let sub_pre_flush_2 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(sub_pre_flush_2.operation, Operation::Flush);

        // Cancel the FIDL scope while the FIFO batch is parked in `pre_flush`.
        scope.cancel().await;

        // A Mapper page-in read after scope cancellation must fail immediately without calling
        // `on_requests`.
        let mapper_read = std::thread::spawn(move || {
            let mut buf = vec![0u8; PAGE_SIZE];
            paged_vmo.read(&mut buf, 0)
        })
        .join()
        .unwrap();
        assert!(mapper_read.is_err());
        assert!(rx.try_recv().is_err());

        let (term_done_tx, term_done_rx) = mpsc::channel();
        let sm_for_term = session_manager.clone();
        let term_thread = std::thread::spawn(move || {
            sm_for_term.terminate();
            let _ = term_done_tx.send(());
        });

        // Complete the FIFO batch; `PRE_BARRIER` and `FORCE_ACCESS` must still finish cleanly.
        session_manager.complete_request(sub_write_1.request_id, Ok(()));
        session_manager.complete_request(sub_pre_flush_2.request_id, Ok(()));

        let sub_barrier_write_2 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(
            sub_barrier_write_2.operation,
            Operation::Write { device_block_offset: 11, .. }
        ));
        let sub_fua_write_3 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(
            sub_fua_write_3.operation,
            Operation::Write { device_block_offset: 12, .. }
        ));

        session_manager.complete_request(sub_barrier_write_2.request_id, Ok(()));
        session_manager.complete_request(sub_fua_write_3.request_id, Ok(()));

        let sub_post_flush_3 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(sub_post_flush_3.operation, Operation::Flush);
        session_manager.complete_request(sub_post_flush_3.request_id, Ok(()));

        term_done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        term_thread.join().unwrap();

        let mut responses = Vec::new();
        while responses.len() < 3 {
            let signals = fifo
                .wait_one(
                    zx::Signals::FIFO_READABLE | zx::Signals::FIFO_PEER_CLOSED,
                    zx::MonotonicInstant::INFINITE,
                )
                .unwrap();
            assert!(signals.contains(zx::Signals::FIFO_READABLE));
            let mut resp = [BlockFifoResponse::default(); 3];
            let count = fifo.read(&mut resp).unwrap();
            responses.extend_from_slice(&resp[..count.get()]);
        }
        for resp in &responses {
            assert_eq!(resp.status, zx::sys::ZX_OK, "unexpected failure on {resp:?}");
        }
    }

    #[fuchsia::test]
    async fn test_guarded_mapper_service_waits_for_active_callback_and_cancels_chained_reads() {
        type PendingRead = (OwnedBuffer, Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>);

        struct ManualBlockService {
            allocator: Arc<BufferAllocator>,
            read_tx: mpsc::Sender<PendingRead>,
        }

        impl BlockService for ManualBlockService {
            fn allocate_buffer(&self, max_len: usize) -> Result<OwnedBuffer, Error> {
                Ok(self.allocator.allocate_buffer_sync_owned(max_len))
            }

            fn read_blocks(
                &self,
                _device_offset: u64,
                dest_buffer: OwnedBuffer,
                on_complete: Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>,
            ) -> Result<(), Error> {
                self.read_tx.send((dest_buffer, on_complete)).unwrap();
                Ok(())
            }
        }

        let (req_tx, _req_rx) = mpsc::channel();
        let interface = Arc::new(MockInterface::new(req_tx));
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));

        let source = BufferSource::new(16384);
        let allocator = Arc::new(BufferAllocator::new(BlockSize::SIZE_4KIB, source));
        let (read_tx, read_rx) = mpsc::channel();
        let inner_service: Arc<dyn BlockService> =
            Arc::new(ManualBlockService { allocator: allocator.clone(), read_tx });

        let (abort_handle, _registration) = AbortHandle::new_pair();
        let mapper_session = Arc::new(MapperSession {
            orchestrator: session_manager.clone(),
            terminated: AtomicBool::new(false),
            abort_handle,
        });
        session_manager.inner.lock().open_sessions.insert(
            Arc::as_ptr(&mapper_session) as usize,
            OpenSession::Mapper(Arc::downgrade(&mapper_session)),
        );
        let guarded_service = Arc::new(GuardedMapperService {
            inner: inner_service,
            session: mapper_session.clone(),
        });

        let (cb_entered_tx, cb_entered_rx) = mpsc::channel();
        let (allow_cb_return_tx, allow_cb_return_rx) = mpsc::channel();
        let (chained_alloc_tx, chained_alloc_rx) = mpsc::channel();
        let (chained_read_tx, chained_read_rx) = mpsc::channel();

        let buf = guarded_service.allocate_buffer(4096).unwrap();
        let service_for_cb = guarded_service.clone();
        let allocator_for_cb = allocator.clone();
        guarded_service
            .read_blocks(
                0,
                buf,
                Box::new(move |res| {
                    assert!(res.is_ok());
                    cb_entered_tx.send(()).unwrap();
                    allow_cb_return_rx.recv().unwrap();

                    // After termination, both `allocate_buffer` and `read_blocks` must fail with
                    // `CANCELED` without calling the inner `BlockService`.
                    let alloc_err = service_for_cb.allocate_buffer(4096).unwrap_err();
                    chained_alloc_tx
                        .send(alloc_err.root_cause().downcast_ref::<zx::Status>().copied())
                        .unwrap();

                    let extra_buf = allocator_for_cb.allocate_buffer_sync_owned(4096);
                    let read_err =
                        service_for_cb.read_blocks(0, extra_buf, Box::new(|_| {})).unwrap_err();
                    chained_read_tx
                        .send(read_err.root_cause().downcast_ref::<zx::Status>().copied())
                        .unwrap();
                }),
            )
            .unwrap();

        let (pending_buf, pending_cb) = read_rx.recv().unwrap();
        // Drop the local session & service refs so only the in-flight callback holds `MapperSession`
        // (aside from `service_for_cb` inside the callback).
        drop(guarded_service);
        drop(mapper_session);

        let (term_done_tx, term_done_rx) = mpsc::channel();
        let sm_for_term = session_manager.clone();
        let term_thread = std::thread::spawn(move || {
            sm_for_term.terminate();
            let _ = term_done_tx.send(());
        });

        // `terminate()` must block while the read is still in flight.
        assert!(term_done_rx.recv_timeout(Duration::from_millis(50)).is_err());

        // Start executing the completion callback on another thread and pause inside it.
        let complete_thread = std::thread::spawn(move || {
            pending_cb(Ok(pending_buf));
        });
        cb_entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // `terminate()` must still block while `on_complete` is running.
        assert!(term_done_rx.recv_timeout(Duration::from_millis(50)).is_err());

        // Let the callback run its chained calls and return.
        allow_cb_return_tx.send(()).unwrap();
        complete_thread.join().unwrap();
        term_done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        term_thread.join().unwrap();

        assert_eq!(chained_alloc_rx.recv().unwrap(), Some(zx::Status::CANCELED));
        assert_eq!(chained_read_rx.recv().unwrap(), Some(zx::Status::CANCELED));
        assert!(read_rx.try_recv().is_err());
    }

    #[fuchsia::test]
    async fn test_drop_unpolled_mapper_session_future_cleans_up() {
        let (tx, _rx) = mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));

        let (_session_proxy, session_server) = create_proxy::<fblock::MapperSessionMarker>();
        let mapping_vmo = zx::Vmo::create(65536).unwrap();
        let fut = <SessionManager<MockInterface> as crate::SessionManager>::open_mapper_session(
            session_manager.clone(),
            session_server,
            mapping_vmo,
            BLOCK_SIZE,
            None,
            None,
        )
        .unwrap();
        drop(fut);

        // Dropping the unpolled future must clean up its `open_sessions` entry so `terminate()`
        // returns immediately.
        fasync::unblock(move || session_manager.terminate()).await;
    }

    #[fuchsia::test]
    async fn test_terminate_logs_periodic_warning_while_session_stalled() {
        struct LoggingInterface {
            inner: MockInterface,
            warn_tx: mpsc::Sender<String>,
        }

        impl Interface for LoggingInterface {
            type Orchestrator = SessionManager<Self>;

            fn get_info(&self) -> Cow<'_, super::super::DeviceInfo> {
                self.inner.get_info()
            }

            fn spawn_session(&self, session: Arc<Session<Self>>) {
                std::thread::spawn(move || session.run());
            }

            fn on_requests(&self, requests: &[Request]) {
                self.inner.on_requests(requests);
            }

            fn log_warn(&self, message: &str) {
                let _ = self.warn_tx.send(message.to_string());
            }
        }

        let (req_tx, req_rx) = mpsc::channel();
        let (warn_tx, warn_rx) = mpsc::channel();
        let interface = Arc::new(LoggingInterface { inner: MockInterface::new(req_tx), warn_tx });
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));

        let scope = fasync::Scope::new();
        let (mapper_proxy, mapper_stream) = create_proxy_and_stream::<fblock::MapperMarker>();
        let sm_clone = session_manager.clone();
        scope.spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            let _ = server.handle_mapper_requests(mapper_stream).await;
        });

        let (_mapper_session_proxy, paged_vmo) = open_mapped_vmo(&mapper_proxy).await;
        let reader_thread = std::thread::spawn(move || {
            let mut buf = vec![0u8; 4096];
            paged_vmo.read(&mut buf, 0)
        });

        let req = req_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        scope.cancel().await;

        let sm_for_term = session_manager.clone();
        let term_thread = std::thread::spawn(move || {
            sm_for_term.terminate_with_warn_interval(Duration::from_millis(10));
        });

        let warn_msg = warn_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            warn_msg.contains("Still waiting for block sessions to terminate during shutdown"),
            "unexpected warn message: {warn_msg}"
        );

        session_manager.complete_request(req.request_id, Err(zx::Status::IO));
        term_thread.join().unwrap();
        assert_eq!(reader_thread.join().unwrap(), Err(zx::Status::IO));
    }

    #[fuchsia::test]
    async fn test_terminate_rejects_subsequent_sessions_and_key_registration() {
        let (tx, _rx) = mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));

        assert!(session_manager.key_registry.register_key_slot(0).is_ok());

        let sm_for_term = session_manager.clone();
        fasync::unblock(move || sm_for_term.terminate()).await;

        // Second `terminate()` call must be an idempotent no-op.
        let sm_for_term2 = session_manager.clone();
        fasync::unblock(move || sm_for_term2.terminate()).await;

        // Key registration after shutdown must return `ZX_ERR_CANCELED`.
        assert_eq!(session_manager.key_registry.register_key_slot(1), Err(zx::Status::CANCELED));

        // New Mapper sessions after shutdown must be rejected with `ZX_ERR_CANCELED`.
        let (_session_proxy, session_server) = create_proxy::<fblock::MapperSessionMarker>();
        let mapping_vmo = zx::Vmo::create(65536).unwrap();
        let mapper_res =
            <SessionManager<MockInterface> as crate::SessionManager>::open_mapper_session(
                session_manager.clone(),
                session_server,
                mapping_vmo,
                BLOCK_SIZE,
                None,
                None,
            );
        assert_eq!(mapper_res.err(), Some(zx::Status::CANCELED));

        // New FIFO sessions after shutdown must fail with `ZX_ERR_CANCELED`.
        let (_fifo_proxy, fifo_stream) = create_proxy_and_stream::<fblock::SessionMarker>();
        let fifo_res = <SessionManager<MockInterface> as crate::SessionManager>::open_session(
            session_manager.clone(),
            fifo_stream,
            OffsetMap::empty(),
            BLOCK_SIZE,
            false,
        )
        .await;
        assert_eq!(
            fifo_res.unwrap_err().root_cause().downcast_ref::<zx::Status>().copied(),
            Some(zx::Status::CANCELED)
        );
    }

    #[fuchsia::test]
    #[should_panic(expected = "complete_request called after BlockServer shutdown completed")]
    async fn test_complete_request_after_terminate_panics() {
        let (tx, _rx) = mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));

        let sm_for_term = session_manager.clone();
        fasync::unblock(move || sm_for_term.terminate()).await;

        session_manager.complete_request(RequestId(0), Ok(()));
    }

    #[fuchsia::test]
    async fn test_dropping_open_session_preserves_fifo_until_terminate() {
        let (tx, rx) = mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));

        let scope = fasync::Scope::new();
        let (proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let sm_clone = session_manager.clone();
        scope.spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            let _ = server.handle_requests(stream).await;
        });

        let (session_proxy, session_server_end) =
            fidl::endpoints::create_proxy::<fblock::SessionMarker>();
        proxy.open_session(session_server_end).unwrap();
        let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> =
            zx::Fifo::from(session_proxy.get_fifo().await.unwrap().unwrap());
        let vmo = zx::Vmo::create(8192).unwrap();
        let vmo_id = session_proxy
            .attach_vmo(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        // Leave more than the 16-entry kernel FIFO capacity in flight so completing all of them
        // before reading spills at least one response into `SessionQueue::responses`, requiring a
        // live `fifo_loop` to deliver it once the client drains `fifo`.
        const NUM_REQUESTS: u32 = 17;
        let mut in_flight = Vec::with_capacity(NUM_REQUESTS as usize);
        for reqid in 0..NUM_REQUESTS {
            let req = BlockFifoRequest {
                command: BlockFifoCommand {
                    opcode: fblock::BlockOpcode::Read.into_primitive(),
                    ..Default::default()
                },
                reqid,
                vmoid: vmo_id.id,
                length: 1,
                vmo_offset: 0,
                dev_offset: 0,
                ..Default::default()
            };
            fifo.write(&[req]).unwrap();
            in_flight.push(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        }

        // Cancelling the server scope drops `open_session`, which must NOT prematurely kill the
        // FIFO thread before in-flight responses drain or `terminate()` is called.
        scope.cancel().await;

        for req in in_flight {
            session_manager.complete_request(req.request_id, Ok(()));
        }

        let mut received = Vec::with_capacity(NUM_REQUESTS as usize);
        while received.len() < NUM_REQUESTS as usize {
            let signals = fifo
                .wait_one(
                    zx::Signals::FIFO_READABLE | zx::Signals::FIFO_PEER_CLOSED,
                    zx::MonotonicInstant::INFINITE,
                )
                .to_result()
                .unwrap();
            assert!(
                signals.contains(zx::Signals::FIFO_READABLE),
                "FIFO closed after {}/{NUM_REQUESTS} responses",
                received.len()
            );
            let resp = fifo.read_one().unwrap();
            assert_eq!(zx::Status::ok(resp.status), Ok(()));
            received.push(resp.reqid);
        }
        received.sort();
        assert_eq!(received, (0..NUM_REQUESTS).collect::<Vec<_>>());

        // `terminate()` must still signal `SHUTDOWN_SIGNAL` and stop the FIFO thread even though
        // the client holds `fifo` open and `open_session` was already dropped.
        let sm_for_term = session_manager.clone();
        fasync::unblock(move || sm_for_term.terminate()).await;

        // `remove_session` notifies `terminate()` from `Session::drop` before the `fifo` field is
        // dropped, so wait for the server FIFO handle to finish closing.
        let signals = fasync::unblock(move || {
            fifo.wait_one(zx::Signals::FIFO_PEER_CLOSED, zx::MonotonicInstant::INFINITE).to_result()
        })
        .await
        .unwrap();
        assert!(signals.contains(zx::Signals::FIFO_PEER_CLOSED));
    }

    #[test]
    fn test_session_close_after_executor_exit_does_not_panic() {
        struct NotifyExitInterface {
            inner: MockInterface,
            fifo_exit_tx: mpsc::Sender<()>,
        }

        impl Interface for NotifyExitInterface {
            type Orchestrator = SessionManager<Self>;

            fn get_info(&self) -> Cow<'_, super::super::DeviceInfo> {
                self.inner.get_info()
            }

            fn spawn_session(&self, session: Arc<Session<Self>>) {
                let fifo_exit_tx = self.fifo_exit_tx.clone();
                std::thread::spawn(move || {
                    session.run();
                    drop(session);
                    let _ = fifo_exit_tx.send(());
                });
            }

            fn on_requests(&self, requests: &[Request]) {
                self.inner.on_requests(requests);
            }
        }

        let (tx, rx) = mpsc::channel();
        let (fifo_exit_tx, fifo_exit_rx) = mpsc::channel();
        let interface =
            Arc::new(NotifyExitInterface { inner: MockInterface::new(tx), fifo_exit_tx });
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));

        let (in_flight, fifo) = {
            let mut executor = fasync::LocalExecutor::default();
            executor.run_singlethreaded(async {
                let (proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
                let sm_clone = session_manager.clone();
                let _server_task = fasync::Task::local(async move {
                    let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
                    let _ = server.handle_requests(stream).await;
                });

                let (session_proxy, session_server_end) = create_proxy::<fblock::SessionMarker>();
                proxy.open_session(session_server_end).unwrap();
                let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> =
                    zx::Fifo::from(session_proxy.get_fifo().await.unwrap().unwrap());
                let vmo = zx::Vmo::create(8192).unwrap();
                let vmo_id = session_proxy
                    .attach_vmo(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
                    .await
                    .unwrap()
                    .unwrap();

                let req = BlockFifoRequest {
                    command: BlockFifoCommand {
                        opcode: fblock::BlockOpcode::Read.into_primitive(),
                        ..Default::default()
                    },
                    reqid: 1,
                    vmoid: vmo_id.id,
                    length: 1,
                    ..Default::default()
                };
                fifo.write(&[req]).unwrap();
                let in_flight = rx.recv_timeout(Duration::from_secs(5)).unwrap();

                // Issue `Session.Close` and drive the executor until `open_session` handles it,
                // signals the FIFO thread to exit, drops its `Arc<Session>`, and parks awaiting
                // `dropped_rx`.
                let mut close_fut = std::pin::pin!(session_proxy.close().fuse());
                let mut fifo_exit_fut = std::pin::pin!(
                    fasync::unblock(move || fifo_exit_rx.recv_timeout(Duration::from_secs(5)))
                        .fuse()
                );
                futures::select! {
                    res = close_fut => {
                        panic!("Session.Close completed while request in flight: {res:?}")
                    }
                    res = fifo_exit_fut => res.unwrap(),
                }

                // Returning drops `_server_task` and then `executor` while `in_flight` still holds
                // the final `Arc<Session>`.
                (in_flight, fifo)
            })
        };

        // Completing the request off-executor after `LocalExecutor` teardown runs `Session::drop`
        // without dropping `SessionCloseResponder` after the executor has gone away.
        assert_eq!(session_manager.inner.lock().open_sessions.len(), 1);
        session_manager.complete_request(in_flight.request_id, Ok(()));
        assert!(session_manager.inner.lock().open_sessions.is_empty());

        let signals = fifo
            .wait_one(zx::Signals::FIFO_PEER_CLOSED, zx::MonotonicInstant::INFINITE)
            .to_result()
            .unwrap();
        assert!(signals.contains(zx::Signals::FIFO_PEER_CLOSED));
        session_manager.terminate();
    }

    #[fuchsia::test]
    async fn test_terminate_async() {
        let (tx, rx) = mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));

        assert!(session_manager.key_registry.register_key_slot(0).is_ok());

        let scope = fasync::Scope::new();
        let (proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let sm_clone = session_manager.clone();
        scope.spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            let _ = server.handle_requests(stream).await;
        });

        let (session_proxy, session_server_end) = create_proxy::<fblock::SessionMarker>();
        proxy.open_session(session_server_end).unwrap();
        let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> =
            zx::Fifo::from(session_proxy.get_fifo().await.unwrap().unwrap());
        let vmo = zx::Vmo::create(8192).unwrap();
        let vmo_id = session_proxy
            .attach_vmo(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        let req = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Read.into_primitive(),
                ..Default::default()
            },
            reqid: 1,
            vmoid: vmo_id.id,
            length: 1,
            ..Default::default()
        };
        fifo.write(&[req]).unwrap();
        let in_flight = rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // `terminate_async` returns immediately without waiting for the in-flight request, keeping
        // the manager in `ShuttingDown`.
        session_manager.terminate_async();
        assert_eq!(session_manager.inner.lock().state, ShutdownState::ShuttingDown);
        assert!(!session_manager.is_shutdown.load(Ordering::Acquire));

        // Key registration and new Mapper/FIFO sessions must be rejected immediately.
        assert_eq!(session_manager.key_registry.register_key_slot(1), Err(zx::Status::CANCELED));

        let (_mapper_proxy, mapper_server) = create_proxy::<fblock::MapperSessionMarker>();
        let mapping_vmo = zx::Vmo::create(65536).unwrap();
        let mapper_res =
            <SessionManager<MockInterface> as crate::SessionManager>::open_mapper_session(
                session_manager.clone(),
                mapper_server,
                mapping_vmo,
                BLOCK_SIZE,
                None,
                None,
            );
        assert_eq!(mapper_res.err(), Some(zx::Status::CANCELED));

        let (_fifo_proxy, fifo_stream) = create_proxy_and_stream::<fblock::SessionMarker>();
        let fifo_res = <SessionManager<MockInterface> as crate::SessionManager>::open_session(
            session_manager.clone(),
            fifo_stream,
            OffsetMap::empty(),
            BLOCK_SIZE,
            false,
        )
        .await;
        assert_eq!(
            fifo_res.unwrap_err().root_cause().downcast_ref::<zx::Status>().copied(),
            Some(zx::Status::CANCELED)
        );

        // Completing the in-flight request after `terminate_async` must not trip the `is_shutdown`
        // panic.
        session_manager.complete_request(in_flight.request_id, Ok(()));
        let signals = fifo
            .wait_one(
                zx::Signals::FIFO_READABLE | zx::Signals::FIFO_PEER_CLOSED,
                zx::MonotonicInstant::INFINITE,
            )
            .to_result()
            .unwrap();
        assert!(signals.contains(zx::Signals::FIFO_READABLE));
        let resp = fifo.read_one().unwrap();
        assert_eq!(resp.reqid, 1);
        assert_eq!(zx::Status::ok(resp.status), Ok(()));

        // A follow-up `terminate()` transitions cleanly to `Shutdown`.
        let sm_for_term = session_manager.clone();
        fasync::unblock(move || sm_for_term.terminate()).await;
        assert_eq!(session_manager.inner.lock().state, ShutdownState::Shutdown);
        assert!(session_manager.is_shutdown.load(Ordering::Acquire));

        // `terminate_async` is idempotent once `Shutdown` has been reached.
        session_manager.terminate_async();
        assert_eq!(session_manager.inner.lock().state, ShutdownState::Shutdown);

        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_terminate_async_stops_reading_pending_fifo_requests() {
        let (tx, rx) = mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));

        let scope = fasync::Scope::new();
        let (proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let sm_clone = session_manager.clone();
        scope.spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            let _ = server.handle_requests(stream).await;
        });

        let (session_proxy, session_server_end) = create_proxy::<fblock::SessionMarker>();
        proxy.open_session(session_server_end).unwrap();
        let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> =
            zx::Fifo::from(session_proxy.get_fifo().await.unwrap().unwrap());
        let vmo = zx::Vmo::create(8192).unwrap();
        let vmo_id = session_proxy
            .attach_vmo(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        // Park `fifo_loop` inside `pre_flush` so we can deterministically leave another request
        // buffered in `fifo` before `terminate_async()` runs.
        let barrier_write = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Write.into_primitive(),
                flags: fblock::BlockIoFlag::PRE_BARRIER.bits(),
                ..Default::default()
            },
            reqid: 1,
            vmoid: vmo_id.id,
            length: 1,
            dev_offset: 10,
            ..Default::default()
        };
        fifo.write(&[barrier_write]).unwrap();
        let pre_flush = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(pre_flush.operation, Operation::Flush);

        // Queue a new request while `fifo_loop` is blocked so `read_uninit` would succeed without
        // returning `SHOULD_WAIT` if `fifo_loop` failed to check `terminated`.
        let pending_read = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Read.into_primitive(),
                ..Default::default()
            },
            reqid: 2,
            vmoid: vmo_id.id,
            length: 1,
            dev_offset: 20,
            ..Default::default()
        };
        fifo.write(&[pending_read]).unwrap();

        session_manager.terminate_async();

        // Finish the already-dequeued barrier request; `fifo_loop` must then exit without reading
        // `pending_read`.
        session_manager.complete_request(pre_flush.request_id, Ok(()));
        let write_req = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(write_req.operation, Operation::Write { device_block_offset: 10, .. }));
        session_manager.complete_request(write_req.request_id, Ok(()));

        let sm_for_term = session_manager.clone();
        fasync::unblock(move || sm_for_term.terminate()).await;
        assert!(rx.try_recv().is_err(), "pending FIFO request should not have been dispatched");

        let signals = fasync::unblock(move || {
            fifo.wait_one(zx::Signals::FIFO_PEER_CLOSED, zx::MonotonicInstant::INFINITE).to_result()
        })
        .await
        .unwrap();
        assert!(signals.contains(zx::Signals::FIFO_PEER_CLOSED));

        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_handle_requests_read_only_rejects_write_and_trim() {
        let (tx, rx) = std::sync::mpsc::channel();
        let interface = Arc::new(MockInterface::new(tx));
        let session_manager = Arc::new(SessionManager::new(interface, BLOCK_SIZE));
        let server = Arc::new(crate::BlockServer::new(BLOCK_SIZE, session_manager.clone()));

        let (proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let scope = fasync::Scope::new();
        let server_clone = server.clone();
        scope.spawn(async move {
            let _ = server_clone.handle_requests_read_only(stream).await;
        });

        let info = proxy.get_info().await.unwrap().unwrap();
        assert!(info.flags.contains(fblock::DeviceFlag::READONLY));

        let (session_proxy, session_server) = create_proxy::<fblock::SessionMarker>();
        proxy.open_session(session_server).unwrap();
        let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> =
            zx::Fifo::from(session_proxy.get_fifo().await.unwrap().unwrap());
        let vmo = zx::Vmo::create(BLOCK_SIZE as u64).unwrap();
        let vmo_id = session_proxy
            .attach_vmo(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        let requests = [
            BlockFifoRequest {
                command: BlockFifoCommand {
                    opcode: fblock::BlockOpcode::Write.into_primitive(),
                    ..Default::default()
                },
                reqid: 1,
                vmoid: vmo_id.id,
                length: 1,
                dev_offset: 0,
                ..Default::default()
            },
            BlockFifoRequest {
                command: BlockFifoCommand {
                    opcode: fblock::BlockOpcode::Trim.into_primitive(),
                    ..Default::default()
                },
                reqid: 2,
                vmoid: vmo_id.id,
                length: 1,
                dev_offset: 0,
                ..Default::default()
            },
        ];
        fifo.write(&requests).unwrap();

        let mut responses = [BlockFifoResponse::default(); 2];
        let mut received = 0;
        while received < 2 {
            fifo.wait_one(zx::Signals::FIFO_READABLE, zx::MonotonicInstant::INFINITE)
                .to_result()
                .unwrap();
            received += fifo.read(&mut responses[received..]).unwrap().get();
        }
        assert_eq!(zx::Status::ok(responses[0].status), Err(zx::Status::ACCESS_DENIED));
        assert_eq!(zx::Status::ok(responses[1].status), Err(zx::Status::ACCESS_DENIED));
        assert!(rx.try_recv().is_err(), "write/trim should not reach callback interface");

        // Reads must still be dispatched to the interface.
        let read_req = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Read.into_primitive(),
                ..Default::default()
            },
            reqid: 3,
            vmoid: vmo_id.id,
            length: 1,
            dev_offset: 0,
            ..Default::default()
        };
        fifo.write(&[read_req]).unwrap();
        let dispatched = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(dispatched.operation, Operation::Read { device_block_offset: 0, .. }));
        session_manager.complete_request(dispatched.request_id, Ok(()));
        fifo.wait_one(zx::Signals::FIFO_READABLE, zx::MonotonicInstant::INFINITE)
            .to_result()
            .unwrap();
        let mut read_resp = BlockFifoResponse::default();
        assert_eq!(fifo.read(std::slice::from_mut(&mut read_resp)).unwrap().get(), 1);
        assert_eq!(read_resp.reqid, 3);
        assert_eq!(zx::Status::ok(read_resp.status), Ok(()));

        drop(proxy);
        drop(session_proxy);
        let sm_for_term = session_manager.clone();
        fasync::unblock(move || sm_for_term.terminate()).await;
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_fifo_loop_applies_response_queue_backpressure() {
        const KERNEL_FIFO_CAPACITY: usize = 16;
        const BACKPRESSURE_LIMIT: usize = KERNEL_FIFO_CAPACITY + MAX_REQUESTS;

        struct SyncCompleteInterface {
            session_manager: OnceLock<Weak<SessionManager<Self>>>,
            session: OnceLock<Weak<Session<Self>>>,
            dispatched: AtomicUsize,
            session_done: Mutex<Option<mpsc::Sender<()>>>,
        }

        impl Interface for SyncCompleteInterface {
            type Orchestrator = SessionManager<Self>;

            fn get_info(&self) -> Cow<'_, DeviceInfo> {
                Cow::Owned(DeviceInfo::Block(BlockInfo { block_count: 1024, ..Default::default() }))
            }

            fn spawn_session(&self, session: Arc<Session<Self>>) {
                let _ = self.session.set(Arc::downgrade(&session));
                let done = self.session_done.lock().take();
                std::thread::spawn(move || {
                    session.run();
                    if let Some(done) = done {
                        let _ = done.send(());
                    }
                });
            }

            fn on_requests(&self, requests: &[Request]) {
                let sm = self.session_manager.get().unwrap().upgrade().unwrap();
                for req in requests {
                    sm.complete_request(req.request_id, Ok(()));
                }

                // Publish completion count after `complete_request` so observers immediately see
                // the updated `SessionQueue::responses` length.
                self.dispatched.fetch_add(requests.len(), Ordering::Release);
            }
        }

        let (done_tx, done_rx) = mpsc::channel();
        let interface = Arc::new(SyncCompleteInterface {
            session_manager: OnceLock::new(),
            session: OnceLock::new(),
            dispatched: AtomicUsize::new(0),
            session_done: Mutex::new(Some(done_tx)),
        });
        let session_manager = Arc::new(SessionManager::new(interface.clone(), BLOCK_SIZE));
        interface.session_manager.set(Arc::downgrade(&session_manager)).ok().unwrap();

        let scope = fasync::Scope::new();
        let (proxy, stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let sm_clone = session_manager.clone();
        scope.spawn(async move {
            let server = crate::BlockServer::new(BLOCK_SIZE, sm_clone);
            let _ = server.handle_requests(stream).await;
        });

        let (session_proxy, session_server_end) = create_proxy::<fblock::SessionMarker>();
        proxy.open_session(session_server_end).unwrap();
        let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> =
            zx::Fifo::from(session_proxy.get_fifo().await.unwrap().unwrap());
        let vmo = zx::Vmo::create(8192).unwrap();
        let vmo_id = session_proxy
            .attach_vmo(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            .await
            .unwrap()
            .unwrap();

        let make_read = |reqid: u32| BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Read.into_primitive(),
                ..Default::default()
            },
            reqid,
            vmoid: vmo_id.id,
            length: 1,
            ..Default::default()
        };

        let write_blocking = |fifo: &zx::Fifo<BlockFifoResponse, BlockFifoRequest>, reqid: u32| {
            let req = make_read(reqid);
            loop {
                match fifo.write_one(&req) {
                    Ok(()) => return,
                    Err(zx::Status::SHOULD_WAIT) => {
                        fifo.wait_one(
                            zx::Signals::FIFO_WRITABLE | zx::Signals::FIFO_PEER_CLOSED,
                            zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5)),
                        )
                        .to_result()
                        .unwrap();
                    }
                    Err(status) => panic!("unexpected write error: {status}"),
                }
            }
        };

        // Fill the 16-entry kernel response FIFO and all `MAX_REQUESTS` queued response slots
        // without reading any responses.
        for reqid in 0..BACKPRESSURE_LIMIT as u32 {
            write_blocking(&fifo, reqid);
        }
        while interface.dispatched.load(Ordering::Acquire) < BACKPRESSURE_LIMIT {
            fasync::Timer::new(Duration::from_millis(1)).await;
        }
        let session = interface.session.get().unwrap().upgrade().unwrap();
        assert_eq!(interface.dispatched.load(Ordering::Acquire), BACKPRESSURE_LIMIT);
        assert_eq!(session.queue.lock().responses.len(), MAX_REQUESTS);

        // Filling the 16-entry request FIFO must now stall because `fifo_loop` stopped reading.
        let total = BACKPRESSURE_LIMIT + KERNEL_FIFO_CAPACITY;
        for reqid in BACKPRESSURE_LIMIT..total {
            fifo.write_one(&make_read(reqid as u32)).unwrap();
        }
        assert_eq!(fifo.write_one(&make_read(total as u32)), Err(zx::Status::SHOULD_WAIT));
        fasync::Timer::new(Duration::from_millis(50)).await;
        assert_eq!(interface.dispatched.load(Ordering::Acquire), BACKPRESSURE_LIMIT);
        assert_eq!(session.queue.lock().responses.len(), MAX_REQUESTS);
        assert_eq!(fifo.write_one(&make_read(total as u32)), Err(zx::Status::SHOULD_WAIT));

        // Draining responses releases backpressure and processes the remaining 16 queued requests.
        let mut received = Vec::with_capacity(total);
        while received.len() < total {
            let signals = fifo
                .wait_one(
                    zx::Signals::FIFO_READABLE | zx::Signals::FIFO_PEER_CLOSED,
                    zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5)),
                )
                .to_result()
                .unwrap();
            assert!(signals.contains(zx::Signals::FIFO_READABLE));
            let resp = fifo.read_one().unwrap();
            assert_eq!(zx::Status::ok(resp.status), Ok(()));
            received.push(resp.reqid);
        }
        received.sort();
        assert_eq!(received, (0..total as u32).collect::<Vec<_>>());
        while interface.dispatched.load(Ordering::Acquire) < total {
            fasync::Timer::new(Duration::from_millis(1)).await;
        }
        assert_eq!(interface.dispatched.load(Ordering::Acquire), total);
        assert_eq!(session.queue.lock().responses.len(), 0);

        // Refill until backpressured again, then close the session without draining responses:
        // `fifo_loop` must exit promptly via `SHUTDOWN_SIGNAL`.
        for i in 0..BACKPRESSURE_LIMIT {
            write_blocking(&fifo, (total + i) as u32);
        }
        while interface.dispatched.load(Ordering::Acquire) < total + BACKPRESSURE_LIMIT {
            fasync::Timer::new(Duration::from_millis(1)).await;
        }
        drop(session);
        drop(session_proxy);
        fasync::unblock(move || done_rx.recv_timeout(Duration::from_secs(5))).await.unwrap();

        drop(fifo);
        scope.cancel().await;
    }
}
