// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![cfg(any(feature = "c_interface", test))]

use super::{Operation, RequestId, TraceFlowId};
use crate::{IntoOrchestrator, callback_interface};
use fidl::endpoints::RequestStream;
use fidl_fuchsia_storage_block as fblock;
use fidl_fuchsia_storage_block::MAX_TRANSFER_UNBOUNDED;
use fuchsia_async as fasync;
use fuchsia_sync::{Condvar, Mutex};
use futures::stream::{AbortHandle, Abortable};
use std::borrow::{Borrow, Cow};
use std::ffi::{CStr, c_char, c_void};
use std::num::NonZero;
use std::sync::Arc;

/// cbindgen:no-export
pub type Session = callback_interface::Session<InterfaceAdapter>;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogSeverity {
    Info = 0,
    Warn = 1,
}

#[repr(C)]
pub struct Callbacks {
    /// An opaque context object retained by this library.  The library will pass this back into all
    /// callbacks.  The memory pointed to by `context` must last until [`block_server_delete`] is
    /// called.
    pub context: *mut c_void,
    /// Starts a thread.  The implementation must call [`block_server_thread`] on this newly created
    /// thread, providing `arg`.  Once this completes, the implementation must NOT use the block
    /// server for which the thread was started, as it could be destroyed at any time.
    /// The implementation must call [`block_server_thread_release`] after [`block_server_thread`]
    /// completes (but before [`block_server_delete`] is called).
    pub start_thread: unsafe extern "C" fn(context: *mut c_void, arg: *const c_void),
    /// Notifies the implementation of a new session.  The implementation must call
    /// [`block_server_session_run`] on a separate thread, and must call
    /// [`block_server_session_release`] after [`block_server_session_run`] (but before
    /// [`block_server_delete`] is called).
    pub on_new_session: unsafe extern "C" fn(context: *mut c_void, session: *const Session),
    /// Submits a batch of requests to be handled by the implementation.  The implementation must
    /// not retain references to `requests` after it returns.  The implementation must ensure that
    /// [`block_server_send_reply`] is called exactly once with the request ID of each entry in
    /// `requests`, regardless of its status; this call can be asynchronous but must occur before
    /// [`block_server_delete`] is called.  Note that a reply must be sent for every request before
    /// shutdown.
    pub on_requests:
        unsafe extern "C" fn(context: *mut c_void, requests: *mut Request, request_count: usize),
    /// Logs `message` at `severity` to the implementation's logger.  The implementation must not
    /// retain references to `message`.
    pub log: unsafe extern "C" fn(
        context: *mut c_void,
        severity: LogSeverity,
        message: *const c_char,
        message_len: usize,
    ),
}

impl Callbacks {
    fn log(&self, severity: LogSeverity, msg: &str) {
        let msg = msg.as_bytes();
        // SAFETY: This is safe if `context` and `log` are good.
        unsafe {
            (self.log)(self.context, severity, msg.as_ptr() as *const c_char, msg.len());
        }
    }
}

/// cbindgen:no-export
#[allow(dead_code)]
pub struct UnownedVmo(zx::sys::zx_handle_t);

#[repr(C)]
pub struct Request {
    pub request_id: RequestId,
    pub operation: Operation,
    pub trace_flow_id: TraceFlowId,
    pub vmo: UnownedVmo,
}

unsafe impl Send for Callbacks {}
unsafe impl Sync for Callbacks {}

/// Implements [`callback_interface::Interface`] using C callbacks.
pub struct InterfaceAdapter {
    callbacks: Callbacks,
    info: super::DeviceInfo,
}

impl callback_interface::Interface for InterfaceAdapter {
    type Orchestrator = Orchestrator;

