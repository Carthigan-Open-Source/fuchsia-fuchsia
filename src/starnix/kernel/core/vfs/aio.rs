// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::{
    DesiredAddress, IOVecPtr, MappingName, MappingOptions, MemoryAccessorExt, MemoryManager,
    ProtectionFlags, TaskMemoryAccessor,
};
use crate::security;
use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
use crate::task::{CurrentTask, SimpleWaiter, Task, TaskFlags, WaitQueue};
use crate::vfs::eventfd::EventFdFileObject;
use crate::vfs::syscalls::IocbPtr;
use crate::vfs::{
    AsyncIoCanceler, AsyncReadCompleter, AsyncWriteCompleter, FdNumber, FileHandle, InputBuffer,
    UserBuffersInputBuffer, UserBuffersOutputBuffer, VecInputBuffer, WeakFileHandle,
    checked_add_offset_and_length,
};
use smallvec::smallvec;
use starnix_logging::track_stub;
use starnix_sync::{AioEventsLock, AioPendingOperationsLock, InterruptibleEvent, LockDepMutex};
use starnix_syscalls::SyscallResult;
use starnix_types::user_buffer::{UserBuffer, UserBuffers};
use starnix_uapi::errors::{EINTR, ETIMEDOUT, Errno};
use starnix_uapi::{
    IOCB_CMD_PREAD, IOCB_CMD_PREADV, IOCB_CMD_PWRITE, IOCB_CMD_PWRITEV, IOCB_FLAG_RESFD,
    aio_context_t, errno, error, io_event, iocb,
};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, OnceLock, Weak};

/// From aio.go in gVisor.
const AIO_RING_SIZE: usize = 32;

/// Kernel state-machine-based implementation of asynchronous I/O.
/// See https://man7.org/linux/man-pages/man7/aio.7.html#NOTES
pub struct AioContext {
    inner: Arc<AioContextInner>,
}

impl AioContext {
    pub fn create(
        current_task: &CurrentTask,
        max_operations: usize,
    ) -> Result<aio_context_t, Errno> {
        let mm = current_task.mm()?;
        let inner = AioContextInner::new(max_operations);
        let context = Arc::new(AioContext { inner });
        let context_addr = mm.map_anonymous(
            DesiredAddress::Any,
            AIO_RING_SIZE,
            ProtectionFlags::READ | ProtectionFlags::WRITE,
            MappingOptions::ANONYMOUS | MappingOptions::DONT_EXPAND,
            MappingName::AioContext(context),
        )?;
        Ok(context_addr.ptr() as aio_context_t)
    }

    pub fn get_events(
        &self,
        current_task: &CurrentTask,
        min_results: usize,
        max_results: usize,
        deadline: zx::MonotonicInstant,
    ) -> Result<Vec<io_event>, Errno> {
        self.inner.get_events(current_task, min_results, max_results, deadline)
    }

    pub fn submit(
        self: &Arc<Self>,
        current_task: &CurrentTask,
        control_block: iocb,
        iocb_addr: IocbPtr,
    ) -> Result<(), Errno> {
        self.inner.submit(current_task, control_block, iocb_addr)
    }

    pub fn cancel(
        self: &Arc<Self>,
        _current_task: &CurrentTask,
        control_block: iocb,
        iocb_addr: IocbPtr,
    ) -> Result<(), Errno> {
        self.inner.cancel(control_block, iocb_addr)
    }

    /// Explicitly destroys the AIO context (`io_destroy`), canceling both active reads and writes.
    pub fn destroy(&self) {
        self.inner.stop(true);
    }
}

impl std::fmt::Debug for AioContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AioContext").finish()
    }
}

impl std::cmp::PartialEq for AioContext {
    fn eq(&self, other: &AioContext) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl std::cmp::Eq for AioContext {}

impl Drop for AioContext {
    fn drop(&mut self) {
        self.inner.stop(false);
    }
}

struct WorkerCompletion {
    thread_id: OnceLock<std::thread::ThreadId>,
    done: zx::Event,
}

impl Default for WorkerCompletion {
    fn default() -> Self {
        Self { thread_id: OnceLock::new(), done: zx::Event::create() }
    }
}

impl WorkerCompletion {
    fn record_current_thread(&self) {
        self.thread_id
            .set(std::thread::current().id())
            .expect("worker thread id should only be set once");
    }

    fn is_current_thread(&self) -> bool {
        self.thread_id.get() == Some(&std::thread::current().id())
    }

    fn signal(&self) {
        let _ = self.done.signal(zx::Signals::NONE, zx::Signals::USER_0);
    }

    fn wait(&self) {
        // `AioContext` is owned by `MemoryManager` (via `MappingName::AioContext`) and is normally
        // dropped synchronously by the user task on `io_destroy`, `munmap`, or last-task exit
        // (`MemoryManager::exit_aio`). Guard against waiting on the current thread as defense in
        // depth to avoid self-deadlock if `AioContext::drop` ever executes on this worker thread.
        debug_assert!(!self.is_current_thread());
        if !self.is_current_thread() {
            let _ = self.done.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE);
        }
    }
}

fn signal_eventfd(eventfd: Option<WeakFileHandle>) {
    if let Some(eventfd) = eventfd.and_then(|w| w.upgrade()) {
        if let Some(eventfd_obj) = eventfd.downcast_file::<EventFdFileObject>() {
            eventfd_obj.signal(1);
        }
    }
}

fn make_io_event(id: u64, iocb_addr: IocbPtr, result: Result<SyscallResult, Errno>) -> io_event {
    let res = match result {
        Ok(return_value) => return_value.value() as i64,
        Err(errno) => errno.return_value() as i64,
    };
    io_event { data: id, obj: iocb_addr.addr().into(), res, ..Default::default() }
}

struct AioContextInner {
    operations: OperationQueue,
    results: ResultQueue,
    read_worker: WorkerCompletion,
    write_worker: WorkerCompletion,
}

impl AioContextInner {
    fn new(max_operations: usize) -> Arc<Self> {
        Arc::new(Self {
            operations: OperationQueue::new(max_operations),
            results: Default::default(),
            read_worker: Default::default(),
            write_worker: Default::default(),
        })
    }

    fn worker_for(&self, worker_type: WorkerType) -> &WorkerCompletion {
        match worker_type {
            WorkerType::Read => &self.read_worker,
            WorkerType::Write => &self.write_worker,
        }
    }

    fn emit_event(&self, event: io_event, eventfd: Option<WeakFileHandle>) {
        self.results.enqueue(event);
        signal_eventfd(eventfd);
    }

    fn stop(&self, cancel_writes: bool) {
        let (wait_read, wait_write) = self.operations.stop(cancel_writes);
        self.operations.wait_for_completing_reads();
        if wait_write {
            self.write_worker.wait();
        }
        if wait_read {
            self.read_worker.wait();
        }
    }

    fn get_events(
        &self,
        current_task: &CurrentTask,
        min_results: usize,
        max_results: usize,
        deadline: zx::MonotonicInstant,
    ) -> Result<Vec<io_event>, Errno> {
        let mut events = self.results.dequeue(max_results);
        if events.len() >= min_results {
            return Ok(events);
        }
        let event = InterruptibleEvent::new();
        loop {
            let (mut waiter, guard) = SimpleWaiter::new(&event);
            self.results.waiters.wait_async_simple(&mut waiter);
            events.extend(self.results.dequeue(max_results - events.len()));
            if events.len() >= min_results {
                return Ok(events);
            }
            match current_task.block_until(guard, deadline) {
                Err(err) if err == ETIMEDOUT => {
                    return Ok(events);
                }
                Err(err) if err == EINTR => {
                    if events.is_empty() {
                        Err(err)
                    } else {
                        return Ok(events);
                    }
                }
                result => result,
            }?;
        }
    }

    fn submit(
        self: &Arc<Self>,
        current_task: &CurrentTask,
        control_block: iocb,
        iocb_addr: IocbPtr,
    ) -> Result<(), Errno> {
        let validated = ValidatedIocb::parse(current_task, control_block, iocb_addr)?;
        let mm = current_task.mm()?;
        if validated.file.supports_async_io() {
            return self.try_submit_async(current_task, &mm, validated);
        }
        let op = validated.into_sync_operation(&mm);
        let worker_type = op.worker_type();
        if self.operations.enqueue(op)? {
            self.spawn_worker_for(current_task, worker_type);
        }
        Ok(())
    }

    fn try_submit_async(
        self: &Arc<Self>,
        current_task: &CurrentTask,
        mm: &Arc<MemoryManager>,
        validated: ValidatedIocb,
    ) -> Result<(), Errno> {
        let worker_type = validated.op_type.worker_type();
        let id = validated.id;
        let iocb_addr = validated.iocb_addr;
        let eventfd = validated.eventfd.clone();
        let (async_id, validated) =
            match self.operations.try_reserve_async_slot(worker_type, validated, mm)? {
                ReserveAsyncOutcome::Reserved(async_id, validated) => (async_id, validated),
                ReserveAsyncOutcome::EnqueuedSync { should_spawn } => {
                    if should_spawn {
                        self.spawn_worker_for(current_task, worker_type);
                    }
                    return Ok(());
                }
            };
        let effective_offset =
            if validated.file.ops().is_seekable() { Some(validated.offset) } else { None };
        let weak_inner = Arc::downgrade(self);
        let make_complete = |eventfd_for_cb: Option<WeakFileHandle>| {
            let weak_inner = Weak::clone(&weak_inner);
            move |result: Result<usize, Errno>| {
                if let Some(inner) = weak_inner.upgrade() {
                    inner.complete_async_op(
                        async_id,
                        id,
                        iocb_addr,
                        eventfd_for_cb,
                        result.map(Into::into),
                    );
                }
            }
        };

        let submit_res = match validated.op_type {
            OpType::PRead | OpType::PReadV => {
                let weak_mm = Arc::downgrade(mm);
                let buffers = validated.buffers.clone();
                let eventfd_for_cb = eventfd.clone();
                let weak_inner = Weak::clone(&weak_inner);
                let complete = make_complete(eventfd.clone());
                validated.file.async_read_checked(
                    current_task,
                    effective_offset,
                    validated.buffer_length,
                    AsyncReadCompleter::new(move |res| match res {
                        Ok(writer) => {
                            let Some(inner) = weak_inner.upgrade() else {
                                return;
                            };
                            if !inner.operations.begin_async_read_completion(async_id) {
                                return;
                            }
                            let completion_guard = scopeguard::guard((), |_| {
                                let (_, waiters) =
                                    inner.operations.finish_async_read_completion(async_id);
                                OperationQueue::signal_completing_read_waiters(waiters);
                            });
                            // Drop `mm` before `finish_async_read_completion` so `exit_aio()`,
                            // `destroy_aio_context()`, `munmap()`, and `exec()` still hold a
                            // strong `Arc<MemoryManager>` across `wait_for_completing_reads()`.
                            let outcome = match weak_mm.upgrade() {
                                Some(mm) => UserBuffersOutputBuffer::syscall_new(&mm, buffers)
                                    .and_then(|mut output_buffer| writer(&mut output_buffer)),
                                None => error!(EFAULT),
                            };
                            scopeguard::ScopeGuard::into_inner(completion_guard);
                            inner.complete_async_read_op(
                                async_id,
                                id,
                                iocb_addr,
                                eventfd_for_cb,
                                outcome.map(Into::into),
                            );
                        }
                        Err(err) => complete(Err(err)),
                    }),
                )
            }
            OpType::PWrite | OpType::PWriteV => {
                UserBuffersInputBuffer::unified_new(current_task, validated.buffers.clone())
                    .and_then(|mut input_buffer| {
                        let complete = make_complete(eventfd.clone());
                        validated.file.async_write_checked(
                            current_task,
                            effective_offset,
                            &mut input_buffer,
                            AsyncWriteCompleter::new(complete),
                        )
                    })
            }
        };

        match submit_res {
            Ok(Some(canceler)) => {
                if let Some((event, eventfd)) =
                    self.operations.activate_async_slot(async_id, canceler)
                {
                    self.emit_event(event, eventfd);
                }
                Ok(())
            }
            Ok(None) => {
                // Keep async-capable write fallbacks lazy so user buffers are not read until the
                // write worker runs `FileOps::write` (preserving backend backpressure bounds).
                let (op, released_file) = validated.into_deferred_sync_operation(mm);
                drop(released_file);
                match self.operations.convert_unused_async_slot_to_sync(async_id, op)? {
                    SyncConversion::SpawnWorker(should_spawn) => {
                        if should_spawn {
                            self.spawn_worker_for(current_task, worker_type);
                        }
                    }
                    SyncConversion::Canceled(Some((event, eventfd))) => {
                        self.emit_event(event, eventfd);
                    }
                    SyncConversion::Canceled(None) => {}
                }
                Ok(())
            }
            Err(errno) => {
                self.complete_async_op(async_id, id, iocb_addr, eventfd, Err(errno));
                Ok(())
            }
        }
    }

    fn complete_async_op(
        &self,
        async_id: u64,
        id: u64,
        iocb_addr: IocbPtr,
        eventfd: Option<WeakFileHandle>,
        result: Result<SyscallResult, Errno>,
    ) {
        match self.operations.finish_async_slot(async_id, result.is_ok()) {
            FinishAsyncSlot::EmitResult => {
                self.emit_event(make_io_event(id, iocb_addr, result), eventfd);
            }
            FinishAsyncSlot::Canceled((event, cancel_eventfd)) => {
                self.emit_event(event, cancel_eventfd);
            }
            FinishAsyncSlot::Suppress => {}
        }
    }

    fn complete_async_read_op(
        &self,
        async_id: u64,
        id: u64,
        iocb_addr: IocbPtr,
        eventfd: Option<WeakFileHandle>,
        result: Result<SyscallResult, Errno>,
    ) {
        let (should_emit, waiters) = self.operations.finish_async_read_completion(async_id);
        if should_emit {
            self.emit_event(make_io_event(id, iocb_addr, result), eventfd);
        }
        OperationQueue::signal_completing_read_waiters(waiters);
    }

    fn cancel(self: &Arc<Self>, control_block: iocb, iocb_addr: IocbPtr) -> Result<(), Errno> {
        let op_type: OpType = (control_block.aio_lio_opcode as u32).try_into()?;
        if let Some((event, eventfd)) = self.operations.remove(op_type.worker_type(), iocb_addr)? {
            self.emit_event(event, eventfd);
        }
        Ok(())
    }

    /// Lazily spawns the fallback worker for `worker_type` on the first synchronous submission,
    /// inheriting credentials from that submitting task.
    ///
    /// Between marking `*_worker_spawned` under `AioPendingOperationsLock` and starting this
    /// kthread, a concurrent `stop()` may wait on `WorkerCompletion` before the thread begins
    /// running; once started, the worker observes `is_stopped`, drains or exits immediately, and
    /// signals completion without deadlocking.
    fn spawn_worker_for(self: &Arc<Self>, current_task: &CurrentTask, worker_type: WorkerType) {
        let creds = current_task.current_creds().clone();
        let inner = self.clone();
        let closure = move |current_task: &CurrentTask| {
            let worker = inner.worker_for(worker_type);
            worker.record_current_thread();
            let _guard = scopeguard::guard((), |_| {
                current_task.write().set_flags(TaskFlags::WORK_CANCELLED, false);
                worker.signal();
            });
            current_task
                .override_creds(creds, || inner.perform_next_action(current_task, worker_type))
        };
        let req = SpawnRequestBuilder::new()
            .with_debug_name("aio-worker")
            .with_sync_closure(closure)
            .build();
        current_task.kernel().kthreads.spawner().spawn_from_request(req);
    }

