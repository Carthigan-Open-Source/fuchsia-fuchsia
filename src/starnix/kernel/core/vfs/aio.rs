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
    FdNumber, FileHandle, InputBuffer, UserBuffersInputBuffer, UserBuffersOutputBuffer,
    VecInputBuffer, WeakFileHandle, checked_add_offset_and_length,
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
use std::collections::VecDeque;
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

    /// Explicitly destroys the AIO context (`io_destroy`), canceling pending reads and writes.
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

    fn stop(&self, cancel_writes: bool) {
        let (wait_read, wait_write) = self.operations.stop(cancel_writes);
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
        let op = validated.into_sync_operation(&mm);
        let worker_type = op.worker_type();
        if self.operations.enqueue(op)? {
            self.spawn_worker_for(current_task, worker_type);
        }
        Ok(())
    }

    fn cancel(self: &Arc<Self>, control_block: iocb, iocb_addr: IocbPtr) -> Result<(), Errno> {
        let op_type: OpType = (control_block.aio_lio_opcode as u32).try_into()?;
        self.operations.remove(op_type.worker_type(), iocb_addr)
    }

    /// Lazily spawns the worker for `worker_type` on the first submission, inheriting credentials
    /// from that submitting task.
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
                if matches!(worker_type, WorkerType::Read) {
                    current_task.write().set_flags(TaskFlags::WORK_CANCELLED, false);
                }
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
            let result = op.execute(current_task);
            // Reclaim the in-flight sync slot before publishing the completion event so
            // `max_operations` reflects completed work immediately. For read workers, this also
            // clears `active_read_task` and resets `WORK_CANCELLED` before eventfd notifications
            // and `trigger_delayed_releaser()` / `FileOps::close`.
            self.operations.finish_active_sync_op(current_task, worker_type);
            if let Some(result) = result {
                self.results.enqueue(op.complete(result));
                signal_eventfd(op.eventfd.clone());
            }
            drop(op);
            // Release closed files immediately instead of waiting for the worker thread to exit.
            current_task.trigger_delayed_releaser();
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

        Ok(Self { file, op_type, buffers, offset, id: control_block.aio_data, iocb_addr, eventfd })
    }

    fn into_sync_operation(self, mm: &Arc<MemoryManager>) -> IoOperation {
        let Self { file, op_type, buffers, offset, id, iocb_addr, eventfd } = self;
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
}

enum IoOperationType {
    Read { file: WeakFileHandle, mm: Arc<MemoryManager>, buffers: UserBuffers },
    Write { file: FileHandle, buffer: Result<VecInputBuffer, Errno> },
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
            IoOperationType::Write { .. } => WorkerType::Write,
        }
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

#[derive(Default)]
struct PendingOperations {
    is_stopped: bool,
    read_worker_spawned: bool,
    write_worker_spawned: bool,
    // We currently queue the read and write operations to separate threads.
    // That behavior is incorrect, but it keeps our clients working well enough while we work on
    // getting the correct parallelism.
    read_ops: VecDeque<IoOperation>,
    write_ops: VecDeque<IoOperation>,
    in_flight_sync_ops: usize,
    active_read_task: Weak<Task>,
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
        self.read_ops.len() + self.write_ops.len() + self.in_flight_sync_ops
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

    /// Enqueues a synchronous operation, returning `Ok(true)` if the corresponding background
    /// worker thread must be spawned for the first time.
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
        let (read_ops, write_ops, wait_read, wait_write) = {
            let mut pending = self.pending.lock();
            pending.is_stopped = true;
            let read_ops = std::mem::take(&mut pending.read_ops);
            let write_ops = if cancel_writes {
                std::mem::take(&mut pending.write_ops)
            } else {
                VecDeque::new()
            };
            if let Some(task) = std::mem::take(&mut pending.active_read_task).upgrade() {
                task.write().set_flags(TaskFlags::WORK_CANCELLED, true);
                task.interrupt();
            }
            (read_ops, write_ops, pending.read_worker_spawned, pending.write_worker_spawned)
        };
        drop(read_ops);
        drop(write_ops);
        self.read_waiters.notify_all();
        self.write_waiters.notify_all();
        (wait_read, wait_write)
    }

    fn finish_active_sync_op(&self, current_task: &CurrentTask, worker_type: WorkerType) {
        let mut pending = self.pending.lock();
        pending.in_flight_sync_ops = pending.in_flight_sync_ops.saturating_sub(1);
        if matches!(worker_type, WorkerType::Read) {
            pending.active_read_task = Default::default();
            current_task.write().set_flags(TaskFlags::WORK_CANCELLED, false);
        }
    }

    fn dequeue(&self, current_task: &CurrentTask, worker_type: WorkerType) -> Option<IoAction> {
        let mut pending = self.pending.lock();
        match worker_type {
            WorkerType::Read => {
                if pending.is_stopped {
                    return Some(IoAction::Stop);
                }
                if let Some(op) = pending.read_ops.pop_front() {
                    pending.active_read_task = current_task.weak_task();
                    pending.in_flight_sync_ops += 1;
                    Some(IoAction::Op(op))
                } else {
                    None
                }
            }
            WorkerType::Write => {
                if let Some(op) = pending.write_ops.pop_front() {
                    pending.in_flight_sync_ops += 1;
                    return Some(IoAction::Op(op));
                }
                if pending.is_stopped {
                    return Some(IoAction::Stop);
                }
                None
            }
        }
    }

    fn remove(&self, worker_type: WorkerType, iocb_addr: IocbPtr) -> Result<(), Errno> {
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
            let Some(op) = queued else {
                return error!(EINVAL);
            };
            op
        };
        drop(removed);
        Ok(())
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
    use crate::task::Waiter;
    use crate::testing::{map_memory, spawn_kernel_and_run};
    use crate::vfs::{
        Anon, FdFlags, FileObject, FileObjectState, FileOps, OutputBuffer, fileops_impl_dataless,
        fileops_impl_noop_sync, fileops_impl_seekless, with_iovec_segments,
    };
    use starnix_sync::{Mutex, PipeLock};
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::user_address::{UserAddress, UserRef};
    use starnix_uapi::{CLONE_SIGHAND, CLONE_THREAD, CLONE_VM, MADV_DONTFORK};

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
}