    fn get_info(&self) -> Cow<'_, super::DeviceInfo> {
        Cow::Borrowed(&self.info)
    }

    fn spawn_session(&self, session: Arc<Session>) {
        unsafe {
            (self.callbacks.on_new_session)(self.callbacks.context, Arc::into_raw(session));
        }
    }

    fn on_requests(&self, requests: &[callback_interface::Request]) {
        let mut c_requests = Vec::with_capacity(requests.len());
        for req in requests {
            c_requests.push(Request {
                request_id: req.request_id,
                operation: req.operation.clone(),
                trace_flow_id: req.trace_flow_id,
                // We are handing out unowned references to the VMO here.  This is safe because the
                // VMO bin holds references to any closed VMOs until all preceding operations have
                // finished.
                vmo: UnownedVmo(
                    req.vmo.as_ref().map(|v| v.raw_handle()).unwrap_or(zx::sys::ZX_HANDLE_INVALID),
                ),
            });
        }
        unsafe {
            (self.callbacks.on_requests)(
                self.callbacks.context,
                c_requests.as_mut_ptr(),
                c_requests.len(),
            )
        }
    }

    fn log_warn(&self, message: &str) {
        self.callbacks.log(LogSeverity::Warn, message);
    }
}

#[repr(C)]
pub struct PartitionInfo {
    pub device_flags: u32,
    pub start_block: u64,
    pub block_count: u64,
    pub block_size: u32,
    pub type_guid: [u8; 16],
    pub instance_guid: [u8; 16],
    pub name: *const c_char,
    pub flags: u64,
    pub max_transfer_size: u32,
}

/// cbindgen:no-export
#[allow(non_camel_case_types)]
type zx_handle_t = zx::sys::zx_handle_t;

/// cbindgen:no-export
#[allow(non_camel_case_types)]
type zx_status_t = zx::sys::zx_status_t;

impl PartitionInfo {
    /// # Safety
    ///
    /// [`self.name`] must point to valid, null-terminated C-string, or be a nullptr.
    unsafe fn to_rust(&self) -> super::DeviceInfo {
        super::DeviceInfo::Partition(super::PartitionInfo {
            device_flags: fblock::DeviceFlag::from_bits_truncate(self.device_flags),
            start_block_offset: Some(self.start_block),
            block_count: self.block_count,
            type_guid: self.type_guid,
            instance_guid: self.instance_guid,
            name: if self.name.is_null() {
                "".to_string()
            } else {
                String::from_utf8_lossy(unsafe { CStr::from_ptr(self.name).to_bytes() }).to_string()
            },
            flags: Some(self.flags),
            max_transfer_blocks: if self.max_transfer_size != MAX_TRANSFER_UNBOUNDED {
                NonZero::new(self.max_transfer_size / self.block_size)
            } else {
                None
            },
        })
    }
}

struct ExecutorMailbox(Mutex<Mail>, Condvar);

impl ExecutorMailbox {
    fn post(&self, mail: Mail) -> Mail {
        let old = std::mem::replace(&mut *self.0.lock(), mail);
        self.1.notify_all();
        old
    }

    fn new() -> Self {
        Self(Mutex::default(), Condvar::new())
    }
}

type ShutdownCallback = unsafe extern "C" fn(*mut c_void);

#[derive(Default)]
enum Mail {
    #[default]
    None,
    Initialized(fasync::ScopeHandle, AbortHandle),
    AsyncShutdown(ShutdownCallback, *mut c_void),
    ThreadFinished(ShutdownCallback, *mut c_void),
    Finished,
}

// SAFETY: `Mail::AsyncShutdown` and `Mail::ThreadFinished` carry an opaque context pointer whose
// thread-safety is guaranteed by the caller of `block_server_shutdown_async`.
unsafe impl Send for Mail {}

pub struct Orchestrator {
    session_manager: callback_interface::SessionManager<InterfaceAdapter>,
    mbox: ExecutorMailbox,
}

impl IntoOrchestrator for Arc<Orchestrator> {
    type SM = callback_interface::SessionManager<InterfaceAdapter>;

    fn into_orchestrator(self) -> Arc<Orchestrator> {
        self
    }
}

impl Borrow<callback_interface::SessionManager<InterfaceAdapter>> for Orchestrator {
    fn borrow(&self) -> &callback_interface::SessionManager<InterfaceAdapter> {
        &self.session_manager
    }
}

pub struct BlockServer {
    server: super::BlockServer<callback_interface::SessionManager<InterfaceAdapter>>,
    scope: fasync::ScopeHandle,
    abort_handle: AbortHandle,
    orchestrator: Arc<Orchestrator>,
}