    fn perform_next_action(&self, current_task: &CurrentTask, worker_type: WorkerType) {
        while let Ok(IoAction::Op(mut op)) =
            self.operations.block_until_dequeue(current_task, worker_type)
        {
            current_task.reset_signal_state_if_flagged();
            let result = op.execute(current_task);
            // Reclaim the in-flight sync slot before publishing the completion event so
            // `max_operations` reflects completed work immediately. This also clears the active
            // worker task and resets `WORK_CANCELLED` for both read and write workers before
            // eventfd notifications and `trigger_delayed_releaser()` / `FileOps::close`.
            let should_emit = self.operations.finish_active_sync_op(current_task, worker_type);
            // Clear any per-task signal state left by `op.execute` before eventfd notifications,
            // delayed release, or blocking for the next operation.
            current_task.reset_signal_state_if_flagged();
            if should_emit {
                if let Some(result) = result {
                    let event = op.complete(result);
                    self.emit_event(event, op.eventfd.take());
                }
            }
            drop(op);
            // Release closed files immediately instead of waiting for the worker thread to exit.
            current_task.trigger_delayed_releaser();
            current_task.reset_signal_state_if_flagged();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerType {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy)]
enum OpType {
    PRead,
    PReadV,
    // TODO: IOCB_CMD_FSYNC
    // TODO: IOCB_CMD_FDSYNC
    // TODO: IOCB_CMD_POLL
    // TODO: IOCB_CMD_NOOP
    PWrite,
    PWriteV,
}

impl OpType {
    fn worker_type(self) -> WorkerType {
        match self {
            OpType::PRead | OpType::PReadV => WorkerType::Read,
            OpType::PWrite | OpType::PWriteV => WorkerType::Write,
        }
    }
}

impl TryFrom<u32> for OpType {
    type Error = Errno;

    fn try_from(opcode: u32) -> Result<Self, Self::Error> {
        match opcode {
            IOCB_CMD_PREAD => Ok(Self::PRead),
            IOCB_CMD_PREADV => Ok(Self::PReadV),
            IOCB_CMD_PWRITE => Ok(Self::PWrite),
            IOCB_CMD_PWRITEV => Ok(Self::PWriteV),
            _ => {
                track_stub!(TODO("https://fxbug.dev/297433877"), "io_submit opcode", opcode);
                return error!(ENOSYS);
            }
        }
    }
}

struct ValidatedIocb {
    file: FileHandle,
    op_type: OpType,
    buffers: UserBuffers,
    buffer_length: usize,
    offset: usize,
    id: u64,
    iocb_addr: IocbPtr,
    eventfd: Option<WeakFileHandle>,
}

impl ValidatedIocb {
    fn parse(
        current_task: &CurrentTask,
        control_block: iocb,
        iocb_addr: IocbPtr,
    ) -> Result<Self, Errno> {
        if control_block.aio_reserved2 != 0 {
            return error!(EINVAL);
        }
        let file = current_task.files().get(FdNumber::from_raw(control_block.aio_fildes as i32))?;
        let op_type = (control_block.aio_lio_opcode as u32).try_into()?;
        let offset = control_block.aio_offset.try_into().map_err(|_| errno!(EINVAL))?;
        let flags = control_block.aio_flags;

        match op_type {
            OpType::PRead | OpType::PReadV => {
                if !file.can_read() {
                    return error!(EBADF);
                }
                security::file_permission(current_task, &file, security::PermissionFlags::READ)?;
            }
            OpType::PWrite | OpType::PWriteV => {
                if !file.can_write() {
                    return error!(EBADF);
                }
                security::file_permission(current_task, &file, security::PermissionFlags::WRITE)?;
            }
        }
        let mut buffers = match op_type {
            OpType::PRead | OpType::PWrite => smallvec![UserBuffer {
                address: control_block.aio_buf.into(),
                length: control_block.aio_nbytes as usize,
            }],
            OpType::PReadV | OpType::PWriteV => {
                let iovec_addr = IOVecPtr::new(control_block.aio_buf.into());
                let count: i32 = control_block.aio_nbytes.try_into().map_err(|_| errno!(EINVAL))?;
                current_task.read_iovec(iovec_addr, count.into())?
            }
        };

        // Validate the user buffers and offset synchronously.
        let max_addr = current_task.maximum_valid_address().ok_or_else(|| errno!(EINVAL))?;
        let buffer_length = UserBuffer::cap_buffers_to_max_rw_count(max_addr, &mut buffers)?;
        checked_add_offset_and_length(offset, buffer_length)?;

        let eventfd = if flags & IOCB_FLAG_RESFD != 0 {
            let eventfd =
                current_task.files().get(FdNumber::from_raw(control_block.aio_resfd as i32))?;
            if eventfd.downcast_file::<EventFdFileObject>().is_none() {
                return error!(EINVAL);
            }
            Some(Arc::downgrade(&eventfd))
        } else {
            None
        };

        Ok(Self {
            file,
            op_type,
            buffers,
            buffer_length,
            offset,
            id: control_block.aio_data,
            iocb_addr,
            eventfd,
        })
    }

    fn into_sync_operation(self, mm: &Arc<MemoryManager>) -> IoOperation {
        let Self { file, op_type, buffers, offset, id, iocb_addr, eventfd, .. } = self;
        let op = match op_type {
            OpType::PRead | OpType::PReadV => {
                IoOperationType::Read { file: Arc::downgrade(&file), mm: Arc::clone(mm), buffers }
            }
            OpType::PWrite | OpType::PWriteV => {
                let buffer = UserBuffersInputBuffer::syscall_new(mm, buffers)
                    .and_then(|mut source| source.read_all())
                    .map(VecInputBuffer::from);
                IoOperationType::Write { file, buffer }
            }
        };
        IoOperation { op, offset, id, iocb_addr, eventfd }
    }

    /// Converts an async-capable operation into a sync-worker operation without reading user
    /// memory eagerly. Returns any displaced `FileHandle` so callers holding
    /// `AioPendingOperationsLock` can drop it after releasing the lock.
    fn into_deferred_sync_operation(
        self,
        mm: &Arc<MemoryManager>,
    ) -> (IoOperation, Option<FileHandle>) {
        let Self { file, op_type, buffers, offset, id, iocb_addr, eventfd, .. } = self;
        let (op, released_file) = match op_type {
            OpType::PRead | OpType::PReadV => (
                IoOperationType::Read { file: Arc::downgrade(&file), mm: Arc::clone(mm), buffers },
                Some(file),
            ),
            OpType::PWrite | OpType::PWriteV => {
                (IoOperationType::DeferredWrite { file, mm: Arc::clone(mm), buffers }, None)
            }
        };
        (IoOperation { op, offset, id, iocb_addr, eventfd }, released_file)
    }
}

enum IoOperationType {
    Read { file: WeakFileHandle, mm: Arc<MemoryManager>, buffers: UserBuffers },
    Write { file: FileHandle, buffer: Result<VecInputBuffer, Errno> },
    DeferredWrite { file: FileHandle, mm: Arc<MemoryManager>, buffers: UserBuffers },
}

struct IoOperation {
    op: IoOperationType,
    offset: usize,
    id: u64,
    iocb_addr: IocbPtr,
    eventfd: Option<WeakFileHandle>,
}

impl IoOperation {
    fn worker_type(&self) -> WorkerType {
        match &self.op {
            IoOperationType::Read { .. } => WorkerType::Read,
            IoOperationType::Write { .. } | IoOperationType::DeferredWrite { .. } => {
                WorkerType::Write
            }
        }
    }

    fn weak_file(&self) -> &WeakFileHandle {
        match &self.op {
            IoOperationType::Read { file, .. } => file,
            IoOperationType::Write { file, .. } | IoOperationType::DeferredWrite { file, .. } => {
                file.weak_handle()
            }
        }
    }

    fn is_deferred_write(&self) -> bool {
        matches!(self.op, IoOperationType::DeferredWrite { .. })
    }

    fn execute(&mut self, current_task: &CurrentTask) -> Option<Result<SyscallResult, Errno>> {
        let offset = self.offset;
        let result = match &mut self.op {
            IoOperationType::Read { file, mm, buffers } => {
                let Some(file) = file.upgrade() else {
                    // The FileHandle can close while async IO operations are ongoing.
                    // Ignore this operation when this happens.
                    return None;
                };
                Self::do_read(current_task, file, mm, std::mem::take(buffers), offset)
                    .map(Into::into)
            }
            IoOperationType::Write { file, buffer } => match buffer {
                Ok(input_buffer) => {
                    Self::do_write(current_task, file, offset, input_buffer).map(Into::into)
                }
                Err(errno) => Err(errno.clone()),
            },
            IoOperationType::DeferredWrite { file, mm, buffers } => {
                Self::do_deferred_write(current_task, file, mm, std::mem::take(buffers), offset)
                    .map(Into::into)
            }
        };
        Some(result)
    }

    fn complete(&self, result: Result<SyscallResult, Errno>) -> io_event {
        make_io_event(self.id, self.iocb_addr, result)
    }

    fn do_read(
        current_task: &CurrentTask,
        file: FileHandle,
        mm: &MemoryManager,
        buffers: UserBuffers,
        offset: usize,
    ) -> Result<usize, Errno> {
        let mut output_buffer = UserBuffersOutputBuffer::syscall_new(mm, buffers)?;
        if file.ops().is_seekable() {
            file.read_at(current_task, offset, &mut output_buffer)
        } else {
            file.read(current_task, &mut output_buffer)
        }
    }

    fn do_deferred_write(
        current_task: &CurrentTask,
        file: &FileHandle,
        mm: &MemoryManager,
        buffers: UserBuffers,
        offset: usize,
    ) -> Result<usize, Errno> {
        let mut input_buffer = UserBuffersInputBuffer::syscall_new(mm, buffers)?;
        Self::do_write(current_task, file, offset, &mut input_buffer)
    }

    fn do_write(
        current_task: &CurrentTask,
        file: &FileHandle,
        offset: usize,
        input_buffer: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        if file.ops().is_seekable() {
            file.write_at(current_task, offset, input_buffer)
        } else {
            file.write(current_task, input_buffer)
        }
    }
}

enum IoAction {
    Op(IoOperation),
    Stop,
}

enum AsyncSlotState {
    Submitting,
    Active(AsyncIoCanceler),
    /// An async read completion callback is currently writing into user buffers.
    Completing {
        thread_id: std::thread::ThreadId,
    },
    /// Cancellation was requested while `Submitting`. `emit_event` is true only for user
    /// `io_cancel` requests so silent teardown cancellations never enqueue an `io_event`.
    CancelRequested {
        emit_event: bool,
    },
}

type CanceledEvent = (io_event, Option<WeakFileHandle>);

enum SyncConversion {
    SpawnWorker(bool),
    Canceled(Option<CanceledEvent>),
}

enum FinishAsyncSlot {
    EmitResult,
    Canceled(CanceledEvent),
    Suppress,
}

struct ActiveAsyncOp {
    worker_type: WorkerType,
    id: u64,
    file: FileHandle,
    iocb_addr: IocbPtr,
    eventfd: Option<WeakFileHandle>,
    state: AsyncSlotState,
}

impl ActiveAsyncOp {
    fn cancel_and_release(self) -> CanceledEvent {
        let Self { id, iocb_addr, eventfd, file, state, .. } = self;
        if let AsyncSlotState::Active(canceler) = state {
            canceler.cancel();
        }
        drop(file);
        (make_io_event(id, iocb_addr, error!(ECANCELED)), eventfd)
    }

    fn detach_and_release(self) {
        // Dropping `AsyncIoCanceler` uninvoked detaches the accepted write so the backend can
        // finish draining it while `self.file` is released synchronously.
        if let AsyncSlotState::Active(canceler) = self.state {
            drop(canceler);
        }
        drop(self.file);
    }
}

enum ReserveAsyncOutcome {
    Reserved(u64, ValidatedIocb),
    EnqueuedSync { should_spawn: bool },
}

struct ActiveSyncWrite {
    file: WeakFileHandle,
    is_deferred: bool,
}

#[derive(Default)]
struct PendingOperations {
    is_stopped: bool,
    read_worker_spawned: bool,
    write_worker_spawned: bool,
    // Synchronous fallback read and write operations are queued to separate threads.
    // Non-blocking `FileOps::async_read` and `FileOps::async_write` operations are dispatched
    // directly during `io_submit` and tracked in `active_async_ops`.
    read_ops: VecDeque<IoOperation>,
    write_ops: VecDeque<IoOperation>,
    active_sync_read_file: Option<WeakFileHandle>,
    active_sync_write: Option<ActiveSyncWrite>,
    next_async_id: u64,
    active_async_ops: BTreeMap<u64, ActiveAsyncOp>,
    completing_read_waiters: Vec<Arc<zx::Event>>,
    active_read_task: Weak<Task>,
    active_write_task: Weak<Task>,
}

impl PendingOperations {
    fn ops_for(&mut self, worker_type: WorkerType) -> &mut VecDeque<IoOperation> {
        match worker_type {
            WorkerType::Read => &mut self.read_ops,
            WorkerType::Write => &mut self.write_ops,
        }
    }

    fn worker_spawned_mut(&mut self, worker_type: WorkerType) -> &mut bool {
        match worker_type {
            WorkerType::Read => &mut self.read_worker_spawned,
            WorkerType::Write => &mut self.write_worker_spawned,
        }
    }

    fn ops_len(&self) -> usize {
        self.read_ops.len()
            + self.write_ops.len()
            + usize::from(self.active_sync_read_file.is_some())
            + usize::from(self.active_sync_write.is_some())
            + self.active_async_ops.len()
    }

    fn has_pending_sync_op_for(&self, worker_type: WorkerType, file: &FileHandle) -> bool {
        let target = file.weak_handle();
        let (active, ops) = match worker_type {
            WorkerType::Read => (self.active_sync_read_file.as_ref(), &self.read_ops),
            WorkerType::Write => {
                (self.active_sync_write.as_ref().map(|w| &w.file), &self.write_ops)
            }
        };
        active.is_some_and(|w| Weak::ptr_eq(w, target))
            || ops.iter().any(|op| Weak::ptr_eq(op.weak_file(), target))
    }
}

struct OperationQueue {
    max_operations: usize,
    pending: LockDepMutex<PendingOperations, AioPendingOperationsLock>,
    read_waiters: WaitQueue,
    write_waiters: WaitQueue,
}

impl OperationQueue {
    fn new(max_operations: usize) -> Self {
        Self {
            max_operations,
            pending: Default::default(),
            read_waiters: Default::default(),
            write_waiters: Default::default(),
        }
    }

    fn waiters_for(&self, worker_type: WorkerType) -> &WaitQueue {
        match worker_type {
            WorkerType::Read => &self.read_waiters,
            WorkerType::Write => &self.write_waiters,
        }
    }

    /// Reserves an async slot when no fallback sync operations for `validated.file` are queued or
    /// in flight on `worker_type`, or atomically enqueues a deferred sync operation behind them to
    /// preserve per-file FIFO ordering.
    fn try_reserve_async_slot(
        &self,
        worker_type: WorkerType,
        validated: ValidatedIocb,
        mm: &Arc<MemoryManager>,
    ) -> Result<ReserveAsyncOutcome, Errno> {
        let (result, drop_file, drop_validated) = {
            let mut pending = self.pending.lock();
            if pending.is_stopped {
                (error!(EINVAL), None, Some(validated))
            } else if pending.ops_len() >= self.max_operations {
                (error!(EAGAIN), None, Some(validated))
            } else if pending.has_pending_sync_op_for(worker_type, &validated.file) {
                let (op, released_file) = validated.into_deferred_sync_operation(mm);
                pending.ops_for(worker_type).push_back(op);
                let should_spawn =
                    !std::mem::replace(pending.worker_spawned_mut(worker_type), true);
                (Ok(ReserveAsyncOutcome::EnqueuedSync { should_spawn }), released_file, None)
            } else {
                let async_id = pending.next_async_id;
                pending.next_async_id = pending.next_async_id.wrapping_add(1);
                pending.active_async_ops.insert(
                    async_id,
                    ActiveAsyncOp {
                        worker_type,
                        id: validated.id,
                        file: Arc::clone(&validated.file),
                        iocb_addr: validated.iocb_addr,
                        eventfd: validated.eventfd.clone(),
                        state: AsyncSlotState::Submitting,
                    },
                );
                (Ok(ReserveAsyncOutcome::Reserved(async_id, validated)), None, None)
            }
        };
        drop(drop_file);
        drop(drop_validated);
        if matches!(result, Ok(ReserveAsyncOutcome::EnqueuedSync { .. })) {
            self.waiters_for(worker_type).notify_unordered_count(1);
        }
        result
    }

    fn activate_async_slot(
        &self,
        async_id: u64,
        canceler: AsyncIoCanceler,
    ) -> Option<CanceledEvent> {
        enum Action {
            None,
            DropCanceler(AsyncIoCanceler),
            CancelNow(AsyncIoCanceler, ActiveAsyncOp, bool),
        }
        let action = {
            let mut pending = self.pending.lock();
            match pending.active_async_ops.entry(async_id) {
                Entry::Occupied(mut entry) => match entry.get().state {
                    AsyncSlotState::Submitting => {
                        entry.get_mut().state = AsyncSlotState::Active(canceler);
                        Action::None
                    }
                    AsyncSlotState::CancelRequested { emit_event } => {
                        let removed = entry.remove();
                        Action::CancelNow(canceler, removed, emit_event)
                    }
                    AsyncSlotState::Completing { .. } => Action::DropCanceler(canceler),
                    AsyncSlotState::Active(_) => unreachable!("async slot activated twice"),
                },
                // Already completed before `async_read` / `async_write` returned, or detached on
                // implicit `AioContext::drop` (`stop(false)`).
                Entry::Vacant(_) => Action::DropCanceler(canceler),
            }
        };
        match action {
            Action::None => None,
            Action::DropCanceler(canceler) => {
                drop(canceler);
                None
            }
            Action::CancelNow(canceler, mut removed, emit_event) => {
                removed.state = AsyncSlotState::Active(canceler);
                let canceled = removed.cancel_and_release();
                emit_event.then_some(canceled)
            }
        }
    }

    /// Atomically converts a reserved `Submitting` slot into a queued synchronous fallback
    /// operation when `FileOps::async_*` returns `Ok(None)`, preserving `ops_len()` without a gap.
    ///
    /// Returns `SyncConversion::Canceled(...)` if the slot was already marked `CancelRequested`
    /// (carrying the deferred `ECANCELED` event when requested by user `io_cancel`),
    /// `SyncConversion::SpawnWorker(should_spawn)` when queued for fallback execution, or
    /// `Err(EINVAL)` if the context was stopped concurrently.
    fn convert_unused_async_slot_to_sync(
        &self,
        async_id: u64,
        op: IoOperation,
    ) -> Result<SyncConversion, Errno> {
        let worker_type = op.worker_type();
        let (result, drop_active, drop_op) = {
            let mut pending = self.pending.lock();
            match pending.active_async_ops.remove(&async_id) {
                Some(mut active_op) => {
                    if let AsyncSlotState::CancelRequested { emit_event } = active_op.state {
                        let canceled = emit_event.then(|| {
                            (
                                make_io_event(active_op.id, active_op.iocb_addr, error!(ECANCELED)),
                                active_op.eventfd.take(),
                            )
                        });
                        (Ok(SyncConversion::Canceled(canceled)), Some(active_op), Some(op))
                    } else if pending.is_stopped {
                        (error!(EINVAL), Some(active_op), Some(op))
                    } else {
                        pending.ops_for(worker_type).push_back(op);
                        let should_spawn =
                            !std::mem::replace(pending.worker_spawned_mut(worker_type), true);
                        (Ok(SyncConversion::SpawnWorker(should_spawn)), Some(active_op), None)
                    }
                }
                None => (error!(EINVAL), None, Some(op)),
            }
        };
        drop(drop_active);
        drop(drop_op);
        if matches!(result, Ok(SyncConversion::SpawnWorker(_))) {
            self.waiters_for(worker_type).notify_unordered_count(1);
        }
        result
    }

    fn begin_async_read_completion(&self, async_id: u64) -> bool {
        let old_state = {
            let mut pending = self.pending.lock();
            if pending.is_stopped {
                return false;
            }
            let Some(op) = pending.active_async_ops.get_mut(&async_id) else {
                return false;
            };
            match op.state {
                AsyncSlotState::Submitting | AsyncSlotState::Active(_) => Some(std::mem::replace(
                    &mut op.state,
                    AsyncSlotState::Completing { thread_id: std::thread::current().id() },
                )),
                AsyncSlotState::CancelRequested { .. } | AsyncSlotState::Completing { .. } => None,
            }
        };
        let began = old_state.is_some();
        drop(old_state);
        began
    }

    fn finish_async_read_completion(&self, async_id: u64) -> (bool, Vec<Arc<zx::Event>>) {
        let (removed, should_emit, waiters) = {
            let mut pending = self.pending.lock();
            let removed = pending.active_async_ops.remove(&async_id);
            let should_emit = removed.is_some() && !pending.is_stopped;
            let waiters = std::mem::take(&mut pending.completing_read_waiters);
            (removed, should_emit, waiters)
        };
        drop(removed);
        (should_emit, waiters)
    }

    fn signal_completing_read_waiters(waiters: Vec<Arc<zx::Event>>) {
        for waiter in waiters {
            let _ = waiter.signal(zx::Signals::NONE, zx::Signals::USER_0);
        }
    }

    fn wait_for_completing_reads(&self) {
        let current_thread = std::thread::current().id();
        loop {
            let event = {
                let mut pending = self.pending.lock();
                let has_other_completing = pending.active_async_ops.values().any(|op| {
                    matches!(
                        op.state,
                        AsyncSlotState::Completing { thread_id } if thread_id != current_thread
                    )
                });
                if !has_other_completing {
                    return;
                }
                let event = Arc::new(zx::Event::create());
                pending.completing_read_waiters.push(Arc::clone(&event));
                event
            };
            let _ = event.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE);
        }
    }

    fn finish_async_slot(&self, async_id: u64, succeeded: bool) -> FinishAsyncSlot {
        let (removed, outcome) = {
            let mut pending = self.pending.lock();
            let mut removed = pending.active_async_ops.remove(&async_id);
            let outcome = match &mut removed {
                Some(op) => match op.state {
                    AsyncSlotState::CancelRequested { emit_event } => {
                        if !emit_event {
                            FinishAsyncSlot::Suppress
                        } else if succeeded {
                            FinishAsyncSlot::EmitResult
                        } else {
                            FinishAsyncSlot::Canceled((
                                make_io_event(op.id, op.iocb_addr, error!(ECANCELED)),
                                op.eventfd.take(),
                            ))
                        }
                    }
                    _ if !pending.is_stopped => FinishAsyncSlot::EmitResult,
                    _ => FinishAsyncSlot::Suppress,
                },
                None => FinishAsyncSlot::Suppress,
            };
            (removed, outcome)
        };
        drop(removed);
        outcome
    }

    /// Enqueues a fallback synchronous operation, returning `Ok(true)` if the corresponding
    /// background worker thread must be spawned for the first time.
    fn enqueue(&self, op: IoOperation) -> Result<bool, Errno> {
        let worker_type = op.worker_type();
        let should_spawn = {
            let mut pending = self.pending.lock();
            if pending.is_stopped {
                return error!(EINVAL);
            }
            if pending.ops_len() >= self.max_operations {
                return error!(EAGAIN);
            }
            pending.ops_for(worker_type).push_back(op);
            !std::mem::replace(pending.worker_spawned_mut(worker_type), true)
        };
        self.waiters_for(worker_type).notify_unordered_count(1);
        Ok(should_spawn)
    }

    fn stop(&self, cancel_writes: bool) -> (bool, bool) {
        let (read_ops, write_ops, async_ops, read_task, write_task, wait_read, wait_write) = {
            let mut pending = self.pending.lock();
            pending.is_stopped = true;
            let read_ops = std::mem::take(&mut pending.read_ops);
            let write_ops = if cancel_writes {
                std::mem::take(&mut pending.write_ops)
            } else {
                // Cancel queued `DeferredWrite` fallbacks on implicit teardown too: they hold a
                // strong `FileHandle` and `Arc<MemoryManager>` and may block on the endpoint file
                // closing (which waits for `AioContext::drop`), whereas eager-snapshot `Write`
                // operations for non-async files continue draining.
                let mut retained = VecDeque::new();
                let mut canceled = VecDeque::new();
                for op in std::mem::take(&mut pending.write_ops) {
                    if op.is_deferred_write() {
                        canceled.push_back(op);
                    } else {
                        retained.push_back(op);
                    }
                }
                pending.write_ops = retained;
                canceled
            };
            let mut retained_async = BTreeMap::new();
            let mut extracted_async = Vec::new();
            for (async_id, mut op) in std::mem::take(&mut pending.active_async_ops) {
                let should_cancel = cancel_writes || op.worker_type == WorkerType::Read;
                match op.state {
                    AsyncSlotState::CancelRequested { .. } | AsyncSlotState::Completing { .. } => {
                        retained_async.insert(async_id, op);
                    }
                    AsyncSlotState::Submitting if should_cancel => {
                        // Keep the slot marked `CancelRequested` until `activate_async_slot` runs
                        // so the canceler returned by the in-flight `submit` is invoked
                        // immediately without emitting an `io_event`.
                        op.state = AsyncSlotState::CancelRequested { emit_event: false };
                        retained_async.insert(async_id, op);
                    }
                    _ => {
                        extracted_async.push(op);
                    }
                }
            }
            pending.active_async_ops = retained_async;
            let read_task = std::mem::take(&mut pending.active_read_task).upgrade();
            if let Some(task) = read_task.as_ref() {
                task.write().set_flags(TaskFlags::WORK_CANCELLED, true);
                task.interrupt();
            }
            let write_task = if cancel_writes
                || pending.active_sync_write.as_ref().is_some_and(|w| w.is_deferred)
            {
                let task = std::mem::take(&mut pending.active_write_task).upgrade();
                if let Some(task) = task.as_ref() {
                    task.write().set_flags(TaskFlags::WORK_CANCELLED, true);
                    task.interrupt();
                }
                task
            } else {
                None
            };
            (
                read_ops,
                write_ops,
                extracted_async,
                read_task,
                write_task,
                pending.read_worker_spawned,
                pending.write_worker_spawned,
            )
        };
        drop(read_task);
        drop(write_task);
        for op in async_ops {
            if cancel_writes || op.worker_type == WorkerType::Read {
                op.cancel_and_release();
            } else {
                op.detach_and_release();
            }
        }
        drop(read_ops);
        drop(write_ops);
        self.read_waiters.notify_all();
        self.write_waiters.notify_all();
        (wait_read, wait_write)
    }

    fn finish_active_sync_op(&self, current_task: &CurrentTask, worker_type: WorkerType) -> bool {
        let (should_emit, drop_file, drop_task) = {
            let mut pending = self.pending.lock();
            let (drop_file, drop_task) = match worker_type {
                WorkerType::Read => (
                    pending.active_sync_read_file.take(),
                    std::mem::take(&mut pending.active_read_task),
                ),
                WorkerType::Write => (
                    pending.active_sync_write.take().map(|w| w.file),
                    std::mem::take(&mut pending.active_write_task),
                ),
            };
            let mut task_state = current_task.write();
            let was_cancelled = task_state.base.flags().contains(TaskFlags::WORK_CANCELLED);
            task_state.set_flags(TaskFlags::WORK_CANCELLED, false);
            (!was_cancelled, drop_file, drop_task)
        };
        drop(drop_file);
        drop(drop_task);
        should_emit
    }

    fn dequeue(&self, current_task: &CurrentTask, worker_type: WorkerType) -> Option<IoAction> {
        let mut pending = self.pending.lock();
        match worker_type {
            WorkerType::Read => {
                if pending.is_stopped {
                    return Some(IoAction::Stop);
                }
                if let Some(op) = pending.read_ops.pop_front() {
                    debug_assert!(pending.active_sync_read_file.is_none());
                    pending.active_sync_read_file = Some(op.weak_file().clone());
                    pending.active_read_task = current_task.weak_task();
                    Some(IoAction::Op(op))
                } else {
                    None
                }
            }
            WorkerType::Write => {
                if let Some(op) = pending.write_ops.pop_front() {
                    debug_assert!(pending.active_sync_write.is_none());
                    pending.active_sync_write = Some(ActiveSyncWrite {
                        file: op.weak_file().clone(),
                        is_deferred: op.is_deferred_write(),
                    });
                    pending.active_write_task = current_task.weak_task();
                    return Some(IoAction::Op(op));
                }
                if pending.is_stopped {
                    return Some(IoAction::Stop);
                }
                None
            }
        }
    }

    fn remove(
        &self,
        worker_type: WorkerType,
        iocb_addr: IocbPtr,
    ) -> Result<Option<CanceledEvent>, Errno> {
        enum RemovedOp {
            Queued(IoOperation),
            Async(ActiveAsyncOp),
            MarkedCancelRequested,
        }
        let removed = {
            let mut pending = self.pending.lock();
            if pending.is_stopped {
                return error!(EINVAL);
            }
            let queued = pending
                .ops_for(worker_type)
                .iter()
                .position(|value| value.iocb_addr.addr() == iocb_addr.addr())
                .and_then(|idx| pending.ops_for(worker_type).remove(idx));
            if let Some(op) = queued {
                RemovedOp::Queued(op)
            } else {
                let mut saw_completing = false;
                let matching_id = pending.active_async_ops.iter().find_map(|(&id, op)| {
                    if op.worker_type != worker_type || op.iocb_addr.addr() != iocb_addr.addr() {
                        return None;
                    }
                    match op.state {
                        AsyncSlotState::CancelRequested { .. } => None,
                        AsyncSlotState::Completing { .. } => {
                            saw_completing = true;
                            None
                        }
                        AsyncSlotState::Submitting | AsyncSlotState::Active(_) => Some(id),
                    }
                });
                let Some(async_id) = matching_id else {
                    return if saw_completing { error!(EAGAIN) } else { error!(EINVAL) };
                };
                match pending.active_async_ops.entry(async_id) {
                    Entry::Occupied(mut entry) => {
                        if matches!(entry.get().state, AsyncSlotState::Submitting) {
                            entry.get_mut().state =
                                AsyncSlotState::CancelRequested { emit_event: true };
                            RemovedOp::MarkedCancelRequested
                        } else {
                            RemovedOp::Async(entry.remove())
                        }
                    }
                    Entry::Vacant(_) => return error!(EINVAL),
                }
            }
        };
        // Queued and active async operations release their resources before returning the
        // `ECANCELED` event to enqueue. Slots still in `Submitting` defer emission until
        // `activate_async_slot`, `convert_unused_async_slot_to_sync`, or `finish_async_slot`
        // finishes canceling and releasing the slot.
        match removed {
            RemovedOp::Queued(mut op) => {
                let eventfd = op.eventfd.take();
                let event = op.complete(error!(ECANCELED));
                drop(op);
                Ok(Some((event, eventfd)))
            }
            RemovedOp::Async(op) => Ok(Some(op.cancel_and_release())),
            RemovedOp::MarkedCancelRequested => Ok(None),
        }
    }

    fn block_until_dequeue(
        &self,
        current_task: &CurrentTask,
        worker_type: WorkerType,
    ) -> Result<IoAction, Errno> {
        if let Some(action) = self.dequeue(current_task, worker_type) {
            return Ok(action);
        }
        loop {
            let event = InterruptibleEvent::new();
            let (mut waiter, guard) = SimpleWaiter::new(&event);
            self.waiters_for(worker_type).wait_async_simple(&mut waiter);
            if let Some(action) = self.dequeue(current_task, worker_type) {
                return Ok(action);
            }
            current_task.reset_signal_state_if_flagged();
            match current_task.block_until(guard, zx::MonotonicInstant::INFINITE) {
                Err(err) if err == EINTR => continue,
                result => result?,
            }
        }
    }
}

#[derive(Default)]
struct ResultQueue {
    waiters: WaitQueue,
    events: LockDepMutex<VecDeque<io_event>, AioEventsLock>,
}

impl ResultQueue {
    fn enqueue(&self, event: io_event) {
        self.events.lock().push_back(event);
        self.waiters.notify_unordered_count(1);
    }