/// Creates a new block server.  Returns nullptr on failure (e.g. if the thread to run the block
/// server failed to start).
///
/// # Safety
///
/// All callbacks in `callbacks` must be safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn block_server_new(
    partition_info: &PartitionInfo,
    callbacks: Callbacks,
) -> *mut BlockServer {
    let start_thread = callbacks.start_thread;
    let context = callbacks.context;
    let block_size = partition_info.block_size;

    let session_manager = callback_interface::SessionManager::new(
        Arc::new(InterfaceAdapter { callbacks, info: unsafe { partition_info.to_rust() } }),
        block_size,
    );

    let orchestrator = Arc::new(Orchestrator { session_manager, mbox: ExecutorMailbox::new() });

    unsafe {
        (start_thread)(context, Arc::into_raw(orchestrator.clone()) as *const c_void);
    }

    let mbox = &orchestrator.mbox;
    let mail = {
        let mut mail = mbox.0.lock();
        mbox.1.wait_while(&mut mail, |mail| matches!(mail, Mail::None));
        std::mem::replace(&mut *mail, Mail::None)
    };

    match mail {
        Mail::Initialized(scope, abort_handle) => Box::into_raw(Box::new(BlockServer {
            server: super::BlockServer::new(block_size, orchestrator.clone()),
            scope,
            abort_handle,
            orchestrator: orchestrator.clone(),
        })),
        Mail::Finished => std::ptr::null_mut(),
        _ => unreachable!(),
    }
}

/// Runs the main loop to handle FIDL requests for the block server.  Blocks until the server is
/// shutting down.
///
/// After this returns, the caller *must* call [`block_server_thread_release`] on the same thread.
///
/// # Safety
///
/// `arg` must be the value passed to the `start_thread` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn block_server_thread(arg: *const c_void) {
    let orchestrator = unsafe { &*(arg as *const Orchestrator) };

    let mut executor = fasync::LocalExecutor::default();
    let scope = fasync::Scope::new();

    // Create a future which will run until `abort_handle` is aborted, so that the scope will run
    // that long as well.
    let (abort_handle, registration) = AbortHandle::new_pair();
    let root_task = scope.spawn(async move {
        let _ = Abortable::new(std::future::pending::<()>(), registration).await;
    });
    orchestrator.mbox.post(Mail::Initialized(scope.clone(), abort_handle));

    // Block until the abort handle is fired.  This is the main entry point, tasks are spawned on
    // this executor.
    let _ = executor.run_singlethreaded(root_task);

    // At this point, the abort handle was fired, which happens when shutdown begins.
    {
        let mut mbox = orchestrator.mbox.0.lock();
        let mail = std::mem::take(&mut *mbox);
        if let Mail::AsyncShutdown(callback, arg) = mail {
            *mbox = Mail::ThreadFinished(callback, arg);
            orchestrator.mbox.1.notify_all();
        } else {
            *mbox = mail;
        }
    }

    // Transition the session manager to ShuttingDown before cancelling so no new sessions or key
    // registrations can start during teardown.
    orchestrator.session_manager.begin_shutdown();

    // Synchronously cancel the scope which is processing FIDL requests.
    let _ = executor.run_singlethreaded(scope.cancel());

    // No more sessions can be created.  Before we signal shutdown completion we must make sure
    // there are no sessions running because otherwise there could be outstanding responses that
    // would result in `block_server_send_reply` being called.
    orchestrator.session_manager.terminate();
}

/// Called to release the thread.  This *must* always be called on the thread spawned by
/// [`Callbacks::start_thread`], regardless of whether [`block_server_thread`] is called or not.
///
/// # Safety
///
/// `arg` must be the value passed to the `start_thread` callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn block_server_thread_release(arg: *const c_void) {
    // SAFETY: This balances the `into_raw` in `block_server_new`.
    let orchestrator = unsafe { Arc::from_raw(arg as *const Orchestrator) };

    let mail = orchestrator.mbox.post(Mail::Finished);
    // Drop our `Orchestrator` reference before invoking the shutdown callback so that once the
    // callback frees `BlockServer` (via `block_server_delete`), `Orchestrator`, `SessionManager`,
    // and the C `Callbacks` are dropped.
    drop(orchestrator);
    match mail {
        Mail::None | Mail::Finished => {}
        Mail::ThreadFinished(callback, arg) => {
            // SAFETY: Whoever supplied the callback must guarantee it's safe.
            unsafe {
                callback(arg);
            }
        }
        _ => panic!("block_server_thread_release called while thread is still running"),
    }
}

/// Shuts down `block_server` (if not already shut down via [`block_server_shutdown_async`]) and
/// frees it.
///
/// # Safety
///
/// `block_server` must be valid, `block_server_delete` may only be called once, and callers must
/// not invoke any other `block_server_*` entry point concurrently with or after
/// `block_server_delete`, except [`block_server_send_reply`] for in-flight requests while
/// synchronous shutdown is draining (or the unwinding tail of the final [`block_server_send_reply`]
/// after [`block_server_shutdown_async`]'s callback destroys the server).
///
/// # Panics
///
/// Panics if [`block_server_shutdown_async`] is currently in flight and its callback has not yet
/// run.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn block_server_delete(block_server: *const BlockServer) {
    {
        // SAFETY: The caller asserts that `block_server` is valid.
        let server = unsafe { &*block_server };
        let needs_sync_shutdown = {
            let mail = server.orchestrator.mbox.0.lock();
            match &*mail {
                Mail::Finished => false,
                Mail::None => true,
                Mail::AsyncShutdown(..) | Mail::ThreadFinished(..) => {
                    panic!("BlockServer destroyed while DestroyAsync is in flight!");
                }
                Mail::Initialized(..) => {
                    unreachable!("Mail::Initialized is consumed by block_server_new");
                }
            }
        };
        if needs_sync_shutdown {
            // NOTE: Close the scope and session manager before terminating the main server thread
            // and draining sessions so no new tasks, sessions, or key registrations can race with
            // shutdown.
            server.scope.close();
            server.orchestrator.session_manager.begin_shutdown();
            server.abort_handle.abort();
            {
                let mbox = &server.orchestrator.mbox;
                let mut mail = mbox.0.lock();
                mbox.1.wait_while(&mut mail, |mbox| !matches!(mbox, Mail::Finished));
            }
        }
    }

    // SAFETY: Shutdown is complete (no active threads or sessions remain, and any unwinding
    // `block_server_send_reply` already dropped its reference to `block_server` after cloning
    // `orchestrator`), so the caller has exclusive ownership and we can drop `BlockServer`.
    let _ = unsafe { Box::from_raw(block_server as *mut BlockServer) };
}

/// Asynchronously shuts down `block_server` and invokes `callback(arg)` on the server thread once
/// shutdown is complete.  Does not free `block_server`; the caller must still call
/// [`block_server_delete`] (either inside `callback` or after it returns).
///
/// # Safety
///
/// `block_server` must be valid, and `block_server_shutdown_async` may be called at most once
/// before `block_server_delete`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn block_server_shutdown_async(
    block_server: *const BlockServer,
    callback: ShutdownCallback,
    arg: *mut c_void,
) {
    let abort_handle = {
        // SAFETY: The caller asserts that `block_server` is valid.
        let server = unsafe { &*block_server };

        // Synchronously close the scope and key registry before waking the server thread so
        // subsequent `Serve`, `ServeMapper`, and `RegisterKeySlot` calls are rejected immediately.
        server.scope.close();
        server.orchestrator.session_manager.begin_shutdown();

        // We must post to the mailbox before we call abort to ensure that the callback is correctly
        // called.
        {
            let mut mail = server.orchestrator.mbox.0.lock();
            assert!(matches!(*mail, Mail::None), "DestroyAsync called multiple times!");
            *mail = Mail::AsyncShutdown(callback, arg);
            server.orchestrator.mbox.1.notify_all();
        }

        server.abort_handle.clone()
    };

    // As soon as we call `abort`, the shutdown callback may run and free `block_server`, so do not
    // dereference `block_server` after this point.
    abort_handle.abort();
}

/// Serves the Volume protocol for this server.  `handle` is consumed.
///
/// # Safety
///
/// `block_server` and `handle` must be valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn block_server_serve(block_server: *const BlockServer, handle: zx_handle_t) {
    // SAFETY: The caller ensures that `block_server` and `handle` are valid.
    let (block_server, handle) = unsafe { (&*block_server, zx::NullableHandle::from_raw(handle)) };
    block_server.scope.spawn(async move {
        let _ = block_server
            .server
            .handle_requests(fblock::BlockRequestStream::from_channel(
                fasync::Channel::from_channel(handle.into()),
            ))
            .await;
    });
}