    fn dequeue(&self, limit: usize) -> Vec<io_event> {
        let mut events = self.events.lock();
        let len = std::cmp::min(events.len(), limit);
        events.drain(..len).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::{
        DesiredAddress, MappingName, MappingOptions, MemoryAccessor, PAGE_SIZE, ProtectionFlags,
    };
    use crate::signals::{SignalInfo, send_standard_signal};
    use crate::task::Waiter;
    use crate::testing::{map_memory, spawn_kernel_and_run};
    use crate::vfs::eventfd::{EventFdType, new_eventfd};
    use crate::vfs::pipe::new_pipe;
    use crate::vfs::{
        Anon, FdFlags, FileObject, FileObjectState, FileOps, OutputBuffer, VecOutputBuffer,
        fileops_impl_dataless, fileops_impl_noop_sync, fileops_impl_seekless, with_iovec_segments,
    };
    use futures::StreamExt;
    use starnix_sync::{Mutex, PipeLock};
    use starnix_uapi::errors::EPIPE;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::signals::{SIGPIPE, SigSet};
    use starnix_uapi::user_address::{UserAddress, UserRef};
    use starnix_uapi::{CLONE_SIGHAND, CLONE_THREAD, CLONE_VM, MADV_DONTFORK};
    use zerocopy::IntoBytes;

    struct TestSinkFile {
        written: Arc<Mutex<Vec<u8>>>,
    }

    impl FileOps for TestSinkFile {
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            error!(EINVAL)
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            let bytes = data.read_all()?;
            let len = bytes.len();
            self.written.lock().extend_from_slice(&bytes);
            Ok(len)
        }
    }

    struct TestBlockedReadFile {
        read_started: Arc<zx::Event>,
        file_released: Arc<zx::Event>,
    }

    impl Drop for TestBlockedReadFile {
        fn drop(&mut self) {
            let _ = self.file_released.signal(zx::Signals::NONE, zx::Signals::USER_0);
        }
    }

    impl FileOps for TestBlockedReadFile {
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn read(
            &self,
            _file: &FileObject,
            current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            let _ = self.read_started.signal(zx::Signals::NONE, zx::Signals::USER_0);
            let waiter = Waiter::new();
            waiter.wait(current_task)?;
            unreachable!("blocked read should be interrupted on context drop");
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            error!(EINVAL)
        }
    }

    struct TestGatedReadFile {
        unblock: Arc<zx::Event>,
        payload: Vec<u8>,
    }

    impl FileOps for TestGatedReadFile {
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            self.unblock
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .map_err(|_| errno!(EINTR))?;
            data.write(&self.payload)
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            error!(EINVAL)
        }
    }

    struct TestCloseSignalFile {
        closed: Arc<zx::Event>,
    }

    impl FileOps for TestCloseSignalFile {
        fileops_impl_dataless!();
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn close(self: Box<Self>, _file: &FileObjectState, _current_task: &CurrentTask) {
            let _ = self.closed.signal(zx::Signals::NONE, zx::Signals::USER_0);
        }
    }

    struct TestBlockedWriteFile {
        write_started: Arc<zx::Event>,
        unblock: Arc<zx::Event>,
    }