/// Serves the Mapper protocol for this server.  `handle` is consumed.
///
/// # Safety
///
/// `block_server` and `handle` must be valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn block_server_serve_mapper(
    block_server: *const BlockServer,
    handle: zx_handle_t,
) {
    // SAFETY: The caller ensures that `block_server` and `handle` are valid.
    let (block_server, handle) = unsafe { (&*block_server, zx::NullableHandle::from_raw(handle)) };
    block_server.scope.spawn(async move {
        let _ = block_server
            .server
            .handle_mapper_requests(fblock::MapperRequestStream::from_channel(
                fasync::Channel::from_channel(handle.into()),
            ))
            .await;
    });
}

/// # Safety
///
/// `session` must be valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn block_server_session_run(session: &Session) {
    let session = unsafe { Arc::from_raw(session) };
    session.run();
    let _ = Arc::into_raw(session);
}

/// # Safety
///
/// `session` must be valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn block_server_session_release(session: &Session) {
    session.terminate_async();
    unsafe { Arc::from_raw(session) };
}

/// # Safety
///
/// `block_server` must be valid, and this must only be called for an in-flight request before
/// shutdown completes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn block_server_send_reply(
    block_server: *const BlockServer,
    request_id: RequestId,
    status: zx_status_t,
) {
    // SAFETY: `block_server` remains valid until `block_server_delete` (`~BlockServer()`). While
    // this request is in flight, `SessionManager::terminate()` cannot finish and `DestroyAsync`'s
    // callback cannot run `~BlockServer()`. Cloning `orchestrator` releases the borrow of
    // `block_server` before `complete_request()` can unblock shutdown/deletion while keeping
    // `SessionManager` alive through the unwinding tail of the last reply.
    let orchestrator = unsafe { (*block_server).orchestrator.clone() };
    orchestrator.session_manager.complete_request(request_id, zx::Status::ok(status));
}

/// Registers a hardware inline encryption key slot `hw_slot` with `block_server`, writing the
/// client end of the minted eventpair token to `out_handle`.
///
/// # Safety
///
/// `block_server` must be a valid reference.
/// `out_handle` must be valid for writes, properly aligned, and not accessed concurrently or
/// aliased by active references for the duration of the write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn block_server_register_key_slot(
    block_server: &BlockServer,
    hw_slot: u8,
    out_handle: *mut zx_handle_t,
) -> zx_status_t {
    match block_server.server.register_key_slot(hw_slot) {
        Ok(client_ep) => {
            // SAFETY: The caller guarantees `out_handle` is valid for writes, properly aligned,
            // and not accessed concurrently or aliased by active references for the duration of
            // the write.
            unsafe {
                *out_handle = zx::NullableHandle::from(client_ep).into_raw();
            }
            zx::sys::ZX_OK
        }
        Err(status) => status.into_raw(),
    }
}

/// Immediately revokes `hw_slots` (`slots_count` elements at `hw_slots`) from `block_server`,
/// scheduling `callback(arg)` to run once any in-flight requests decoded prior to revocation have
/// completed.
///
/// # Safety
///
/// `block_server` must be a valid reference. If `slots_count > 0`, `hw_slots` must point to
/// `slots_count` valid bytes for the duration of this call. `callback` must be safe to invoke
/// once with `arg` either synchronously on the calling thread or asynchronously on another thread
/// (including after `block_server_shutdown_async` or `block_server_delete` completes), and must
/// not destroy `block_server` (synchronously via `block_server_delete`, or by triggering
/// `block_server_shutdown_async` whose callback destroys it before this function returns).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn block_server_revoke_key_slots_async(
    block_server: &BlockServer,
    hw_slots: *const u8,
    slots_count: usize,
    callback: ShutdownCallback,
    arg: *mut c_void,
) {
    let slots = if slots_count == 0 {
        &[]
    } else {
        // SAFETY: Caller guarantees `hw_slots` is valid for `slots_count` bytes.
        unsafe { std::slice::from_raw_parts(hw_slots, slots_count) }
    };
    struct CallbackCtx(ShutdownCallback, *mut c_void);
    // SAFETY: Caller guarantees `callback(arg)` is thread-safe (`Send`).
    unsafe impl Send for CallbackCtx {}
    impl CallbackCtx {
        fn call(self) {
            // SAFETY: Guaranteed by caller.
            unsafe { (self.0)(self.1) };
        }
    }
    let ctx = CallbackCtx(callback, arg);
    block_server.server.revoke_key_slots_when_idle(slots, move || ctx.call());
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::create_proxy;
    use std::sync::mpsc;
    use std::time::Duration;

    struct SendConstPtr<T>(*const T);
    // SAFETY: Used in tests to transfer opaque C callback pointers onto worker threads according to
    // the C ABI contract (`block_server_thread`, `block_server_session_run`).
    unsafe impl<T> Send for SendConstPtr<T> {}

    struct SendMutPtr<T>(*mut T);
    // SAFETY: Used in tests to guard `*mut BlockServer` behind a `Mutex` across threads, mirroring
    // the C++ `BlockServer` wrapper.
    unsafe impl<T> Send for SendMutPtr<T> {}

    struct ReceivedRequest {
        request_id: RequestId,
        operation: Operation,
        vmo_offset: u64,
        vmo: Option<zx::Vmo>,
    }

    struct TestContext {
        req_tx: mpsc::Sender<ReceivedRequest>,
        log_tx: mpsc::Sender<(LogSeverity, String)>,
        server_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
        session_threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    }

    unsafe extern "C" fn test_start_thread(context: *mut c_void, arg: *const c_void) {
        // SAFETY: `context` points to a live `TestContext` until after `block_server_delete`.
        let ctx = unsafe { &*(context as *const TestContext) };
        let arg = SendConstPtr(arg);
        let handle = std::thread::spawn(move || {
            let arg = arg;
            // SAFETY: `arg.0` is the orchestrator pointer passed by `block_server_new`.
            unsafe {
                block_server_thread(arg.0);
                block_server_thread_release(arg.0);
            }
        });
        *ctx.server_thread.lock() = Some(handle);
    }

    unsafe extern "C" fn test_on_new_session(context: *mut c_void, session: *const Session) {
        // SAFETY: `context` points to a live `TestContext` until after `block_server_delete`.
        let ctx = unsafe { &*(context as *const TestContext) };
        let session = SendConstPtr(session);
        let handle = std::thread::spawn(move || {
            let session = session;
            // SAFETY: `session.0` is valid until `block_server_session_release` consumes it.
            unsafe {
                block_server_session_run(&*session.0);
                block_server_session_release(&*session.0);
            }
        });
        ctx.session_threads.lock().push(handle);
    }

    unsafe extern "C" fn test_on_requests(
        context: *mut c_void,
        requests: *mut Request,
        request_count: usize,
    ) {
        // SAFETY: `context` points to a live `TestContext` and `requests` has `request_count`
        // valid elements for the duration of this call.
        let (ctx, requests) = unsafe {
            (&*(context as *const TestContext), std::slice::from_raw_parts(requests, request_count))
        };
        for req in requests {
            let (vmo_offset, vmo) = match &req.operation {
                Operation::Read { vmo_offset, .. } => {
                    // SAFETY: `req.vmo.0` is a valid VMO handle owned by the server for the
                    // duration of `on_requests`.
                    let dup = unsafe {
                        zx::Unowned::<zx::Vmo>::from_raw_handle(req.vmo.0)
                            .duplicate_handle(zx::Rights::SAME_RIGHTS)
                            .unwrap()
                    };
                    (*vmo_offset, Some(dup))
                }
                _ => (0, None),
            };
            let _ = ctx.req_tx.send(ReceivedRequest {
                request_id: req.request_id,
                operation: req.operation.clone(),
                vmo_offset,
                vmo,
            });
        }
    }

    unsafe extern "C" fn test_log(
        context: *mut c_void,
        severity: LogSeverity,
        message: *const c_char,
        message_len: usize,
    ) {
        // SAFETY: `context` points to a live `TestContext`, and `message` points to `message_len`
        // valid bytes for the duration of this call.
        let (ctx, bytes) = unsafe {
            (
                &*(context as *const TestContext),
                std::slice::from_raw_parts(message as *const u8, message_len),
            )
        };
        let _ = ctx.log_tx.send((severity, String::from_utf8_lossy(bytes).into_owned()));
    }

    struct MapperReadHarness {
        ctx: Arc<TestContext>,
        ctx_raw: *const TestContext,
        server_slot: Arc<Mutex<Option<SendMutPtr<BlockServer>>>>,
        req_rx: mpsc::Receiver<ReceivedRequest>,
        log_rx: mpsc::Receiver<(LogSeverity, String)>,
        inflight_req: ReceivedRequest,
        reader_thread: std::thread::JoinHandle<(Result<(), zx::Status>, Vec<u8>)>,
        _mapper_proxy: fblock::MapperProxy,
        _session_proxy: fblock::MapperSessionProxy,
    }

    impl MapperReadHarness {
        async fn start() -> Self {
            const BLOCK_SIZE: u32 = 512;
            const PAGE_SIZE: u64 = 4096;

            let (req_tx, req_rx) = mpsc::channel();
            let (log_tx, log_rx) = mpsc::channel();
            let ctx = Arc::new(TestContext {
                req_tx,
                log_tx,
                server_thread: Mutex::new(None),
                session_threads: Mutex::new(Vec::new()),
            });
            let ctx_raw = Arc::into_raw(ctx.clone());

            let partition_info = PartitionInfo {
                device_flags: 0,
                start_block: 0,
                block_count: 1024,
                block_size: BLOCK_SIZE,
                type_guid: [1; 16],
                instance_guid: [2; 16],
                name: std::ptr::null(),
                flags: 0,
                max_transfer_size: MAX_TRANSFER_UNBOUNDED,
            };
            let callbacks = Callbacks {
                context: ctx_raw as *mut c_void,
                start_thread: test_start_thread,
                on_new_session: test_on_new_session,
                on_requests: test_on_requests,
                log: test_log,
            };
            // SAFETY: All callbacks in `callbacks` uphold the C ABI safety contract.
            let server = unsafe { block_server_new(&partition_info, callbacks) };
            assert!(!server.is_null());
            let server_slot = Arc::new(Mutex::new(Some(SendMutPtr(server))));

            let (mapper_proxy, mapper_server) = create_proxy::<fblock::MapperMarker>();
            // SAFETY: `server` is valid and `mapper_server` transfers ownership of the channel.
            unsafe {
                block_server_serve_mapper(server, mapper_server.into_channel().into_raw());
            }

            let (session_proxy, paged_vmo) = crate::testing::open_mapped_vmo(&mapper_proxy).await;

            let reader_thread = std::thread::spawn(move || {
                let mut buf = vec![0u8; PAGE_SIZE as usize];
                let res = paged_vmo.read(&mut buf, 0);
                (res, buf)
            });

            let inflight_req = req_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_ne!(inflight_req.request_id.0 & (1 << 63), 0);
            assert!(matches!(inflight_req.operation, Operation::Read { .. }));

            Self {
                ctx,
                ctx_raw,
                server_slot,
                req_rx,
                log_rx,
                inflight_req,
                reader_thread,
                _mapper_proxy: mapper_proxy,
                _session_proxy: session_proxy,
            }
        }

        fn send_reply(&self, request_id: RequestId, status: Result<(), zx::Status>) {
            let raw_status = match status {
                Ok(()) => zx::sys::ZX_OK,
                Err(s) => s.into_raw(),
            };
            let guard = self.server_slot.lock();
            if let Some(server) = guard.as_ref() {
                // SAFETY: `server.0` remains live while `server_slot` is locked.
                unsafe {
                    block_server_send_reply(server.0, request_id, raw_status);
                }
            }
        }

        fn finish(self) -> (Result<(), zx::Status>, Vec<u8>) {
            assert!(self.req_rx.try_recv().is_err());
            if let Some(handle) = self.ctx.server_thread.lock().take() {
                handle.join().unwrap();
            }
            let session_threads = std::mem::take(&mut *self.ctx.session_threads.lock());
            for handle in session_threads {
                handle.join().unwrap();
            }
            // SAFETY: `block_server_delete` has freed the server and all worker threads have
            // joined, so this balances the `Arc::into_raw` passed to `Callbacks::context`.
            let _ = unsafe { Arc::from_raw(self.ctx_raw) };
            self.reader_thread.join().unwrap()
        }
    }

    #[fuchsia::test]
    async fn test_shutdown_async_waits_for_inflight_mapper_read() {
        struct AsyncShutdownState {
            server_slot: Arc<Mutex<Option<SendMutPtr<BlockServer>>>>,
            done_tx: mpsc::Sender<()>,
        }

        unsafe extern "C" fn on_shutdown(arg: *mut c_void) {
            // SAFETY: `arg` was allocated by `Box::into_raw` in this test and invoked once.
            let state = unsafe { Box::from_raw(arg as *mut AsyncShutdownState) };
            let server = state.server_slot.lock().take().expect("server already freed");
            // SAFETY: `server_slot` is cleared so no concurrent `block_server_send_reply` can run.
            unsafe {
                block_server_delete(server.0);
            }
            let _ = state.done_tx.send(());
        }

        let harness = MapperReadHarness::start().await;
        let (done_tx, done_rx) = mpsc::channel();
        let state = Box::into_raw(Box::new(AsyncShutdownState {
            server_slot: harness.server_slot.clone(),
            done_tx,
        }));
        let server_ptr = harness.server_slot.lock().as_ref().unwrap().0;
        // SAFETY: `server_ptr` is valid and `on_shutdown` frees it once shutdown completes.
        unsafe {
            block_server_shutdown_async(server_ptr, on_shutdown, state as *mut c_void);
        }

        // Shutdown must remain pending while the internal Mapper read is still in flight.
        assert!(done_rx.recv_timeout(Duration::from_millis(100)).is_err());

        let expected = vec![0xABu8; 4096];
        harness
            .inflight_req
            .vmo
            .as_ref()
            .unwrap()
            .write(&expected, harness.inflight_req.vmo_offset)
            .unwrap();
        harness.send_reply(harness.inflight_req.request_id, Ok(()));

        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (read_res, read_buf) = harness.finish();
        assert_eq!(read_res, Ok(()));
        assert_eq!(read_buf, expected);
    }

    #[fuchsia::test]
    async fn test_shutdown_sync_waits_for_inflight_mapper_read() {
        let harness = MapperReadHarness::start().await;
        let (done_tx, done_rx) = mpsc::channel();
        let server_slot = harness.server_slot.clone();

        let shutdown_thread = std::thread::spawn(move || {
            let server_ptr = server_slot.lock().as_ref().unwrap().0;
            // SAFETY: `server_ptr` stays valid while the in-flight Mapper read keeps
            // `SessionManager::terminate()` blocked, and `block_server_send_reply` clones
            // `orchestrator` before completing it.
            unsafe {
                block_server_delete(server_ptr);
            }
            let _ = server_slot.lock().take();
            let _ = done_tx.send(());
        });

        // Synchronous shutdown must block while the internal Mapper read is still in flight.
        assert!(done_rx.recv_timeout(Duration::from_millis(100)).is_err());

        harness.send_reply(harness.inflight_req.request_id, Err(zx::Status::IO));

        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        shutdown_thread.join().unwrap();
        let (read_res, _) = harness.finish();
        assert_eq!(read_res, Err(zx::Status::IO));
    }

    #[fuchsia::test]
    async fn test_terminate_logs_warn_via_callback() {
        let harness = MapperReadHarness::start().await;
        let orchestrator = {
            let guard = harness.server_slot.lock();
            let server_ptr = guard.as_ref().unwrap().0;
            // SAFETY: `server_ptr` stays valid while `server_slot` is locked.
            unsafe { (&*server_ptr).orchestrator.clone() }
        };

        let wait_thread = std::thread::spawn(move || {
            orchestrator.session_manager.terminate_with_warn_interval(Duration::from_millis(10));
        });

        let (severity, logged) = harness.log_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(severity, LogSeverity::Warn);
        assert!(
            logged.contains("Still waiting for block sessions to terminate during shutdown"),
            "unexpected log message: {logged}"
        );

        harness.send_reply(harness.inflight_req.request_id, Err(zx::Status::IO));
        wait_thread.join().unwrap();

        let server = harness.server_slot.lock().take().expect("server already freed");
        // SAFETY: `server_slot` is cleared and `wait_thread` has joined, so no concurrent calls
        // can access `server.0`.
        unsafe {
            block_server_delete(server.0);
        }
        let (read_res, _) = harness.finish();
        assert_eq!(read_res, Err(zx::Status::IO));
    }
}