    impl FileOps for TestBlockedWriteFile {
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            error!(EINVAL)
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            let _ = self.write_started.signal(zx::Signals::NONE, zx::Signals::USER_0);
            self.unblock
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .map_err(|_| errno!(EINTR))?;
            Ok(data.read_all()?.len())
        }
    }

    struct BlockedReadAio {
        ctx_id: aio_context_t,
        weak_file: WeakFileHandle,
        file_released: Arc<zx::Event>,
    }

    fn submit_blocked_read(current_task: &CurrentTask) -> BlockedReadAio {
        let user_buf = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let iocb_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let iocb_ref = IocbPtr::new(iocb_addr);

        let read_started = Arc::new(zx::Event::create());
        let file_released = Arc::new(zx::Event::create());
        let read_file = Anon::new_private_file(
            current_task,
            Box::new(TestBlockedReadFile {
                read_started: Arc::clone(&read_started),
                file_released: Arc::clone(&file_released),
            }),
            OpenFlags::RDONLY,
            "[test-blocked-read]",
        );
        let weak_file = Arc::downgrade(&read_file);
        let read_fd = current_task.add_file(read_file, FdFlags::empty()).expect("add file");

        let cb = iocb {
            aio_fildes: read_fd.raw() as u32,
            aio_lio_opcode: IOCB_CMD_PREAD as u16,
            aio_buf: user_buf.ptr() as u64,
            aio_nbytes: 64,
            aio_offset: 0,
            aio_data: 0x5678,
            ..Default::default()
        };

        let ctx_id = AioContext::create(current_task, 16).expect("create aio context");
        let aio_ctx =
            current_task.mm().expect("mm").get_aio_context(ctx_id.into()).expect("get aio context");
        aio_ctx.submit(current_task, cb, iocb_ref).expect("submit read op");
        std::mem::drop(aio_ctx);

        // Wait until the read worker has upgraded its `WeakFileHandle` and entered `read()`.
        read_started
            .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
            .expect("read started");

        current_task.files().close(read_fd).expect("close read fd");
        current_task.trigger_delayed_releaser();

        BlockedReadAio { ctx_id, weak_file, file_released }
    }

    #[::fuchsia::test]
    async fn test_pwrite_completes_after_fd_closed_and_buffer_unmapped() {
        spawn_kernel_and_run(async |current_task| {
            let header = b"A_WRTE_HEADER:";
            let payload = b"restarting adbd as root\n";
            let user_buf = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(user_buf, header).expect("write header");
            let payload_buf = (user_buf + header.len()).expect("payload addr");
            current_task.write_memory(payload_buf, payload).expect("write user payload");

            let iocb_addr1 = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_ref1 = IocbPtr::new(iocb_addr1);
            let iocb_addr2 = (iocb_addr1 + std::mem::size_of::<iocb>()).expect("iocb2 addr");
            let iocb_ref2 = IocbPtr::new(iocb_addr2);

            let written = Arc::new(Mutex::new(Vec::new()));
            let write_file = Anon::new_private_file(
                current_task,
                Box::new(TestSinkFile { written: Arc::clone(&written) }),
                OpenFlags::WRONLY,
                "[test-sink]",
            );
            let write_fd = current_task.add_file(write_file, FdFlags::empty()).expect("add file");

            let cb1 = iocb {
                aio_fildes: write_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: user_buf.ptr() as u64,
                aio_nbytes: header.len() as u64,
                aio_offset: 0,
                aio_data: 0x1234,
                ..Default::default()
            };
            let cb2 = iocb {
                aio_fildes: write_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: payload_buf.ptr() as u64,
                aio_nbytes: payload.len() as u64,
                aio_offset: 0,
                aio_data: 0x1235,
                ..Default::default()
            };

            let ctx_id = AioContext::create(current_task, 16).expect("create aio context");
            let aio_ctx = current_task
                .mm()
                .expect("mm")
                .get_aio_context(ctx_id.into())
                .expect("get aio context");
            aio_ctx.submit(current_task, cb1, iocb_ref1).expect("submit header op");
            aio_ctx.submit(current_task, cb2, iocb_ref2).expect("submit payload op");

            // Simulate adbd exiting immediately after io_submit returns: close the FD table entry,
            // unmap userspace buffers, and stop the AIO context before waiting for background writes.
            current_task.files().close(write_fd).expect("close write fd");
            current_task
                .mm()
                .expect("mm")
                .unmap(user_buf, (*PAGE_SIZE) as usize)
                .expect("unmap user buf");
            aio_ctx.inner.stop(false);

            let mut expected = Vec::new();
            expected.extend_from_slice(header);
            expected.extend_from_slice(payload);
            assert_eq!(written.lock().as_slice(), expected.as_slice());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_drop_cancels_blocked_read_and_releases_file() {
        spawn_kernel_and_run(async |current_task| {
            let BlockedReadAio { ctx_id, weak_file, file_released } =
                submit_blocked_read(current_task);
            assert!(
                weak_file.upgrade().is_some(),
                "blocked read worker should hold strong FileHandle before context teardown"
            );

            let aio_ctx = current_task
                .mm()
                .expect("mm")
                .destroy_aio_context(ctx_id.into())
                .expect("destroy aio context");
            std::mem::drop(aio_ctx);

            file_released
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                .expect("read file released synchronously before context drop returns");

            assert!(
                weak_file.upgrade().is_none(),
                "tearing down AioContext must interrupt blocked read and release FileHandle"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_process_exit_cancels_blocked_read_without_io_destroy() {
        spawn_kernel_and_run(async |current_task| {
            let child_task = current_task.clone_task_for_test(0, None);
            let weak_child_mm = Arc::downgrade(child_task.mm().expect("child mm"));

            let user_buf = map_memory(&child_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_addr = map_memory(&child_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_ref = IocbPtr::new(iocb_addr);

            let read_started = Arc::new(zx::Event::create());
            let file_released = Arc::new(zx::Event::create());
            let read_file = Anon::new_private_file(
                &child_task,
                Box::new(TestBlockedReadFile {
                    read_started: Arc::clone(&read_started),
                    file_released: Arc::clone(&file_released),
                }),
                OpenFlags::RDONLY,
                "[test-exit-blocked-read]",
            );
            let weak_read_file = Arc::downgrade(&read_file);
            let read_fd = child_task.add_file(read_file, FdFlags::empty()).expect("add file");

            let cb = iocb {
                aio_fildes: read_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: user_buf.ptr() as u64,
                aio_nbytes: 64,
                aio_offset: 0,
                aio_data: 0x5679,
                ..Default::default()
            };

            let ctx_id = AioContext::create(&child_task, 16).expect("create aio context");
            let aio_ctx = child_task
                .mm()
                .expect("child mm")
                .get_aio_context(ctx_id.into())
                .expect("get aio context");
            aio_ctx.submit(&child_task, cb, iocb_ref).expect("submit read op");
            std::mem::drop(aio_ctx);

            // Wait until the read worker has entered the blocking `read()` call.
            read_started
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("read started");

            // Drop the child task without calling `destroy_aio_context` (matching process exit via
            // `SIGKILL`). `SharedMemoryManager` tears down mapped `AioContext`s synchronously on
            // last user exit, interrupting the blocked read worker and releasing `read_file` and
            // the worker's `Arc<MemoryManager>`.
            std::mem::drop(child_task);

            assert!(
                weak_child_mm.upgrade().is_none(),
                "task exit must tear down AioContext and release the read worker's Arc<MemoryManager>"
            );
            file_released
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                .expect("read file released synchronously on task exit");
            assert!(
                weak_read_file.upgrade().is_none(),
                "task exit must release FileHandle held by blocked AIO read"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_pread_completes_after_submitting_thread_exits() {
        spawn_kernel_and_run(async |current_task| {
            let payload = b"pread-after-submitting-thread-exit";
            let user_buf = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_ref = IocbPtr::new(iocb_addr);

            let unblock = Arc::new(zx::Event::create());
            let read_file = Anon::new_private_file(
                current_task,
                Box::new(TestGatedReadFile {
                    unblock: Arc::clone(&unblock),
                    payload: payload.to_vec(),
                }),
                OpenFlags::RDONLY,
                "[test-gated-pread]",
            );
            let read_fd = current_task.add_file(read_file, FdFlags::empty()).expect("add file");

            let cb = iocb {
                aio_fildes: read_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: user_buf.ptr() as u64,
                aio_nbytes: payload.len() as u64,
                aio_offset: 0,
                aio_data: 0x9abc,
                ..Default::default()
            };

            let ctx_id = AioContext::create(current_task, 16).expect("create aio context");
            let aio_ctx = current_task
                .mm()
                .expect("mm")
                .get_aio_context(ctx_id.into())
                .expect("get aio context");

            let submitting_thread = current_task
                .clone_task_for_test((CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64, None);
            let weak_submitting_task = Arc::downgrade(&submitting_thread.task);
            aio_ctx.submit(&submitting_thread, cb, iocb_ref).expect("submit pread op");
            std::mem::drop(submitting_thread);
            assert!(
                weak_submitting_task.upgrade().is_none(),
                "submitting thread Task should be dropped before read completes"
            );

            unblock.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("signal unblock");
            let events = aio_ctx
                .get_events(current_task, 1, 1, zx::MonotonicInstant::INFINITE)
                .expect("get_events");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].data, 0x9abc);
            assert_eq!(events[0].res, payload.len() as i64);

            let read_bytes =
                current_task.read_memory_to_vec(user_buf, payload.len()).expect("read user_buf");
            assert_eq!(read_bytes.as_slice(), payload);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_preadv_completes_after_submitting_thread_exits() {
        spawn_kernel_and_run(async |current_task| {
            let part1 = b"preadv-part1:";
            let part2 = b"preadv-part2";
            let mut payload = Vec::new();
            payload.extend_from_slice(part1);
            payload.extend_from_slice(part2);

            let part1_buf = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let part2_buf = (part1_buf + part1.len()).expect("part2_buf addr");

            let iovec_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let iovecs = [
                UserBuffer { address: part1_buf, length: part1.len() },
                UserBuffer { address: part2_buf, length: part2.len() },
            ];
            current_task
                .write_objects(UserRef::new(iovec_addr), &iovecs)
                .expect("write iovecs to user memory");

            let iocb_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_ref = IocbPtr::new(iocb_addr);

            let unblock = Arc::new(zx::Event::create());
            let read_file = Anon::new_private_file(
                current_task,
                Box::new(TestGatedReadFile {
                    unblock: Arc::clone(&unblock),
                    payload: payload.clone(),
                }),
                OpenFlags::RDONLY,
                "[test-gated-preadv]",
            );
            let read_fd = current_task.add_file(read_file, FdFlags::empty()).expect("add file");

            let cb = iocb {
                aio_fildes: read_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREADV as u16,
                aio_buf: iovec_addr.ptr() as u64,
                aio_nbytes: iovecs.len() as u64,
                aio_offset: 0,
                aio_data: 0x9abd,
                ..Default::default()
            };

            let ctx_id = AioContext::create(current_task, 16).expect("create aio context");
            let aio_ctx = current_task
                .mm()
                .expect("mm")
                .get_aio_context(ctx_id.into())
                .expect("get aio context");

            let submitting_thread = current_task
                .clone_task_for_test((CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64, None);
            let weak_submitting_task = Arc::downgrade(&submitting_thread.task);
            aio_ctx.submit(&submitting_thread, cb, iocb_ref).expect("submit preadv op");
            std::mem::drop(submitting_thread);
            assert!(
                weak_submitting_task.upgrade().is_none(),
                "submitting thread Task should be dropped before read completes"
            );

            unblock.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("signal unblock");
            let events = aio_ctx
                .get_events(current_task, 1, 1, zx::MonotonicInstant::INFINITE)
                .expect("get_events");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].data, 0x9abd);
            assert_eq!(events[0].res, payload.len() as i64);

            let read_part1 =
                current_task.read_memory_to_vec(part1_buf, part1.len()).expect("read part1_buf");
            assert_eq!(read_part1.as_slice(), part1);

            let read_part2 =
                current_task.read_memory_to_vec(part2_buf, part2.len()).expect("read part2_buf");
            assert_eq!(read_part2.as_slice(), part2);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exit_aio_runs_on_last_user_exit_with_external_mm_ref() {
        spawn_kernel_and_run(async |current_task| {
            let child_task = current_task.clone_task_for_test(0, None);
            let external_mm_ref = Arc::clone(child_task.mm().expect("child mm"));
            let weak_mm = Arc::downgrade(&external_mm_ref);
            let BlockedReadAio { ctx_id, weak_file, file_released } =
                submit_blocked_read(&child_task);

            // Exit the child while `external_mm_ref` keeps `MemoryManager` alive. `exit_aio()`
            // must still unmap and drop the `AioContext`, interrupting the blocked read worker.
            std::mem::drop(child_task);

            file_released
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                .expect("exit_aio should cancel blocked read synchronously on last user exit");
            assert!(
                weak_file.upgrade().is_none(),
                "exit_aio should release blocked read FileHandle"
            );
            assert!(
                external_mm_ref.get_aio_context(ctx_id.into()).is_none(),
                "exit_aio should unmap AioContext from MemoryManager"
            );
            assert_eq!(weak_mm.strong_count(), 1);
            std::mem::drop(external_mm_ref);
            assert!(weak_mm.upgrade().is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exit_aio_flushes_dropped_fds_before_waiting_for_blocked_write() {
        spawn_kernel_and_run(async |current_task| {
            let child_task = current_task.clone_task_for_test(0, None);
            let external_mm_ref = Arc::clone(child_task.mm().expect("child mm"));

            let payload = b"blocked-aio-write";
            let user_buf = map_memory(&child_task, UserAddress::default(), *PAGE_SIZE);
            external_mm_ref.write_memory(user_buf, payload).expect("write payload");
            let iocb_addr = map_memory(&child_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_ref = IocbPtr::new(iocb_addr);

            let write_started = Arc::new(zx::Event::create());
            let peer_closed = Arc::new(zx::Event::create());

            // Keep the companion FD open in `child_task`'s FdTable so it is only released once
            // `CurrentTask::exit` drops `files` and flushes the delayed releaser.
            let peer_file = Anon::new_private_file(
                &child_task,
                Box::new(TestCloseSignalFile { closed: Arc::clone(&peer_closed) }),
                OpenFlags::RDONLY,
                "[test-close-signal]",
            );
            let weak_peer_file = Arc::downgrade(&peer_file);
            let _peer_fd = child_task.add_file(peer_file, FdFlags::empty()).expect("add peer file");

            let write_file = Anon::new_private_file(
                &child_task,
                Box::new(TestBlockedWriteFile {
                    write_started: Arc::clone(&write_started),
                    unblock: Arc::clone(&peer_closed),
                }),
                OpenFlags::WRONLY,
                "[test-blocked-write]",
            );
            let write_fd =
                child_task.add_file(write_file, FdFlags::empty()).expect("add write file");

            let cb = iocb {
                aio_fildes: write_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: user_buf.ptr() as u64,
                aio_nbytes: payload.len() as u64,
                aio_offset: 0,
                aio_data: 0x2468,
                ..Default::default()
            };

            let ctx_id = AioContext::create(&child_task, 16).expect("create aio context");
            let aio_ctx = external_mm_ref.get_aio_context(ctx_id.into()).expect("get aio context");
            aio_ctx.submit(&child_task, cb, iocb_ref).expect("submit write op");
            std::mem::drop(aio_ctx);

            // Wait until the write worker is blocked inside `write()`, waiting for `peer_closed`.
            write_started
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("write started");
            assert_eq!(
                peer_closed
                    .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                    .to_result(),
                Err(zx::Status::TIMED_OUT),
                "peer FD must remain open until child exits"
            );
            assert!(
                weak_peer_file.upgrade().is_some(),
                "peer FileHandle should stay alive in child FdTable until exit"
            );

            // Exit the child while `external_mm_ref` keeps `MemoryManager` alive.
            // `update_for_exit` must flush the delayed releaser (running
            // `TestCloseSignalFile::close`) before `exit_aio()` waits on the write worker.
            std::mem::drop(child_task);

            peer_closed
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                .expect("peer FD should be closed before exit_aio waits on blocked write");
            assert!(
                weak_peer_file.upgrade().is_none(),
                "peer FileHandle should be released before exit_aio returns"
            );
            assert!(
                external_mm_ref.get_aio_context(ctx_id.into()).is_none(),
                "exit_aio should unmap AioContext from MemoryManager"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_clone_vm_propagates_aio_context_teardown_on_exit_with_external_mm_ref() {
        spawn_kernel_and_run(async |current_task| {
            let BlockedReadAio { ctx_id, weak_file, file_released } =
                submit_blocked_read(current_task);

            let child_task = current_task.clone_task_for_test(CLONE_VM as u64, None);
            let child_external_mm_ref = Arc::clone(child_task.mm().expect("child mm"));
            let weak_child_mm = Arc::downgrade(&child_external_mm_ref);
            assert!(
                !Arc::ptr_eq(&child_external_mm_ref, current_task.mm().expect("parent mm")),
                "CLONE_VM without CLONE_THREAD should snapshot into a distinct MemoryManager"
            );
            assert!(
                child_external_mm_ref.get_aio_context(ctx_id.into()).is_some(),
                "CLONE_VM child should inherit parent AioContext mapping"
            );

            // Destroy the parent's mapping so only the CLONE_VM child references the AioContext.
            let parent_aio_ctx = current_task
                .mm()
                .expect("parent mm")
                .destroy_aio_context(ctx_id.into())
                .expect("destroy parent aio context");
            std::mem::drop(parent_aio_ctx);
            assert!(
                weak_file.upgrade().is_some(),
                "AioContext should remain active while CLONE_VM child still maps it"
            );

            // Exit the child while `child_external_mm_ref` keeps its `MemoryManager` alive.
            // `exit_aio()` must still run synchronously on child exit and tear down the inherited
            // AioContext.
            std::mem::drop(child_task);

            file_released
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                .expect("CLONE_VM child exit_aio should cancel blocked read synchronously");
            assert!(
                weak_file.upgrade().is_none(),
                "CLONE_VM child exit_aio should release blocked read FileHandle"
            );
            assert!(
                child_external_mm_ref.get_aio_context(ctx_id.into()).is_none(),
                "CLONE_VM child exit_aio should unmap inherited AioContext"
            );
            assert_eq!(weak_child_mm.strong_count(), 1);
            std::mem::drop(child_external_mm_ref);
            assert!(weak_child_mm.upgrade().is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exit_aio_preserves_context_until_last_thread_exits() {
        spawn_kernel_and_run(async |current_task| {
            let child_task = current_task.clone_task_for_test(0, None);
            let external_mm_ref = Arc::clone(child_task.mm().expect("child mm"));
            let ctx_id = AioContext::create(&child_task, 8).expect("create aio context");

            let sibling_thread = child_task
                .clone_task_for_test((CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64, None);
            assert!(Arc::ptr_eq(sibling_thread.mm().expect("sibling mm"), &external_mm_ref));

            // Exiting one thread of a multi-threaded process must preserve mapped AIO contexts.
            std::mem::drop(sibling_thread);
            assert!(
                external_mm_ref.get_aio_context(ctx_id.into()).is_some(),
                "AioContext must remain mapped while another thread shares MemoryManager"
            );

            // Exiting the final thread must unmap and tear down the AIO context.
            std::mem::drop(child_task);
            assert!(
                external_mm_ref.get_aio_context(ctx_id.into()).is_none(),
                "AioContext must be torn down once the last thread exits"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fork_does_not_inherit_aio_context() {
        spawn_kernel_and_run(async |current_task| {
            let ctx_id = AioContext::create(current_task, 8).expect("create aio context");
            let ctx_addr = UserAddress::from(ctx_id);
            let sentinel = b"aio-ring-sentinel";
            let sentinel_addr = (ctx_addr + 64usize).expect("sentinel addr");
            current_task.write_memory(sentinel_addr, sentinel).expect("write sentinel");

            let forked_child = current_task.clone_task_for_test(0, None);
            let forked_child_mm = forked_child.mm().expect("child mm");
            assert!(
                forked_child_mm.get_aio_context(ctx_addr).is_none(),
                "forked child must not inherit parent AioContext ownership"
            );
            let child_bytes = forked_child_mm
                .read_memory_to_vec(sentinel_addr, sentinel.len())
                .expect("ring VMA should remain mapped as a regular mapping in forked child");
            assert_eq!(child_bytes.as_slice(), sentinel);
            std::mem::drop(forked_child);

            // Setting `MADV_DONTFORK` omits the mapping in the child and zeroes its
            // `PrivateAnonymous` backing pages so remapping the same address yields zeroes.
            current_task
                .mm()
                .expect("parent mm")
                .madvise(current_task, ctx_addr, *PAGE_SIZE as usize, MADV_DONTFORK)
                .expect("madvise MADV_DONTFORK on AIO ring");
            let dontfork_child = current_task.clone_task_for_test(0, None);
            let dontfork_child_mm = dontfork_child.mm().expect("child mm");
            assert!(dontfork_child_mm.get_aio_context(ctx_addr).is_none());
            assert_eq!(
                dontfork_child_mm.read_memory_to_vec(sentinel_addr, sentinel.len()),
                error!(EFAULT),
                "MADV_DONTFORK AIO ring must not be mapped in child"
            );
            let remapped = dontfork_child_mm
                .map_anonymous(
                    DesiredAddress::Fixed(ctx_addr),
                    *PAGE_SIZE as usize,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS,
                    MappingName::None,
                )
                .expect("remap MADV_DONTFORK AIO ring address in child");
            assert_eq!(remapped, ctx_addr);
            let zeroed = dontfork_child_mm
                .read_memory_to_vec(sentinel_addr, sentinel.len())
                .expect("read remapped page");
            assert!(zeroed.iter().all(|&b| b == 0), "remapped DONTFORK page must be zeroed");
            std::mem::drop(dontfork_child);

            assert!(
                current_task.mm().expect("parent mm").get_aio_context(ctx_addr).is_some(),
                "parent AioContext must remain mapped after forked children exit"
            );
            let aio_ctx = current_task
                .mm()
                .expect("parent mm")
                .destroy_aio_context(ctx_addr)
                .expect("destroy parent aio context");
            std::mem::drop(aio_ctx);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_pread_and_preadv_on_remote_vmo_file() {
        spawn_kernel_and_run(async |current_task| {
            let vmo = zx::Vmo::create(4096).expect("create vmo");
            let content = b"remote-vmo-aio-direct-read-payload";
            vmo.write(content, 64).expect("write vmo");
            vmo.set_content_size(&(64 + content.len() as u64)).expect("set_content_size");
            let remote_file =
                crate::fs::fuchsia::new_remote_file(current_task, vmo.into(), OpenFlags::RDONLY)
                    .expect("new_remote_file");
            let fd = current_task.add_file(remote_file, FdFlags::empty()).expect("add_file");

            let user_buf = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let part1_buf = (user_buf + 128usize).expect("part1_buf");
            let part2_buf = (user_buf + 256usize).expect("part2_buf");
            let iovec_addr = (user_buf + 512usize).expect("iovec_addr");
            let iovecs = [
                UserBuffer { address: part1_buf, length: 11 },
                UserBuffer { address: part2_buf, length: content.len() - 11 },
            ];
            current_task.write_objects(UserRef::new(iovec_addr), &iovecs).expect("write iovecs");

            let iocb_addr1 = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_ref1 = IocbPtr::new(iocb_addr1);
            let iocb_addr2 = (iocb_addr1 + std::mem::size_of::<iocb>()).expect("iocb2");
            let iocb_ref2 = IocbPtr::new(iocb_addr2);

            let cb_pread = iocb {
                aio_fildes: fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: user_buf.ptr() as u64,
                aio_nbytes: content.len() as u64,
                aio_offset: 64,
                aio_data: 0x7001,
                ..Default::default()
            };
            let cb_preadv = iocb {
                aio_fildes: fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREADV as u16,
                aio_buf: iovec_addr.ptr() as u64,
                aio_nbytes: iovecs.len() as u64,
                aio_offset: 64,
                aio_data: 0x7002,
                ..Default::default()
            };

            let ctx_id = AioContext::create(current_task, 16).expect("create aio context");
            let aio_ctx = current_task
                .mm()
                .expect("mm")
                .get_aio_context(ctx_id.into())
                .expect("get aio context");

            aio_ctx.submit(current_task, cb_pread, iocb_ref1).expect("submit pread");
            aio_ctx.submit(current_task, cb_preadv, iocb_ref2).expect("submit preadv");

            let events = aio_ctx
                .get_events(current_task, 2, 2, zx::MonotonicInstant::INFINITE)
                .expect("get_events");
            assert_eq!(events.len(), 2);
            assert_eq!(events[0].data, 0x7001);
            assert_eq!(events[0].res, content.len() as i64);
            assert_eq!(events[1].data, 0x7002);
            assert_eq!(events[1].res, content.len() as i64);

            assert_eq!(
                current_task.read_memory_to_vec(user_buf, content.len()).expect("read user_buf"),
                content
            );
            assert_eq!(
                current_task.read_memory_to_vec(part1_buf, 11).expect("read part1"),
                &content[..11]
            );
            assert_eq!(
                current_task.read_memory_to_vec(part2_buf, content.len() - 11).expect("read part2"),
                &content[11..]
            );
        })
        .await;
    }

    struct TestPipeLockRaceState {
        pipe_lock: LockDepMutex<(), PipeLock>,
        first_write_done: zx::Event,
        resume_second_write: zx::Event,
        read_closed: zx::Event,
        write_started: zx::Event,
    }

    struct TestPipeLockRaceReadFile {
        state: Arc<TestPipeLockRaceState>,
    }

    impl Drop for TestPipeLockRaceReadFile {
        fn drop(&mut self) {
            let _ = self.state.read_closed.signal(zx::Signals::NONE, zx::Signals::USER_0);
        }
    }

    impl FileOps for TestPipeLockRaceReadFile {
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            let _guard = self.state.pipe_lock.lock();
            let n1 = data.write(b"part1")?;
            let _ = self.state.first_write_done.signal(zx::Signals::NONE, zx::Signals::USER_0);
            self.state
                .resume_second_write
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .map_err(|_| errno!(EINTR))?;
            let n2 = data.write(b"part2")?;
            Ok(n1 + n2)
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            error!(EINVAL)
        }
    }

    struct TestPipeLockRaceWriteFile {
        state: Arc<TestPipeLockRaceState>,
    }

    impl FileOps for TestPipeLockRaceWriteFile {
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            error!(EINVAL)
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            let _ = self.state.write_started.signal(zx::Signals::NONE, zx::Signals::USER_0);
            self.state
                .read_closed
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .map_err(|_| errno!(EINTR))?;
            error!(EPIPE)
        }
    }

    #[::fuchsia::test]
    async fn test_process_exit_during_write_memory_under_pipe_lock_with_active_write_worker() {
        spawn_kernel_and_run(async |current_task| {
            let child_builder = current_task.clone_task_builder_for_test(0, None);
            let weak_child_mm = Arc::downgrade(&child_builder.task.mm().expect("child mm"));

            let state = Arc::new(TestPipeLockRaceState {
                pipe_lock: Default::default(),
                first_write_done: zx::Event::create(),
                resume_second_write: zx::Event::create(),
                read_closed: zx::Event::create(),
                write_started: zx::Event::create(),
            });
            let state_for_child = Arc::clone(&state);
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            crate::execution::execute_task(
                child_builder,
                move |child_task| {
                    let child_thread = fuchsia_runtime::with_thread_self(|thread| {
                        thread.duplicate_handle(zx::Rights::WAIT)
                    })
                    .expect("duplicate child thread");

                    let user_buf = map_memory(child_task, UserAddress::default(), *PAGE_SIZE);
                    let part1_buf = user_buf;
                    let part2_buf = (user_buf + 64usize).expect("part2_buf");
                    let write_buf = (user_buf + 128usize).expect("write_buf");
                    let iovec_addr = (user_buf + 256usize).expect("iovec_addr");
                    child_task.write_memory(write_buf, b"w").expect("write_buf");
                    let iovecs = [
                        UserBuffer { address: part1_buf, length: 5 },
                        UserBuffer { address: part2_buf, length: 5 },
                    ];
                    child_task
                        .write_objects(UserRef::new(iovec_addr), &iovecs)
                        .expect("write iovecs");

                    let iocb_addr1 = map_memory(child_task, UserAddress::default(), *PAGE_SIZE);
                    let iocb_ref1 = IocbPtr::new(iocb_addr1);
                    let iocb_addr2 = (iocb_addr1 + std::mem::size_of::<iocb>()).expect("iocb2");
                    let iocb_ref2 = IocbPtr::new(iocb_addr2);

                    let read_file = Anon::new_private_file(
                        child_task,
                        Box::new(TestPipeLockRaceReadFile { state: Arc::clone(&state_for_child) }),
                        OpenFlags::RDONLY,
                        "[test-pipelock-read]",
                    );
                    let write_file = Anon::new_private_file(
                        child_task,
                        Box::new(TestPipeLockRaceWriteFile { state: Arc::clone(&state_for_child) }),
                        OpenFlags::WRONLY,
                        "[test-pipelock-write]",
                    );
                    let read_fd =
                        child_task.add_file(read_file, FdFlags::empty()).expect("add read fd");
                    let write_fd =
                        child_task.add_file(write_file, FdFlags::empty()).expect("add write fd");

                    let ctx_id = AioContext::create(child_task, 16).expect("create aio context");
                    let aio_ctx = child_task
                        .mm()
                        .expect("child mm")
                        .get_aio_context(ctx_id.into())
                        .expect("get aio context");
                    let read_worker_done = aio_ctx
                        .inner
                        .read_worker
                        .done
                        .duplicate_handle(zx::Rights::SAME_RIGHTS)
                        .expect("duplicate read_worker event");
                    let write_worker_done = aio_ctx
                        .inner
                        .write_worker
                        .done
                        .duplicate_handle(zx::Rights::SAME_RIGHTS)
                        .expect("duplicate write_worker event");

                    let cb_write = iocb {
                        aio_fildes: write_fd.raw() as u32,
                        aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                        aio_buf: write_buf.ptr() as u64,
                        aio_nbytes: 1,
                        aio_data: 0x8001,
                        ..Default::default()
                    };
                    aio_ctx.submit(child_task, cb_write, iocb_ref1).expect("submit write");
                    state_for_child
                        .write_started
                        .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                        .expect("write started");

                    let cb_readv = iocb {
                        aio_fildes: read_fd.raw() as u32,
                        aio_lio_opcode: IOCB_CMD_PREADV as u16,
                        aio_buf: iovec_addr.ptr() as u64,
                        aio_nbytes: iovecs.len() as u64,
                        aio_data: 0x8002,
                        ..Default::default()
                    };
                    aio_ctx.submit(child_task, cb_readv, iocb_ref2).expect("submit readv");
                    state_for_child
                        .first_write_done
                        .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                        .expect("first write done under PipeLock");

                    // Exit the child process while the read worker holds `PipeLock`, `read_file`,
                    // and `Arc<MemoryManager>`. `exit_aio()` on the exiting thread unmaps and
                    // drops the `AioContext` at the `Unlocked` lock level without LockDep
                    // inversions or read/write worker deadlocks.
                    std::mem::drop(aio_ctx);
                    tx.send((child_thread, read_worker_done, write_worker_done))
                        .expect("send handles");
                    child_task.write().set_exiting(crate::task::ExitStatus::Exit(0));
                    error!(EHWPOISON)
                },
                |_| {},
            )
            .expect("execute_task");

            let (child_thread, read_worker_done, write_worker_done) =
                rx.recv().expect("recv handles");
            assert!(
                weak_child_mm.strong_count() >= 1,
                "MemoryManager must remain alive while read_worker holds PipeLock"
            );

            state
                .resume_second_write
                .signal(zx::Signals::NONE, zx::Signals::USER_0)
                .expect("resume second write");

            state
                .read_closed
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("read file released");
            write_worker_done
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("write worker exited");
            read_worker_done
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("read worker exited");
            child_thread
                .wait_one(zx::Signals::THREAD_TERMINATED, zx::MonotonicInstant::INFINITE)
                .expect("child thread exited");
            assert!(weak_child_mm.upgrade().is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_pread_and_preadv_null_iovec_handling() {
        spawn_kernel_and_run(async |current_task| {
            let payload = b"null-iovec-test-payload";

            let vmo = zx::Vmo::create(4096).expect("create vmo");
            vmo.write(payload, 0).expect("write vmo");
            vmo.set_content_size(&(payload.len() as u64)).expect("set_content_size");
            let vmo_file =
                crate::fs::fuchsia::new_remote_file(current_task, vmo.into(), OpenFlags::RDONLY)
                    .expect("new_remote_file");
            let vmo_fd = current_task.add_file(vmo_file, FdFlags::empty()).expect("add vmo fd");

            let unblock = Arc::new(zx::Event::create());
            unblock.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("unblock");
            let stream_file = Anon::new_private_file(
                current_task,
                Box::new(TestGatedReadFile {
                    unblock: Arc::clone(&unblock),
                    payload: payload.to_vec(),
                }),
                OpenFlags::RDONLY,
                "[test-null-iovec-stream]",
            );
            let stream_fd =
                current_task.add_file(stream_file, FdFlags::empty()).expect("add stream fd");

            let user_buf = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let valid_buf1 = (user_buf + 64usize).expect("valid_buf1");
            let valid_buf2 = (user_buf + 128usize).expect("valid_buf2");
            let null_nonzero_iov_addr = (user_buf + 256usize).expect("null_nonzero_iov_addr");
            let mixed_iov_addr1 = (user_buf + 512usize).expect("mixed_iov_addr1");
            let mixed_iov_addr2 = (user_buf + 768usize).expect("mixed_iov_addr2");

            let null_nonzero_iovs =
                [UserBuffer { address: UserAddress::NULL, length: payload.len() }];
            current_task
                .write_objects(UserRef::new(null_nonzero_iov_addr), &null_nonzero_iovs)
                .expect("write null_nonzero_iovs");

            let mixed_iovs1 = [
                UserBuffer { address: UserAddress::NULL, length: 0 },
                UserBuffer { address: user_buf, length: 0 },
                UserBuffer { address: valid_buf1, length: payload.len() },
            ];
            current_task
                .write_objects(UserRef::new(mixed_iov_addr1), &mixed_iovs1)
                .expect("write mixed_iovs1");

            let mixed_iovs2 = [
                UserBuffer { address: UserAddress::NULL, length: 0 },
                UserBuffer { address: user_buf, length: 0 },
                UserBuffer { address: valid_buf2, length: payload.len() },
            ];
            current_task
                .write_objects(UserRef::new(mixed_iov_addr2), &mixed_iovs2)
                .expect("write mixed_iovs2");

            let iocb_base = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let make_iocb_ref = |idx: usize| {
                IocbPtr::new((iocb_base + idx * std::mem::size_of::<iocb>()).expect("iocb addr"))
            };

            let ctx_id = AioContext::create(current_task, 16).expect("create aio context");
            let aio_ctx = current_task
                .mm()
                .expect("mm")
                .get_aio_context(ctx_id.into())
                .expect("get aio context");

            let efault_res = errno!(EFAULT).return_value() as i64;
            let ops = [
                iocb {
                    aio_fildes: stream_fd.raw() as u32,
                    aio_lio_opcode: IOCB_CMD_PREAD as u16,
                    aio_buf: 0,
                    aio_nbytes: payload.len() as u64,
                    aio_data: 0x9001,
                    ..Default::default()
                },
                iocb {
                    aio_fildes: stream_fd.raw() as u32,
                    aio_lio_opcode: IOCB_CMD_PREADV as u16,
                    aio_buf: null_nonzero_iov_addr.ptr() as u64,
                    aio_nbytes: null_nonzero_iovs.len() as u64,
                    aio_data: 0x9002,
                    ..Default::default()
                },
                iocb {
                    aio_fildes: stream_fd.raw() as u32,
                    aio_lio_opcode: IOCB_CMD_PREADV as u16,
                    aio_buf: mixed_iov_addr1.ptr() as u64,
                    aio_nbytes: mixed_iovs1.len() as u64,
                    aio_data: 0x9003,
                    ..Default::default()
                },
                iocb {
                    aio_fildes: vmo_fd.raw() as u32,
                    aio_lio_opcode: IOCB_CMD_PREAD as u16,
                    aio_buf: 0,
                    aio_nbytes: payload.len() as u64,
                    aio_data: 0x9004,
                    ..Default::default()
                },
                iocb {
                    aio_fildes: vmo_fd.raw() as u32,
                    aio_lio_opcode: IOCB_CMD_PREADV as u16,
                    aio_buf: null_nonzero_iov_addr.ptr() as u64,
                    aio_nbytes: null_nonzero_iovs.len() as u64,
                    aio_data: 0x9005,
                    ..Default::default()
                },
                iocb {
                    aio_fildes: vmo_fd.raw() as u32,
                    aio_lio_opcode: IOCB_CMD_PREADV as u16,
                    aio_buf: mixed_iov_addr2.ptr() as u64,
                    aio_nbytes: mixed_iovs2.len() as u64,
                    aio_data: 0x9006,
                    ..Default::default()
                },
            ];
            for (idx, cb) in ops.into_iter().enumerate() {
                aio_ctx.submit(current_task, cb, make_iocb_ref(idx)).expect("submit");
            }

            let events = aio_ctx
                .get_events(current_task, 6, 6, zx::MonotonicInstant::INFINITE)
                .expect("get_events");
            assert_eq!(events.len(), 6);
            assert_eq!((events[0].data, events[0].res), (0x9001, efault_res));
            assert_eq!((events[1].data, events[1].res), (0x9002, efault_res));
            assert_eq!((events[2].data, events[2].res), (0x9003, payload.len() as i64));
            assert_eq!((events[3].data, events[3].res), (0x9004, efault_res));
            assert_eq!((events[4].data, events[4].res), (0x9005, efault_res));
            assert_eq!((events[5].data, events[5].res), (0x9006, payload.len() as i64));

            assert_eq!(
                current_task.read_memory_to_vec(valid_buf1, payload.len()).expect("read valid1"),
                payload
            );
            assert_eq!(
                current_task.read_memory_to_vec(valid_buf2, payload.len()).expect("read valid2"),
                payload
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_syscall_new_mm_disables_iovec_segments() {
        spawn_kernel_and_run(async |current_task| {
            let addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let iovecs = smallvec![UserBuffer { address: addr, length: 16 }];
            let mut output_buffer =
                UserBuffersOutputBuffer::syscall_new(current_task.mm().expect("mm"), iovecs)
                    .expect("UserBuffersOutputBuffer::syscall_new");
            assert!(
                with_iovec_segments(
                    &mut output_buffer,
                    |_: &mut [zx::sys::zx_iovec_t]| -> Result<(), Errno> {
                        unreachable!("syscall_new must not expose unmapped user VAs as iovecs")
                    },
                )
                .is_none()
            );
            assert_eq!(output_buffer.write_all(b"0123456789abcdef").expect("write_all"), 16);
            assert_eq!(
                current_task.read_memory_to_vec(addr, 16).expect("read_memory_to_vec"),
                b"0123456789abcdef"
            );
        })
        .await;
    }

    struct TestAsyncIoFile {
        pending_reads: Arc<Mutex<VecDeque<(usize, AsyncReadCompleter)>>>,
        pending_writes: Arc<Mutex<VecDeque<(Vec<u8>, AsyncWriteCompleter)>>>,
        cancelled_reads: Arc<std::sync::atomic::AtomicUsize>,
        cancelled_writes: Arc<std::sync::atomic::AtomicUsize>,
        cancelled_order: Arc<Mutex<Vec<usize>>>,
        next_op_seq: Arc<std::sync::atomic::AtomicUsize>,
        file_released: Option<Arc<zx::Event>>,
    }

    impl TestAsyncIoFile {
        fn new(file_released: Option<Arc<zx::Event>>) -> Self {
            Self {
                pending_reads: Arc::new(Mutex::new(VecDeque::new())),
                pending_writes: Arc::new(Mutex::new(VecDeque::new())),
                cancelled_reads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                cancelled_writes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                cancelled_order: Arc::new(Mutex::new(Vec::new())),
                next_op_seq: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                file_released,
            }
        }
    }

    impl Drop for TestAsyncIoFile {
        fn drop(&mut self) {
            if let Some(file_released) = &self.file_released {
                let _ = file_released.signal(zx::Signals::NONE, zx::Signals::USER_0);
            }
        }
    }

    impl FileOps for TestAsyncIoFile {
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn supports_async_io(&self) -> bool {
            true
        }

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            unreachable!("async_read must be invoked directly during submit")
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            unreachable!("async_write must be invoked directly during submit")
        }

        fn async_read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            max_len: usize,
            completer: AsyncReadCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            let seq = self.next_op_seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.pending_reads.lock().push_back((max_len, completer));
            let cancelled = Arc::clone(&self.cancelled_reads);
            let order = Arc::clone(&self.cancelled_order);
            Ok(Some(AsyncIoCanceler::new(move || {
                cancelled.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                order.lock().push(seq);
            })))
        }

        fn async_write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn InputBuffer,
            completer: AsyncWriteCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            let bytes = data.read_all()?;
            let seq = self.next_op_seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.pending_writes.lock().push_back((bytes, completer));
            let cancelled = Arc::clone(&self.cancelled_writes);
            let order = Arc::clone(&self.cancelled_order);
            Ok(Some(AsyncIoCanceler::new(move || {
                cancelled.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                order.lock().push(seq);
            })))
        }
    }

    #[::fuchsia::test]
    async fn test_direct_async_read_and_write_with_eventfd_and_no_workers() {
        spawn_kernel_and_run(async |current_task| {
            let file_ops = TestAsyncIoFile::new(None);
            let pending_reads = Arc::clone(&file_ops.pending_reads);
            let pending_writes = Arc::clone(&file_ops.pending_writes);
            let async_file = Anon::new_private_file(
                current_task,
                Box::new(file_ops),
                OpenFlags::RDWR,
                "[test-async-io]",
            );
            let async_fd = current_task.add_file(async_file, FdFlags::empty()).expect("add file");

            let eventfd_file = crate::vfs::eventfd::new_eventfd(
                current_task,
                0,
                crate::vfs::eventfd::EventFdType::Counter,
                false,
            );
            let eventfd =
                current_task.add_file(Arc::clone(&eventfd_file), FdFlags::empty()).expect("evfd");

            let page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let write_payload = b"direct-async-write-payload";
            current_task.write_memory(page, write_payload).expect("write payload");
            let read_buf = (page + 128usize).expect("read_buf");
            let drop_buf = (page + 256usize).expect("drop_buf");
            current_task.write_memory(drop_buf, b"drop-me").expect("write drop_buf");

            let iocb_page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_ref1 = IocbPtr::new(iocb_page);
            let iocb_ref2 = IocbPtr::new((iocb_page + std::mem::size_of::<iocb>()).unwrap());
            let iocb_ref3 = IocbPtr::new((iocb_page + 2 * std::mem::size_of::<iocb>()).unwrap());

            let cb_read = iocb {
                aio_fildes: async_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: read_buf.ptr() as u64,
                aio_nbytes: 64,
                aio_data: 0xaa01,
                aio_flags: IOCB_FLAG_RESFD,
                aio_resfd: eventfd.raw() as u32,
                ..Default::default()
            };
            let cb_write = iocb {
                aio_fildes: async_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: page.ptr() as u64,
                aio_nbytes: write_payload.len() as u64,
                aio_data: 0xaa02,
                aio_flags: IOCB_FLAG_RESFD,
                aio_resfd: eventfd.raw() as u32,
                ..Default::default()
            };
            let cb_dropped_write = iocb {
                aio_fildes: async_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: drop_buf.ptr() as u64,
                aio_nbytes: 7,
                aio_data: 0xaa03,
                aio_flags: IOCB_FLAG_RESFD,
                aio_resfd: eventfd.raw() as u32,
                ..Default::default()
            };

            let ctx_id = AioContext::create(current_task, 16).expect("create aio context");
            let aio_ctx =
                current_task.mm().expect("mm").get_aio_context(ctx_id.into()).expect("aio_ctx");

            aio_ctx.submit(current_task, cb_read, iocb_ref1).expect("submit read");
            aio_ctx.submit(current_task, cb_write, iocb_ref2).expect("submit write");
            aio_ctx.submit(current_task, cb_dropped_write, iocb_ref3).expect("submit drop write");

            // Neither fallback worker thread should be spawned for direct async FileOps.
            {
                let pending = aio_ctx.inner.operations.pending.lock();
                assert!(!pending.read_worker_spawned);
                assert!(!pending.write_worker_spawned);
            }

            // Complete read (coalescing two slices into user memory) and writes synchronously
            // right from pending queues.
            let (max_len, read_completer) =
                pending_reads.lock().pop_front().expect("queued async_read");
            assert_eq!(max_len, 64);
            read_completer.complete_with(|out| {
                let n1 = out.write(b"coalesced-")?;
                let n2 = out.write(b"rx-slices")?;
                Ok(n1 + n2)
            });

            let (bytes1, write_completer1) =
                pending_writes.lock().pop_front().expect("queued async_write 1");
            assert_eq!(bytes1.as_slice(), write_payload);
            write_completer1.complete(Ok(bytes1.len()));

            let (_bytes2, write_completer2) =
                pending_writes.lock().pop_front().expect("queued async_write 2");
            drop(write_completer2);

            let events = aio_ctx
                .get_events(current_task, 3, 3, zx::MonotonicInstant::INFINITE)
                .expect("get_events");
            assert_eq!(events.len(), 3);
            assert_eq!(events[0].data, 0xaa01);
            assert_eq!(events[0].res, b"coalesced-rx-slices".len() as i64);
            assert_eq!(events[1].data, 0xaa02);
            assert_eq!(events[1].res, write_payload.len() as i64);
            assert_eq!(events[2].data, 0xaa03);
            assert_eq!(events[2].res, starnix_uapi::errors::ECANCELED.return_value() as i64);

            assert_eq!(
                current_task
                    .read_memory_to_vec(read_buf, b"coalesced-rx-slices".len())
                    .expect("read_buf"),
                b"coalesced-rx-slices"
            );

            // Verify all 3 completions incremented the eventfd counter directly without workers.
            let mut ev_buf = crate::vfs::buffers::VecOutputBuffer::new(8);
            assert_eq!(eventfd_file.read(current_task, &mut ev_buf).expect("read evfd"), 8);
            let ev_bytes: Vec<u8> = ev_buf.into();
            assert_eq!(u64::from_ne_bytes(ev_bytes.try_into().unwrap()), 3);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_direct_async_vectored_preadv_and_pwritev() {
        spawn_kernel_and_run(async |current_task| {
            let file_ops = TestAsyncIoFile::new(None);
            let pending_reads = Arc::clone(&file_ops.pending_reads);
            let pending_writes = Arc::clone(&file_ops.pending_writes);
            let async_file = Anon::new_private_file(
                current_task,
                Box::new(file_ops),
                OpenFlags::RDWR,
                "[test-async-vectored]",
            );
            let async_fd = current_task.add_file(async_file, FdFlags::empty()).expect("add file");

            let page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let w1 = page;
            let w2 = (page + 64usize).expect("w2");
            let r1 = (page + 128usize).expect("r1");
            let r2 = (page + 192usize).expect("r2");
            let w_iov_addr = (page + 256usize).expect("w_iov");
            let r_iov_addr = (page + 512usize).expect("r_iov");

            current_task.write_memory(w1, b"vec-head:").expect("write w1");
            current_task.write_memory(w2, b"vec-tail").expect("write w2");
            let w_iovs =
                [UserBuffer { address: w1, length: 9 }, UserBuffer { address: w2, length: 8 }];
            let r_iovs =
                [UserBuffer { address: r1, length: 6 }, UserBuffer { address: r2, length: 10 }];
            current_task.write_objects(UserRef::new(w_iov_addr), &w_iovs).expect("write w_iovs");
            current_task.write_objects(UserRef::new(r_iov_addr), &r_iovs).expect("write r_iovs");

            let iocb_page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_ref1 = IocbPtr::new(iocb_page);
            let iocb_ref2 = IocbPtr::new((iocb_page + std::mem::size_of::<iocb>()).unwrap());

            let ctx_id = AioContext::create(current_task, 8).expect("create");
            let aio_ctx =
                current_task.mm().expect("mm").get_aio_context(ctx_id.into()).expect("aio_ctx");

            let cb_writev = iocb {
                aio_fildes: async_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITEV as u16,
                aio_buf: w_iov_addr.ptr() as u64,
                aio_nbytes: w_iovs.len() as u64,
                aio_data: 0xbb01,
                ..Default::default()
            };
            let cb_readv = iocb {
                aio_fildes: async_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREADV as u16,
                aio_buf: r_iov_addr.ptr() as u64,
                aio_nbytes: r_iovs.len() as u64,
                aio_data: 0xbb02,
                ..Default::default()
            };

            aio_ctx.submit(current_task, cb_writev, iocb_ref1).expect("submit pwritev");
            aio_ctx.submit(current_task, cb_readv, iocb_ref2).expect("submit preadv");

            {
                let pending = aio_ctx.inner.operations.pending.lock();
                assert!(!pending.read_worker_spawned);
                assert!(!pending.write_worker_spawned);
            }

            let (written_bytes, wc) = pending_writes.lock().pop_front().expect("pwritev queued");
            assert_eq!(written_bytes.as_slice(), b"vec-head:vec-tail");
            wc.complete(Ok(written_bytes.len()));

            let (max_len, rc) = pending_reads.lock().pop_front().expect("preadv queued");
            assert_eq!(max_len, 16);
            rc.complete_with(|out| out.write(b"partA-partB-data"));

            let events = aio_ctx
                .get_events(current_task, 2, 2, zx::MonotonicInstant::INFINITE)
                .expect("get_events");
            assert_eq!(events.len(), 2);
            assert_eq!((events[0].data, events[0].res), (0xbb01, 17));
            assert_eq!((events[1].data, events[1].res), (0xbb02, 16));
            assert_eq!(current_task.read_memory_to_vec(r1, 6).expect("r1"), b"partA-");
            assert_eq!(current_task.read_memory_to_vec(r2, 10).expect("r2"), b"partB-data");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_destroy_vs_drop_and_cancel_async_ops_and_release_file() {
        spawn_kernel_and_run(async |current_task| {
            let page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(page, b"farewell").expect("write");
            let read_buf = (page + 64usize).expect("read_buf");
            current_task.write_memory(read_buf, b"UNTOUCHED_BUFFER").expect("init read_buf");

            let iocb_page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_ref1 = IocbPtr::new(iocb_page);
            let iocb_ref2 = IocbPtr::new((iocb_page + std::mem::size_of::<iocb>()).unwrap());
            let iocb_ref3 = IocbPtr::new((iocb_page + 2 * std::mem::size_of::<iocb>()).unwrap());

            // Part 1: Implicit Drop (`stop(false)`) cancels active reads, detaches uncanceled
            // active writes without invoking their canceler, and releases every `FileHandle`
            // synchronously so open files never outlive context teardown.
            let released1 = Arc::new(zx::Event::create());
            let ops1 = TestAsyncIoFile::new(Some(Arc::clone(&released1)));
            let pending_reads1 = Arc::clone(&ops1.pending_reads);
            let pending_writes1 = Arc::clone(&ops1.pending_writes);
            let cancelled_reads1 = Arc::clone(&ops1.cancelled_reads);
            let cancelled_writes1 = Arc::clone(&ops1.cancelled_writes);
            let file1 = Anon::new_private_file(
                current_task,
                Box::new(ops1),
                OpenFlags::RDWR,
                "[test-drop-async]",
            );
            let weak_file1 = Arc::downgrade(&file1);
            let fd1 = current_task.add_file(file1, FdFlags::empty()).expect("add fd1");

            let cb_r = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: read_buf.ptr() as u64,
                aio_nbytes: 16,
                aio_data: 1,
                ..Default::default()
            };
            let cb_w1 = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: page.ptr() as u64,
                aio_nbytes: 8,
                aio_data: 2,
                ..Default::default()
            };
            let cb_w2 = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: page.ptr() as u64,
                aio_nbytes: 8,
                aio_data: 3,
                ..Default::default()
            };

            let ctx1 = AioContext::create(current_task, 16).expect("create ctx1");
            let aio1 = current_task.mm().unwrap().get_aio_context(ctx1.into()).unwrap();
            aio1.submit(current_task, cb_r, iocb_ref1).expect("submit r");
            aio1.submit(current_task, cb_w1, iocb_ref2).expect("submit w1");
            aio1.submit(current_task, cb_w2, iocb_ref3).expect("submit w2");

            // Explicit `io_cancel` cancels `cb_w2` immediately.
            aio1.cancel(current_task, cb_w2, iocb_ref3).expect("cancel w2");
            assert_eq!(cancelled_writes1.load(std::sync::atomic::Ordering::SeqCst), 1);

            current_task.files().close(fd1).expect("close fd1");
            current_task.trigger_delayed_releaser();
            assert!(
                weak_file1.upgrade().is_some(),
                "active async slots must retain FileHandle while AioContext is alive"
            );
            drop(aio1);

            // Simulate implicit teardown (`mm.destroy_aio_context` + `Drop` WITHOUT `.destroy()`).
            let aio1 = current_task.mm().unwrap().destroy_aio_context(ctx1.into()).unwrap();
            drop(aio1);
            current_task.trigger_delayed_releaser();

            assert_eq!(cancelled_reads1.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(
                cancelled_writes1.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "implicit Drop must detach rather than cancel remaining in-flight async writes"
            );
            released1
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                .expect("implicit Drop must release FileHandle synchronously");
            assert!(
                weak_file1.upgrade().is_none(),
                "implicit Drop must not retain FileHandle for detached async writes"
            );

            // Firing late completions on the canceled read, canceled write, and detached write
            // must be safe no-ops and must not overwrite user memory.
            let (_, late_read1) = pending_reads1.lock().pop_front().expect("pending read1");
            late_read1.complete_with(|out| out.write(b"CORRUPTED_MEMORY"));
            assert_eq!(
                current_task.read_memory_to_vec(read_buf, 16).expect("read_buf"),
                b"UNTOUCHED_BUFFER"
            );
            let (_, detached_write1) = pending_writes1.lock().pop_front().expect("cb_w1");
            let (_, canceled_write2) = pending_writes1.lock().pop_front().expect("cb_w2");
            canceled_write2.complete(Ok(8));
            detached_write1.complete(Ok(8));

            // Part 2: Explicit `destroy()` (`sys_io_destroy` -> `stop(true)`) cancels BOTH active
            // reads and active writes and releases `FileHandle` synchronously even while backend
            // completers remain pending, and late completions neither touch user memory nor emit.
            let released2 = Arc::new(zx::Event::create());
            let ops2 = TestAsyncIoFile::new(Some(Arc::clone(&released2)));
            let pending_reads2 = Arc::clone(&ops2.pending_reads);
            let pending_writes2 = Arc::clone(&ops2.pending_writes);
            let cancelled_reads2 = Arc::clone(&ops2.cancelled_reads);
            let cancelled_writes2 = Arc::clone(&ops2.cancelled_writes);
            let file2 = Anon::new_private_file(
                current_task,
                Box::new(ops2),
                OpenFlags::RDWR,
                "[test-destroy-async]",
            );
            let weak_file2 = Arc::downgrade(&file2);
            let fd2 = current_task.add_file(file2, FdFlags::empty()).expect("add fd2");
            let cb_r2 = iocb { aio_fildes: fd2.raw() as u32, ..cb_r };
            let cb_w_destroy = iocb { aio_fildes: fd2.raw() as u32, ..cb_w1 };

            let ctx2 = AioContext::create(current_task, 16).expect("create ctx2");
            let aio2 = current_task.mm().unwrap().get_aio_context(ctx2.into()).unwrap();
            aio2.submit(current_task, cb_r2, iocb_ref1).expect("submit r2");
            aio2.submit(current_task, cb_w_destroy, iocb_ref2).expect("submit w_destroy");
            current_task.files().close(fd2).expect("close fd2");
            drop(aio2);

            let aio2 = current_task.mm().unwrap().destroy_aio_context(ctx2.into()).unwrap();
            aio2.destroy();
            drop(aio2);
            current_task.trigger_delayed_releaser();

            assert_eq!(cancelled_reads2.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(cancelled_writes2.load(std::sync::atomic::Ordering::SeqCst), 1);
            released2
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                .expect("explicit destroy() must release FileHandle synchronously");
            assert!(weak_file2.upgrade().is_none());

            // Fire late completions (without disarm) after destroy().
            let (_, late_read2) = pending_reads2.lock().pop_front().expect("late_read2");
            late_read2.complete_with(|out| out.write(b"OVERWRITTEN_DATA"));
            assert_eq!(
                current_task.read_memory_to_vec(read_buf, 16).expect("read_buf"),
                b"UNTOUCHED_BUFFER"
            );
            let (_, late_write2) = pending_writes2.lock().pop_front().expect("late_write2");
            late_write2.complete(Ok(8));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exit_aio_detaches_async_write_and_closes_file_before_exit() {
        spawn_kernel_and_run(async |current_task| {
            let child_builder = current_task.clone_task_builder_for_test(0, None);
            let external_mm_ref = Arc::clone(&child_builder.task.mm().expect("child mm"));

            let file_released = Arc::new(zx::Event::create());
            let file_released_c = Arc::clone(&file_released);
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            crate::execution::execute_task(
                child_builder,
                move |child_task| {
                    let child_thread = fuchsia_runtime::with_thread_self(|thread| {
                        thread.duplicate_handle(zx::Rights::WAIT)
                    })
                    .expect("duplicate child thread");

                    let page = map_memory(child_task, UserAddress::default(), *PAGE_SIZE);
                    child_task.write_memory(page, b"farewell").expect("write");
                    let read_buf = (page + 64usize).expect("read_buf");
                    child_task.write_memory(read_buf, b"UNTOUCHED_BUFFER").expect("init read_buf");
                    let iocb_page = map_memory(child_task, UserAddress::default(), *PAGE_SIZE);
                    let iocb_ref1 = IocbPtr::new(iocb_page);
                    let iocb_ref2 =
                        IocbPtr::new((iocb_page + std::mem::size_of::<iocb>()).unwrap());

                    let ops = TestAsyncIoFile::new(Some(file_released_c));
                    let pending_reads = Arc::clone(&ops.pending_reads);
                    let pending_writes = Arc::clone(&ops.pending_writes);
                    let cancelled_reads = Arc::clone(&ops.cancelled_reads);
                    let cancelled_writes = Arc::clone(&ops.cancelled_writes);
                    let file = Anon::new_private_file(
                        child_task,
                        Box::new(ops),
                        OpenFlags::RDWR,
                        "[test-exit-async-write]",
                    );
                    let weak_file = Arc::downgrade(&file);
                    let fd = child_task.add_file(file, FdFlags::empty()).expect("add fd");

                    let cb_r = iocb {
                        aio_fildes: fd.raw() as u32,
                        aio_lio_opcode: IOCB_CMD_PREAD as u16,
                        aio_buf: read_buf.ptr() as u64,
                        aio_nbytes: 16,
                        aio_data: 0x101,
                        ..Default::default()
                    };
                    let cb_w = iocb {
                        aio_fildes: fd.raw() as u32,
                        aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                        aio_buf: page.ptr() as u64,
                        aio_nbytes: 8,
                        aio_data: 0x102,
                        ..Default::default()
                    };

                    let ctx_id = AioContext::create(child_task, 16).expect("create ctx");
                    let aio_ctx =
                        child_task.mm().unwrap().get_aio_context(ctx_id.into()).expect("get ctx");
                    aio_ctx.submit(child_task, cb_r, iocb_ref1).expect("submit read");
                    aio_ctx.submit(child_task, cb_w, iocb_ref2).expect("submit write");
                    assert_eq!(pending_reads.lock().len(), 1);
                    assert_eq!(pending_writes.lock().len(), 1);
                    std::mem::drop(aio_ctx);

                    tx.send((
                        child_thread,
                        ctx_id,
                        read_buf,
                        weak_file,
                        pending_reads,
                        pending_writes,
                        cancelled_reads,
                        cancelled_writes,
                    ))
                    .expect("send handles");
                    child_task.write().set_exiting(crate::task::ExitStatus::Exit(0));
                    error!(EHWPOISON)
                },
                |_| {},
            )
            .expect("execute_task");

            let (
                child_thread,
                ctx_id,
                read_buf,
                weak_file,
                pending_reads,
                pending_writes,
                cancelled_reads,
                cancelled_writes,
            ) = rx.recv().expect("recv handles");

            // Wait for the child task to exit while both async ops remain pending in the backend.
            // `exit_aio()` must cancel the read, detach the write without canceling it, and
            // release `FileHandle` so `FileOps::close` runs before task exit completes.
            child_thread
                .wait_one(zx::Signals::THREAD_TERMINATED, zx::MonotonicInstant::INFINITE)
                .expect("child thread exited");

            assert_eq!(cancelled_reads.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(cancelled_writes.load(std::sync::atomic::Ordering::SeqCst), 0);
            file_released
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                .expect("FileOps::close must run before task exit completes");
            assert!(
                weak_file.upgrade().is_none(),
                "no FileHandle may outlive task exit for detached async writes"
            );
            assert!(
                external_mm_ref.get_aio_context(ctx_id.into()).is_none(),
                "exit_aio should unmap AioContext from MemoryManager"
            );

            // Late backend completions after exit must be safe no-ops.
            let (_, late_read) = pending_reads.lock().pop_front().expect("pending read");
            late_read.complete_with(|out| out.write(b"CORRUPTED_MEMORY"));
            assert_eq!(
                external_mm_ref.read_memory_to_vec(read_buf, 16).expect("read_buf"),
                b"UNTOUCHED_BUFFER"
            );
            let (written, detached_write) =
                pending_writes.lock().pop_front().expect("pending write");
            assert_eq!(written, b"farewell");
            detached_write.complete(Ok(written.len()));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_async_read_completing_waits_on_destroy_and_blocks_cancel() {
        spawn_kernel_and_run(async |current_task| {
            let page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(page, b"SENTINEL_BYTES!!").expect("init page");
            let iocb_page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_ref1 = IocbPtr::new(iocb_page);
            let iocb_ref2 = IocbPtr::new((iocb_page + std::mem::size_of::<iocb>()).unwrap());

            let ops = TestAsyncIoFile::new(None);
            let pending_reads = Arc::clone(&ops.pending_reads);
            let file = Anon::new_private_file(
                current_task,
                Box::new(ops),
                OpenFlags::RDWR,
                "[test-completing-async]",
            );
            let fd = current_task.add_file(file, FdFlags::empty()).expect("add fd");

            let ctx_id = AioContext::create(current_task, 8).expect("create");
            let aio_ctx =
                current_task.mm().unwrap().get_aio_context(ctx_id.into()).expect("aio_ctx");

            // 1. io_cancel before complete_with suppresses writer execution and delivers exactly
            // one ECANCELED io_event through the ring and eventfd.
            let eventfd = new_eventfd(current_task, 0, EventFdType::Counter, false);
            let eventfd_fd =
                current_task.add_file(eventfd.clone(), FdFlags::empty()).expect("add eventfd");
            let cb_canceled = iocb {
                aio_fildes: fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: page.ptr() as u64,
                aio_nbytes: 16,
                aio_data: 0xcc01,
                aio_flags: IOCB_FLAG_RESFD,
                aio_resfd: eventfd_fd.raw() as u32,
                ..Default::default()
            };
            aio_ctx.submit(current_task, cb_canceled, iocb_ref1).expect("submit canceled");
            aio_ctx.cancel(current_task, cb_canceled, iocb_ref1).expect("cancel");
            let (_, late_rc) = pending_reads.lock().pop_front().expect("late_rc");
            let writer_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let wc_flag = Arc::clone(&writer_called);
            late_rc.complete_with(move |out| {
                wc_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                out.write(b"SHOULD_NOT_WRITE")
            });
            assert!(!writer_called.load(std::sync::atomic::Ordering::SeqCst));
            assert_eq!(current_task.read_memory_to_vec(page, 16).unwrap(), b"SENTINEL_BYTES!!");
            let events = aio_ctx
                .get_events(current_task, 0, 4, zx::MonotonicInstant::INFINITE_PAST)
                .expect("get_events");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].data, 0xcc01);
            assert_eq!(events[0].obj, iocb_ref1.addr().ptr() as u64);
            assert_eq!(events[0].res, errno!(ECANCELED).return_value() as i64);
            let mut eventfd_value = VecOutputBuffer::new(std::mem::size_of::<u64>());
            eventfd.read(current_task, &mut eventfd_value).expect("read eventfd");
            assert_eq!(eventfd_value.data(), 1u64.as_bytes());

            // 2. While a completion callback is actively writing (`Completing`), `io_cancel`
            // returns `EAGAIN`, and `destroy()` waits until the callback finishes writing.
            let cb_completing = iocb {
                aio_fildes: fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: page.ptr() as u64,
                aio_nbytes: 16,
                aio_data: 0xcc02,
                ..Default::default()
            };
            aio_ctx.submit(current_task, cb_completing, iocb_ref2).expect("submit completing");
            let (_, active_rc) = pending_reads.lock().pop_front().expect("active_rc");

            let entered_writer = Arc::new(zx::Event::create());
            let resume_writer = Arc::new(zx::Event::create());
            let entered_clone = Arc::clone(&entered_writer);
            let resume_clone = Arc::clone(&resume_writer);
            let completer_thread = std::thread::spawn(move || {
                active_rc.complete_with(move |out| {
                    let _ = entered_clone.signal(zx::Signals::NONE, zx::Signals::USER_0);
                    resume_clone
                        .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                        .expect("resume writer");
                    out.write(b"COMPLETED_SAFELY")
                });
            });

            entered_writer
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("entered writer");
            assert_eq!(aio_ctx.cancel(current_task, cb_completing, iocb_ref2), error!(EAGAIN));

            let destroy_done = Arc::new(zx::Event::create());
            let destroy_done_clone = Arc::clone(&destroy_done);
            let aio_for_destroy =
                current_task.mm().unwrap().destroy_aio_context(ctx_id.into()).expect("destroy ctx");
            let weak_inner = Arc::downgrade(&aio_for_destroy.inner);
            drop(aio_ctx);
            let destroy_thread = std::thread::spawn(move || {
                aio_for_destroy.destroy();
                let _ = destroy_done_clone.signal(zx::Signals::NONE, zx::Signals::USER_0);
            });

            // Wait until `destroy()` registers as a `completing_read_waiter`, asserting that it
            // stays blocked while `writer` holds the `Completing` state.
            loop {
                assert!(
                    destroy_done
                        .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                        .is_err(),
                    "destroy() completed while read writer was still in Completing state"
                );
                if let Some(inner) = weak_inner.upgrade() {
                    if !inner.operations.pending.lock().completing_read_waiters.is_empty() {
                        break;
                    }
                }
                std::thread::yield_now();
            }
            assert!(
                destroy_done
                    .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                    .is_err()
            );

            resume_writer.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("signal resume");
            destroy_done
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("destroy completed after writer finished");
            completer_thread.join().expect("join completer");
            destroy_thread.join().expect("join destroy");
            assert_eq!(current_task.read_memory_to_vec(page, 16).unwrap(), b"COMPLETED_SAFELY");
        })
        .await;
    }

    #[derive(Clone, Copy)]
    enum SubmittingRaceMode {
        AcceptAfterGate,
        FallbackNoneAfterGate,
        InlineComplete,
        CompleteOkAfterGate,
    }

    struct TestSubmittingRaceFile {
        mode: SubmittingRaceMode,
        entered: Arc<zx::Event>,
        resume: Arc<zx::Event>,
        cancelled_count: Arc<std::sync::atomic::AtomicUsize>,
        sync_called: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl FileOps for TestSubmittingRaceFile {
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn supports_async_io(&self) -> bool {
            true
        }

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            self.sync_called.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(0)
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            self.sync_called.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(data.drain())
        }

        fn async_read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _max_len: usize,
            completer: AsyncReadCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            match self.mode {
                SubmittingRaceMode::InlineComplete => {
                    completer.complete_with(|out| out.write(b"inline-rx"));
                    Ok(Some(AsyncIoCanceler::new(|| {})))
                }
                SubmittingRaceMode::AcceptAfterGate => {
                    let _ = self.entered.signal(zx::Signals::NONE, zx::Signals::USER_0);
                    self.resume
                        .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                        .expect("resume");
                    let mut completer = completer;
                    completer.disarm();
                    let cancelled = Arc::clone(&self.cancelled_count);
                    Ok(Some(AsyncIoCanceler::new(move || {
                        cancelled.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    })))
                }
                SubmittingRaceMode::FallbackNoneAfterGate => {
                    let _ = self.entered.signal(zx::Signals::NONE, zx::Signals::USER_0);
                    self.resume
                        .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                        .expect("resume");
                    let mut completer = completer;
                    completer.disarm();
                    Ok(None)
                }
                SubmittingRaceMode::CompleteOkAfterGate => unreachable!(),
            }
        }

        fn async_write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn InputBuffer,
            completer: AsyncWriteCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            match self.mode {
                SubmittingRaceMode::InlineComplete => {
                    let n = data.drain();
                    completer.complete(Ok(n));
                    Ok(Some(AsyncIoCanceler::new(|| {})))
                }
                SubmittingRaceMode::AcceptAfterGate => {
                    let _ = data.drain();
                    let _ = self.entered.signal(zx::Signals::NONE, zx::Signals::USER_0);
                    self.resume
                        .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                        .expect("resume");
                    let mut completer = completer;
                    completer.disarm();
                    let cancelled = Arc::clone(&self.cancelled_count);
                    Ok(Some(AsyncIoCanceler::new(move || {
                        cancelled.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    })))
                }
                SubmittingRaceMode::FallbackNoneAfterGate => {
                    let _ = self.entered.signal(zx::Signals::NONE, zx::Signals::USER_0);
                    self.resume
                        .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                        .expect("resume");
                    let mut completer = completer;
                    completer.disarm();
                    Ok(None)
                }
                SubmittingRaceMode::CompleteOkAfterGate => {
                    let n = data.drain();
                    let _ = self.entered.signal(zx::Signals::NONE, zx::Signals::USER_0);
                    self.resume
                        .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                        .expect("resume");
                    completer.complete(Ok(n));
                    Ok(Some(AsyncIoCanceler::new(|| {})))
                }
            }
        }
    }

    #[::fuchsia::test]
    async fn test_async_submitting_concurrency_races() {
        spawn_kernel_and_run(async |current_task| {
            let page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(page, b"race-payload").expect("write");
            let read_buf = (page + 64usize).expect("read_buf");
            let iocb_page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_ref = IocbPtr::new(iocb_page);

            // 1. Inline synchronous completion before async_{read,write} returns Ok(Some).
            let inline_file = Anon::new_private_file(
                current_task,
                Box::new(TestSubmittingRaceFile {
                    mode: SubmittingRaceMode::InlineComplete,
                    entered: Arc::new(zx::Event::create()),
                    resume: Arc::new(zx::Event::create()),
                    cancelled_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    sync_called: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                }),
                OpenFlags::RDWR,
                "[test-inline-aio]",
            );
            let inline_fd = current_task.add_file(inline_file, FdFlags::empty()).expect("fd");
            let ctx1 = AioContext::create(current_task, 8).expect("ctx1");
            let aio1 = current_task.mm().unwrap().get_aio_context(ctx1.into()).unwrap();
            let cb_r = iocb {
                aio_fildes: inline_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: read_buf.ptr() as u64,
                aio_nbytes: 16,
                aio_data: 0xdd01,
                ..Default::default()
            };
            let cb_w = iocb {
                aio_fildes: inline_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: page.ptr() as u64,
                aio_nbytes: 12,
                aio_data: 0xdd02,
                ..Default::default()
            };
            aio1.submit(current_task, cb_r, iocb_ref).expect("inline read");
            aio1.submit(current_task, cb_w, iocb_ref).expect("inline write");
            let events = aio1
                .get_events(current_task, 2, 4, zx::MonotonicInstant::INFINITE_PAST)
                .expect("events");
            assert_eq!(events.len(), 2);
            assert_eq!((events[0].data, events[0].res), (0xdd01, 9));
            assert_eq!((events[1].data, events[1].res), (0xdd02, 12));
            assert_eq!(current_task.read_memory_to_vec(read_buf, 9).unwrap(), b"inline-rx");

            // 2. io_cancel arriving while Submitting before async_read returns Ok(Some) triggers
            // canceler.cancel() immediately in activate_async_slot.
            let entered2 = Arc::new(zx::Event::create());
            let resume2 = Arc::new(zx::Event::create());
            let cancelled2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let sync2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let race_file2 = Anon::new_private_file(
                current_task,
                Box::new(TestSubmittingRaceFile {
                    mode: SubmittingRaceMode::AcceptAfterGate,
                    entered: Arc::clone(&entered2),
                    resume: Arc::clone(&resume2),
                    cancelled_count: Arc::clone(&cancelled2),
                    sync_called: Arc::clone(&sync2),
                }),
                OpenFlags::RDWR,
                "[test-submitting-accept]",
            );
            let weak_file2 = Arc::downgrade(&race_file2);
            let fd2 = current_task.add_file(race_file2, FdFlags::empty()).expect("fd2");
            let eventfd2 = new_eventfd(current_task, 0, EventFdType::Counter, false);
            let eventfd_fd2 =
                current_task.add_file(eventfd2.clone(), FdFlags::empty()).expect("eventfd_fd2");
            let ctx2 = AioContext::create(current_task, 8).expect("ctx2");
            let aio2 = current_task.mm().unwrap().get_aio_context(ctx2.into()).unwrap();
            let cb2 = iocb {
                aio_fildes: fd2.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: read_buf.ptr() as u64,
                aio_nbytes: 16,
                aio_data: 0xdd03,
                aio_flags: IOCB_FLAG_RESFD,
                aio_resfd: eventfd_fd2.raw() as u32,
                ..Default::default()
            };
            let aio2_for_cancel = Arc::clone(&aio2);
            let entered2_c = Arc::clone(&entered2);
            let resume2_c = Arc::clone(&resume2);
            let eventfd2_c = eventfd2.clone();
            let done2 = Arc::new(zx::Event::create());
            let done2_c = Arc::clone(&done2);
            current_task.kernel().kthreads.spawner().spawn_from_request(
                SpawnRequestBuilder::new()
                    .with_debug_name("test-aio-cancel-submitting-accept")
                    .with_sync_closure(move |cancel_task: &CurrentTask| {
                        entered2_c
                            .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                            .expect("entered2");
                        aio2_for_cancel.inner.cancel(cb2, iocb_ref).expect("cancel submitting");
                        assert!(
                            aio2_for_cancel.inner.results.events.lock().is_empty(),
                            "ECANCELED must not be emitted while async_read is still Submitting"
                        );
                        let mut val = VecOutputBuffer::new(std::mem::size_of::<u64>());
                        assert_eq!(
                            eventfd2_c.read(cancel_task, &mut val),
                            error!(EAGAIN),
                            "eventfd must stay unsignaled while async_read is still Submitting"
                        );
                        resume2_c.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("resume2");
                        done2_c.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("done2");
                    })
                    .build(),
            );
            aio2.submit(current_task, cb2, iocb_ref).expect("submit2");
            done2.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE).expect("done2");
            current_task.files().close(fd2).expect("close fd2");
            current_task.trigger_delayed_releaser();
            assert_eq!(weak_file2.strong_count(), 0);
            assert_eq!(cancelled2.load(std::sync::atomic::Ordering::SeqCst), 1);
            let events2 = aio2
                .get_events(current_task, 1, 2, zx::MonotonicInstant::INFINITE_PAST)
                .expect("events2");
            assert_eq!(events2.len(), 1);
            assert_eq!(events2[0].data, 0xdd03);
            assert_eq!(events2[0].obj, iocb_ref.addr().ptr() as u64);
            assert_eq!(events2[0].res, errno!(ECANCELED).return_value() as i64);
            let mut val2 = VecOutputBuffer::new(std::mem::size_of::<u64>());
            eventfd2.read(current_task, &mut val2).expect("read eventfd2");
            assert_eq!(val2.data(), 1u64.as_bytes());

            // 3. io_cancel arriving while Submitting before async_write returns Ok(None) prevents
            // enqueuing/running on the fallback worker.
            let entered3 = Arc::new(zx::Event::create());
            let resume3 = Arc::new(zx::Event::create());
            let sync3 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let race_file3 = Anon::new_private_file(
                current_task,
                Box::new(TestSubmittingRaceFile {
                    mode: SubmittingRaceMode::FallbackNoneAfterGate,
                    entered: Arc::clone(&entered3),
                    resume: Arc::clone(&resume3),
                    cancelled_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    sync_called: Arc::clone(&sync3),
                }),
                OpenFlags::RDWR,
                "[test-submitting-none]",
            );
            let weak_file3 = Arc::downgrade(&race_file3);
            let fd3 = current_task.add_file(race_file3, FdFlags::empty()).expect("fd3");
            let eventfd3 = new_eventfd(current_task, 0, EventFdType::Counter, false);
            let eventfd_fd3 =
                current_task.add_file(eventfd3.clone(), FdFlags::empty()).expect("eventfd_fd3");
            let ctx3 = AioContext::create(current_task, 8).expect("ctx3");
            let aio3 = current_task.mm().unwrap().get_aio_context(ctx3.into()).unwrap();
            let cb3 = iocb {
                aio_fildes: fd3.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: page.ptr() as u64,
                aio_nbytes: 12,
                aio_data: 0xdd04,
                aio_flags: IOCB_FLAG_RESFD,
                aio_resfd: eventfd_fd3.raw() as u32,
                ..Default::default()
            };
            let aio3_for_cancel = Arc::clone(&aio3);
            let entered3_c = Arc::clone(&entered3);
            let resume3_c = Arc::clone(&resume3);
            let eventfd3_c = eventfd3.clone();
            let done3 = Arc::new(zx::Event::create());
            let done3_c = Arc::clone(&done3);
            current_task.kernel().kthreads.spawner().spawn_from_request(
                SpawnRequestBuilder::new()
                    .with_debug_name("test-aio-cancel-submitting-none")
                    .with_sync_closure(move |cancel_task: &CurrentTask| {
                        entered3_c
                            .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                            .expect("entered3");
                        aio3_for_cancel
                            .inner
                            .cancel(cb3, iocb_ref)
                            .expect("cancel submitting none");
                        assert!(
                            aio3_for_cancel.inner.results.events.lock().is_empty(),
                            "ECANCELED must not be emitted while async_write is still Submitting"
                        );
                        let mut val = VecOutputBuffer::new(std::mem::size_of::<u64>());
                        assert_eq!(
                            eventfd3_c.read(cancel_task, &mut val),
                            error!(EAGAIN),
                            "eventfd must stay unsignaled while async_write is still Submitting"
                        );
                        resume3_c.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("resume3");
                        done3_c.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("done3");
                    })
                    .build(),
            );
            aio3.submit(current_task, cb3, iocb_ref).expect("submit3");
            done3.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE).expect("done3");
            current_task.files().close(fd3).expect("close fd3");
            current_task.trigger_delayed_releaser();
            assert_eq!(weak_file3.strong_count(), 0);
            assert_eq!(sync3.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert!(!aio3.inner.operations.pending.lock().write_worker_spawned);
            let events3 = aio3
                .get_events(current_task, 1, 2, zx::MonotonicInstant::INFINITE_PAST)
                .expect("events3");
            assert_eq!(events3.len(), 1);
            assert_eq!(events3[0].data, 0xdd04);
            assert_eq!(events3[0].obj, iocb_ref.addr().ptr() as u64);
            assert_eq!(events3[0].res, errno!(ECANCELED).return_value() as i64);
            let mut val3 = VecOutputBuffer::new(std::mem::size_of::<u64>());
            eventfd3.read(current_task, &mut val3).expect("read eventfd3");
            assert_eq!(val3.data(), 1u64.as_bytes());

            // 4. io_cancel followed by stop(false) while async_write is still Submitting retains
            // CancelRequested so activate_async_slot still invokes canceler.cancel().
            let entered4 = Arc::new(zx::Event::create());
            let resume4 = Arc::new(zx::Event::create());
            let cancelled4 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let race_file4 = Anon::new_private_file(
                current_task,
                Box::new(TestSubmittingRaceFile {
                    mode: SubmittingRaceMode::AcceptAfterGate,
                    entered: Arc::clone(&entered4),
                    resume: Arc::clone(&resume4),
                    cancelled_count: Arc::clone(&cancelled4),
                    sync_called: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                }),
                OpenFlags::RDWR,
                "[test-submitting-cancel-then-stop]",
            );
            let weak_file4 = Arc::downgrade(&race_file4);
            let fd4 = current_task.add_file(race_file4, FdFlags::empty()).expect("fd4");
            let eventfd4 = new_eventfd(current_task, 0, EventFdType::Counter, false);
            let eventfd_fd4 =
                current_task.add_file(eventfd4.clone(), FdFlags::empty()).expect("eventfd_fd4");
            let ctx4 = AioContext::create(current_task, 8).expect("ctx4");
            let aio4 = current_task.mm().unwrap().get_aio_context(ctx4.into()).unwrap();
            let cb4 = iocb {
                aio_fildes: fd4.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: page.ptr() as u64,
                aio_nbytes: 12,
                aio_data: 0xdd05,
                aio_flags: IOCB_FLAG_RESFD,
                aio_resfd: eventfd_fd4.raw() as u32,
                ..Default::default()
            };
            let aio4_for_cancel = Arc::clone(&aio4);
            let entered4_c = Arc::clone(&entered4);
            let resume4_c = Arc::clone(&resume4);
            let eventfd4_c = eventfd4.clone();
            let done4 = Arc::new(zx::Event::create());
            let done4_c = Arc::clone(&done4);
            current_task.kernel().kthreads.spawner().spawn_from_request(
                SpawnRequestBuilder::new()
                    .with_debug_name("test-aio-cancel-submitting-then-stop")
                    .with_sync_closure(move |cancel_task: &CurrentTask| {
                        entered4_c
                            .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                            .expect("entered4");
                        aio4_for_cancel.inner.cancel(cb4, iocb_ref).expect("cancel4");
                        aio4_for_cancel.inner.stop(false);
                        assert!(
                            aio4_for_cancel.inner.results.events.lock().is_empty(),
                            "ECANCELED must not be emitted while async_write is still Submitting"
                        );
                        let mut val = VecOutputBuffer::new(std::mem::size_of::<u64>());
                        assert_eq!(
                            eventfd4_c.read(cancel_task, &mut val),
                            error!(EAGAIN),
                            "eventfd must stay unsignaled while async_write is still Submitting"
                        );
                        resume4_c.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("resume4");
                        done4_c.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("done4");
                    })
                    .build(),
            );
            aio4.submit(current_task, cb4, iocb_ref).expect("submit4");
            done4.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE).expect("done4");
            current_task.files().close(fd4).expect("close fd4");
            current_task.trigger_delayed_releaser();
            assert_eq!(weak_file4.strong_count(), 0);
            assert_eq!(cancelled4.load(std::sync::atomic::Ordering::SeqCst), 1);
            let events4 = aio4
                .get_events(current_task, 1, 2, zx::MonotonicInstant::INFINITE_PAST)
                .expect("events4");
            assert_eq!(events4.len(), 1);
            assert_eq!(events4[0].data, 0xdd05);
            assert_eq!(events4[0].obj, iocb_ref.addr().ptr() as u64);
            assert_eq!(events4[0].res, errno!(ECANCELED).return_value() as i64);
            let mut val4 = VecOutputBuffer::new(std::mem::size_of::<u64>());
            eventfd4.read(current_task, &mut val4).expect("read eventfd4");
            assert_eq!(val4.data(), 1u64.as_bytes());

            // 5. Returning Ok(None) without a concurrent io_cancel converts the Submitting slot
            // into a queued synchronous fallback operation, spawns the write worker lazily, and
            // delivers the resulting io_event.
            let entered5 = Arc::new(zx::Event::create());
            let resume5 = Arc::new(zx::Event::create());
            resume5.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("pre-signal resume5");
            let sync5 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let race_file5 = Anon::new_private_file(
                current_task,
                Box::new(TestSubmittingRaceFile {
                    mode: SubmittingRaceMode::FallbackNoneAfterGate,
                    entered: Arc::clone(&entered5),
                    resume: Arc::clone(&resume5),
                    cancelled_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    sync_called: Arc::clone(&sync5),
                }),
                OpenFlags::RDWR,
                "[test-submitting-fallback-to-sync]",
            );
            let fd5 = current_task.add_file(race_file5, FdFlags::empty()).expect("fd5");
            let ctx5 = AioContext::create(current_task, 8).expect("ctx5");
            let aio5 = current_task.mm().unwrap().get_aio_context(ctx5.into()).unwrap();
            let cb5 = iocb {
                aio_fildes: fd5.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: page.ptr() as u64,
                aio_nbytes: 12,
                aio_data: 0xdd06,
                ..Default::default()
            };
            aio5.submit(current_task, cb5, iocb_ref).expect("submit5");
            let events5 = aio5
                .get_events(current_task, 1, 1, zx::MonotonicInstant::INFINITE)
                .expect("get_events5");
            assert_eq!(events5.len(), 1);
            assert_eq!(events5[0].data, 0xdd06);
            assert_eq!(events5[0].res, 12);
            assert_eq!(sync5.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert!(aio5.inner.operations.pending.lock().write_worker_spawned);

            // 6. A write that commits Ok(n) after io_cancel marks Submitting as CancelRequested
            // emits the committed byte count instead of hiding it behind ECANCELED.
            let entered6 = Arc::new(zx::Event::create());
            let resume6 = Arc::new(zx::Event::create());
            let race_file6 = Anon::new_private_file(
                current_task,
                Box::new(TestSubmittingRaceFile {
                    mode: SubmittingRaceMode::CompleteOkAfterGate,
                    entered: Arc::clone(&entered6),
                    resume: Arc::clone(&resume6),
                    cancelled_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    sync_called: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                }),
                OpenFlags::RDWR,
                "[test-submitting-complete-ok]",
            );
            let weak_file6 = Arc::downgrade(&race_file6);
            let fd6 = current_task.add_file(race_file6, FdFlags::empty()).expect("fd6");
            let eventfd6 = new_eventfd(current_task, 0, EventFdType::Counter, false);
            let eventfd_fd6 =
                current_task.add_file(eventfd6.clone(), FdFlags::empty()).expect("eventfd_fd6");
            let ctx6 = AioContext::create(current_task, 8).expect("ctx6");
            let aio6 = current_task.mm().unwrap().get_aio_context(ctx6.into()).unwrap();
            let cb6 = iocb {
                aio_fildes: fd6.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: page.ptr() as u64,
                aio_nbytes: 12,
                aio_data: 0xdd07,
                aio_flags: IOCB_FLAG_RESFD,
                aio_resfd: eventfd_fd6.raw() as u32,
                ..Default::default()
            };
            let aio6_for_cancel = Arc::clone(&aio6);
            let entered6_c = Arc::clone(&entered6);
            let resume6_c = Arc::clone(&resume6);
            let eventfd6_c = eventfd6.clone();
            let done6 = Arc::new(zx::Event::create());
            let done6_c = Arc::clone(&done6);
            current_task.kernel().kthreads.spawner().spawn_from_request(
                SpawnRequestBuilder::new()
                    .with_debug_name("test-aio-cancel-submitting-complete-ok")
                    .with_sync_closure(move |cancel_task: &CurrentTask| {
                        entered6_c
                            .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                            .expect("entered6");
                        aio6_for_cancel
                            .inner
                            .cancel(cb6, iocb_ref)
                            .expect("cancel submitting complete ok");
                        assert!(
                            aio6_for_cancel.inner.results.events.lock().is_empty(),
                            "event must not be emitted while async_write is still Submitting"
                        );
                        let mut val = VecOutputBuffer::new(std::mem::size_of::<u64>());
                        assert_eq!(
                            eventfd6_c.read(cancel_task, &mut val),
                            error!(EAGAIN),
                            "eventfd must stay unsignaled while async_write is still Submitting"
                        );
                        resume6_c.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("resume6");
                        done6_c.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("done6");
                    })
                    .build(),
            );
            aio6.submit(current_task, cb6, iocb_ref).expect("submit6");
            done6.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE).expect("done6");
            current_task.files().close(fd6).expect("close fd6");
            current_task.trigger_delayed_releaser();
            assert_eq!(weak_file6.strong_count(), 0);
            let events6 = aio6
                .get_events(current_task, 1, 2, zx::MonotonicInstant::INFINITE_PAST)
                .expect("events6");
            assert_eq!(events6.len(), 1);
            assert_eq!(events6[0].data, 0xdd07);
            assert_eq!(events6[0].obj, iocb_ref.addr().ptr() as u64);
            assert_eq!(events6[0].res, 12);
            let mut val6 = VecOutputBuffer::new(std::mem::size_of::<u64>());
            eventfd6.read(current_task, &mut val6).expect("read eventfd6");
            assert_eq!(val6.data(), 1u64.as_bytes());
        })
        .await;
    }

    struct TestErrAsyncFile;

    impl FileOps for TestErrAsyncFile {
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn supports_async_io(&self) -> bool {
            true
        }

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            unreachable!()
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            unreachable!()
        }

        fn async_read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _max_len: usize,
            mut completer: AsyncReadCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            completer.disarm();
            error!(EIO)
        }

        fn async_write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn InputBuffer,
            mut completer: AsyncWriteCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            completer.disarm();
            error!(ENOSPC)
        }
    }

    #[::fuchsia::test]
    async fn test_max_operations_saturation_reclamation_errors_and_fifo_cancel() {
        spawn_kernel_and_run(async |current_task| {
            let page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(page, b"data").expect("write");
            let iocb_page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_ref1 = IocbPtr::new(iocb_page);
            let iocb_ref2 = IocbPtr::new((iocb_page + std::mem::size_of::<iocb>()).unwrap());
            let iocb_ref3 = IocbPtr::new((iocb_page + 2 * std::mem::size_of::<iocb>()).unwrap());

            let sync_unblock = Arc::new(zx::Event::create());
            let sync_file = Anon::new_private_file(
                current_task,
                Box::new(TestGatedReadFile {
                    unblock: Arc::clone(&sync_unblock),
                    payload: b"sync".to_vec(),
                }),
                OpenFlags::RDONLY,
                "[test-sat-sync]",
            );
            let sync_fd = current_task.add_file(sync_file, FdFlags::empty()).expect("sync_fd");

            let async_ops = TestAsyncIoFile::new(None);
            let pending_reads = Arc::clone(&async_ops.pending_reads);
            let cancelled_order = Arc::clone(&async_ops.cancelled_order);
            let async_file = Anon::new_private_file(
                current_task,
                Box::new(async_ops),
                OpenFlags::RDWR,
                "[test-sat-async]",
            );
            let async_fd = current_task.add_file(async_file, FdFlags::empty()).expect("async_fd");

            let err_file = Anon::new_private_file(
                current_task,
                Box::new(TestErrAsyncFile),
                OpenFlags::RDWR,
                "[test-sat-err]",
            );
            let err_fd = current_task.add_file(err_file, FdFlags::empty()).expect("err_fd");

            // max_operations = 2: 1 in-flight sync op + 1 active async op saturates the context.
            let ctx_id = AioContext::create(current_task, 2).expect("create");
            let aio_ctx =
                current_task.mm().unwrap().get_aio_context(ctx_id.into()).expect("aio_ctx");

            let cb_sync = iocb {
                aio_fildes: sync_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: page.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0xee01,
                ..Default::default()
            };
            let cb_async = iocb {
                aio_fildes: async_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: page.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0xee02,
                ..Default::default()
            };

            aio_ctx.submit(current_task, cb_sync, iocb_ref1).expect("submit sync");
            aio_ctx.submit(current_task, cb_async, iocb_ref2).expect("submit async");
            assert_eq!(aio_ctx.submit(current_task, cb_async, iocb_ref3), error!(EAGAIN));

            // Completing the async op reclaims 1 slot.
            let (_, rc) = pending_reads.lock().pop_front().expect("rc");
            rc.complete_with(|out| out.write(b"ok"));
            let ev1 = aio_ctx
                .get_events(current_task, 1, 2, zx::MonotonicInstant::INFINITE)
                .expect("ev1");
            assert_eq!((ev1[0].data, ev1[0].res), (0xee02, 2));

            // Inline Err(EIO) and EFAULT writes both complete via io_event and reclaim their slot.
            let cb_err_read = iocb {
                aio_fildes: err_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: page.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0xee03,
                ..Default::default()
            };
            aio_ctx.submit(current_task, cb_err_read, iocb_ref3).expect("submit err read");
            let cb_efault_write = iocb {
                aio_fildes: async_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: 0,
                aio_nbytes: 4,
                aio_data: 0xee04,
                ..Default::default()
            };
            aio_ctx.submit(current_task, cb_efault_write, iocb_ref3).expect("submit efault write");
            let ev_errs = aio_ctx
                .get_events(current_task, 2, 4, zx::MonotonicInstant::INFINITE)
                .expect("ev_errs");
            assert_eq!(
                (ev_errs[0].data, ev_errs[0].res),
                (0xee03, errno!(EIO).return_value() as i64)
            );
            assert_eq!(
                (ev_errs[1].data, ev_errs[1].res),
                (0xee04, errno!(EFAULT).return_value() as i64)
            );

            // Completing the in-flight sync op reclaims the second slot.
            sync_unblock.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("unblock sync");
            let ev_sync = aio_ctx
                .get_events(current_task, 1, 2, zx::MonotonicInstant::INFINITE)
                .expect("ev_sync");
            assert_eq!((ev_sync[0].data, ev_sync[0].res), (0xee01, 4));

            // Two active async ops sharing the same `iocb_addr` cancel in deterministic FIFO order.
            aio_ctx.submit(current_task, cb_async, iocb_ref2).expect("dup 1");
            aio_ctx.submit(current_task, cb_async, iocb_ref2).expect("dup 2");
            assert_eq!(aio_ctx.submit(current_task, cb_async, iocb_ref2), error!(EAGAIN));
            aio_ctx.cancel(current_task, cb_async, iocb_ref2).expect("cancel first");
            aio_ctx.cancel(current_task, cb_async, iocb_ref2).expect("cancel second");
            assert_eq!(aio_ctx.cancel(current_task, cb_async, iocb_ref2), error!(EINVAL));
            assert_eq!(*cancelled_order.lock(), vec![1, 2]);
            pending_reads.lock().iter_mut().for_each(|(_, c)| c.disarm());
            pending_reads.lock().clear();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mixed_sync_and_async_with_local_executor_mm_drop() {
        spawn_kernel_and_run(async |current_task| {
            let child_builder = current_task.clone_task_builder_for_test(0, None);
            let child_task_ref = Arc::clone(&child_builder.task);
            let weak_child_mm = Arc::downgrade(&child_builder.task.mm().expect("child mm"));

            let write_started = Arc::new(zx::Event::create());
            let unblock_write = Arc::new(zx::Event::create());
            let pinned_mm = Arc::new(zx::Event::create());
            let resume_writer = Arc::new(zx::Event::create());
            let local_exec_done = Arc::new(zx::Event::create());

            let write_started_c = Arc::clone(&write_started);
            let unblock_write_c = Arc::clone(&unblock_write);
            let pinned_mm_c = Arc::clone(&pinned_mm);
            let resume_writer_c = Arc::clone(&resume_writer);
            let local_exec_done_c = Arc::clone(&local_exec_done);
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            crate::execution::execute_task(
                child_builder,
                move |child_task| {
                    let child_thread = fuchsia_runtime::with_thread_self(|thread| {
                        thread.duplicate_handle(zx::Rights::WAIT)
                    })
                    .expect("duplicate child thread");

                    let page = map_memory(child_task, UserAddress::default(), *PAGE_SIZE);
                    child_task.write_memory(page, b"w").expect("init write buf");
                    let read_buf = (page + 64usize).expect("read_buf");
                    let iocb_page = map_memory(child_task, UserAddress::default(), *PAGE_SIZE);
                    let iocb_ref1 = IocbPtr::new(iocb_page);
                    let iocb_ref2 =
                        IocbPtr::new((iocb_page + std::mem::size_of::<iocb>()).unwrap());

                    let sync_write_state = Arc::new(TestPipeLockRaceState {
                        pipe_lock: Default::default(),
                        first_write_done: zx::Event::create(),
                        resume_second_write: zx::Event::create(),
                        read_closed: unblock_write_c
                            .duplicate_handle(zx::Rights::SAME_RIGHTS)
                            .expect("dup unblock_write"),
                        write_started: write_started_c
                            .duplicate_handle(zx::Rights::SAME_RIGHTS)
                            .expect("dup write_started"),
                    });
                    let sync_write_file = Anon::new_private_file(
                        child_task,
                        Box::new(TestPipeLockRaceWriteFile { state: sync_write_state }),
                        OpenFlags::WRONLY,
                        "[test-mixed-sync-write]",
                    );
                    let sync_write_fd = child_task
                        .add_file(sync_write_file, FdFlags::empty())
                        .expect("add sync_write_fd");

                    let async_ops = TestAsyncIoFile::new(None);
                    let pending_reads = Arc::clone(&async_ops.pending_reads);
                    let async_file = Anon::new_private_file(
                        child_task,
                        Box::new(async_ops),
                        OpenFlags::RDWR,
                        "[test-mixed-async-read]",
                    );
                    let async_fd =
                        child_task.add_file(async_file, FdFlags::empty()).expect("add async_fd");

                    let ctx_id = AioContext::create(child_task, 8).expect("create");
                    let aio_ctx =
                        child_task.mm().unwrap().get_aio_context(ctx_id.into()).expect("aio_ctx");
                    let write_worker_done = aio_ctx
                        .inner
                        .write_worker
                        .done
                        .duplicate_handle(zx::Rights::SAME_RIGHTS)
                        .expect("dup write_worker_done");

                    // 1. Submit a blocking sync fallback write so `write_worker` is active.
                    let cb_write = iocb {
                        aio_fildes: sync_write_fd.raw() as u32,
                        aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                        aio_buf: page.ptr() as u64,
                        aio_nbytes: 1,
                        aio_data: 0xff01,
                        ..Default::default()
                    };
                    aio_ctx.submit(child_task, cb_write, iocb_ref1).expect("submit sync write");
                    write_started_c
                        .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                        .expect("write_worker active");

                    // 2. Submit a direct async read and complete it on Starnix's single-threaded
                    // main `LocalExecutor` while `child_task` exits and drops the user
                    // `Arc<MemoryManager>`.
                    let cb_read = iocb {
                        aio_fildes: async_fd.raw() as u32,
                        aio_lio_opcode: IOCB_CMD_PREAD as u16,
                        aio_buf: read_buf.ptr() as u64,
                        aio_nbytes: 16,
                        aio_data: 0xff02,
                        ..Default::default()
                    };
                    aio_ctx.submit(child_task, cb_read, iocb_ref2).expect("submit async read");
                    let (_, read_completer) =
                        pending_reads.lock().pop_front().expect("read_completer");

                    let pinned_c = Arc::clone(&pinned_mm_c);
                    let resume_c = Arc::clone(&resume_writer_c);
                    let done_c = Arc::clone(&local_exec_done_c);
                    child_task.kernel().kthreads.spawn_future(
                        async move || {
                            read_completer.complete_with(move |out| {
                                let n1 = out.write(b"first-")?;
                                let _ = pinned_c.signal(zx::Signals::NONE, zx::Signals::USER_0);
                                resume_c
                                    .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                                    .expect("resume writer");
                                let n2 = out.write(b"second")?;
                                Ok(n1 + n2)
                            });
                            let _ = done_c.signal(zx::Signals::NONE, zx::Signals::USER_0);
                        },
                        "test-aio-local-executor-mm-drop",
                    );

                    pinned_mm_c
                        .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                        .expect("pinned mm on LocalExecutor");

                    let weak_aio_inner = Arc::downgrade(&aio_ctx.inner);
                    drop(aio_ctx);
                    tx.send((child_thread, write_worker_done, weak_aio_inner))
                        .expect("send handles");
                    child_task.write().set_exiting(crate::task::ExitStatus::Exit(0));
                    error!(EHWPOISON)
                },
                |_| {},
            )
            .expect("execute_task");

            let (child_thread, write_worker_done, weak_aio_inner) =
                rx.recv().expect("recv handles");
            // Wait until `child_thread` has detached its `SharedMemoryManager` and entered
            // `exit_aio()` -> `wait_for_completing_reads()`.
            loop {
                if child_task_ref.mm().is_err() {
                    if let Some(inner) = weak_aio_inner.upgrade() {
                        if !inner.operations.pending.lock().completing_read_waiters.is_empty() {
                            break;
                        }
                    }
                }
                std::thread::yield_now();
            }
            assert!(
                weak_child_mm.strong_count() >= 2,
                "exit_aio() must hold Arc<MemoryManager> alongside LocalExecutor during completion"
            );

            // Resume the `LocalExecutor` completion while `write_worker` is STILL blocked.
            // Because `exit_aio()` holds a strong `Arc<MemoryManager>` across
            // `wait_for_completing_reads()`, the completion callback never drops the final
            // `Arc<MemoryManager>` and `LocalExecutor` returns immediately without blocking on
            // `write_worker`.
            resume_writer.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("resume");
            local_exec_done
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("LocalExecutor returned without blocking on write_worker");

            // Confirm `LocalExecutor` remains responsive while `write_worker` is still blocked.
            let ping = Arc::new(zx::Event::create());
            let ping_c = Arc::clone(&ping);
            current_task.kernel().kthreads.spawn_future(
                async move || {
                    let _ = ping_c.signal(zx::Signals::NONE, zx::Signals::USER_0);
                },
                "test-aio-local-executor-ping",
            );
            ping.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("LocalExecutor remains unblocked");

            // Now unblock `write_worker` so `exit_aio()` on `child_thread` finishes cleanly.
            unblock_write.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("unblock write");
            write_worker_done
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("write_worker exited");
            child_thread
                .wait_one(zx::Signals::THREAD_TERMINATED, zx::MonotonicInstant::INFINITE)
                .expect("child thread exited");
            assert!(weak_child_mm.upgrade().is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_async_completion_drops_file_before_event_emission() {
        spawn_kernel_and_run(async |current_task| {
            let page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(page, b"ping").expect("write");
            let iocb_page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_ref1 = IocbPtr::new(iocb_page);
            let iocb_ref2 = IocbPtr::new((iocb_page + std::mem::size_of::<iocb>()).unwrap());

            let ctx_id = AioContext::create(current_task, 4).expect("create");
            let aio_ctx =
                current_task.mm().unwrap().get_aio_context(ctx_id.into()).expect("aio_ctx");

            // Write path: `finish_async_slot` must drop `ActiveAsyncOp::file` before returning
            // `should_emit = true`, so userspace never observes completion while AIO still pins
            // the file.
            let write_ops = TestAsyncIoFile::new(None);
            let pending_writes = Arc::clone(&write_ops.pending_writes);
            let write_file = Anon::new_private_file(
                current_task,
                Box::new(write_ops),
                OpenFlags::RDWR,
                "[test-drop-order-write]",
            );
            let weak_write_file = Arc::downgrade(&write_file);
            let write_fd = current_task.add_file(write_file, FdFlags::empty()).expect("write_fd");
            let cb_write = iocb {
                aio_fildes: write_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: page.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0xaa01,
                ..Default::default()
            };
            aio_ctx.submit(current_task, cb_write, iocb_ref1).expect("submit write");
            current_task.files().close(write_fd).expect("close write_fd");
            current_task.trigger_delayed_releaser();
            assert_eq!(weak_write_file.strong_count(), 1);

            let write_async_id = *aio_ctx
                .inner
                .operations
                .pending
                .lock()
                .active_async_ops
                .keys()
                .next()
                .expect("write slot");
            assert!(matches!(
                aio_ctx.inner.operations.finish_async_slot(write_async_id, true),
                FinishAsyncSlot::EmitResult
            ));
            assert_eq!(
                weak_write_file.strong_count(),
                0,
                "finish_async_slot must release ActiveAsyncOp::file before returning should_emit"
            );
            pending_writes.lock().pop_front().expect("wc").1.disarm();

            // Read completion path: `finish_async_read_completion` must likewise drop
            // `ActiveAsyncOp::file` before returning `should_emit = true`.
            let read_ops = TestAsyncIoFile::new(None);
            let pending_reads = Arc::clone(&read_ops.pending_reads);
            let read_file = Anon::new_private_file(
                current_task,
                Box::new(read_ops),
                OpenFlags::RDWR,
                "[test-drop-order-read]",
            );
            let weak_read_file = Arc::downgrade(&read_file);
            let read_fd = current_task.add_file(read_file, FdFlags::empty()).expect("read_fd");
            let cb_read = iocb {
                aio_fildes: read_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: page.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0xaa02,
                ..Default::default()
            };
            aio_ctx.submit(current_task, cb_read, iocb_ref2).expect("submit read");
            current_task.files().close(read_fd).expect("close read_fd");
            current_task.trigger_delayed_releaser();
            assert_eq!(weak_read_file.strong_count(), 1);

            let read_async_id = *aio_ctx
                .inner
                .operations
                .pending
                .lock()
                .active_async_ops
                .keys()
                .next()
                .expect("read slot");
            assert!(aio_ctx.inner.operations.begin_async_read_completion(read_async_id));
            assert_eq!(weak_read_file.strong_count(), 1);
            let (should_emit, _) =
                aio_ctx.inner.operations.finish_async_read_completion(read_async_id);
            assert!(should_emit);
            assert_eq!(
                weak_read_file.strong_count(),
                0,
                "finish_async_read_completion must release ActiveAsyncOp::file before returning"
            );
            pending_reads.lock().pop_front().expect("rc").1.disarm();
            current_task.trigger_delayed_releaser();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_cancel_queued_write_posts_cancelled_event_and_destroy_interrupts_write() {
        spawn_kernel_and_run(async |current_task| {
            struct TestWaiterBlockedWriteFile {
                write_started: Arc<zx::Event>,
                close_saw_cancelled: Arc<Mutex<Option<bool>>>,
            }

            impl FileOps for TestWaiterBlockedWriteFile {
                fileops_impl_seekless!();
                fileops_impl_noop_sync!();

                fn read(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                    _offset: usize,
                    _data: &mut dyn OutputBuffer,
                ) -> Result<usize, Errno> {
                    error!(EINVAL)
                }

                fn write(
                    &self,
                    _file: &FileObject,
                    current_task: &CurrentTask,
                    _offset: usize,
                    _data: &mut dyn InputBuffer,
                ) -> Result<usize, Errno> {
                    let _ = self.write_started.signal(zx::Signals::NONE, zx::Signals::USER_0);
                    let waiter = Waiter::new();
                    waiter.wait(current_task)?;
                    Ok(0)
                }

                fn close(self: Box<Self>, _file: &FileObjectState, current_task: &CurrentTask) {
                    *self.close_saw_cancelled.lock() = Some(current_task.is_work_cancelled());
                }
            }

            let user_buf = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(user_buf, b"payload").expect("write payload");
            let iocb_addr1 = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_ref1 = IocbPtr::new(iocb_addr1);
            let iocb_addr2 = (iocb_addr1 + std::mem::size_of::<iocb>()).expect("iocb2 addr");
            let iocb_ref2 = IocbPtr::new(iocb_addr2);

            let write_started = Arc::new(zx::Event::create());
            let close_saw_cancelled = Arc::new(Mutex::new(None));
            let blocked_file = Anon::new_private_file(
                current_task,
                Box::new(TestWaiterBlockedWriteFile {
                    write_started: Arc::clone(&write_started),
                    close_saw_cancelled: Arc::clone(&close_saw_cancelled),
                }),
                OpenFlags::WRONLY,
                "[test-blocked-write]",
            );
            let weak_blocked_file = Arc::downgrade(&blocked_file);
            let blocked_fd =
                current_task.add_file(blocked_file, FdFlags::empty()).expect("add blocked file");

            let written = Arc::new(Mutex::new(Vec::new()));
            let sink_file = Anon::new_private_file(
                current_task,
                Box::new(TestSinkFile { written: Arc::clone(&written) }),
                OpenFlags::WRONLY,
                "[test-sink]",
            );
            let sink_fd = current_task.add_file(sink_file, FdFlags::empty()).expect("add sink");

            let eventfd = new_eventfd(current_task, 0, EventFdType::Counter, false);
            let eventfd_fd =
                current_task.add_file(eventfd.clone(), FdFlags::empty()).expect("add eventfd");

            let cb1 = iocb {
                aio_fildes: blocked_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: user_buf.ptr() as u64,
                aio_nbytes: 7,
                aio_offset: 0,
                aio_data: 0x3333,
                ..Default::default()
            };
            let cb2 = iocb {
                aio_fildes: sink_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: user_buf.ptr() as u64,
                aio_nbytes: 7,
                aio_offset: 0,
                aio_data: 0x4444,
                aio_flags: IOCB_FLAG_RESFD,
                aio_resfd: eventfd_fd.raw() as u32,
                ..Default::default()
            };

            let ctx_id = AioContext::create(current_task, 16).expect("create aio context");
            let aio_ctx = current_task
                .mm()
                .expect("mm")
                .get_aio_context(ctx_id.into())
                .expect("get aio context");
            aio_ctx.submit(current_task, cb1, iocb_ref1).expect("submit blocked write");
            aio_ctx.submit(current_task, cb2, iocb_ref2).expect("submit sink write");

            // Once the write worker is blocked in the first write, the second write is queued.
            write_started
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("write started");

            aio_ctx.cancel(current_task, cb2, iocb_ref2).expect("cancel queued write");
            assert_eq!(aio_ctx.cancel(current_task, cb2, iocb_ref2), error!(EINVAL));

            // The cancelled operation must still complete through the ring and the eventfd.
            let events = aio_ctx
                .get_events(current_task, 1, 2, zx::MonotonicInstant::INFINITE_PAST)
                .expect("get_events");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].data, 0x4444);
            assert_eq!(events[0].obj, iocb_addr2.ptr() as u64);
            assert_eq!(events[0].res, errno!(ECANCELED).return_value() as i64);

            let mut eventfd_value = VecOutputBuffer::new(std::mem::size_of::<u64>());
            eventfd.read(current_task, &mut eventfd_value).expect("read eventfd");
            assert_eq!(eventfd_value.data(), 1u64.as_bytes());

            // Close `blocked_fd` before `destroy()` so the write worker releases the last
            // reference and runs `FileOps::close` right after `finish_active_sync_op`.
            current_task.files().close(blocked_fd).expect("close blocked_fd");
            current_task.trigger_delayed_releaser();

            // Explicit io_destroy interrupts the blocked write worker.
            std::mem::drop(aio_ctx);
            let aio_ctx = current_task
                .mm()
                .expect("mm")
                .destroy_aio_context(ctx_id.into())
                .expect("destroy aio context");
            aio_ctx.destroy();
            assert!(
                aio_ctx.inner.results.events.lock().is_empty(),
                "io_destroy teardown must not post a spurious completion event"
            );
            std::mem::drop(aio_ctx);
            current_task.trigger_delayed_releaser();

            assert!(weak_blocked_file.upgrade().is_none());
            assert_eq!(*close_saw_cancelled.lock(), Some(false));
            assert!(written.lock().is_empty(), "cancelled write must not be performed");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_aio_worker_resets_signal_state_between_operations() {
        spawn_kernel_and_run(async |current_task| {
            struct TestBlockUntilWriteFile {
                obs_tx: futures::channel::mpsc::UnboundedSender<(
                    starnix_uapi::pid_t,
                    Weak<Task>,
                    TaskFlags,
                    bool,
                    SigSet,
                )>,
            }

            impl FileOps for TestBlockUntilWriteFile {
                fileops_impl_seekless!();
                fileops_impl_noop_sync!();

                fn read(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                    _offset: usize,
                    _data: &mut dyn OutputBuffer,
                ) -> Result<usize, Errno> {
                    error!(EINVAL)
                }

                fn write(
                    &self,
                    _file: &FileObject,
                    current_task: &CurrentTask,
                    _offset: usize,
                    data: &mut dyn InputBuffer,
                ) -> Result<usize, Errno> {
                    let tid = current_task.get_tid();
                    let weak_task = current_task.weak_task();
                    let flags = current_task.flags();
                    let interrupt_pending = current_task.is_interrupt_pending();
                    let pending_signals = current_task.read().task_specific_pending_signals();
                    self.obs_tx
                        .unbounded_send((tid, weak_task, flags, interrupt_pending, pending_signals))
                        .expect("send write obs");
                    let event = InterruptibleEvent::new();
                    let guard = event.begin_wait();
                    event.notify();
                    current_task.block_until(
                        guard,
                        zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(30)),
                    )?;
                    Ok(data.read_all()?.len())
                }
            }

            let user_buf = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(user_buf, b"ping").expect("write payload");
            let iocb_page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let iocb_ref1 = IocbPtr::new(iocb_page);
            let iocb_ref2 = IocbPtr::new((iocb_page + std::mem::size_of::<iocb>()).unwrap());
            let iocb_ref3 = IocbPtr::new((iocb_page + 2 * std::mem::size_of::<iocb>()).unwrap());

            let (obs_tx, mut obs_rx) = futures::channel::mpsc::unbounded();
            let block_file = Anon::new_private_file(
                current_task,
                Box::new(TestBlockUntilWriteFile { obs_tx }),
                OpenFlags::WRONLY,
                "[test-aio-block-write]",
            );
            let block_fd = current_task.add_file(block_file, FdFlags::empty()).expect("block_fd");

            let (pipe_read, pipe_write) = new_pipe(current_task).expect("new_pipe");
            drop(pipe_read);
            current_task.trigger_delayed_releaser();
            let pipe_fd = current_task.add_file(pipe_write, FdFlags::empty()).expect("pipe_fd");

            let ctx_id = AioContext::create(current_task, 16).expect("create aio context");
            let aio_ctx =
                current_task.mm().expect("mm").get_aio_context(ctx_id.into()).expect("aio_ctx");

            let timeout = || zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(30));

            // 1. Run an initial write to capture the persistent AIO write worker task.
            let cb1 = iocb {
                aio_fildes: block_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: user_buf.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 1,
                ..Default::default()
            };
            aio_ctx.submit(current_task, cb1, iocb_ref1).expect("submit probe write");
            let events = aio_ctx.get_events(current_task, 1, 1, timeout()).expect("get event 1");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].data, 1);
            assert_eq!(events[0].res, 4);
            let (first_tid, worker_weak, _, _, _) = obs_rx.next().await.expect("probe obs");
            let worker_task = worker_weak.upgrade().expect("aio write worker alive");

            // 2. Write to a broken pipe on the same AIO write worker, triggering `EPIPE` +
            // `SIGPIPE`.
            let cb2 = iocb {
                aio_fildes: pipe_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: user_buf.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 2,
                ..Default::default()
            };
            aio_ctx.submit(current_task, cb2, iocb_ref2).expect("submit broken pipe write");
            let events = aio_ctx.get_events(current_task, 1, 1, timeout()).expect("get event 2");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].data, 2);
            assert_eq!(events[0].res, -(EPIPE.error_code() as i64));

            // Wait for the worker to park in `block_until_dequeue` without busy-spinning on
            // `EINTR`, and verify its per-task signal state was reset.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !worker_task.read().is_blocked() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for AIO worker to block in block_until_dequeue"
                );
                fuchsia_async::Timer::new(std::time::Duration::from_millis(10)).await;
            }
            assert!(!worker_task.flags().intersects(TaskFlags::SIGNAL_STATE_FLAGS));
            assert!(!worker_task.is_interrupt_pending());
            assert_eq!(worker_task.read().task_specific_pending_signals(), SigSet::default());

            // 3. Queue a signal while the worker is blocked in `block_until_dequeue` and verify
            // it clears the signal and returns to a blocked wait instead of spinning.
            send_standard_signal(&worker_task, SignalInfo::kernel(SIGPIPE));
            let idle_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                if worker_task.read().is_blocked()
                    && !worker_task.flags().intersects(TaskFlags::SIGNAL_STATE_FLAGS)
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < idle_deadline,
                    "timed out waiting for AIO worker to clear idle signal and re-block"
                );
                fuchsia_async::Timer::new(std::time::Duration::from_millis(10)).await;
            }

            // 4. A subsequent blocking write on the same AIO worker must observe clean signal
            // state and complete `block_until` without `EINTR`.
            let cb3 = iocb {
                aio_fildes: block_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: user_buf.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 3,
                ..Default::default()
            };
            aio_ctx.submit(current_task, cb3, iocb_ref3).expect("submit follow-up write");
            let events = aio_ctx.get_events(current_task, 1, 1, timeout()).expect("get event 3");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].data, 3);
            assert_eq!(events[0].res, 4);

            let (second_tid, _, flags, interrupt_pending, pending_signals) =
                obs_rx.next().await.expect("follow-up obs");
            assert_eq!(second_tid, first_tid);
            assert!(!flags.intersects(TaskFlags::SIGNAL_STATE_FLAGS));
            assert!(!interrupt_pending);
            assert_eq!(pending_signals, SigSet::default());

            aio_ctx.destroy();
        })
        .await;
    }

    struct TestFallbackOrderingFile {
        max_async_len: usize,
        async_write_calls: Arc<std::sync::atomic::AtomicUsize>,
        async_read_calls: Arc<std::sync::atomic::AtomicUsize>,
        sync_write_entered: Arc<zx::Event>,
        sync_write_gate: Arc<zx::Event>,
        sync_read_entered: Arc<zx::Event>,
        sync_read_gate: Arc<zx::Event>,
        writes_recorded: Arc<Mutex<Vec<(&'static str, Vec<u8>)>>>,
        reads_recorded: Arc<Mutex<Vec<&'static str>>>,
    }

    impl FileOps for TestFallbackOrderingFile {
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn supports_async_io(&self) -> bool {
            true
        }

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            let _ = self.sync_read_entered.signal(zx::Signals::NONE, zx::Signals::USER_0);
            let _ =
                self.sync_read_gate.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE);
            self.reads_recorded.lock().push("sync");
            data.write(b"sync")
        }

        fn write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            let _ = self.sync_write_entered.signal(zx::Signals::NONE, zx::Signals::USER_0);
            let _ =
                self.sync_write_gate.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE);
            let bytes = data.read_all()?;
            let len = bytes.len();
            self.writes_recorded.lock().push(("sync", bytes));
            Ok(len)
        }

        fn async_read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            max_len: usize,
            mut completer: AsyncReadCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            self.async_read_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if max_len > self.max_async_len {
                completer.disarm();
                return Ok(None);
            }
            self.reads_recorded.lock().push("async");
            completer.complete_with(|out| out.write(b"fast"));
            Ok(Some(AsyncIoCanceler::new(|| {})))
        }

        fn async_write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn InputBuffer,
            mut completer: AsyncWriteCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            self.async_write_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if data.available() > self.max_async_len {
                completer.disarm();
                return Ok(None);
            }
            let bytes = data.read_all()?;
            let len = bytes.len();
            self.writes_recorded.lock().push(("async", bytes));
            completer.complete(Ok(len));
            Ok(Some(AsyncIoCanceler::new(|| {})))
        }
    }

    #[::fuchsia::test]
    async fn test_async_fallback_preserves_per_file_fifo_and_defers_write_reads() {
        spawn_kernel_and_run(async |current_task| {
            let page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let w1_buf = page;
            let w2_buf = (page + 16u64).unwrap();
            let w3_buf = (page + 48u64).unwrap();
            let v1_buf = (page + 64u64).unwrap();
            let v2_buf = (page + 80u64).unwrap();
            let iov_buf = (page + 96u64).unwrap();
            let w4_buf = (page + 160u64).unwrap();
            let r_buf = (page + 192u64).unwrap();
            let unmapped_buf = UserAddress::from(0x1000u64);

            current_task.write_memory(w1_buf, b"W1__").expect("w1");
            current_task.write_memory(w2_buf, b"W2_INITIAL").expect("w2");
            current_task.write_memory(w3_buf, b"W3__").expect("w3");
            current_task.write_memory(v1_buf, b"V1+").expect("v1");
            current_task.write_memory(v2_buf, b"V2").expect("v2");
            current_task.write_memory(w4_buf, b"W4__").expect("w4");
            let iovs = [
                UserBuffer { address: v1_buf, length: 3 },
                UserBuffer { address: v2_buf, length: 2 },
            ];
            current_task.write_objects(UserRef::new(iov_buf), &iovs).expect("write iovs");

            let async_write_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let async_read_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let sync_write_entered = Arc::new(zx::Event::create());
            let sync_write_gate = Arc::new(zx::Event::create());
            let sync_read_entered = Arc::new(zx::Event::create());
            let sync_read_gate = Arc::new(zx::Event::create());
            let writes_recorded = Arc::new(Mutex::new(Vec::new()));
            let reads_recorded = Arc::new(Mutex::new(Vec::new()));

            let file1 = Anon::new_private_file(
                current_task,
                Box::new(TestFallbackOrderingFile {
                    max_async_len: 4,
                    async_write_calls: Arc::clone(&async_write_calls),
                    async_read_calls: Arc::clone(&async_read_calls),
                    sync_write_entered: Arc::clone(&sync_write_entered),
                    sync_write_gate: Arc::clone(&sync_write_gate),
                    sync_read_entered: Arc::clone(&sync_read_entered),
                    sync_read_gate: Arc::clone(&sync_read_gate),
                    writes_recorded: Arc::clone(&writes_recorded),
                    reads_recorded: Arc::clone(&reads_recorded),
                }),
                OpenFlags::RDWR,
                "[test-fallback-fifo-1]",
            );
            let fd1 = current_task.add_file(file1, FdFlags::empty()).expect("fd1");

            // Unrelated async file on the same AioContext must not be serialized behind file1.
            let other_ops = TestAsyncIoFile::new(None);
            let other_pending_writes = Arc::clone(&other_ops.pending_writes);
            let file2 = Anon::new_private_file(
                current_task,
                Box::new(other_ops),
                OpenFlags::RDWR,
                "[test-fallback-fifo-other]",
            );
            let fd2 = current_task.add_file(file2, FdFlags::empty()).expect("fd2");

            let ctx_id = AioContext::create(current_task, 16).expect("create ctx");
            let aio = current_task.mm().unwrap().get_aio_context(ctx_id.into()).unwrap();

            let iocb_ref = |idx: u64| IocbPtr::new((page + (512u64 + idx * 64u64)).unwrap());

            // 1. Small write takes async fast path.
            let cb_w1 = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: w1_buf.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0x1,
                ..Default::default()
            };
            aio.submit(current_task, cb_w1, iocb_ref(0)).expect("submit w1");
            assert_eq!(async_write_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

            // 2. Oversized write falls back to write_worker (DeferredWrite) and blocks before read.
            let cb_w2 = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: w2_buf.ptr() as u64,
                aio_nbytes: 10,
                aio_data: 0x2,
                ..Default::default()
            };
            aio.submit(current_task, cb_w2, iocb_ref(1)).expect("submit w2");
            assert_eq!(async_write_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
            sync_write_entered
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("w2 entered sync write");

            // 3. Smaller write on the SAME file must queue behind w2 instead of calling async_write.
            let cb_w3 = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: w3_buf.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0x3,
                ..Default::default()
            };
            aio.submit(current_task, cb_w3, iocb_ref(2)).expect("submit w3");
            assert_eq!(
                async_write_calls.load(std::sync::atomic::Ordering::SeqCst),
                2,
                "small write must not bypass queued/active sync fallback write for same file"
            );

            // 4. Vectored PWRITEV, a canceled write, and an EFAULT write queued behind w3.
            let cb_w3v = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITEV as u16,
                aio_buf: iov_buf.ptr() as u64,
                aio_nbytes: 2,
                aio_data: 0x4,
                ..Default::default()
            };
            aio.submit(current_task, cb_w3v, iocb_ref(3)).expect("submit w3v");

            let cb_cancel = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: w3_buf.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0x5,
                ..Default::default()
            };
            aio.submit(current_task, cb_cancel, iocb_ref(4)).expect("submit cancel");
            aio.cancel(current_task, cb_cancel, iocb_ref(4)).expect("cancel queued DeferredWrite");

            let cb_efault = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: unmapped_buf.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0x6,
                ..Default::default()
            };
            aio.submit(current_task, cb_efault, iocb_ref(5)).expect("submit efault");

            // 5. Write on unrelated file2 still dispatches via async_write immediately.
            let cb_other = iocb {
                aio_fildes: fd2.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: w1_buf.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0x7,
                ..Default::default()
            };
            aio.submit(current_task, cb_other, iocb_ref(6)).expect("submit other");
            let (other_bytes, other_completer) =
                other_pending_writes.lock().pop_front().expect("file2 dispatched async");
            assert_eq!(other_bytes, b"W1__");
            other_completer.complete(Ok(4));

            // 6. Update w2's user buffer before releasing sync_write_gate to prove DeferredWrite
            // did not snapshot user memory eagerly during io_submit.
            current_task.write_memory(w2_buf, b"W2_UPDATED").expect("mutate w2");
            sync_write_gate.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("release w2");

            let events = aio
                .get_events(current_task, 7, 16, zx::MonotonicInstant::INFINITE)
                .expect("get write events");
            let ecanceled_res = errno!(ECANCELED).return_value() as i64;
            let efault_res = errno!(EFAULT).return_value() as i64;
            let mut results: BTreeMap<u64, i64> = BTreeMap::new();
            for ev in events {
                results.insert(ev.data, ev.res);
            }
            assert_eq!(results.get(&0x1), Some(&4));
            assert_eq!(results.get(&0x2), Some(&10));
            assert_eq!(results.get(&0x3), Some(&4));
            assert_eq!(results.get(&0x4), Some(&5));
            assert_eq!(results.get(&0x5), Some(&ecanceled_res));
            assert_eq!(results.get(&0x6), Some(&efault_res));
            assert_eq!(results.get(&0x7), Some(&4));

            assert_eq!(
                *writes_recorded.lock(),
                vec![
                    ("async", b"W1__".to_vec()),
                    ("sync", b"W2_UPDATED".to_vec()),
                    ("sync", b"W3__".to_vec()),
                    ("sync", b"V1+V2".to_vec()),
                ],
                "writes must execute in strict FIFO order without bypassing fallback writes"
            );

            // 7. Once sync write backlog drains, subsequent small writes resume async_write.
            let cb_w4 = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: w4_buf.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0x8,
                ..Default::default()
            };
            aio.submit(current_task, cb_w4, iocb_ref(7)).expect("submit w4");
            assert_eq!(async_write_calls.load(std::sync::atomic::Ordering::SeqCst), 3);
            let ev_w4 =
                aio.get_events(current_task, 1, 1, zx::MonotonicInstant::INFINITE).expect("get w4");
            assert_eq!((ev_w4[0].data, ev_w4[0].res), (0x8, 4));
            assert_eq!(writes_recorded.lock().last(), Some(&("async", b"W4__".to_vec())));

            // 8. Mirror check for async_read Ok(None) fallback FIFO ordering.
            let cb_r1 = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: r_buf.ptr() as u64,
                aio_nbytes: 8,
                aio_data: 0x11,
                ..Default::default()
            };
            aio.submit(current_task, cb_r1, iocb_ref(8)).expect("submit r1");
            assert_eq!(async_read_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            sync_read_entered
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("r1 entered sync read");

            let cb_r2 = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: r_buf.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0x12,
                ..Default::default()
            };
            aio.submit(current_task, cb_r2, iocb_ref(9)).expect("submit r2");
            assert_eq!(
                async_read_calls.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "small read must not bypass active sync fallback read for same file"
            );

            sync_read_gate.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("release reads");
            let read_events = aio
                .get_events(current_task, 2, 2, zx::MonotonicInstant::INFINITE)
                .expect("get read events");
            assert_eq!(read_events.len(), 2);
            assert_eq!(*reads_recorded.lock(), vec!["sync", "sync"]);

            let cb_r3 = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: r_buf.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0x13,
                ..Default::default()
            };
            aio.submit(current_task, cb_r3, iocb_ref(10)).expect("submit r3");
            assert_eq!(async_read_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
            let ev_r3 =
                aio.get_events(current_task, 1, 1, zx::MonotonicInstant::INFINITE).expect("get r3");
            assert_eq!((ev_r3[0].data, ev_r3[0].res), (0x13, 4));
            assert_eq!(*reads_recorded.lock(), vec!["sync", "sync", "async"]);

            // 9. Queued-only scan check: block each worker on a different file (`blocker_fd`) so
            // `active_sync_*` points to `blocker_fd`, queue a fallback op for `fd1` behind it, and
            // verify a subsequent small op for `fd1` matches the queued scan instead of bypassing
            // via `async_write` / `async_read`.
            let blocker_write_entered = Arc::new(zx::Event::create());
            let blocker_write_gate = Arc::new(zx::Event::create());
            let blocker_read_entered = Arc::new(zx::Event::create());
            let blocker_read_gate = Arc::new(zx::Event::create());
            let blocker_file = Anon::new_private_file(
                current_task,
                Box::new(TestFallbackOrderingFile {
                    max_async_len: 0,
                    async_write_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    async_read_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    sync_write_entered: Arc::clone(&blocker_write_entered),
                    sync_write_gate: Arc::clone(&blocker_write_gate),
                    sync_read_entered: Arc::clone(&blocker_read_entered),
                    sync_read_gate: Arc::clone(&blocker_read_gate),
                    writes_recorded: Arc::new(Mutex::new(Vec::new())),
                    reads_recorded: Arc::new(Mutex::new(Vec::new())),
                }),
                OpenFlags::RDWR,
                "[test-fallback-fifo-blocker]",
            );
            let blocker_fd = current_task.add_file(blocker_file, FdFlags::empty()).expect("bfd");

            writes_recorded.lock().clear();
            let cb_bw = iocb {
                aio_fildes: blocker_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: w1_buf.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0x21,
                ..Default::default()
            };
            aio.submit(current_task, cb_bw, iocb_ref(11)).expect("submit blocker write");
            blocker_write_entered
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("blocker write active");

            // Oversized write on fd1 falls back into `write_ops` behind blocker_fd's active write.
            let cb_qw1 = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: w2_buf.ptr() as u64,
                aio_nbytes: 10,
                aio_data: 0x22,
                ..Default::default()
            };
            aio.submit(current_task, cb_qw1, iocb_ref(12)).expect("submit queued write 1");
            assert_eq!(async_write_calls.load(std::sync::atomic::Ordering::SeqCst), 4);

            // Small write on fd1 must match the queued `write_ops` scan (not `active_sync_write`)
            // and stay behind `cb_qw1` without calling `async_write`.
            let cb_qw2 = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: w3_buf.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0x23,
                ..Default::default()
            };
            aio.submit(current_task, cb_qw2, iocb_ref(13)).expect("submit queued write 2");
            assert_eq!(
                async_write_calls.load(std::sync::atomic::Ordering::SeqCst),
                4,
                "small write must match queued fallback write when another file is active"
            );

            blocker_write_gate
                .signal(zx::Signals::NONE, zx::Signals::USER_0)
                .expect("release blocker write");
            let qw_events = aio
                .get_events(current_task, 3, 3, zx::MonotonicInstant::INFINITE)
                .expect("get queued write events");
            assert_eq!(qw_events.len(), 3);
            assert_eq!(
                *writes_recorded.lock(),
                vec![("sync", b"W2_UPDATED".to_vec()), ("sync", b"W3__".to_vec())],
                "queued fallback write and trailing small write must run in FIFO order"
            );

            // Mirror queued-only scan check for reads.
            reads_recorded.lock().clear();
            let cb_br = iocb {
                aio_fildes: blocker_fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: r_buf.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0x31,
                ..Default::default()
            };
            aio.submit(current_task, cb_br, iocb_ref(14)).expect("submit blocker read");
            blocker_read_entered
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("blocker read active");

            let cb_qr1 = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: r_buf.ptr() as u64,
                aio_nbytes: 8,
                aio_data: 0x32,
                ..Default::default()
            };
            aio.submit(current_task, cb_qr1, iocb_ref(15)).expect("submit queued read 1");
            assert_eq!(async_read_calls.load(std::sync::atomic::Ordering::SeqCst), 3);

            let cb_qr2 = iocb {
                aio_fildes: fd1.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PREAD as u16,
                aio_buf: r_buf.ptr() as u64,
                aio_nbytes: 4,
                aio_data: 0x33,
                ..Default::default()
            };
            aio.submit(current_task, cb_qr2, iocb_ref(16)).expect("submit queued read 2");
            assert_eq!(
                async_read_calls.load(std::sync::atomic::Ordering::SeqCst),
                3,
                "small read must match queued fallback read when another file is active"
            );

            blocker_read_gate
                .signal(zx::Signals::NONE, zx::Signals::USER_0)
                .expect("release blocker read");
            let qr_events = aio
                .get_events(current_task, 3, 3, zx::MonotonicInstant::INFINITE)
                .expect("get queued read events");
            assert_eq!(qr_events.len(), 3);
            assert_eq!(*reads_recorded.lock(), vec!["sync", "sync"]);
        })
        .await;
    }

    struct TestInterruptibleFallbackWriteFile {
        supports_async: bool,
        entered: Arc<zx::Event>,
        wait_queue: Arc<WaitQueue>,
        unblocked: Arc<std::sync::atomic::AtomicBool>,
        written: Arc<Mutex<Vec<Vec<u8>>>>,
        file_released: Arc<zx::Event>,
    }

    impl Drop for TestInterruptibleFallbackWriteFile {
        fn drop(&mut self) {
            let _ = self.file_released.signal(zx::Signals::NONE, zx::Signals::USER_0);
        }
    }

    impl FileOps for TestInterruptibleFallbackWriteFile {
        fileops_impl_seekless!();
        fileops_impl_noop_sync!();

        fn supports_async_io(&self) -> bool {
            self.supports_async
        }

        fn read(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn OutputBuffer,
        ) -> Result<usize, Errno> {
            error!(EINVAL)
        }

        fn write(
            &self,
            _file: &FileObject,
            current_task: &CurrentTask,
            _offset: usize,
            data: &mut dyn InputBuffer,
        ) -> Result<usize, Errno> {
            let _ = self.entered.signal(zx::Signals::NONE, zx::Signals::USER_0);
            while !self.unblocked.load(std::sync::atomic::Ordering::Acquire) {
                let waiter = Waiter::new();
                self.wait_queue.wait_async(&waiter);
                if self.unblocked.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                waiter.wait(current_task)?;
            }
            let bytes = data.read_all()?;
            let len = bytes.len();
            self.written.lock().push(bytes);
            Ok(len)
        }

        fn async_write(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _offset: usize,
            _data: &mut dyn InputBuffer,
            mut completer: AsyncWriteCompleter,
        ) -> Result<Option<AsyncIoCanceler>, Errno> {
            completer.disarm();
            Ok(None)
        }
    }

    #[::fuchsia::test]
    async fn test_deferred_write_teardown_interrupts_while_eager_write_drains() {
        spawn_kernel_and_run(async |current_task| {
            let page = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(page, b"farewell-deferred").expect("write payload");
            let iocb_ref1 = IocbPtr::new((page + 64u64).unwrap());
            let iocb_ref2 = IocbPtr::new((page + 128u64).unwrap());
            let iocb_ref3 = IocbPtr::new((page + 192u64).unwrap());

            // Parts 1 & 2: Both explicit `destroy()` (`stop(true)`) and implicit `Drop`
            // (`stop(false)`) interrupt an active `DeferredWrite` blocked in `Waiter::wait`, drop
            // queued `DeferredWrite`s, release all `FileHandle`s, and account for `max_operations`.
            for explicit_destroy in [true, false] {
                let entered = Arc::new(zx::Event::create());
                let released = Arc::new(zx::Event::create());
                let wait_queue = Arc::new(WaitQueue::default());
                let unblocked = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let written = Arc::new(Mutex::new(Vec::new()));
                let file = Anon::new_private_file(
                    current_task,
                    Box::new(TestInterruptibleFallbackWriteFile {
                        supports_async: true,
                        entered: Arc::clone(&entered),
                        wait_queue: Arc::clone(&wait_queue),
                        unblocked: Arc::clone(&unblocked),
                        written: Arc::clone(&written),
                        file_released: Arc::clone(&released),
                    }),
                    OpenFlags::RDWR,
                    "[test-deferred-teardown]",
                );
                let fd = current_task.add_file(file, FdFlags::empty()).expect("fd");
                // Capacity 2: 1 active + 1 queued DeferredWrite fills max_operations.
                let ctx = AioContext::create(current_task, 2).expect("ctx");
                let aio = current_task.mm().unwrap().get_aio_context(ctx.into()).unwrap();
                let cb_a = iocb {
                    aio_fildes: fd.raw() as u32,
                    aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                    aio_buf: page.ptr() as u64,
                    aio_nbytes: 17,
                    aio_data: 0x21,
                    ..Default::default()
                };
                let cb_b = iocb { aio_data: 0x22, ..cb_a };
                let cb_over = iocb { aio_data: 0x23, ..cb_a };

                aio.submit(current_task, cb_a, iocb_ref1).expect("submit active");
                entered
                    .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                    .expect("write entered");
                aio.submit(current_task, cb_b, iocb_ref2).expect("submit queued");
                assert_eq!(
                    aio.submit(current_task, cb_over, iocb_ref3),
                    error!(EAGAIN),
                    "active + queued DeferredWrite must count toward max_operations"
                );
                current_task.files().close(fd).expect("close fd");
                drop(aio);

                let aio = current_task.mm().unwrap().destroy_aio_context(ctx.into()).unwrap();
                if explicit_destroy {
                    aio.destroy();
                }
                drop(aio);
                current_task.trigger_delayed_releaser();

                released
                    .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                    .expect("teardown must cancel active+queued DeferredWrite and release file");
                assert!(written.lock().is_empty());
            }

            // Part 3: Implicit `Drop` (`stop(false)`) on a non-async file does NOT interrupt an
            // active eager-snapshot `IoOperationType::Write` in `Waiter::wait` and drains both
            // active and queued writes cleanly.
            let entered = Arc::new(zx::Event::create());
            let released = Arc::new(zx::Event::create());
            let wait_queue = Arc::new(WaitQueue::default());
            let unblocked = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let written = Arc::new(Mutex::new(Vec::new()));
            let file = Anon::new_private_file(
                current_task,
                Box::new(TestInterruptibleFallbackWriteFile {
                    supports_async: false,
                    entered: Arc::clone(&entered),
                    wait_queue: Arc::clone(&wait_queue),
                    unblocked: Arc::clone(&unblocked),
                    written: Arc::clone(&written),
                    file_released: Arc::clone(&released),
                }),
                OpenFlags::RDWR,
                "[test-eager-drop-drain]",
            );
            let fd = current_task.add_file(file, FdFlags::empty()).expect("fd");
            let ctx = AioContext::create(current_task, 8).expect("ctx");
            let aio = current_task.mm().unwrap().get_aio_context(ctx.into()).unwrap();
            let cb_a = iocb {
                aio_fildes: fd.raw() as u32,
                aio_lio_opcode: IOCB_CMD_PWRITE as u16,
                aio_buf: page.ptr() as u64,
                aio_nbytes: 17,
                aio_data: 0x31,
                ..Default::default()
            };
            let cb_b = iocb { aio_data: 0x32, ..cb_a };
            aio.submit(current_task, cb_a, iocb_ref1).expect("submit eager1");
            entered
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("eager1 entered");
            aio.submit(current_task, cb_b, iocb_ref2).expect("submit eager2");
            current_task.files().close(fd).expect("close fd");
            drop(aio);

            let aio = current_task.mm().unwrap().destroy_aio_context(ctx.into()).unwrap();
            let weak_inner = Arc::downgrade(&aio.inner);
            let wait_queue_t = Arc::clone(&wait_queue);
            let unblocked_t = Arc::clone(&unblocked);
            let releaser = std::thread::spawn(move || {
                // Wait until `Drop` -> `stop(false)` has set `is_stopped` before waking the
                // blocked `Waiter::wait` so any spurious interruption would fail the assertion.
                loop {
                    if let Some(inner) = weak_inner.upgrade() {
                        if inner.operations.pending.lock().is_stopped {
                            break;
                        }
                    } else {
                        break;
                    }
                    std::thread::yield_now();
                }
                unblocked_t.store(true, std::sync::atomic::Ordering::Release);
                wait_queue_t.notify_all();
            });
            drop(aio);
            releaser.join().expect("join releaser");
            current_task.trigger_delayed_releaser();

            released
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .expect("implicit Drop must drain eager writes and release FileHandle");
            assert_eq!(
                *written.lock(),
                vec![b"farewell-deferred".to_vec(), b"farewell-deferred".to_vec()]
            );
        })
        .await;
    }
}
