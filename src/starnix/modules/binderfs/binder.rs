// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![allow(non_upper_case_globals)]

use crate::objects::{
    BinderObject, BinderObjectFlags, FlatBinderObject, Handle, LocalBinderObject, RefCountActions,
    SerializedBinderObject, TransactionData,
};
use crate::process::{
    ActiveTransaction, BinderFreezeState, BinderProcess, BinderProcessGuard, BinderProcessState,
    RequestType, TransientTransactionState,
};
use crate::resource_accessor::{
    RemoteIoctl, RemoteMemoryAccessor, RemoteResourceAccessor, ResourceAccessor,
};
use crate::shared_memory::{SharedBuffer, SharedMemory, TransactionBuffers};
use crate::thread::{
    BinderThread, BinderThreadGuard, BinderThreadState, Command, QueuedCommand, RegistrationState,
    StagedSwapCall, TransactionError, TransactionRole, TransactionSender, WeakBinderPeer,
    has_normal_scheduling_priority,
};
use crate::user_memory_cursor::UserMemoryCursor;
use fidl::endpoints::ClientEnd;
use starnix_core::device::DeviceOps;
use starnix_core::device::mem::new_null_file;
use starnix_core::fs::fuchsia::new_remote_file;
use starnix_core::mm::memory::MemoryObject;
use starnix_core::mm::{
    DesiredAddress, MappingName, MappingOptions, MemoryAccessor, MemoryAccessorExt, ProtectionFlags,
};

use crate::trace::{
    CATEGORY_STARNIX_BINDER, NAME_BINDER_IOCTL, NAME_HANDLE_REPLY, NAME_HANDLE_THREAD_READ,
    NAME_HANDLE_THREAD_WRITE, NAME_HANDLE_TRANSACTION, on_command_dequeued, on_command_enqueued,
};
use starnix_core::security;
#[cfg(test)]
use starnix_core::task::Task;
use starnix_core::task::{CurrentTask, EventHandler, Kernel, Pid, WaitCanceler, Waiter};
use starnix_core::vfs::buffers::{InputBuffer, OutputBuffer};
use starnix_core::vfs::{
    FdFlags, FdNumber, FileHandle, FileObject, FileObjectState, FileOps, FsStr, FsString,
    NamespaceNode, fileops_impl_nonseekable, fileops_impl_noop_sync,
};
use starnix_logging::{log_error, log_trace, log_warn, track_stub, with_zx_name};
use starnix_sync::{
    BinderContextManagerLevel, BinderProcsLevel, InterruptibleEvent, LockDepGuard, LockDepMutex,
    LockDepRwLock, ordered_lock_vec,
};
use starnix_syscalls::{SUCCESS, SyscallArg, SyscallResult};
use starnix_types::convert::IntoFidl as _;
use starnix_types::ownership::{
    OwnedRef, Releasable, Share, TempRef, WeakRef, release_after, release_iter_after,
    release_on_error,
};
use starnix_types::user_buffer::UserBuffer;
use starnix_uapi::auth::Credentials;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::{EINTR, ETIMEDOUT, Errno};
use starnix_uapi::math::round_up_to_increment;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    BINDER_BUFFER_FLAG_HAS_PARENT, BINDER_CURRENT_PROTOCOL_VERSION, binder_driver_command_protocol,
    binder_driver_command_protocol_BC_ACQUIRE, binder_driver_command_protocol_BC_ACQUIRE_DONE,
    binder_driver_command_protocol_BC_CLEAR_DEATH_NOTIFICATION,
    binder_driver_command_protocol_BC_CLEAR_FREEZE_NOTIFICATION,
    binder_driver_command_protocol_BC_DEAD_BINDER_DONE, binder_driver_command_protocol_BC_DECREFS,
    binder_driver_command_protocol_BC_ENTER_LOOPER, binder_driver_command_protocol_BC_FREE_BUFFER,
    binder_driver_command_protocol_BC_FREEZE_NOTIFICATION_DONE,
    binder_driver_command_protocol_BC_INCREFS, binder_driver_command_protocol_BC_INCREFS_DONE,
    binder_driver_command_protocol_BC_REGISTER_LOOPER, binder_driver_command_protocol_BC_RELEASE,
    binder_driver_command_protocol_BC_REPLY, binder_driver_command_protocol_BC_REPLY_SG,
    binder_driver_command_protocol_BC_REQUEST_DEATH_NOTIFICATION,
    binder_driver_command_protocol_BC_REQUEST_FREEZE_NOTIFICATION,
    binder_driver_command_protocol_BC_TRANSACTION,
    binder_driver_command_protocol_BC_TRANSACTION_SG, binder_driver_return_protocol_BR_OK,
    binder_extended_error, binder_freeze_info, binder_frozen_status_info, binder_node_info_for_ref,
    binder_transaction_data, binder_transaction_data_sg, binder_uintptr_t, binder_version,
    binder_write_read, errno, error, flat_binder_object, transaction_flags_TF_DEFER_COMPLETE,
    transaction_flags_TF_ONE_WAY, uapi,
};
use std::borrow::BorrowMut;
use std::cell::{Cell, RefCell};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use std::ops::Deref;
use std::sync::Arc;
use std::vec::Vec;

use fidl_fuchsia_starnix_binder as fbinder;
use zerocopy::IntoBytes;
use zx;

#[derive(Debug, Default, Clone)]
pub struct BinderDevice(Arc<BinderDriver>);

impl Deref for BinderDevice {
    type Target = Arc<BinderDriver>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DeviceOps for BinderDevice {
    fn open(
        &self,
        current_task: &CurrentTask,
        _id: DeviceId,
        _node: &NamespaceNode,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        let proc = self
            .create_local_process(current_task.pid.clone(), current_task.current_creds().clone());
        let connection =
            BinderConnection { proc, closed: AtomicBool::new(false), device: self.clone() };
        log_trace!("opened new BinderConnection id={}", connection.identifier());
        Ok(Box::new(connection))
    }
}

/// An instance of the binder driver, associated with the process that opened the binder device.
#[derive(Debug)]
pub struct BinderConnection {
    /// Weak reference to the associated binder process for direct lookup without locking `procs`.
    proc: WeakRef<BinderProcess>,
    /// Whether this connection has been closed.
    ///
    /// Local `FileOps` connections only run `close()` from `FileObject::release` after the last
    /// `FileHandle` is dropped, when no other `FileOps` call can be in flight. However,
    /// `RemoteBinderConnection` is shared via `Arc` and can call `close()` while another
    /// `OwnedRef<BinderProcess>` (e.g. from `BINDER_FREEZE` or a racing remote call) keeps
    /// `proc.re_own()` alive. Checking this flag ensures subsequent `proc()` lookups fail with
    /// `ENOENT`, while any call that already passed `proc()` before `close()` is aborted via
    /// `proc_state.closed`.
    closed: AtomicBool,
    /// The implementation of the binder driver.
    device: BinderDevice,
}

impl BinderConnection {
    pub fn identifier(&self) -> u64 {
        self.proc.as_ptr() as u64
    }

    pub fn proc(&self) -> Result<OwnedRef<BinderProcess>, Errno> {
        if self.closed.load(Ordering::Relaxed) {
            return error!(ENOENT);
        }
        self.proc.re_own().ok_or_else(|| errno!(ENOENT))
    }

    pub fn close(&self, kernel: &Kernel) {
        log_trace!("closing BinderConnection id={}", self.identifier());
        self.closed.store(true, Ordering::Relaxed);
        if let Some(binder_process) = self.device.procs.write().remove(&self.identifier()) {
            binder_process.close();
            binder_process.release(kernel);
        }
    }
}

impl FileOps for BinderConnection {
    fileops_impl_nonseekable!();
    fileops_impl_noop_sync!();

    fn close(self: Box<Self>, _file: &FileObjectState, current_task: &CurrentTask) {
        (*self).close(current_task.kernel());
    }

    fn query_events(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        let Ok(binder_process) = self.proc() else {
            return Ok(FdEvents::POLLERR);
        };
        release_after!(binder_process, current_task.kernel(), {
            let Ok(binder_thread) = binder_process.find_or_register_thread(&current_task.task)
            else {
                return Ok(FdEvents::POLLERR);
            };
            let events = release_after!(binder_thread, current_task.kernel(), {
                let thread_state = binder_thread.lock();
                // A `DeferredTransactionComplete` is only read along with the next
                // command, so it does not make the binder readable on its own.
                if thread_state.command_queue.has_non_deferred_commands() {
                    return FdEvents::POLLIN | FdEvents::POLLOUT;
                } else if !thread_state.transactions.is_empty() {
                    return FdEvents::POLLOUT;
                }
                drop(thread_state);

                let proc_state = binder_process.lock();
                if proc_state.has_runnable_commands() {
                    FdEvents::POLLIN | FdEvents::POLLOUT
                } else {
                    FdEvents::POLLOUT
                }
            });
            Ok(events)
        })
    }

    fn supports_epoll(&self) -> bool {
        true
    }

    fn wait_async(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> Option<WaitCanceler> {
        log_trace!("binder wait_async");
        let Ok(binder_process) = self.proc() else {
            return Some(waiter.fake_wait());
        };
        release_after!(binder_process, current_task.kernel(), {
            let Ok(binder_thread) = binder_process.find_or_register_thread(&current_task.task)
            else {
                return Some(waiter.fake_wait());
            };
            release_after!(binder_thread, current_task.kernel(), {
                Some(self.device.wait_async(
                    &binder_process,
                    &binder_thread,
                    waiter,
                    events,
                    handler,
                ))
            })
        })
    }

    fn ioctl(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        let binder_process = self.proc()?;
        release_after!(binder_process, current_task.kernel(), {
            self.device.ioctl(current_task, &binder_process, None, request, arg, Vec::new())
        })
    }

    fn get_memory(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _length: Option<usize>,
        _prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        error!(EINVAL)
    }

    // The binder buffer is mapped through memory shared with Starnix, which isn't executable.
    fn can_map_executable(&self) -> bool {
        false
    }

    fn mmap(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        addr: DesiredAddress,
        _memory_offset: u64,
        length: usize,
        prot_flags: ProtectionFlags,
        mapping_options: MappingOptions,
    ) -> Result<UserAddress, Errno> {
        let binder_process = self.proc()?;
        let mapping_name = MappingName::File(file.to_mapping(None)?);
        release_after!(binder_process, current_task.kernel(), {
            self.device.mmap(
                current_task,
                &binder_process,
                addr,
                length,
                prot_flags,
                mapping_options,
                mapping_name,
            )
        })
    }

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        offset: usize,
        _data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        debug_assert!(offset == 0);
        error!(EOPNOTSUPP)
    }

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        offset: usize,
        _data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        debug_assert!(offset == 0);
        error!(EOPNOTSUPP)
    }

    fn flush(&self, _file: &FileObject, current_task: &CurrentTask) {
        // Errors are not meaningful on flush.
        let Ok(binder_process) = self.proc() else { return };
        release_after!(binder_process, current_task.kernel(), {
            binder_process.kick_all_threads()
        });
    }
}

/// A connection to a binder driver from a remote process.
#[derive(Debug)]
pub struct RemoteBinderConnection {
    binder_connection: BinderConnection,
}

impl RemoteBinderConnection {
    pub fn map_external_vmo(
        &self,
        current_task: &CurrentTask,
        vmo: fidl::Vmo,
        mapped_address: u64,
        mapped_size: Option<u64>,
    ) -> Result<(), Errno> {
        let binder_process = self.binder_connection.proc()?;
        release_after!(binder_process, current_task.kernel(), {
            binder_process.map_external_vmo(vmo, mapped_address, mapped_size)
        })
    }

    pub fn ioctl(
        &self,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
        ioctl_reads: Vec<fbinder::IoctlReadWrite>,
        files: Vec<fbinder::FileHandle>,
        vmo: zx::Vmo,
    ) -> Result<Vec<fbinder::IoctlReadWrite>, Errno> {
        let binder_process = self.binder_connection.proc()?;
        release_after!(binder_process, current_task.kernel(), {
            let remote_ioctl =
                RemoteIoctl { ioctl_reads, ioctl_writes: Cell::new(Vec::new()), vmo };
            self.binder_connection.device.ioctl(
                current_task,
                &binder_process,
                Some(&remote_ioctl),
                request,
                arg,
                files,
            )?;
            Ok(remote_ioctl.ioctl_writes.take())
        })
    }

    pub fn unregister_current_thread(&self, current_task: &CurrentTask) {
        if let Ok(binder_process) = self.binder_connection.proc() {
            release_after!(binder_process, current_task.kernel(), {
                binder_process.unregister_thread(current_task.kernel(), &current_task.tid);
            });
        }
    }

    pub fn close(&self, kernel: &Kernel) {
        self.binder_connection.close(kernel);
    }
}

enum DequeueResult {
    /// A command was dequeued and is ready to be written into the read buffer.
    Command {
        queued: QueuedCommand,
        /// Whether the command was dequeued from the process command queue, rather than from the
        /// thread command queue or the transaction stack.
        from_process_queue: bool,
    },
    /// The next command requires more bytes than available in the read buffer.
    InsufficientBuffer,
    /// No commands are currently available in the active queue.
    Empty,
}

/// A peer wakeup staged during the write phase of a local `BINDER_WRITE_READ` ioctl, to be
/// dispatched via `zx_futex_swap` when `handle_thread_read` blocks (or flushed on early return /
/// drop).
#[derive(Debug)]
pub enum StagedSwap {
    /// A 2-way `Command::Transaction` deferred until `handle_thread_read` prepares to block.
    Call(StagedSwapCall),
    /// Target `command_event` for a `Command::Reply` sent with `TF_DEFER_COMPLETE`.
    Reply(Arc<InterruptibleEvent>),
}

/// Holds the context for a binder operation, including information about the sending process and
/// thread.
pub struct OperationContext<'a> {
    pub current_task: &'a CurrentTask,
    pub binder_proc: &'a BinderProcess,
    pub binder_thread: &'a BinderThread,
    pub memory_accessor: &'a dyn MemoryAccessor,
    /// Whether the current write command may stage a peer wake for `zx_futex_swap` in
    /// `handle_thread_read`: true only for the final command of a local `BINDER_WRITE_READ` ioctl
    /// that also has a non-empty read buffer.
    allow_swap_staging: Cell<bool>,
    /// Whether an earlier command in the current `BINDER_WRITE_READ` write buffer incremented a
    /// refcount (`BC_INCREFS` / `BC_ACQUIRE`).
    write_increments_refcount: Cell<bool>,
    /// Fast-path flag indicating `staged_swap` holds `Some(...)` so un-staged paths avoid borrowing
    /// `staged_swap`.
    has_staged_swap: Cell<bool>,
    /// Peer wakeup staged for `zx_futex_swap` in `handle_thread_read` (or flushed on early return
    /// / drop).
    staged_swap: RefCell<Option<StagedSwap>>,
}

impl<'a> OperationContext<'a> {
    pub fn new(
        current_task: &'a CurrentTask,
        binder_proc: &'a BinderProcess,
        binder_thread: &'a BinderThread,
        memory_accessor: &'a dyn MemoryAccessor,
    ) -> Self {
        Self {
            current_task,
            binder_proc,
            binder_thread,
            memory_accessor,
            allow_swap_staging: Cell::new(false),
            write_increments_refcount: Cell::new(false),
            has_staged_swap: Cell::new(false),
            staged_swap: RefCell::new(None),
        }
    }

    #[cfg(test)]
    pub fn set_allow_swap_staging(&self, allow: bool) {
        self.allow_swap_staging.set(allow);
    }

    #[cfg(test)]
    pub fn set_write_increments_refcount(&self, increments: bool) {
        self.write_increments_refcount.set(increments);
    }

    pub fn has_staged_swap_call(&self) -> bool {
        self.has_staged_swap.get()
            && matches!(&*self.staged_swap.borrow(), Some(StagedSwap::Call(_)))
    }

    #[cfg(test)]
    pub fn has_staged_swap_reply(&self) -> bool {
        self.has_staged_swap.get()
            && matches!(&*self.staged_swap.borrow(), Some(StagedSwap::Reply(_)))
    }

    fn stage_swap(&self, swap: StagedSwap) -> Option<StagedSwap> {
        self.has_staged_swap.set(true);
        self.staged_swap.borrow_mut().replace(swap)
    }

    pub fn take_staged_swap(&self) -> Option<StagedSwap> {
        if !self.has_staged_swap.get() {
            return None;
        }
        self.has_staged_swap.set(false);
        self.staged_swap.borrow_mut().take()
    }

    /// Flushes any staged swap call or reply so the peer is always woken before returning to
    /// userspace. Must be called without holding `BinderProcess` or `BinderThread` locks.
    pub fn flush_staged_swaps(&self) {
        if !self.has_staged_swap.get() {
            return;
        }
        match self.take_staged_swap() {
            Some(StagedSwap::Call(handoff)) => {
                BinderProcess::flush_active_swap_call(self.binder_thread, handoff);
            }
            Some(StagedSwap::Reply(reply_event)) => {
                reply_event.notify();
            }
            None => {}
        }
    }

    /// Returns a drop guard that calls [`Self::flush_staged_swaps`] when dropped.
    pub fn flush_guard(&self) -> StagedSwapFlushGuard<'_, 'a> {
        StagedSwapFlushGuard(self)
    }

    fn resource_accessor(&self) -> &dyn ResourceAccessor {
        self.binder_proc.get_resource_accessor(self.current_task)
    }

    /// Acquires both the [`BinderProcess::state`] and [`BinderThread::state`] locks in the correct
    /// order. This ensures that deadlocks are avoided by always locking Process before Thread.
    fn lock(&self) -> (BinderProcessGuard<'_>, BinderThreadGuard<'_>) {
        let proc_guard = self.binder_proc.lock();
        let thread_guard = self.binder_thread.lock();
        (proc_guard, thread_guard)
    }
}

/// Drop guard that flushes any remaining staged swap call or reply on an [`OperationContext`]
/// when the enclosing `BINDER_WRITE_READ` scope exits.
#[must_use]
pub struct StagedSwapFlushGuard<'ctx, 'a>(&'ctx OperationContext<'a>);

impl Drop for StagedSwapFlushGuard<'_, '_> {
    fn drop(&mut self) {
        self.0.flush_staged_swaps();
    }
}

/// Android's binder kernel driver implementation.
#[derive(Debug)]
pub struct BinderDriver {
    /// The context manager, the object represented by the zero handle.
    pub context_manager: LockDepMutex<Option<Arc<BinderObject>>, BinderContextManagerLevel>,

    /// euid of the first process that successfully registered as context manager.
    /// Matches Linux `binder_context_mgr_uid`: once set, only the same euid may
    /// re-register after the previous manager exits. `u32::MAX` means unset.
    pub context_manager_uid: AtomicU32,

    /// Manages the internal state of each process interacting with the binder driver.
    ///
    /// The Driver owns the BinderProcess. There can be at most one connection to the binder driver
    /// per process. When the last file descriptor to the binder in the process is closed, the
    /// value is removed from the map.
    pub procs: LockDepRwLock<BTreeMap<u64, OwnedRef<BinderProcess>>, BinderProcsLevel>,
}

impl Releasable for BinderDriver {
    type Context<'a> = &'a CurrentTask;

    fn release<'a>(mut self, context: &'a CurrentTask) {
        let current_task = context;
        for binder_process in std::mem::take(self.procs.get_mut()).into_values() {
            binder_process.release(current_task.kernel());
        }
    }
}

impl Default for BinderDriver {
    #[allow(clippy::let_and_return)]
    fn default() -> Self {
        Self {
            context_manager: Default::default(),
            context_manager_uid: AtomicU32::new(u32::MAX),
            procs: Default::default(),
        }
    }
}

/// Action to take on a dequeued refcount command.
#[derive(Debug)]
enum RefcountDisposition {
    /// The command was not transient and should be retained and dispatched to userspace.
    Retain,
    /// The command was cancelled, optionally producing an unblocked command
    /// (e.g. `ReleaseRef`, `DecRef`, or `IncRef`) to be dispatched in its place.
    Cancel(Option<Command>),
}

impl BinderDriver {
    #[cfg(test)]
    pub fn find_process(&self, identifier: u64) -> Result<OwnedRef<BinderProcess>, Errno> {
        self.procs.read().get(&identifier).map(OwnedRef::share).ok_or_else(|| errno!(ENOENT))
    }

    /// Finds all binder processes that associate with the given `pid`.
    fn find_processes_by_pid(&self, pid: &Pid) -> Vec<OwnedRef<BinderProcess>> {
        self.procs
            .read()
            .iter()
            .filter_map(|(_k, v)| if &v.key == pid { Some(OwnedRef::share(v)) } else { None })
            .collect::<Vec<_>>()
    }

    /// Creates and register the binder process state to represent a local process with `key`.
    fn create_local_process(&self, key: Pid, creds: Arc<Credentials>) -> WeakRef<BinderProcess> {
        self.create_process(key, None, creds)
    }

    /// Creates and register the binder process state to represent a remote process with `key`.
    fn create_remote_process(
        &self,
        key: Pid,
        resource_accessor: RemoteResourceAccessor,
    ) -> WeakRef<BinderProcess> {
        let creds = resource_accessor.remote_creds.clone();
        self.create_process(key, Some(Arc::new(resource_accessor)), creds)
    }

    /// Creates and register the binder process state to represent a process with `key`.
    fn create_process(
        &self,
        key: Pid,
        resource_accessor: Option<Arc<RemoteResourceAccessor>>,
        creds: Arc<Credentials>,
    ) -> WeakRef<BinderProcess> {
        let binder_process = BinderProcess::new(key, resource_accessor, creds);
        let weak_proc = binder_process.weak_self.clone();
        assert!(
            self.procs.write().insert(binder_process.identifier(), binder_process).is_none(),
            "process with same identifier created"
        );
        weak_proc
    }

    /// Creates the binder process and thread state to represent a process with `key` and one main
    /// thread.
    #[cfg(test)]
    /// Return a `RemoteBinderConnection` that can be used to driver a remote connection to the
    /// binder device represented by this driver.
    pub fn create_process_and_thread(
        &self,
        key: Pid,
        task: &Task,
    ) -> (OwnedRef<BinderProcess>, OwnedRef<BinderThread>) {
        let proc = self.create_local_process(key.clone(), task.clone_creds());
        let binder_process = proc.re_own().expect("re_own");
        let binder_thread =
            binder_process.find_or_register_thread(task).expect("find_or_register_thread");
        (binder_process, binder_thread)
    }

    /// Return a `RemoteBinderConnection` that can be used to driver a remote connection to the
    /// binder device represented by this driver.
    pub fn open_remote(
        this: &BinderDevice,
        current_task: &CurrentTask,
        process_accessor: ClientEnd<fbinder::ProcessAccessorMarker>,
        process: zx::Process,
    ) -> Arc<RemoteBinderConnection> {
        let process_accessor =
            fbinder::ProcessAccessorSynchronousProxy::new(process_accessor.into_channel());
        let proc = this.create_remote_process(
            current_task.pid.clone(),
            RemoteResourceAccessor {
                process_accessor,
                process,
                remote_creds: current_task.current_creds().clone(),
            },
        );
        Arc::new(RemoteBinderConnection {
            binder_connection: BinderConnection {
                proc,
                closed: AtomicBool::new(false),
                device: BinderDevice(Arc::clone(this)),
            },
        })
    }

    pub fn get_context_manager(
        &self,
        current_task: &CurrentTask,
    ) -> Result<(Arc<BinderObject>, TempRef<'_, BinderProcess>), Errno> {
        let mut context_manager = self.context_manager.lock();
        if let Some(context_manager_object) = context_manager.as_ref().cloned() {
            match context_manager_object.owner.upgrade().map(TempRef::into_static) {
                Some(owner) => {
                    return Ok((context_manager_object, owner));
                }
                None => {
                    // The context manager was registered, but its owner process has died. Returning
                    // ESRCH dispatches BR_DEAD_REPLY to the client.
                    *context_manager = None;
                    return error!(ESRCH);
                }
            }
        }

        log_trace!(
            "Task {} tried to get context manager but one is not registered or dead. \
            Avoid the race condition by waiting until the context manager is ready.",
            current_task.tid
        );
        error!(ESRCH)
    }

    pub fn ioctl(
        &self,
        current_task: &CurrentTask,
        binder_proc: &BinderProcess,
        remote_ioctl: Option<&RemoteIoctl>,
        request: u32,
        arg: SyscallArg,
        files: Vec<fbinder::FileHandle>,
    ) -> Result<SyscallResult, Errno> {
        fuchsia_trace::duration!(CATEGORY_STARNIX_BINDER, NAME_BINDER_IOCTL, "request" => request);
        let user_arg = UserAddress::from(arg);
        let remote_memory_accessor =
            match (binder_proc.remote_resource_accessor.as_ref(), remote_ioctl) {
                (Some(remote_resource_accessor), Some(remote_ioctl)) => {
                    Some(&RemoteMemoryAccessor {
                        remote_resource_accessor: remote_resource_accessor.clone(),
                        remote_ioctl,
                    })
                }
                _ => None,
            };
        match request {
            uapi::BINDER_FREEZE => {
                if user_arg.is_null() {
                    return error!(EINVAL);
                }

                let user_ref = UserRef::<binder_freeze_info>::new(user_arg);
                let binder_freeze_info { pid, enable, timeout_ms } = binder_proc
                    .get_memory_accessor(current_task, remote_memory_accessor)
                    .read_object(user_ref)?;
                let freezing = match enable {
                    0 => false,
                    1 => true,
                    _ => return error!(EINVAL),
                };

                let Ok(pid) = current_task.kernel().pids.get(pid as i32) else {
                    return error!(EINVAL);
                };
                let target_binder_procs = self.find_processes_by_pid(&pid);
                if target_binder_procs.is_empty() {
                    return error!(EINVAL);
                }

                let mut pending_notifications = Vec::with_capacity(target_binder_procs.len());

                let wait_state =
                    release_iter_after!(target_binder_procs, current_task.kernel(), {
                        let state_locks =
                            target_binder_procs.iter().map(|p| &p.state).collect::<Vec<_>>();
                        let freeze_locks =
                            target_binder_procs.iter().map(|p| &p.freeze_state).collect::<Vec<_>>();

                        let mut target_binder_procs_state_locked = ordered_lock_vec(&state_locks);
                        let mut target_binder_procs_freeze_locked = ordered_lock_vec(&freeze_locks);
                        if !freezing {
                            let mut procs_to_wake = Vec::new();
                            for (proc, (bp_freeze, bp_state)) in target_binder_procs.iter().zip(
                                target_binder_procs_freeze_locked
                                    .iter_mut()
                                    .zip(target_binder_procs_state_locked.iter_mut()),
                            ) {
                                let (notifications, should_wake) =
                                    bp_freeze.thaw(&proc.weak_self, bp_state);
                                pending_notifications.extend(notifications);
                                if should_wake {
                                    procs_to_wake.push(proc);
                                }
                            }
                            drop(target_binder_procs_freeze_locked);
                            drop(target_binder_procs_state_locked);
                            for proc in &target_binder_procs {
                                proc.freeze_waiters.notify_all();
                            }
                            for proc in procs_to_wake {
                                proc.wake_process_and_available_thread();
                            }
                            return Ok(None);
                        }

                        let waiter = (timeout_ms > 0).then(|| {
                            let waiter = Waiter::new();
                            for proc in target_binder_procs.iter() {
                                proc.freeze_waiters.wait_async(&waiter);
                            }
                            waiter
                        });

                        if !target_binder_procs
                            .iter()
                            .zip(target_binder_procs_state_locked.iter())
                            .any(|(proc, state)| proc.has_pending_transactions(state))
                        {
                            for (proc, bp) in target_binder_procs
                                .iter()
                                .zip(target_binder_procs_freeze_locked.iter_mut())
                            {
                                bp.begin_freeze();
                                pending_notifications.extend(bp.notify_frozen(&proc.weak_self));
                            }
                            return Ok(None);
                        }

                        let Some(waiter) = waiter else {
                            return error!(EAGAIN);
                        };

                        let weak_target_procs = target_binder_procs
                            .iter()
                            .zip(target_binder_procs_freeze_locked.iter_mut())
                            .map(|(proc, bp)| (OwnedRef::downgrade(proc), bp.begin_freeze()))
                            .collect::<Vec<(WeakRef<BinderProcess>, u64)>>();

                        let deadline = zx::MonotonicInstant::after(
                            zx::MonotonicDuration::from_millis(timeout_ms as i64),
                        );

                        Ok(Some((weak_target_procs, waiter, deadline)))
                    })?;

                if let Some((weak_target_procs, mut waiter, deadline)) = wait_state {
                    let rollback_freezes = |live_procs: &[(TempRef<'_, BinderProcess>, u64)],
                                            mut freeze_locked: Vec<
                        LockDepGuard<'_, BinderFreezeState>,
                    >,
                                            mut state_locked: Vec<
                        LockDepGuard<'_, BinderProcessState>,
                    >| {
                        let mut procs_to_wake = Vec::new();
                        for ((proc, expected_gen), (bp_freeze, bp_state)) in live_procs
                            .iter()
                            .zip(freeze_locked.iter_mut().zip(state_locked.iter_mut()))
                        {
                            if bp_freeze.cancel_freeze(*expected_gen, bp_state) {
                                procs_to_wake.push(proc.deref());
                            }
                        }
                        drop(freeze_locked);
                        drop(state_locked);
                        for proc in procs_to_wake {
                            proc.wake_process_and_available_thread();
                        }
                    };

                    loop {
                        let wait_res = waiter.wait_until(current_task, deadline);

                        let live_procs = weak_target_procs
                            .iter()
                            .filter_map(|(proc, expected_gen)| {
                                Some((proc.upgrade()?, *expected_gen))
                            })
                            .collect::<Vec<_>>();
                        let state_locks =
                            live_procs.iter().map(|(p, _)| &p.state).collect::<Vec<_>>();
                        let freeze_locks =
                            live_procs.iter().map(|(p, _)| &p.freeze_state).collect::<Vec<_>>();
                        let target_binder_procs_state_locked = ordered_lock_vec(&state_locks);
                        let mut target_binder_procs_freeze_locked = ordered_lock_vec(&freeze_locks);

                        let timed_out = match wait_res {
                            Ok(()) => false,
                            Err(err) if err == ETIMEDOUT => true,
                            Err(err) => {
                                rollback_freezes(
                                    &live_procs,
                                    target_binder_procs_freeze_locked,
                                    target_binder_procs_state_locked,
                                );
                                return Err(err);
                            }
                        };
                        if live_procs.is_empty() {
                            return error!(EINVAL);
                        }

                        let thawed = target_binder_procs_freeze_locked
                            .iter()
                            .zip(live_procs.iter())
                            .any(|(bp, (_, expected_gen))| bp.thaw_generation != *expected_gen);

                        if !timed_out && !thawed {
                            waiter = Waiter::new();
                            for (proc, _) in live_procs.iter() {
                                proc.freeze_waiters.wait_async(&waiter);
                            }
                        }

                        if !thawed
                            && !live_procs
                                .iter()
                                .zip(target_binder_procs_state_locked.iter())
                                .any(|((proc, _), state)| proc.has_pending_transactions(state))
                        {
                            live_procs
                                .iter()
                                .zip(target_binder_procs_freeze_locked.iter_mut())
                                .for_each(|((proc, _), bp)| {
                                    pending_notifications.extend(bp.notify_frozen(&proc.weak_self));
                                });
                            break;
                        } else if thawed || timed_out {
                            rollback_freezes(
                                &live_procs,
                                target_binder_procs_freeze_locked,
                                target_binder_procs_state_locked,
                            );
                            return error!(EAGAIN);
                        }
                    }
                }

                for notification in pending_notifications {
                    notification.dispatch(current_task.kernel());
                }
                return Ok(SUCCESS);
            }
            uapi::BINDER_GET_FROZEN_INFO => {
                if user_arg.is_null() {
                    return error!(EINVAL);
                }

                let user_ref = UserRef::<binder_frozen_status_info>::new(user_arg);
                let memory_accessor =
                    binder_proc.get_memory_accessor(current_task, remote_memory_accessor);
                let binder_frozen_status_info { pid, .. } =
                    memory_accessor.read_object(user_ref)?;
                let Ok(target_pid) = current_task.kernel().pids.get(pid as i32) else {
                    return error!(EINVAL);
                };
                let target_binder_procs = self.find_processes_by_pid(&target_pid);
                if target_binder_procs.is_empty() {
                    return error!(EINVAL);
                }
                let mut has_sync_recv = false;
                let mut has_async_recv = false;
                let mut has_pending_txns = false;
                release_iter_after!(target_binder_procs, current_task.kernel(), {
                    target_binder_procs.iter().for_each(|binder_proc| {
                        let proc_state = binder_proc.state.lock();
                        let freeze_state = binder_proc.freeze_state.lock();
                        has_sync_recv |= freeze_state.freeze_status.has_sync_recv;
                        has_async_recv |= freeze_state.freeze_status.has_async_recv;
                        has_pending_txns |= binder_proc.has_pending_transactions(&proc_state);
                    });
                });
                memory_accessor.write_object(
                    user_ref,
                    &binder_frozen_status_info {
                        pid,
                        sync_recv: (has_sync_recv as u32) | ((has_pending_txns as u32) << 1),
                        async_recv: has_async_recv as u32,
                    },
                )?;
                return Ok(SUCCESS);
            }
            uapi::BINDER_VERSION => {
                // A thread is requesting the version of this binder driver.
                if user_arg.is_null() {
                    return error!(EINVAL);
                }
                let response =
                    binder_version { protocol_version: BINDER_CURRENT_PROTOCOL_VERSION as i32 };
                log_trace!("binder version is {:?}", response);
                binder_proc
                    .get_memory_accessor(current_task, remote_memory_accessor)
                    .write_object(UserRef::new(user_arg), &response)?;
                return Ok(SUCCESS);
            }
            uapi::BINDER_GET_NODE_DEBUG_INFO => {
                track_stub!(TODO("https://fxbug.dev/322874232"), "binder GET_NODE_DEBUG_INFO");
                return error!(EOPNOTSUPP);
            }
            uapi::BINDER_GET_NODE_INFO_FOR_REF => {
                let memory_accessor =
                    binder_proc.get_memory_accessor(current_task, remote_memory_accessor);
                let user_ref = UserRef::<binder_node_info_for_ref>::new(user_arg);
                let mut info = memory_accessor.read_object(user_ref)?;
                // Only `handle` may be non-zero on input.
                if info.strong_count != 0
                    || info.weak_count != 0
                    || info.reserved1 != 0
                    || info.reserved2 != 0
                    || info.reserved3 != 0
                {
                    return error!(EINVAL);
                }
                // Only the registered context manager may query node reference counts.
                {
                    let context_manager = self.context_manager.lock();
                    let is_context_manager = context_manager
                        .as_ref()
                        .is_some_and(|cm| WeakRef::ptr_eq(&cm.owner, &binder_proc.weak_self));
                    if !is_context_manager {
                        return error!(EPERM);
                    }
                }
                let Handle::Object { index } = Handle::from(info.handle) else {
                    return error!(EINVAL);
                };
                {
                    let proc_state = binder_proc.lock();
                    let object = proc_state
                        .handles
                        .get_strong_object(index)
                        .ok_or_else(|| errno!(EINVAL))?;
                    let object_state = object.lock();
                    info.strong_count = object_state.strong_count().try_into().unwrap_or(u32::MAX);
                    // Linux reports only local weak refs (not remote BC_INCREFS), which
                    // Starnix does not track.
                    info.weak_count = 0;
                }
                memory_accessor.write_object(user_ref, &info)?;
                return Ok(SUCCESS);
            }
            _ => {}
        }
        // Ioctls handled above are non-thread operations permitted cross-process (matching Linux
        // `rust_binder`). Everything below requires a thread in the owning process and enforces
        // owning-PID checks via `find_or_register_thread`.
        let binder_thread = binder_proc.find_or_register_thread(&current_task.task)?;
        release_after!(binder_thread, current_task.kernel(), {
            match request {
                uapi::BINDER_SET_CONTEXT_MGR | uapi::BINDER_SET_CONTEXT_MGR_EXT => {
                    // A process is registering itself as the context manager.
                    // Match Linux binder_ioctl_set_ctx_mgr: reject if a live manager is
                    // already set (EBUSY), and lock the manager role to the first setter's
                    // euid (EPERM on mismatch).
                    security::binder_set_context_mgr(current_task, &binder_proc.creds)?;
                    let flags = if request == uapi::BINDER_SET_CONTEXT_MGR_EXT {
                        if user_arg.is_null() {
                            return error!(EINVAL);
                        }
                        let user_ref = UserRef::<flat_binder_object>::new(user_arg);
                        let flat_binder_object = binder_proc
                            .get_memory_accessor(current_task, remote_memory_accessor)
                            .read_object(user_ref)?;
                        BinderObjectFlags::from_bits_retain(flat_binder_object.flags)
                    } else {
                        BinderObjectFlags::empty()
                    };

                    log_trace!("binder setting context manager with flags {:x}", flags);

                    let euid = current_task.current_creds().euid as u32;
                    // Lock the manager uid to the first successful setter (Linux behavior).
                    match self.context_manager_uid.compare_exchange(
                        u32::MAX,
                        euid,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {}
                        Err(existing) if existing == euid => {}
                        Err(_) => return error!(EPERM),
                    }

                    let mut context_manager = self.context_manager.lock();
                    if let Some(existing) = context_manager.as_ref() {
                        if existing.owner.upgrade().is_some() {
                            return error!(EBUSY);
                        }
                        // Drop a dead manager marker so a same-euid process can re-register.
                        *context_manager = None;
                    }

                    *context_manager =
                        Some(BinderObject::new_context_manager_marker(binder_proc, flags));
                    Ok(SUCCESS)
                }
                uapi::BINDER_WRITE_READ => {
                    // A thread is requesting to exchange data with the binder driver.
                    if user_arg.is_null() {
                        return error!(EINVAL);
                    }

                    let memory_accessor =
                        binder_proc.get_memory_accessor(current_task, remote_memory_accessor);
                    let user_ref = UserRef::<binder_write_read>::new(user_arg);
                    let mut input = memory_accessor.read_object(user_ref)?;

                    log_trace!("binder write/read request start {:?}", input);
                    let will_read_and_write = remote_ioctl.is_none()
                        && input.read_size > input.read_consumed
                        && input.write_size > input.write_consumed;
                    let mut has_consumed_write = false;
                    let result = (|| {
                        let context = OperationContext::new(
                            current_task,
                            binder_proc,
                            &binder_thread,
                            memory_accessor,
                        );
                        let _flush_guard = context.flush_guard();
                        if input.write_size > input.write_consumed {
                            // The calling thread wants to write some data to the binder driver.
                            let mut cursor = UserMemoryCursor::new(
                                memory_accessor,
                                UserAddress::from(input.write_buffer),
                                input.write_size,
                            )?;

                            // Skip already-consumed commands.
                            cursor.advance(input.write_consumed)?;

                            // Resolve prefetched remote file handles before processing commands
                            // and acquiring any target process locks (notably
                            // `target_proc.shared_memory`). `new_remote_file` may perform
                            // synchronous FIDL calls back to the sender's FIDL server; holding
                            // `target_proc.shared_memory` across that call causes ABBA deadlocks
                            // if the sender concurrently sends a transaction to `target_proc`.
                            let mut resolved_files =
                                ResolvedSourceFiles::resolve(current_task, files);

                            // Handle all the data the calling thread sent, which may include
                            // multiple commands. The reference count changes of all the commands
                            // are applied together once the write buffer is consumed, so that
                            // the resulting commands are batched per owner process. They must be
                            // applied before reading, which may block.
                            let mut actions = RefCountActions::default();
                            release_after!(actions, (), || -> Result<(), Errno> {
                                let mut increments_refcount = false;
                                let mut write_result = Ok(());
                                while cursor.bytes_read() < input.write_size as usize {
                                    let command = match self.handle_thread_write(
                                        &context,
                                        &mut resolved_files,
                                        &mut cursor,
                                        &mut actions,
                                        will_read_and_write,
                                        increments_refcount,
                                    ) {
                                        Ok(command) => command,
                                        Err(err) => {
                                            write_result = Err(err);
                                            break;
                                        }
                                    };
                                    increments_refcount |= matches!(
                                        command,
                                        binder_driver_command_protocol_BC_INCREFS
                                            | binder_driver_command_protocol_BC_ACQUIRE
                                    );
                                    has_consumed_write = true;
                                    input.write_consumed = cursor.bytes_read() as u64;
                                }

                                // libbinder holds a temporary reference on each proxy whose
                                // reference count it increments, until the write that contains the
                                // increment is consumed, i.e. until this ioctl returns. Waiting
                                // for the next command after the BR_TRANSACTION_COMPLETE of a
                                // reply sent with TF_DEFER_COMPLETE would keep these proxies, and
                                // the remote objects they reference, alive until an unrelated
                                // command arrives. So, return the BR_TRANSACTION_COMPLETE without
                                // waiting. This also applies if a later command of the write
                                // fails, as the consumed commands are reported to userspace even
                                // then.
                                if increments_refcount {
                                    binder_thread
                                        .lock()
                                        .command_queue
                                        .undefer_transaction_complete();
                                }
                                write_result
                            })?;
                        }

                        // Drain any delayed releases queued during the write phase (for example,
                        // files closed by `BC_FREE_BUFFER`, failed transactions, or unused
                        // `ResolvedSourceFiles`) before `handle_thread_read` potentially blocks
                        // waiting for the next command. Flush any staged swap first when releases
                        // are pending so closing a slow file (such as a FUSE file) cannot delay a
                        // staged local call or reply in the same batch; when nothing is pending,
                        // keep the staged swap intact for `handle_thread_read`.
                        if current_task.has_pending_delayed_releasers() {
                            context.flush_staged_swaps();
                            current_task.trigger_delayed_releaser();
                        }

                        if input.read_size > input.read_consumed {
                            // The calling thread wants to read some data from the binder driver,
                            // blocking if there is nothing immediately available.
                            let mut read_buffer = UserBuffer {
                                address: UserAddress::from(input.read_buffer),
                                length: input.read_size as usize,
                            };
                            read_buffer.advance(input.read_consumed as usize)?;
                            let read_result = match self.handle_thread_read(&context, &read_buffer)
                            {
                                // If the wait was interrupted and some command has been consumed,
                                // return a success.
                                Err(err) if err == EINTR && has_consumed_write => Ok(0),
                                r => r,
                            };
                            input.read_consumed += read_result? as u64;
                        }

                        log_trace!("binder write/read request end {:?}", input);
                        Ok(SUCCESS)
                    })();

                    // Write back to the calling thread how much data was read/written, even when
                    // returning an error.
                    memory_accessor.write_object(user_ref, &input)?;
                    result
                }
                uapi::BINDER_SET_MAX_THREADS => {
                    if user_arg.is_null() {
                        return error!(EINVAL);
                    }

                    let user_ref = UserRef::<u32>::new(user_arg);
                    let new_max_threads = binder_proc
                        .get_memory_accessor(current_task, remote_memory_accessor)
                        .read_object(user_ref)? as usize;
                    log_trace!("setting max binder threads to {}", new_max_threads);
                    binder_proc.lock().max_thread_count = new_max_threads;
                    Ok(SUCCESS)
                }
                uapi::BINDER_ENABLE_ONEWAY_SPAM_DETECTION => {
                    track_stub!(
                        TODO("https://fxbug.dev/322874289"),
                        "binder ENABLE_ONEWAY_SPAM_DETECTION"
                    );
                    Ok(SUCCESS)
                }
                uapi::BINDER_THREAD_EXIT => {
                    log_trace!("binder thread {} exiting", binder_thread.tid);
                    binder_proc.unregister_thread(current_task.kernel(), &binder_thread.tid);
                    Ok(SUCCESS)
                }
                uapi::BINDER_GET_EXTENDED_ERROR => {
                    if user_arg.is_null() {
                        return error!(EINVAL);
                    }
                    // Report `BR_OK` when no error has been recorded since the last transaction.
                    let ee = binder_thread.lock().take_extended_error().unwrap_or(
                        binder_extended_error {
                            id: 0,
                            command: binder_driver_return_protocol_BR_OK,
                            param: 0,
                        },
                    );
                    binder_proc
                        .get_memory_accessor(current_task, remote_memory_accessor)
                        .write_object(UserRef::new(user_arg), &ee)?;
                    Ok(SUCCESS)
                }

                _ => {
                    track_stub!(
                        TODO("https://fxbug.dev/322874384"),
                        "binder unknown ioctl",
                        request
                    );
                    log_error!("binder received unknown ioctl request 0x{:08x}", request);
                    error!(EINVAL)
                }
            }
        })
    }

    /// Consumes one command from the userspace binder_write_read buffer and handles it.
    /// This method will never block. Returns the command that was handled.
    /// Takes a `RefCountActions` that must be `release`d without holding a lock on
    /// `BinderProcess`.
    pub(crate) fn handle_thread_write(
        &self,
        context: &OperationContext<'_>,
        files: &mut ResolvedSourceFiles,
        cursor: &mut UserMemoryCursor,
        actions: &mut RefCountActions,
        will_read_and_write: bool,
        increments_refcount: bool,
    ) -> Result<binder_driver_command_protocol, Errno> {
        let command = cursor.read_object::<binder_driver_command_protocol>()?;
        fuchsia_trace::duration!(
            CATEGORY_STARNIX_BINDER,
            NAME_HANDLE_THREAD_WRITE,
            "command" => command
        );
        let result = match command {
            binder_driver_command_protocol_BC_ENTER_LOOPER => {
                let (mut proc_state, mut thread_state) = context.lock();
                thread_state.handle_looper_registration(&mut proc_state, RegistrationState::Main)
            }
            binder_driver_command_protocol_BC_REGISTER_LOOPER => {
                let (mut proc_state, mut thread_state) = context.lock();
                thread_state
                    .handle_looper_registration(&mut proc_state, RegistrationState::Auxiliary)
            }
            binder_driver_command_protocol_BC_INCREFS
            | binder_driver_command_protocol_BC_ACQUIRE
            | binder_driver_command_protocol_BC_DECREFS
            | binder_driver_command_protocol_BC_RELEASE => {
                let handle = cursor.read_object::<u32>()?.into();
                context.binder_proc.handle_refcount_operation(command, handle, actions)
            }
            binder_driver_command_protocol_BC_INCREFS_DONE
            | binder_driver_command_protocol_BC_ACQUIRE_DONE => {
                let object = LocalBinderObject {
                    weak_ref_addr: UserAddress::from(cursor.read_object::<binder_uintptr_t>()?),
                    strong_ref_addr: UserAddress::from(cursor.read_object::<binder_uintptr_t>()?),
                };
                context.binder_proc.handle_refcount_operation_done(command, object, actions)
            }
            binder_driver_command_protocol_BC_FREE_BUFFER => {
                let buffer_ptr = UserAddress::from(cursor.read_object::<binder_uintptr_t>()?);
                context.binder_proc.handle_free_buffer(buffer_ptr)
            }
            binder_driver_command_protocol_BC_REQUEST_DEATH_NOTIFICATION => {
                let handle = cursor.read_object::<u32>()?.into();
                let cookie = cursor.read_object::<binder_uintptr_t>()?;
                context.binder_proc.handle_request_death_notification(handle, cookie)
            }
            binder_driver_command_protocol_BC_CLEAR_DEATH_NOTIFICATION => {
                let handle = cursor.read_object::<u32>()?.into();
                let cookie = cursor.read_object::<binder_uintptr_t>()?;
                context.binder_proc.handle_clear_death_notification(handle, cookie)
            }
            binder_driver_command_protocol_BC_DEAD_BINDER_DONE => {
                let cookie = cursor.read_object::<binder_uintptr_t>()?;
                context.binder_proc.handle_dead_binder_done(cookie);
                Ok(())
            }
            binder_driver_command_protocol_BC_TRANSACTION => {
                let data = cursor.read_object::<binder_transaction_data>()?;
                context.allow_swap_staging.set(will_read_and_write && cursor.is_at_end());
                let res = self.handle_transaction(
                    context,
                    files,
                    binder_transaction_data_sg { transaction_data: data, buffers_size: 0 },
                );
                context.allow_swap_staging.set(false);
                res.or_else(|err| err.dispatch(context.binder_thread))
            }
            binder_driver_command_protocol_BC_REPLY => {
                let data = cursor.read_object::<binder_transaction_data>()?;
                context
                    .allow_swap_staging
                    .set(will_read_and_write && !increments_refcount && cursor.is_at_end());
                context.write_increments_refcount.set(increments_refcount);
                let res = self.handle_reply(
                    context,
                    files,
                    binder_transaction_data_sg { transaction_data: data, buffers_size: 0 },
                );
                context.allow_swap_staging.set(false);
                context.write_increments_refcount.set(false);
                res.or_else(|err| err.dispatch(context.binder_thread))
            }
            binder_driver_command_protocol_BC_TRANSACTION_SG => {
                let data = cursor.read_object::<binder_transaction_data_sg>()?;
                context.allow_swap_staging.set(will_read_and_write && cursor.is_at_end());
                let res = self.handle_transaction(context, files, data);
                context.allow_swap_staging.set(false);
                res.or_else(|err| err.dispatch(context.binder_thread))
            }
            binder_driver_command_protocol_BC_REPLY_SG => {
                let data = cursor.read_object::<binder_transaction_data_sg>()?;
                context
                    .allow_swap_staging
                    .set(will_read_and_write && !increments_refcount && cursor.is_at_end());
                context.write_increments_refcount.set(increments_refcount);
                let res = self.handle_reply(context, files, data);
                context.allow_swap_staging.set(false);
                context.write_increments_refcount.set(false);
                res.or_else(|err| err.dispatch(context.binder_thread))
            }
            binder_driver_command_protocol_BC_REQUEST_FREEZE_NOTIFICATION => {
                let handle = cursor.read_object::<u32>()?.into();
                let cookie = cursor.read_object::<binder_uintptr_t>()?;
                context.binder_proc.handle_request_freeze_notification(handle, cookie)
            }
            binder_driver_command_protocol_BC_FREEZE_NOTIFICATION_DONE => {
                let cookie = cursor.read_object::<binder_uintptr_t>()?;
                context.binder_proc.handle_freeze_notification_done(cookie);
                Ok(())
            }
            binder_driver_command_protocol_BC_CLEAR_FREEZE_NOTIFICATION => {
                let handle = cursor.read_object::<u32>()?.into();
                let cookie = cursor.read_object::<binder_uintptr_t>()?;
                context.binder_proc.handle_clear_freeze_notification(handle, cookie)
            }
            _ => {
                log_error!("binder received unknown RW command: {:#08x}", command);
                error!(EINVAL)
            }
        };

        if let Err(err) = &result {
            // Downgrade to TRACE level as the driver is stable and standard userspace IPC
            // command failures (e.g. expected ENOENT/EAGAIN races during teardown/freeze)
            // must not flood the Fuchsia system log at ERROR level (fixes VIM3 logspam b/409499623).
            log_trace!("binder command {:#x} failed: {:?}", command, err);
        }
        result.map(|()| command)
    }

    /// A binder thread is starting a transaction on a remote binder object.
    pub fn handle_transaction(
        &self,
        context: &OperationContext<'_>,
        files: impl IntoResolvedSourceFiles,
        data: binder_transaction_data_sg,
    ) -> Result<(), TransactionError> {
        fuchsia_trace::duration!(
            CATEGORY_STARNIX_BINDER,
            NAME_HANDLE_TRANSACTION,
            "code" => data.transaction_data.code,
            "data_size" => data.transaction_data.data_size as u64,
            "offsets_size" => data.transaction_data.offsets_size as u64
        );
        // Defensive flush if a caller invoked `handle_transaction` directly twice on the same
        // `OperationContext` with staging enabled (`handle_thread_write` only allows staging on
        // the final command in `write_buffer`).
        context.flush_staged_swaps();
        let oneway = data.transaction_data.flags & transaction_flags_TF_ONE_WAY != 0;
        let in_flight_transaction = {
            let mut thread_state = context.binder_thread.lock();
            thread_state.reset_extended_error();
            (!oneway).then(|| thread_state.begin_transaction())
        };
        // SAFETY: Transactions can only refer to handles.
        let handle = unsafe { data.transaction_data.target.handle }.into();

        let (object, target_proc, mut guard) = match handle {
            Handle::ContextManager => {
                let (object, owner) = self
                    .get_context_manager(context.current_task)
                    .map_err(|_| TransactionError::Dead(Some(errno!(EINVAL))))?;
                (object, Some(owner), None)
            }
            Handle::Object { index } => {
                let binder_proc = context.binder_proc.lock();
                let (object, guard) = binder_proc
                    .handles
                    .get(index)
                    .ok_or_else(|| TransactionError::Failure(errno!(EINVAL)))?;
                let owner = object.owner.upgrade().map(TempRef::into_static);
                (object, owner, Some(guard))
            }
        };

        let mut actions = RefCountActions::default();
        release_after!(actions, (), {
            release_after!(guard, &mut actions, {
                let target_proc =
                    target_proc.ok_or_else(|| TransactionError::Dead(Some(errno!(EINVAL))))?;
                // Reject synchronous transactions immediately if the target process is already
                // frozen. Freeze state is also re-checked when registering the transaction in
                // `active_transactions` after `copy_transaction_buffers`.
                if !oneway {
                    let mut freeze_state = target_proc.freeze_state.lock();
                    if freeze_state.freeze_status.frozen {
                        freeze_state.freeze_status.has_sync_recv = true;
                        return Err(TransactionError::Frozen);
                    }
                }
                let target_task = target_proc
                    .get_task()
                    .ok_or_else(|| TransactionError::Dead(Some(errno!(EINVAL))))?;

                // Linux maps binder transaction security denials to BR_FAILED_REPLY with -EPERM.
                security::binder_transaction(
                    context.current_task,
                    &context.binder_proc.creds,
                    &target_proc.creds,
                )
                .map_err(|_| TransactionError::Failure(errno!(EPERM)))?;

                let security_context: Option<FsString> =
                    object.flags.contains(BinderObjectFlags::TXN_SECURITY_CTX).then(|| {
                        security::binder_get_context(
                            context.current_task,
                            &context.binder_proc.creds,
                        )
                    });

                // Copy the transaction data to the target process.
                let (buffers, mut transaction_state) = self.copy_transaction_buffers(
                    context,
                    files,
                    target_proc.get_resource_accessor(target_task.deref()),
                    &target_proc,
                    &data,
                    security_context.as_ref().map(|c: &FsString| c.as_ref()),
                )?;

                let transaction = TransactionData {
                    peer_pid: (!oneway).then(|| context.binder_proc.key.clone()),
                    peer_tid: context.binder_thread.tid.clone(),
                    peer_euid: context.current_task.current_creds().euid,
                    object: {
                        if handle.is_handle_0() {
                            // This handle (0) always refers to the context manager, which is always
                            // "remote", even for the context manager itself.
                            FlatBinderObject::Remote { handle }
                        } else {
                            FlatBinderObject::Local { object: object.local }
                        }
                    },
                    code: data.transaction_data.code,
                    flags: data.transaction_data.flags,

                    buffers: buffers.clone(),
                };

                if let Some(guard) = guard.take() {
                    transaction_state.push_guard(guard);
                }

                // Skip `StagedSwap::Call` when the transaction carries binder objects/handles or
                // scatter-gather buffers (`BINDER_TYPE_BINDER`, `BINDER_TYPE_HANDLE`,
                // `BINDER_TYPE_PTR`, `BINDER_TYPE_FDA`): `libbinder` issues `BC_INCREFS`/
                // `BC_ACQUIRE` before replying (defeating `TF_DEFER_COMPLETE` and turning the call
                // swap into a one-sided half-swap) and benefits from 2-CPU overlap on post-reply
                // `BC_RELEASE`/`BC_DECREFS`, while `hwbinder` scatter-gather calls never use
                // `TF_DEFER_COMPLETE`. Plain `BINDER_TYPE_FD`-only transactions do not increment
                // binder refcounts and remain eligible for `StagedSwap::Call`.
                let has_non_fd_objects = data.buffers_size > 0
                    || transaction_state
                        .transient_fds
                        .len()
                        .checked_mul(std::mem::size_of::<binder_uintptr_t>())
                        != Some(data.transaction_data.offsets_size as usize);

                let trace_id = fuchsia_trace::Id::new();

                // Re-check `target_proc.freeze_state` while holding `target_proc.state` to avoid
                // racing with a concurrent `BINDER_FREEZE` during `copy_transaction_buffers`.
                {
                    let mut target_proc_state = target_proc.lock();
                    let is_target_frozen = {
                        let mut freeze_state = target_proc.freeze_state.lock();
                        let is_target_frozen = freeze_state.freeze_status.frozen;
                        if is_target_frozen {
                            freeze_state.freeze_status.has_sync_recv |= !oneway;
                            freeze_state.freeze_status.has_async_recv |= oneway;
                        }
                        is_target_frozen
                    };
                    if is_target_frozen && !oneway {
                        drop(target_proc_state);
                        transaction_state.release(());
                        if let Some(shared_memory) = target_proc.shared_memory.lock().as_mut() {
                            let _ = shared_memory.free_buffer(buffers.data.address);
                        }
                        return Err(TransactionError::Frozen);
                    }

                    // Register the transaction buffer. Oneway transactions sent to an already
                    // frozen process are buffered until thaw/unfreeze and do not count as pending
                    // in-flight transactions while the process remains frozen.
                    target_proc_state.active_transactions.insert(
                        buffers.data.address,
                        ActiveTransaction {
                            request_type: if oneway {
                                RequestType::Oneway { object: object.clone() }
                            } else {
                                RequestType::RequestResponse
                            },
                            is_pending: !is_target_frozen,
                            state: transaction_state.into_state(),
                        }
                        .into(),
                    );

                    if oneway {
                        // The caller is not expecting a reply.
                        context.binder_thread.lock().enqueue_command(
                            if is_target_frozen {
                                Command::PendingFrozen
                            } else {
                                Command::OnewayTransactionComplete
                            }
                            .into(),
                        );

                        // Oneway transactions are enqueued on the binder object and processed one
                        // at a time. Keep `target_proc_state` locked while locking `object` and
                        // enqueueing so a concurrent `BINDER_FREEZE`/`thaw`/`cancel_freeze` (which
                        // acquires `state` before `freeze_state`) and `handle_free_buffer` cannot
                        // interleave and a post-freeze oneway transaction cannot overtake a
                        // pre-freeze oneway transaction.
                        let mut object_state = object.lock();
                        if object_state.handling_oneway_transaction {
                            // Currently, a oneway transaction is being handled. Queue this one so
                            // that it is scheduled when the buffer from the in-progress transaction
                            // is freed.
                            object_state.oneway_transactions.push_back((transaction, trace_id));
                            return Ok(());
                        }

                        // No oneway transactions are being handled, which means that no buffer will
                        // be freed, kicking off scheduling from the oneway queue. Instead, we must
                        // schedule the transaction regularly, but mark the object as handling a
                        // oneway transaction.
                        object_state.handling_oneway_transaction = true;
                        drop(object_state);

                        let queued =
                            QueuedCommand::new(Command::OnewayTransaction(transaction), trace_id);
                        on_command_enqueued(&queued.command, queued.trace_id);
                        target_proc_state.command_queue.push_back(queued);
                        drop(target_proc_state);

                        if !is_target_frozen {
                            target_proc.wake_process_and_available_thread();
                        }
                        return Ok(());
                    }
                }

                let mut queued = Some(QueuedCommand::new(
                    Command::Transaction {
                        sender: WeakBinderPeer::new(context.binder_proc, context.binder_thread),
                        data: transaction,
                    },
                    trace_id,
                ));

                // Make the sender thread part of the transaction so it doesn't get scheduled to handle
                // any other transactions. `TwoWayTransactionComplete` is enqueued before the
                // transaction is dispatched to the target, so that it is always read before
                // the reply (or failure) for this transaction.
                let (target_thread, expected_len) = {
                    let mut thread_state = context.binder_thread.lock();
                    let target_thread = match match thread_state.transactions.last() {
                        Some(TransactionRole::Receiver { peer, .. }) => peer.upgrade(),
                        _ => None,
                    } {
                        Some((proc, thread)) if proc.key == target_proc.key => Some(thread),
                        _ => None,
                    };

                    let transaction_sender = TransactionSender {
                        target_proc: target_proc.identifier(),
                        target_thread: target_thread.as_ref().map(|t| t.tid.clone()),
                        is_alive: true,
                        target_thread_handle: target_thread.as_ref().map(|t| t.thread.clone()),
                        trace_id,
                    };

                    thread_state.complete_begin_transaction(
                        in_flight_transaction.expect("two-way transaction in flight"),
                        transaction_sender,
                    );
                    let expected_len = thread_state.transactions.len();
                    // Deferring the target wake into `handle_thread_read`'s `zx_futex_swap` allows
                    // fair callers to donate their time slice to a fair server thread and receive
                    // it back on `TF_DEFER_COMPLETE` replies. Skip staging when either caller or
                    // target is real-time (`SCHED_FIFO`, waking the server immediately during the
                    // write phase rather than Call-only half-swapping), when the call carries
                    // non-FD binder/SG objects, or when `target_proc` has been observed not to use
                    // `TF_DEFER_COMPLETE` replies.
                    let defer_for_read = context.allow_swap_staging.get()
                        && !has_non_fd_objects
                        && target_proc.remote_resource_accessor.is_none()
                        && target_proc.deferred_reply_capable.load(Ordering::Relaxed)
                        && thread_state.command_queue.only_has_two_way_complete()
                        && has_normal_scheduling_priority(context.current_task)
                        && target_thread
                            .as_ref()
                            .and_then(|t| t.get_task())
                            .is_none_or(|t| has_normal_scheduling_priority(&t))
                        && (target_thread.is_some() || !target_proc.available_threads.is_empty());
                    if defer_for_read {
                        let prev = context.stage_swap(StagedSwap::Call(StagedSwapCall {
                            target_proc: target_proc.weak_self.clone(),
                            target_thread: target_thread.as_ref().map(|t| t.weak_self.clone()),
                            target_thread_tid: target_thread.as_ref().map(|t| t.tid.clone()),
                            queued: queued.take().unwrap(),
                            expected_len,
                        }));
                        debug_assert!(prev.is_none());
                    }
                    (target_thread, expected_len)
                };

                let Some(queued) = queued else {
                    return Ok(());
                };

                if let Some(target_thread) = target_thread {
                    target_thread.lock().enqueue_command(queued);
                } else {
                    // If we don't have an already known target thread, select one if
                    // available.
                    if let Some(thread) = target_proc.enqueue_command(queued) {
                        // If we were able to schedule on a thread's queue (rather than on a
                        // process' queue), we can update the sender record with that
                        // information.
                        context.binder_thread.lock().set_sender_target_thread(
                            expected_len,
                            target_proc.identifier(),
                            thread.thread.clone(),
                        );
                    }
                }
                Ok(())
            })
        })
    }

    /// A binder thread is sending a reply to a transaction.
    ///
    /// As in Linux, once the transaction being replied to has been popped from the replying
    /// thread's transaction stack, the replying thread receives a BR_TRANSACTION_COMPLETE even if
    /// the reply cannot be delivered. The failure is only reported to the thread that sent the
    /// transaction, if it is still alive. Userspace does not expect a failure in response to its
    /// BC_REPLY: libbinder may defer writing a BC_REPLY until its looper reads the next command,
    /// and aborts on such a failure.
    ///
    /// If the reply is sent with `TF_DEFER_COMPLETE`, the BR_TRANSACTION_COMPLETE is read along
    /// with the next command for the replying thread (see `handle_thread_read`), whether or not
    /// the reply could be delivered. Unless the write that contains the reply also increments a
    /// reference count: then, the BR_TRANSACTION_COMPLETE is read on its own (see
    /// `BINDER_WRITE_READ` in `ioctl`).
    pub fn handle_reply(
        &self,
        context: &OperationContext<'_>,
        files: impl IntoResolvedSourceFiles,
        data: binder_transaction_data_sg,
    ) -> Result<(), TransactionError> {
        fuchsia_trace::duration!(
            CATEGORY_STARNIX_BINDER,
            NAME_HANDLE_REPLY,
            "code" => data.transaction_data.code,
            "data_size" => data.transaction_data.data_size as u64,
            "offsets_size" => data.transaction_data.offsets_size as u64
        );
        context.flush_staged_swaps();
        let defer_complete = data.transaction_data.flags & transaction_flags_TF_DEFER_COMPLETE != 0;
        // Find the process and thread that initiated the transaction. This reply is for them.
        let (peer, trace_id, in_flight_reply) = {
            let mut thread_state = context.binder_thread.lock();
            thread_state.reset_extended_error();
            thread_state.pop_transaction_caller()?
        };
        if defer_complete {
            if !context.binder_proc.deferred_reply_capable.load(Ordering::Relaxed) {
                context.binder_proc.deferred_reply_capable.store(true, Ordering::Relaxed);
            }
        } else if data.transaction_data.offsets_size == 0
            && !context.write_increments_refcount.get()
            && context.binder_proc.deferred_reply_capable.load(Ordering::Relaxed)
        {
            context.binder_proc.deferred_reply_capable.store(false, Ordering::Relaxed);
        }
        let Some((target_proc, target_thread)) = peer.upgrade() else {
            // The thread that initiated the transaction is dead, so there is nobody to reply to.
            context.binder_thread.lock().complete_reply(in_flight_reply, defer_complete);
            return Ok(());
        };
        let send_reply = || -> Result<(TransactionBuffers, bool), TransactionError> {
            let target_task = target_thread.get_task().ok_or(TransactionError::Dead(None))?;
            // Keep `target_is_normal` gating `StagedSwap::Reply`: Zircon's
            // `wake_or_switch_for_swap` requires `both_fair` for `local_ok` and `!reply` for
            // `mixed_call_sync`, so staging a reply to a real-time (`SCHED_FIFO`) caller would
            // only delay waking it into a guaranteed-declined `zx_futex_swap`.
            let target_is_normal = defer_complete
                && context.allow_swap_staging.get()
                && target_proc.remote_resource_accessor.is_none()
                && has_normal_scheduling_priority(&target_task);

            // Copy the transaction data to the target process.
            let (buffers, transaction_state) = self.copy_transaction_buffers(
                context,
                files,
                target_proc.get_resource_accessor(target_task.deref()),
                &target_proc,
                &data,
                None,
            )?;

            // Register the transaction buffer. The sender thread's transaction stack already
            // tracks this transaction as pending until BR_REPLY is read.
            target_proc.lock().active_transactions.insert(
                buffers.data.address,
                ActiveTransaction {
                    request_type: RequestType::RequestResponse,
                    is_pending: false,
                    state: transaction_state.into_state(),
                }
                .into(),
            );

            Ok((buffers, target_is_normal))
        };
        let reply_result = send_reply();
        let can_defer_reply = defer_complete
            && context.allow_swap_staging.get()
            && matches!(&reply_result, Ok((_, true)))
            && has_normal_scheduling_priority(context.current_task);
        // Atomically enqueue the reply or failure on the target thread and the transaction
        // complete command on the local thread.
        let (mut target_guard, mut binder_thread) =
            BinderThread::ordered_lock(&target_thread, context.binder_thread);
        let defer_reply =
            can_defer_reply && !binder_thread.command_queue.has_non_deferred_commands();
        match reply_result {
            Ok((buffers, _)) => {
                let reply_cmd = QueuedCommand::new(
                    Command::Reply(TransactionData {
                        peer_pid: Some(context.binder_proc.key.clone()),
                        peer_tid: context.binder_thread.tid.clone(),
                        peer_euid: context.current_task.current_creds().euid,

                        object: FlatBinderObject::Remote { handle: Handle::ContextManager },
                        code: data.transaction_data.code,
                        flags: data.transaction_data.flags,

                        buffers,
                    }),
                    trace_id,
                );
                if defer_reply {
                    target_guard.enqueue_command_without_notify(reply_cmd);
                    binder_thread.complete_reply(in_flight_reply, defer_complete);
                    let prev = context
                        .stage_swap(StagedSwap::Reply(Arc::clone(&target_thread.command_event)));
                    debug_assert!(prev.is_none());
                } else {
                    target_guard.enqueue_command(reply_cmd);
                    binder_thread.complete_reply(in_flight_reply, defer_complete);
                }
            }
            Err(e) => {
                if let TransactionError::Malformed(err) = &e {
                    log_warn!(
                        "binder thread {} sent a malformed reply: {:?}",
                        context.binder_thread.tid,
                        err
                    );
                }
                target_guard.deliver_failed_reply(context.binder_proc.identifier(), &e, trace_id);
                binder_thread.complete_reply(in_flight_reply, defer_complete);
            }
        }
        Ok(())
    }

    /// Dequeues the next active command if one is available and fits within `available_buffer_len`.
    /// Prefers the thread-local command queue over the process command queue.
    ///
    /// If `wait_for_proc_work` is false (e.g. the thread has pending transactions or thread-local
    /// work), commands will only be dequeued from `thread_state.command_queue` and never from
    /// `proc_state.command_queue`, matching Linux Binder semantics.
    ///
    /// If `!is_first_command`, terminal commands are not dequeued so they are never batched after
    /// non-terminal commands, preventing `libbinder` protocol desynchronization.
    ///
    /// Refcount increments (`AcquireRef`/`IncRef`) are dequeued even if they do not fit, since they
    /// may be lazily cancelled without writing anything (see `try_cancel_transient_refcount`). The
    /// caller must put back the command to write if it does not fit.
    fn get_active_command(
        thread_state: &mut BinderThreadState,
        proc_state: &mut crate::process::BinderProcessState,
        worker_thread: &Arc<zx::Thread>,
        available_buffer_len: usize,
        wait_for_proc_work: bool,
        is_first_command: bool,
    ) -> DequeueResult {
        // Whether `command` fits in the buffer, or may be cancelled without writing anything.
        let may_fit = |command: &Command| {
            matches!(command, Command::AcquireRef(_) | Command::IncRef(_))
                || available_buffer_len >= command.required_buffer_size()
        };
        if let Some(queued) = thread_state.command_queue.front() {
            if !is_first_command && queued.command.is_terminal() {
                return DequeueResult::Empty;
            }
            if !may_fit(&queued.command) {
                return DequeueResult::InsufficientBuffer;
            }
            let queued = thread_state
                .command_queue
                .pop_front()
                .expect("command queue was checked to be non-empty");
            DequeueResult::Command { queued, from_process_queue: false }
        } else if let Some(TransactionRole::Sender(TransactionSender {
            is_alive: false,
            trace_id,
            ..
        })) = thread_state.transactions.last()
        {
            // If the command queue is empty but a pending transaction is marked dead,
            // pop the transaction and dispatch a synthetic DeadReply.
            if !is_first_command {
                return DequeueResult::Empty;
            }
            let trace_id = *trace_id;
            if available_buffer_len < Command::DeadReply.required_buffer_size() {
                return DequeueResult::InsufficientBuffer;
            }
            thread_state.transactions.pop();
            on_command_dequeued(&Command::DeadReply, trace_id);
            DequeueResult::Command {
                queued: QueuedCommand::new(Command::DeadReply, trace_id),
                from_process_queue: false,
            }
        } else if wait_for_proc_work {
            let Some(idx) = proc_state
                .command_queue
                .iter()
                .position(|queued| proc_state.is_command_runnable(&queued.command))
            else {
                return DequeueResult::Empty;
            };
            let queued = &proc_state.command_queue[idx];
            if !is_first_command && queued.command.is_terminal() {
                return DequeueResult::Empty;
            }
            if !may_fit(&queued.command) {
                return DequeueResult::InsufficientBuffer;
            }
            let queued = proc_state
                .command_queue
                .remove(idx)
                .expect("process command queue index was checked to be valid");
            on_command_dequeued(&queued.command, queued.trace_id);
            if let Command::Transaction { sender, .. } = &queued.command {
                if let Some((_proc, sender_thread)) = sender.upgrade() {
                    sender_thread.try_assign_owner(worker_thread);
                }
            }
            DequeueResult::Command { queued, from_process_queue: true }
        } else {
            DequeueResult::Empty
        }
    }

    /// Checks if a dequeued refcount command is transient and can be lazily cancelled.
    /// If cancelled, removes the object from the process table if no references remain,
    /// and returns any unblocked command (e.g. ReleaseRef / DecRef / IncRef).
    fn try_cancel_transient_refcount(
        proc_state: &mut crate::process::BinderProcessState,
        command: &Command,
    ) -> RefcountDisposition {
        let (local, is_acquire) = match command {
            Command::AcquireRef(local) => (local, true),
            Command::IncRef(local) => (local, false),
            _ => return RefcountDisposition::Retain,
        };

        match proc_state.objects.entry(local.weak_ref_addr) {
            Entry::Occupied(entry) => {
                if entry.get().local != *local {
                    log_warn!(
                        "Dropping refcount command {:?} due to mismatched object cookie in table: {:?}",
                        command,
                        entry.get().local
                    );
                    return RefcountDisposition::Cancel(None);
                }
                if let Some((unblocked, has_no_ref)) =
                    entry.get().cancel_transient_refcount(is_acquire)
                {
                    if has_no_ref {
                        entry.remove();
                    }
                    return RefcountDisposition::Cancel(unblocked);
                }
                RefcountDisposition::Retain
            }
            Entry::Vacant(_) => {
                log_warn!("Dropping refcount command {:?} for missing object in table", command);
                RefcountDisposition::Cancel(None)
            }
        }
    }

    /// Puts back `command`, which `handle_thread_read` dequeued but did not write to the read
    /// buffer, at the front of the queue it was dequeued from, so that it is the next command read
    /// from that queue rather than being lost.
    ///
    /// The command is queued with a new trace id, as the trace flow of its original id was already
    /// ended (or stepped, for a transaction) when it was dequeued, and `command` may be a command
    /// unblocked by `try_cancel_transient_refcount` that was never queued under that id.
    fn requeue_command(
        thread_state: &mut BinderThreadState,
        proc_state: &mut crate::process::BinderProcessState,
        command: Command,
        from_process_queue: bool,
    ) {
        let queued = QueuedCommand::from(command);
        if from_process_queue {
            on_command_enqueued(&queued.command, queued.trace_id);
            proc_state.command_queue.push_front(queued);
        } else {
            thread_state.command_queue.push_front(queued);
        }
    }

    /// Unlocks `thread_state` and `proc_state`, then flushes any staged swap on `context`.
    fn flush_staged_swaps(
        context: &OperationContext<'_>,
        thread_state: BinderThreadGuard<'_>,
        proc_state: BinderProcessGuard<'_>,
    ) {
        drop(thread_state);
        drop(proc_state);
        context.flush_staged_swaps();
    }

    /// Dequeues commands from the thread's commands' queue, or blocks until commands are available.
    ///
    /// Readily available commands are written in batches: a batch is either a single terminal
    /// command, or a sequence of non-terminal commands that ends before the next terminal command
    /// or before the first command that does not fit in `read_buffer` (see `Command::is_terminal`).
    ///
    /// For a two-way transaction, `TwoWayTransactionComplete` is not returned on its own: the
    /// thread keeps waiting for the next command (usually the reply) and returns it in a new batch
    /// of the same read, so that a single write/read of a two-way transaction observes both the
    /// BR_TRANSACTION_COMPLETE and the outcome of the transaction. The BR_TRANSACTION_COMPLETE of
    /// a reply or of a oneway transaction is returned without waiting, unless the reply was sent
    /// with `TF_DEFER_COMPLETE`: then, its `DeferredTransactionComplete` is returned along with
    /// the next command for the thread (usually the next transaction), so that a single
    /// write/read sends the reply and receives the next transaction. Note that the `AcquireRef`
    /// of an object sent for the first time is queued before the `TwoWayTransactionComplete` of
    /// the transaction that sends it, so if the `AcquireRef` is returned, the terminal
    /// `TwoWayTransactionComplete` is only returned by the next read (see
    /// https://fxbug.dev/441451502).
    ///
    /// When waiting for the next command after a BR_TRANSACTION_COMPLETE, the
    /// BR_TRANSACTION_COMPLETE is returned on its own if the read buffer cannot fit any other
    /// command, or if the wait is interrupted. After a deferred BR_TRANSACTION_COMPLETE, if the
    /// thread has no transaction pending, it waits for work, so a BR_SPAWN_LOOPER may be returned
    /// instead of the next command.
    pub fn handle_thread_read(
        &self,
        context: &OperationContext<'_>,
        read_buffer: &UserBuffer,
    ) -> Result<usize, Errno> {
        fuchsia_trace::duration!(CATEGORY_STARNIX_BINDER, NAME_HANDLE_THREAD_READ);
        // The part of `read_buffer` that has not been written yet, and the number of bytes
        // already written to `read_buffer`.
        let mut remaining_buffer = *read_buffer;
        let mut bytes_read = 0;
        // Whether the only command written so far is the BR_TRANSACTION_COMPLETE of a reply sent
        // with TF_DEFER_COMPLETE, by a thread that had no transaction pending when it was written.
        let mut only_idle_deferred_complete_written = false;
        loop {
            // Check if the process needs to spawn a new worker thread. This MUST be checked
            // inside the wait loop on every wake-up iteration: when threads are blocked waiting
            // for work and a sudden burst of transactions arrives, all active threads become
            // busy (depleting `available_threads`). Waking threads must evaluate this to dispatch
            // `BR_SPAWN_LOOPER` and scale the thread pool up to `max_thread_count`.
            //
            // If this were checked only once before the loop, sleeping threads that wake up under
            // heavy load would never request new threads, starving the thread pool and deadlocking
            // concurrent callers (e.g. `BinderLibTest.ThreadPoolAvailableThreads`).
            //
            // It is only checked while the read waits for work: while nothing has been written
            // yet, if the thread has no transaction pending and no deferred BR_TRANSACTION_COMPLETE
            // is queued first (it is read first), or after a deferred BR_TRANSACTION_COMPLETE
            // written while the thread had no transaction pending. Otherwise, the read waits for
            // the outcome of the thread's own transaction (e.g. after the BR_TRANSACTION_COMPLETE
            // of a two-way transaction, or of a deferred reply to a nested transaction), and must
            // return that outcome rather than a BR_SPAWN_LOOPER, even if the outcome already
            // popped the transaction (e.g. a BR_DEAD_REPLY). The next read checks again.
            let (mut proc_state, mut thread_state) = context.lock();

            let waits_for_work = if bytes_read == 0 {
                thread_state.transactions.is_empty()
                    && !context.has_staged_swap_call()
                    && !matches!(
                        thread_state.command_queue.front(),
                        Some(QueuedCommand {
                            command: Command::DeferredTransactionComplete
                                | Command::TwoWayTransactionComplete,
                            ..
                        })
                    )
            } else {
                only_idle_deferred_complete_written && !context.has_staged_swap_call()
            };
            if waits_for_work && proc_state.should_request_thread_locked(&thread_state) {
                drop(thread_state);
                let bytes_written = match Command::SpawnLooper
                    .write_to_memory(context.memory_accessor, &remaining_buffer)
                {
                    Ok(bytes_written) => bytes_written,
                    // If a deferred BR_TRANSACTION_COMPLETE has already been written, return it
                    // rather than the error: on error, `read_consumed` is not updated, so
                    // userspace would never see it.
                    Err(err) => {
                        drop(proc_state);
                        context.flush_staged_swaps();
                        return if bytes_read > 0 { Ok(bytes_read) } else { Err(err) };
                    }
                };
                debug_assert_eq!(bytes_written, Command::SpawnLooper.required_buffer_size());
                proc_state.did_request_thread();
                drop(proc_state);
                context.flush_staged_swaps();
                return Ok(bytes_read + bytes_written);
            }

            if thread_state.request_kick {
                thread_state.request_kick = false;
                Self::flush_staged_swaps(context, thread_state, proc_state);
                return Ok(bytes_read);
            }

            // Mirror Linux logic: a thread can only process work from the process queue if it has
            // no thread-local work and is not waiting for a reply in an active transaction.
            let mut wait_for_proc_work =
                thread_state.transactions.is_empty() && thread_state.command_queue.is_empty();

            // Drain any readily available commands from the queues into the read buffer, as a batch
            // starting at `batch_start`.
            let batch_start = bytes_read;
            // Whether the read must return after this batch, even if the batch is empty.
            let mut end_read = false;
            // Whether the read must wait for the next command after this batch, which then ends
            // with the BR_TRANSACTION_COMPLETE of a two-way transaction or of a reply sent with
            // TF_DEFER_COMPLETE.
            let mut wait_for_next_command = false;
            while remaining_buffer.length > 0 {
                let is_first_command = bytes_read == batch_start;
                let (QueuedCommand { command, trace_id }, from_process_queue) =
                    match Self::get_active_command(
                        &mut thread_state,
                        &mut proc_state,
                        &context.binder_thread.thread,
                        remaining_buffer.length,
                        wait_for_proc_work,
                        is_first_command,
                    ) {
                        DequeueResult::Command { queued, from_process_queue } => {
                            (queued, from_process_queue)
                        }
                        DequeueResult::InsufficientBuffer => {
                            if bytes_read == 0 {
                                Self::flush_staged_swaps(context, thread_state, proc_state);
                                return error!(ENOMEM);
                            }
                            end_read = true;
                            break;
                        }
                        DequeueResult::Empty => break,
                    };

                // Lazily cancel transient refcount increments (see
                // `try_cancel_transient_refcount`). A cancelled command is either dropped or
                // replaced by the deferred command it unblocks. Replacements
                // (`ReleaseRef`/`DecRef`/`IncRef`) are non-terminal.
                let command = if matches!(&command, Command::AcquireRef(_) | Command::IncRef(_)) {
                    // Lock order is BinderProcessState -> BinderObject -> BinderThreadState, so the
                    // thread lock must be released before the object lock is taken, and re-acquired
                    // afterwards (still ordered after the held process lock).
                    drop(thread_state);
                    let disposition =
                        Self::try_cancel_transient_refcount(&mut proc_state, &command);
                    thread_state = context.binder_thread.lock();
                    let command = match disposition {
                        RefcountDisposition::Retain => command,
                        RefcountDisposition::Cancel(Some(unblocked)) => unblocked,
                        RefcountDisposition::Cancel(None) => {
                            // The cancelled command never reaches userspace, so it must not affect
                            // queue isolation. If this batch has not delivered anything yet,
                            // re-evaluate as if the command had never been queued; otherwise a
                            // thread whose only thread-local work was cancelled would block while
                            // the process queue still has pending work.
                            if is_first_command {
                                wait_for_proc_work = thread_state.transactions.is_empty()
                                    && thread_state.command_queue.is_empty();
                            }
                            continue;
                        }
                    };
                    // `get_active_command` does not check whether refcount increments fit, so that
                    // cancelled ones never fail the read. If the command to write does not fit, put
                    // it back where it was dequeued from, for the next read.
                    if remaining_buffer.length < command.required_buffer_size() {
                        Self::requeue_command(
                            &mut thread_state,
                            &mut proc_state,
                            command,
                            from_process_queue,
                        );
                        if bytes_read == 0 {
                            Self::flush_staged_swaps(context, thread_state, proc_state);
                            return error!(ENOMEM);
                        }
                        end_read = true;
                        break;
                    }
                    command
                } else {
                    command
                };

                let bytes_written =
                    match command.write_to_memory(context.memory_accessor, &remaining_buffer) {
                        Ok(bytes_written) => bytes_written,
                        Err(err) => {
                            // The command fits in the buffer, so the buffer is not writable (e.g.
                            // EFAULT). Put the command back rather than dropping it, as the driver
                            // expects it to be delivered: e.g. a refcount increment waiting for its
                            // acknowledgement, a decrement of an object that is already forgotten,
                            // or a reply whose transaction is still on the transaction stack.
                            Self::requeue_command(
                                &mut thread_state,
                                &mut proc_state,
                                command,
                                from_process_queue,
                            );
                            // If some commands have already been written, return them rather than
                            // the error: they have already been dequeued, and on error
                            // `read_consumed` is not updated, so userspace would never see them.
                            if bytes_read == 0 {
                                Self::flush_staged_swaps(context, thread_state, proc_state);
                                return Err(err);
                            }
                            end_read = true;
                            break;
                        }
                    };
                debug_assert_eq!(bytes_written, command.required_buffer_size());
                remaining_buffer.advance(bytes_written)?;
                bytes_read += bytes_written;

                // After the BR_TRANSACTION_COMPLETE of a two-way transaction, also wait for and
                // return the next command, as long as one is expected (a reply is still pending or
                // a command is already queued) and the buffer has room for any command. This does
                // not apply to the BR_TRANSACTION_COMPLETE of a reply: when replying to a nested
                // transaction, the thread's own transaction is still pending, and its reply must
                // not be waited for here. Unless the reply was sent with TF_DEFER_COMPLETE: then,
                // userspace expects the next command to be waited for, whatever it is.
                wait_for_next_command = remaining_buffer.length >= Command::MAX_SIZE
                    && match command {
                        Command::TwoWayTransactionComplete => {
                            !thread_state.command_queue.is_empty()
                                || matches!(
                                    thread_state.transactions.last(),
                                    Some(TransactionRole::Sender(_))
                                )
                        }
                        Command::DeferredTransactionComplete => true,
                        _ => false,
                    };
                only_idle_deferred_complete_written =
                    matches!(command, Command::DeferredTransactionComplete)
                        && thread_state.transactions.is_empty();

                let is_terminal = command.is_terminal();
                match command {
                    Command::Transaction { sender, data } => {
                        // The transaction is synchronous and we're expected to give a reply, so
                        // push the transaction onto the transaction stack. Once on the thread's
                        // transaction stack, its pending status is tracked by the thread until
                        // BC_REPLY rather than by the buffer entry in `active_transactions`.
                        // Userspace also owns any delivered BINDER_TYPE_FD FDs.
                        if let Some(active) =
                            proc_state.active_transactions.get_mut(&data.buffers.data.address)
                        {
                            active.is_pending = false;
                            if data.buffers.offsets.length > 0 {
                                active.state.undelivered_fds.clear();
                            }
                        }
                        let tx = TransactionRole::Receiver { peer: sender, trace_id };
                        thread_state.transactions.push(tx);
                    }
                    Command::OnewayTransaction(ref data) => {
                        if data.buffers.offsets.length > 0
                            && let Some(active) =
                                proc_state.active_transactions.get_mut(&data.buffers.data.address)
                        {
                            active.state.undelivered_fds.clear();
                        }
                    }
                    Command::Reply(ref data) => {
                        if data.buffers.offsets.length > 0
                            && let Some(active) =
                                proc_state.active_transactions.get_mut(&data.buffers.data.address)
                        {
                            active.state.undelivered_fds.clear();
                        }
                        // The sender got a reply, pop the sender entry from the transaction stack.
                        let transaction =
                            thread_state.transactions.pop().expect("transaction stack underflow!");
                        // Command::Reply is sent to the receiver side. So the popped transaction
                        // must be a Sender role.
                        assert!(
                            matches!(transaction, TransactionRole::Sender(_)),
                            "Active Transaction: {:?}, Pending Transactions {:?}, Command: {:?}, Pending Commands: {:?}",
                            transaction,
                            thread_state.transactions,
                            command,
                            thread_state.command_queue,
                        );
                    }
                    Command::FrozenBinder(info) => {
                        proc_state.in_flight_freeze_notifications.insert(info.cookie);
                    }
                    _ => {}
                }

                if is_terminal {
                    break;
                }
            }

            // If any data was written, return so userspace can process the commands, unless the
            // read waits for the command following a two-way or deferred BR_TRANSACTION_COMPLETE.
            if bytes_read > batch_start || end_read {
                // Wake another thread to handle the remaining process work, unless this thread
                // waits for the next command after a deferred BR_TRANSACTION_COMPLETE: it then
                // handles that work itself.
                let wake_process = !wait_for_next_command
                    && thread_state.transactions.is_empty()
                    && thread_state.command_queue.is_empty()
                    && proc_state.has_runnable_commands();
                drop(thread_state);
                drop(proc_state);
                if !wait_for_next_command {
                    context.flush_staged_swaps();
                }

                if wake_process {
                    context.binder_proc.wake_process_and_available_thread();
                }

                if !wait_for_next_command {
                    return Ok(bytes_read);
                }
                continue;
            }

            // Ensure the file descriptor has not been closed before waiting. If some commands have
            // already been written (e.g. the BR_TRANSACTION_COMPLETE of a two-way transaction whose
            // reply is being waited for), return them rather than an error: they have already been
            // dequeued, and on error `read_consumed` is not updated, so userspace would never see
            // them.
            if proc_state.closed {
                Self::flush_staged_swaps(context, thread_state, proc_state);
                return if bytes_read > 0 { Ok(bytes_read) } else { error!(EBADF) };
            }
            // `kick_all_threads` only locks `thread_pool` (not `proc_state`), so it can set
            // `request_kick` and notify `command_event` while `thread_state` is temporarily
            // dropped in `try_cancel_transient_refcount` above, before `begin_wait` transitions
            // `command_event` to `WAITING`. Re-check `request_kick` before setting up the wait so
            // the kick is not missed.
            if thread_state.request_kick {
                thread_state.request_kick = false;
                Self::flush_staged_swaps(context, thread_state, proc_state);
                return Ok(bytes_read);
            }

            // No commands readily available to read. If a 2-way transaction was staged on
            // `context`, dispatch it now and block via `notify_and_block_with_optional_owner_until`
            // (`zx_futex_swap`).
            let pending_reply = match context.take_staged_swap() {
                Some(StagedSwap::Call(handoff)) => {
                    let mut guard = thread_state.begin_wait();
                    drop(thread_state);
                    drop(proc_state);
                    let (target_command_event, resolved_owner) = BinderProcess::prepare_swap_call(
                        context.binder_thread,
                        &mut guard,
                        handoff,
                    );
                    let wait_res = if let Some(target_command_event) = target_command_event {
                        context.current_task.notify_and_block_with_optional_owner_until(
                            guard,
                            &target_command_event,
                            resolved_owner.as_deref(),
                            zx::MonotonicInstant::INFINITE,
                        )
                    } else {
                        context.current_task.block_with_optional_owner_until(
                            guard,
                            resolved_owner.as_deref(),
                            zx::MonotonicInstant::INFINITE,
                        )
                    };
                    if let Err(err) = wait_res {
                        return if bytes_read > 0 { Ok(bytes_read) } else { Err(err) };
                    }
                    continue;
                }
                Some(StagedSwap::Reply(reply_event)) => Some(reply_event),
                None => None,
            };

            // No commands readily available to read. Wait for work. The thread will wait on both
            // the thread queue and the process queue, and loop back to check whether some work is
            // available.
            let latest_sender = thread_state.transactions.iter().rev().find_map(|t| match t {
                // Only look for the most recently sent transaction, even if it doesn't have a
                // target_thread set. Earlier transactions (if any) won't unblock this thread
                // any sooner by inheriting increased priority.
                TransactionRole::Sender(sender) => Some(sender),
                _ => None,
            });
            let target_thread = latest_sender.and_then(|s| s.target_thread_handle.clone());

            // Only allow dynamic PI owner assignment when waiting on an unscheduled sent
            // transaction (`latest_sender` is present with `target_thread == None`). Known-target
            // waits and idle worker waits use `begin_wait()`, which rejects `assign_new_owner`.
            let guard = if latest_sender.is_some() && target_thread.is_none() {
                thread_state.begin_wait_requeueable()
            } else {
                thread_state.begin_wait()
            };

            // Drop locks before sleeping. Order matters: thread_state first, then proc_state
            // because dropping thread_state registers it in available_threads. If we drop
            // proc_state first, Process could check available_threads while thread_state
            // is still held and falsely assume there are no threads available, missing
            // the queued command!
            drop(thread_state);
            drop(proc_state);

            // Put this thread to sleep. If we know the thread we are sending to, use that to
            // inherit priority. As above, if the wait fails after some commands have been written,
            // return them rather than the error.
            let wait_res = if let Some(reply_event) = pending_reply {
                context.current_task.notify_and_block_with_optional_owner_until(
                    guard,
                    &reply_event,
                    target_thread.as_deref(),
                    zx::MonotonicInstant::INFINITE,
                )
            } else {
                context.current_task.block_with_optional_owner_until(
                    guard,
                    target_thread.as_deref(),
                    zx::MonotonicInstant::INFINITE,
                )
            };
            if let Err(err) = wait_res {
                // The wait failed (e.g. the thread was interrupted), so this thread no longer
                // waits, but may still be queued in `available_threads`. Remove its entry, so that
                // it does not stay queued below the threads that keep becoming available (see
                // `AvailableThreads::is_empty`), and clear `available`, so that it is queued again
                // when it next waits.
                let mut thread_state = context.binder_thread.lock();
                thread_state.available = false;
                context.binder_thread.available_threads.remove(&context.binder_thread.weak_self);
                drop(thread_state);
                return if bytes_read > 0 { Ok(bytes_read) } else { Err(err) };
            }
        }
    }

    /// Copies transaction buffers from the source process' address space to a new buffer in the
    /// target process' shared binder VMO.
    /// Returns the transaction buffers in the target process, as well as the transaction state.
    ///
    /// If `security_context` is present, it must be null terminated.
    pub fn copy_transaction_buffers<'a>(
        &self,
        source: &OperationContext<'_>,
        source_files: impl IntoResolvedSourceFiles,
        target_resource_accessor: &'a dyn ResourceAccessor,
        target_proc: &BinderProcess,
        data: &binder_transaction_data_sg,
        security_context: Option<&FsStr>,
    ) -> Result<(TransactionBuffers, TransientTransactionState<'a>), TransactionError> {
        let mut source_files = source_files.into_resolved(source.current_task);

        // Get the shared memory of the target process.
        let mut shared_memory_lock = target_proc.shared_memory.lock();
        let shared_memory = shared_memory_lock.as_mut().ok_or_else(|| errno!(ENOMEM))?;

        // Allocate a buffer from the target process' shared memory.
        let mut allocations = shared_memory.allocate_buffers(
            data.transaction_data.data_size as usize,
            data.transaction_data.offsets_size as usize,
            data.buffers_size as usize,
            round_up_to_increment(
                security_context.map(|s| s.len()).unwrap_or(0),
                std::mem::size_of::<binder_uintptr_t>(),
            )?,
        )?;

        // Copy the security context content.
        if let Some(data) = security_context {
            let security_buffer = allocations.security_context_buffer.as_mut().unwrap();
            security_buffer.as_mut_bytes()[..data.len()].copy_from_slice(data);
        }

        // SAFETY: `binder_transaction_data` was read from a userspace VMO, which means that all
        // bytes are defined, making union access safe (even if the value is garbage).
        let userspace_addrs = unsafe { data.transaction_data.data.ptr };

        // Copy the data straight into the target's buffer.
        if data.transaction_data.data_size > 0 {
            source.memory_accessor.read_memory_to_slice(
                UserAddress::from(userspace_addrs.buffer),
                allocations.data_buffer.as_mut_bytes(),
            )?;
        }
        if data.transaction_data.offsets_size > 0 {
            source.memory_accessor.read_objects_to_slice(
                UserRef::new(UserAddress::from(userspace_addrs.offsets)),
                allocations.offsets_buffer.as_mut_bytes(),
            )?;
        }

        // Translate any handles/fds from the source process' handle table to the target process'
        // handle table.
        let transient_transaction_state = self.translate_objects(
            source,
            source_files.borrow_mut(),
            target_resource_accessor,
            target_proc,
            allocations.offsets_buffer.as_bytes(),
            allocations.data_buffer.as_mut_bytes(),
            &mut allocations.scatter_gather_buffer,
        )?;

        Ok((allocations.into(), transient_transaction_state))
    }

    /// Translates file descriptors from the sending process to the receiving process.
    fn translate_files<'a>(
        source: &OperationContext<'_>,
        source_files: &mut ResolvedSourceFiles,
        target_resource_accessor: &'a dyn ResourceAccessor,
        target_proc: &BinderProcess,
        fds: Vec<FdNumber>,
        add_action: &mut dyn FnMut(FdNumber),
    ) -> Result<Vec<FdNumber>, Errno> {
        // Create a map of FD to index into `source_files`. This is used to check if the already
        // file exists in `source_files`, allowing us to avoid fetching it via the
        // `source_resource_accessor`.
        let source_map = source_files
            .0
            .iter()
            .enumerate()
            .filter_map(|(i, file)| Some((file.fd?, i)))
            .collect::<HashMap<_, _>>();
        // Create a vector of FDs to fetch via the `source_resource_accessor`.
        let fds_to_get = fds
            .iter()
            .filter(|fd| !source_map.contains_key(&fd.raw()))
            .copied()
            .collect::<Vec<_>>();
        let mut get_files = if fds_to_get.is_empty() {
            Vec::new()
        } else {
            source.resource_accessor().get_files_with_flags(source.current_task, fds_to_get)?
        };
        let mut drain = get_files.drain(0..);
        // Merge `source_files` and `get_files` together.
        let mut target_files = Vec::with_capacity(fds.len());
        for fd in fds {
            let file = if let Some(pos) = source_map.get(&fd.raw()) {
                let source_file = std::mem::take(&mut source_files.0[*pos]);
                let new_file = source_file.file.ok_or_else(|| errno!(ENOENT))??;
                (new_file, FdFlags::empty())
            } else if let Some(file) = drain.next() {
                file
            } else {
                return error!(ENOENT);
            };

            // Linux maps binder file-transfer security denials to -EPERM.
            security::binder_transfer_file(source.current_task, &target_proc.creds, &(file.0))
                .map_err(|_| errno!(EPERM))?;

            target_files.push(file);
        }
        // Finally add the files to the `target_resource_accessor`.
        target_resource_accessor.add_files_with_flags(source.current_task, target_files, add_action)
    }

    /// Translates binder object handles/FDs from the sending process to the receiver process,
    /// patching the transaction data as needed.
    ///
    /// When a binder object is sent from one process to another, it must be added to the receiving
    /// process' handle table. Conversely, a handle being sent to the process that owns the
    /// underlying binder object should receive the actual pointers to the object.
    ///
    /// When a binder buffer object is sent from one process to another, the buffer described by the
    /// buffer object must be copied into the receiver's address space.
    ///
    /// When a binder file descriptor object is sent from one process to another, the file
    /// descriptor must be `dup`-ed into the receiver's FD table.
    ///
    /// Returns [`TransientTransactionState`], which contains the handles in the target process'
    /// handle table for which temporary strong references were acquired, along with duped FDs. This
    /// object takes care of releasing these resources when dropped, due to an error or a
    /// `BC_FREE_BUFFER` command.
    pub fn translate_objects<'a>(
        &self,
        source: &OperationContext<'_>,
        source_files: impl IntoResolvedSourceFiles,
        target_resource_accessor: &'a dyn ResourceAccessor,
        target_proc: &BinderProcess,
        offsets: &[binder_uintptr_t],
        transaction_data: &mut [u8],
        sg_buffer: &mut SharedBuffer<'_, u8>,
    ) -> Result<TransientTransactionState<'a>, TransactionError> {
        if offsets.is_empty() {
            return Ok(TransientTransactionState::new(target_resource_accessor, target_proc));
        }
        let mut source_files = source_files.into_resolved(source.current_task);
        let source_files = source_files.borrow_mut();

        let mut transaction_state =
            TransientTransactionState::new(target_resource_accessor, target_proc);
        release_on_error!(transaction_state, (), {
            let mut sg_remaining_buffer = sg_buffer.user_buffer();
            let mut sg_buffer_offset = 0usize;
            let mut min_offset = 0usize;
            let mut active_parent_chain: Vec<(usize, usize)> = Vec::new();
            let mut files = Vec::new();
            for (offset_idx, object_offset) in offsets.iter().map(|o| *o as usize).enumerate() {
                // Enforce 4-byte alignment and monotonically non-overlapping object offsets,
                // matching Linux's binder_transaction off_min validation.
                if object_offset % std::mem::size_of::<u32>() != 0
                    || object_offset < min_offset
                    || object_offset >= transaction_data.len()
                {
                    return error!(EINVAL)?;
                }
                let serialized_object =
                    SerializedBinderObject::from_bytes(&transaction_data[object_offset..])?;
                min_offset = object_offset
                    .checked_add(serialized_object.serialized_size())
                    .ok_or_else(|| errno!(EINVAL))?;
                let translated_object = match serialized_object {
                    SerializedBinderObject::Handle { handle, flags, cookie } => {
                        // Linux maps binder handle-transfer security denials to -EPERM.
                        security::binder_transfer_binder(
                            source.current_task,
                            &source.binder_proc.creds,
                            &target_proc.creds,
                        )
                        .map_err(|_| TransactionError::Failure(errno!(EPERM)))?;

                        match handle {
                            Handle::ContextManager => {
                                // The special handle 0 does not need to be translated. It is universal.
                                serialized_object
                            }
                            Handle::Object { index } => {
                                // 1. Find the object and add a guard on it in the
                                //    transaction to ensures the receiving process keep
                                //    it alive until the transactions is finished
                                let (proxy, guard) =
                                    source
                                        .binder_proc
                                        .lock()
                                        .handles
                                        .get(index)
                                        .ok_or_else(|| TransactionError::Failure(errno!(EINVAL)))?;
                                if proxy.owner.as_ptr() == target_proc.weak_self.as_ptr() {
                                    // The binder object belongs to the receiving process.

                                    transaction_state.push_guard(guard);

                                    // 2. Convert the binder object from a handle to a local object.
                                    SerializedBinderObject::Object { local: proxy.local, flags }
                                } else {
                                    // The binder object does not belong to the receiving
                                    // process.

                                    // Insert the handle in the handle table of the receiving process
                                    // and add a strong reference to it to ensure it survives for the
                                    // lifetime of the transaction.
                                    let mut actions = RefCountActions::default();
                                    let new_handle = target_proc
                                        .lock()
                                        .insert_for_transaction(guard, &mut actions);
                                    actions.release(());
                                    // Tie this handle's strong reference to be held as long as this
                                    // buffer.
                                    transaction_state.push_handle(new_handle);
                                    SerializedBinderObject::Handle {
                                        handle: new_handle,
                                        flags,
                                        cookie,
                                    }
                                }
                            }
                        }
                    }
                    SerializedBinderObject::Object { local, flags } => {
                        // Linux maps binder object-transfer security denials to -EPERM.
                        security::binder_transfer_binder(
                            source.current_task,
                            &source.binder_proc.creds,
                            &target_proc.creds,
                        )
                        .map_err(|_| TransactionError::Failure(errno!(EPERM)))?;

                        let mut actions = RefCountActions::default();
                        release_after!(actions, (), {
                            // We are passing a binder object across process boundaries. We need
                            // to translate this address to some handle.

                            // Register this binder object if it hasn't already been registered.
                            let guard = source
                                .binder_proc
                                .lock()
                                .find_or_register_object(source.binder_thread, local, flags)
                                .map_err(TransactionError::Failure)?;
                            // Create a handle in the receiving process that references the binder object
                            // in the sender's process.
                            let handle =
                                target_proc.lock().insert_for_transaction(guard, &mut actions);
                            // Tie this handle's strong reference to be held as long as this buffer.
                            transaction_state.push_handle(handle);

                            // Translate the serialized object into a handle.
                            Result::<SerializedBinderObject, TransactionError>::Ok(
                                SerializedBinderObject::Handle { handle, flags, cookie: 0 },
                            )
                        })?
                    }
                    SerializedBinderObject::File { fd, cookie } => {
                        files.push(TransientFile { object_offset, fd, cookie });
                        continue;
                    }
                    SerializedBinderObject::Buffer {
                        buffer,
                        length,
                        flags,
                        parent,
                        parent_offset,
                    } => {
                        // Pad the length of this buffer so that the next buffer starts at an aligned
                        // offset, and check against the remaining scatter-gather capacity up front.
                        let padded_length =
                            round_up_to_increment(length, std::mem::size_of::<binder_uintptr_t>())?;
                        if padded_length > sg_remaining_buffer.length {
                            return error!(EINVAL)?;
                        }
                        let dst_end =
                            sg_buffer_offset.checked_add(length).ok_or_else(|| errno!(EINVAL))?;
                        let dst_slice = sg_buffer
                            .as_mut_bytes()
                            .get_mut(sg_buffer_offset..dst_end)
                            .ok_or_else(|| errno!(EINVAL))?;
                        // Copy the memory pointed to by this buffer object into the receiver.
                        source.memory_accessor.read_memory_to_slice(buffer, dst_slice)?;

                        let translated_buffer_address = sg_remaining_buffer.address;

                        // If the buffer has a parent, it means that the parent buffer has a pointer to
                        // this buffer. This pointer will need to be translated to the receiver's
                        // address space.
                        if flags & BINDER_BUFFER_FLAG_HAS_PARENT != 0 {
                            // The parent buffer must come earlier in the object list, be on the
                            // active ancestor chain, and have monotonically non-overlapping fixup
                            // offsets (matching Linux's `binder_validate_fixup`).
                            if parent >= offset_idx {
                                return error!(EINVAL)?;
                            }
                            validate_and_advance_parent_fixup(
                                &mut active_parent_chain,
                                parent,
                                parent_offset,
                                std::mem::size_of::<binder_uintptr_t>(),
                            )?;

                            // Find the parent buffer payload. There is a pointer in the buffer
                            // that points to this object.
                            let parent_buffer_payload = find_parent_buffer(
                                transaction_data,
                                sg_buffer,
                                offsets[parent] as usize,
                            )?;

                            // Bounds-check that the offset is within the buffer.
                            if parent_offset >= parent_buffer_payload.len() {
                                return error!(EINVAL)?;
                            }

                            // Patch the pointer with the translated address.
                            translated_buffer_address
                                .write_to_prefix(&mut parent_buffer_payload[parent_offset..])
                                .map_err(|_| errno!(EINVAL))?;
                        } else {
                            active_parent_chain.clear();
                        }
                        active_parent_chain.push((offset_idx, 0));

                        // Update the scatter-gather buffer to account for the buffer we just wrote.
                        sg_remaining_buffer = UserBuffer {
                            address: (sg_remaining_buffer.address + padded_length)?,
                            length: sg_remaining_buffer.length - padded_length,
                        };
                        sg_buffer_offset += padded_length;

                        // Patch this buffer with the translated address.
                        SerializedBinderObject::Buffer {
                            buffer: translated_buffer_address,
                            length,
                            flags,
                            parent,
                            parent_offset,
                        }
                    }
                    SerializedBinderObject::FileArray { num_fds, parent, parent_offset } => {
                        // The parent buffer must come earlier in the object list, be on the
                        // active ancestor chain, and have monotonically non-overlapping fixup
                        // offsets (matching Linux's `binder_validate_fixup`).
                        if parent >= offset_idx {
                            return error!(EINVAL)?;
                        }
                        let fixup_size = num_fds
                            .checked_mul(std::mem::size_of::<u32>())
                            .ok_or_else(|| errno!(EINVAL))?;
                        validate_and_advance_parent_fixup(
                            &mut active_parent_chain,
                            parent,
                            parent_offset,
                            fixup_size,
                        )?;

                        // Find the parent buffer payload. The file descriptor array is in here.
                        let parent_buffer_payload = find_parent_buffer(
                            transaction_data,
                            sg_buffer,
                            offsets[parent] as usize,
                        )?;

                        // Bounds-check that the offset is within the buffer.
                        if parent_offset >= parent_buffer_payload.len() {
                            return error!(EINVAL)?;
                        }

                        // Verify alignment and size before reading the data as a [u32].
                        let (layout, _) =
                            zerocopy::Ref::<&mut [u8], [u32]>::from_prefix_with_elems(
                                &mut parent_buffer_payload[parent_offset..],
                                num_fds,
                            )
                            .map_err(|_| errno!(EINVAL))?;
                        let fd_array = zerocopy::Ref::into_mut(layout);

                        // Dup each file descriptor and re-write the value of the new FD.
                        let new_fds = Self::translate_files(
                            source,
                            source_files,
                            target_resource_accessor,
                            target_proc,
                            fd_array.iter().map(|fd| FdNumber::from_raw(*fd as i32)).collect(),
                            // Close this FD if the transaction ends either by success or failure.
                            &mut |fd| transaction_state.push_owned_fd(fd),
                        )?;
                        for (fd, new_fd) in std::iter::zip(fd_array, new_fds) {
                            *fd = new_fd.raw() as u32;
                        }

                        SerializedBinderObject::FileArray { num_fds, parent, parent_offset }
                    }
                };

                translated_object.write_to(&mut transaction_data[object_offset..])?;
            }

            if !files.is_empty() {
                let new_fds = Self::translate_files(
                    source,
                    source_files,
                    target_resource_accessor,
                    target_proc,
                    files.iter().map(|TransientFile { fd, .. }| *fd).collect(),
                    // Close this FD if the transaction fails.
                    &mut |fd| transaction_state.push_transient_fd(fd),
                )?;
                for (TransientFile { object_offset, cookie, .. }, new_fd) in
                    std::iter::zip(files, new_fds)
                {
                    SerializedBinderObject::File { fd: new_fd, cookie }
                        .write_to(&mut transaction_data[object_offset..])?;
                }
            }

            Ok(())
        });
        Ok(transaction_state)
    }

    pub fn mmap(
        &self,
        current_task: &CurrentTask,
        binder_proc: &BinderProcess,
        addr: DesiredAddress,
        length: usize,
        prot_flags: ProtectionFlags,
        mapping_options: MappingOptions,
        mapping_name: MappingName,
    ) -> Result<UserAddress, Errno> {
        // Only the process that opened the binder connection may map its buffer.
        if binder_proc.key != current_task.pid {
            return error!(EINVAL);
        }

        // Do not support mapping shared memory more than once.
        let mut shared_memory = binder_proc.shared_memory.lock();
        if shared_memory.is_some() {
            return error!(EINVAL);
        }

        // Reject writable mappings (Linux binder_mmap returns -EPERM).
        if prot_flags.contains(ProtectionFlags::WRITE) {
            return error!(EPERM);
        }

        // Create a VMO that will be shared between the driver and the client process.
        let vmo = with_zx_name(
            zx::Vmo::create(length as u64).map_err(|_| errno!(ENOMEM))?,
            b"starnix:device_binder",
        );
        let memory = MemoryObject::from(vmo);

        // Strip WRITE from the userspace handle so mprotect(PROT_WRITE) fails
        // at zx_vmar_protect, matching Linux's VM_MAYWRITE clearing.
        let user_memory = Arc::new(
            memory
                .duplicate_handle(zx::Rights::VMO_DEFAULT - zx::Rights::WRITE)
                .map_err(|_| errno!(ENOMEM))?,
        );

        // Map the VMO into the binder process' address space.
        let mm = current_task.mm()?;
        let user_address = mm.map_memory(
            addr,
            user_memory,
            0,
            length,
            prot_flags,
            mapping_options | MappingOptions::DONTFORK | MappingOptions::DONT_EXPAND,
            mapping_name,
        )?;

        // Map the VMO into the driver's address space.
        match SharedMemory::map(&memory, user_address, length) {
            Ok(mem) => {
                *shared_memory = Some(mem);
                Ok(user_address)
            }
            Err(err) => {
                // Try to cleanup by unmapping from userspace, but ignore any errors. We
                // can't really recover from them.
                let _ = mm.unmap(user_address, length);
                Err(err)
            }
        }
    }

    fn wait_async(
        &self,
        binder_proc: &BinderProcess,
        binder_thread: &BinderThread,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> WaitCanceler {
        // THREADING: Always acquire the [`BinderThread::state`] lock before the
        // [`BinderProcess::command_queue`] lock or else it may lead to deadlock.
        let thread_state = binder_thread.lock();

        let handler = match handler {
            EventHandler::None | EventHandler::HandleOnce(_) => handler,
            EventHandler::Enqueue { .. } | EventHandler::Epoll(_) => {
                EventHandler::HandleOnce(Arc::new(Some(handler).into()))
            }
        };

        let w1 = thread_state.command_queue.wait_async_fd_events(waiter, events, handler.clone());
        let w2 = binder_proc.process_waiters.wait_async_fd_events(waiter, events, handler);
        WaitCanceler::merge(w1, w2)
    }
}

/// Validates that `parent` is on the active ancestor chain and that `parent_offset` is at or after
/// `parent`'s `min_fixup_offset`, then pops any completed descendant subtrees and advances
/// `parent`'s `min_fixup_offset` by `fixup_size` (matching Linux's `binder_validate_fixup`).
fn validate_and_advance_parent_fixup(
    active_parent_chain: &mut Vec<(usize, usize)>,
    parent: usize,
    parent_offset: usize,
    fixup_size: usize,
) -> Result<(), Errno> {
    while active_parent_chain.last().is_some_and(|(idx, _)| *idx != parent) {
        active_parent_chain.pop();
    }
    let (_, min_fixup_offset) = active_parent_chain.last_mut().ok_or_else(|| errno!(EINVAL))?;
    if parent_offset < *min_fixup_offset {
        return error!(EINVAL);
    }
    *min_fixup_offset = parent_offset.checked_add(fixup_size).ok_or_else(|| errno!(EINVAL))?;
    Ok(())
}

/// Finds a buffer object's payload in the transaction. The buffer object describing the payload is
/// deserialized from `transaction_data` at `buffer_object_offset`. The actual payload is located in
/// `sg_buffer`. The buffer object must have already been validated and its payload copied to
/// `sg_buffer`. This is true for parent objects, as they are required to be processed before being
/// referenced by child objects.
fn find_parent_buffer<'a>(
    transaction_data: &[u8],
    sg_buffer: &mut SharedBuffer<'a, u8>,
    buffer_object_offset: usize,
) -> Result<&'a mut [u8], Errno> {
    // The buffer object has already been validated, since the requirement is that parent objects
    // are processed before their children. In addition, the payload has been written by us, so it
    // should be guaranteed to be valid. Still, it is possible for userspace to mutate this memory
    // while we are processing it, so we still perform checked arithmetic to avoid panics in
    // starnix.

    // Verify that the offset is within the transaction data.
    if buffer_object_offset >= transaction_data.len() {
        return error!(EINVAL);
    }

    // Deserialize the parent object buffer and extract the relevant data.
    let (buffer_payload_addr, buffer_payload_length) =
        match SerializedBinderObject::from_bytes(&transaction_data[buffer_object_offset..])? {
            SerializedBinderObject::Buffer { buffer, length, .. } => (buffer, length),
            _ => return error!(EINVAL)?,
        };

    // Calculate the start and end of the buffer payload in the scatter gather buffer.
    // The buffer payload will have been copied to the scatter gather buffer, so recover the
    // offset from its userspace address.
    if buffer_payload_addr < sg_buffer.user_buffer().address {
        // This should never happen unless userspace is messing with us, since we wrote this address
        // during translation.
        return error!(EINVAL);
    }
    let buffer_payload_start = buffer_payload_addr - sg_buffer.user_buffer().address;
    let buffer_payload_end =
        buffer_payload_start.checked_add(buffer_payload_length).ok_or_else(|| errno!(EINVAL))?;

    // Return a slice that represents the parent buffer.
    sg_buffer
        .as_mut_bytes()
        .get_mut(buffer_payload_start..buffer_payload_end)
        .ok_or_else(|| errno!(EINVAL))
}

/// Represents a file descriptor during a binder transaction.
struct TransientFile {
    /// Offset of `BINDER_TYPE_FD` object within transaction data.
    object_offset: usize,
    /// A `BINDER_TYPE_FD` object. A file descriptor.
    fd: FdNumber,
    cookie: binder_uintptr_t,
}

#[derive(Default)]
struct ResolvedSourceFile {
    fd: Option<i32>,
    file: Option<Result<FileHandle, Errno>>,
}

/// Prefetched remote file handles resolved before acquiring `target_proc.shared_memory`.
///
/// Converting a `fbinder::FileHandle` via `new_remote_file` may perform synchronous FIDL calls
/// (such as `Queryable::Query` and `UnixDomainSocket::GetEvent`) back to the sender's FIDL
/// server. Resolving these handles before locking `target_proc.shared_memory` avoids an ABBA
/// deadlock when the sender concurrently issues a Binder transaction targeting `target_proc`.
pub struct ResolvedSourceFiles(Vec<ResolvedSourceFile>);

pub trait IntoResolvedSourceFiles {
    type Resolved: BorrowMut<ResolvedSourceFiles>;

    fn into_resolved(self, current_task: &CurrentTask) -> Self::Resolved;
}

impl<'a> IntoResolvedSourceFiles for &'a mut ResolvedSourceFiles {
    type Resolved = &'a mut ResolvedSourceFiles;

    fn into_resolved(self, _current_task: &CurrentTask) -> Self::Resolved {
        self
    }
}

#[cfg(test)]
impl IntoResolvedSourceFiles for &mut Vec<fbinder::FileHandle> {
    type Resolved = ResolvedSourceFiles;

    fn into_resolved(self, current_task: &CurrentTask) -> Self::Resolved {
        ResolvedSourceFiles::resolve(current_task, std::mem::take(self))
    }
}

impl ResolvedSourceFiles {
    fn resolve(current_task: &CurrentTask, source_files: Vec<fbinder::FileHandle>) -> Self {
        if source_files.is_empty() {
            return Self(Vec::new());
        }
        let mut files = Vec::with_capacity(source_files.len());
        for source_file in source_files {
            let fd = source_file.fd;
            let file = resolve_fidl_file_handle(current_task, source_file);
            files.push(ResolvedSourceFile { fd, file: Some(file) });
        }
        Self(files)
    }
}

fn resolve_fidl_file_handle(
    current_task: &CurrentTask,
    source_file: fbinder::FileHandle,
) -> Result<FileHandle, Errno> {
    let flags = source_file.flags.ok_or_else(|| errno!(ENOENT))?.into_fidl();
    if let Some(handle) = source_file.handle {
        new_remote_file(current_task, handle, flags)
    } else if source_file.bag.is_some() {
        // TODO(https://fxbug.dev/481167098): Support composite file descriptors.
        log_warn!("FileHandle::bag is not supported");
        error!(EBADFD)
    } else {
        Ok(new_null_file(current_task, flags))
    }
}

#[cfg(test)]
mod swap_gating_tests {
    use super::{
        BinderDevice, BinderDriver, BinderObject, BinderObjectFlags, BinderProcess, BinderThread,
        Handle, LocalBinderObject, OperationContext, RegistrationState, TransactionRole,
        TransactionSender, WeakBinderPeer, has_normal_scheduling_priority,
    };
    use starnix_core::mm::{
        DesiredAddress, MappingName, MappingOptions, MemoryAccessor, MemoryAccessorExt, PAGE_SIZE,
        ProtectionFlags,
    };
    use starnix_core::task::{CurrentTask, ExitStatus, Kernel, SchedulerState};
    use starnix_core::testing::{
        AutoReleasableTask, create_task, map_memory, spawn_kernel_and_run,
    };
    use starnix_types::ownership::{OwnedRef, Releasable};
    use starnix_uapi::union::struct_with_union_into_bytes;
    use starnix_uapi::user_address::{UserAddress, UserRef};
    use starnix_uapi::{
        BINDER_TYPE_BINDER, BINDER_TYPE_PTR, binder_buffer_object, binder_transaction_data,
        binder_transaction_data__bindgen_ty_1, binder_transaction_data__bindgen_ty_2,
        binder_transaction_data__bindgen_ty_2__bindgen_ty_1, binder_transaction_data_sg,
        binder_uintptr_t, flat_binder_object, transaction_flags_TF_DEFER_COMPLETE,
    };
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Weak};
    use zerocopy::IntoBytes;

    const TEST_VMO_LENGTH: usize = 4096;

    struct LocalBinderFixture {
        device: Weak<BinderDriver>,
        proc: OwnedRef<BinderProcess>,
        thread: OwnedRef<BinderThread>,
        kernel: Arc<Kernel>,
        task: Option<AutoReleasableTask>,
    }

    impl LocalBinderFixture {
        fn new(current_task: &CurrentTask, device: &BinderDevice) -> Self {
            let task = create_task(current_task.kernel(), "swap_gate_task");
            let (proc, thread) = device.create_process_and_thread(task.pid.clone(), &task.task);
            Self::mmap(device, &task, &proc);
            Self {
                device: Arc::downgrade(device),
                proc,
                thread,
                kernel: current_task.kernel().clone(),
                task: Some(task),
            }
        }

        fn new_current(current_task: &CurrentTask, device: &BinderDevice) -> Self {
            let (proc, thread) =
                device.create_process_and_thread(current_task.pid.clone(), &current_task.task);
            Self::mmap(device, current_task, &proc);
            Self {
                device: Arc::downgrade(device),
                proc,
                thread,
                kernel: current_task.kernel().clone(),
                task: None,
            }
        }

        fn mmap(driver: &BinderDriver, task: &CurrentTask, proc: &BinderProcess) {
            driver
                .mmap(
                    task,
                    proc,
                    DesiredAddress::Any,
                    TEST_VMO_LENGTH,
                    ProtectionFlags::READ,
                    MappingOptions::empty(),
                    MappingName::None,
                )
                .expect("mmap");
        }

        fn context<'a>(&'a self, current_task: &'a CurrentTask) -> OperationContext<'a> {
            let task = self.task.as_ref().map_or(current_task, |t| t);
            OperationContext::new(task, &self.proc, &self.thread, task)
        }
    }

    impl Drop for LocalBinderFixture {
        fn drop(&mut self) {
            OwnedRef::take(&mut self.thread).release(&self.kernel);
            if let Some(device) = self.device.upgrade() {
                device.procs.write().remove(&self.proc.identifier()).release(&self.kernel);
            }
            OwnedRef::take(&mut self.proc).release(&self.kernel);
            if let Some(task) = self.task.as_ref() {
                task.write().set_exiting(ExitStatus::Exit(0));
            }
        }
    }

    fn register_target_handle(
        sender: &LocalBinderFixture,
        receiver: &LocalBinderFixture,
    ) -> Handle {
        let local = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x1000),
            strong_ref_addr: UserAddress::from(0x2000),
        };
        let (object, guard) = BinderObject::new(&receiver.proc, local, BinderObjectFlags::empty());
        receiver.proc.lock().objects.insert(local.weak_ref_addr, object);
        let mut actions = crate::objects::RefCountActions::default();
        let handle = sender.proc.lock().handles.insert_for_transaction(guard, &mut actions);
        actions.release(());
        handle
    }

    fn make_empty_tx(target_handle: Handle, code: u32) -> binder_transaction_data_sg {
        binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code,
                target: binder_transaction_data__bindgen_ty_1 { handle: target_handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        }
    }

    fn push_in_flight_pair(sender: &LocalBinderFixture, receiver: &LocalBinderFixture) {
        sender.thread.lock().transactions.push(TransactionRole::Sender(TransactionSender {
            target_proc: receiver.proc.identifier(),
            target_thread: Some(receiver.thread.tid.clone()),
            is_alive: true,
            target_thread_handle: Some(receiver.thread.thread.clone()),
            trace_id: fuchsia_trace::Id::new(),
        }));
        receiver.thread.lock().transactions.push(TransactionRole::Receiver {
            peer: WeakBinderPeer::new(&sender.proc, &sender.thread),
            trace_id: fuchsia_trace::Id::new(),
        });
    }

    #[fuchsia::test]
    async fn object_bearing_transaction_skips_staged_swap_call() {
        spawn_kernel_and_run(async |current_task| {
            let device = BinderDevice::default();
            let sender = LocalBinderFixture::new_current(current_task, &device);
            let receiver = LocalBinderFixture::new(current_task, &device);
            receiver.thread.lock().registration = RegistrationState::Main;
            let target_handle = register_target_handle(&sender, &receiver);

            // 1. `BC_TRANSACTION` carrying a `BINDER_TYPE_BINDER` object (`offsets_size > 0`)
            // must NOT stage `StagedSwap::Call` and must wake the receiver immediately.
            let binder_obj_bytes = struct_with_union_into_bytes!(flat_binder_object {
                hdr.type_: BINDER_TYPE_BINDER,
                flags: 0,
                __bindgen_anon_1.binder: 0x3000,
                cookie: 0x4000,
            });
            let data_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let offsets_addr = (data_addr
                + current_task
                    .write_memory(data_addr, &binder_obj_bytes)
                    .expect("write flat_binder_object"))
            .unwrap();
            let offset_zero: binder_uintptr_t = 0;
            current_task
                .write_object(UserRef::new(offsets_addr), &offset_zero)
                .expect("write offsets");
            let binder_tx = binder_transaction_data_sg {
                transaction_data: binder_transaction_data {
                    code: 10,
                    target: binder_transaction_data__bindgen_ty_1 { handle: target_handle.into() },
                    data_size: binder_obj_bytes.len() as u64,
                    offsets_size: std::mem::size_of::<binder_uintptr_t>() as u64,
                    data: binder_transaction_data__bindgen_ty_2 {
                        ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                            buffer: data_addr.ptr() as u64,
                            offsets: offsets_addr.ptr() as u64,
                        },
                    },
                    ..binder_transaction_data::default()
                },
                buffers_size: 0,
            };

            let wait_guard = receiver.thread.lock().begin_wait();
            let ctx = sender.context(current_task);
            ctx.set_allow_swap_staging(true);
            device
                .handle_transaction(&ctx, &mut Vec::new(), binder_tx)
                .expect("handle_transaction with BINDER_TYPE_BINDER");
            assert!(!ctx.has_staged_swap_call());
            assert_eq!(wait_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
            receiver.thread.lock().command_queue.commands.clear();
            sender.thread.lock().command_queue.commands.clear();
            let _ = sender.thread.lock().transactions.pop();

            // 2. `BC_TRANSACTION_SG` carrying a `BINDER_TYPE_PTR` scatter-gather buffer must NOT
            // stage `StagedSwap::Call`.
            let sg_payload: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
            let sg_payload_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(sg_payload_addr, &sg_payload).expect("write sg payload");
            let buf_obj = binder_buffer_object {
                hdr: starnix_uapi::binder_object_header { type_: BINDER_TYPE_PTR },
                flags: 0,
                buffer: sg_payload_addr.ptr() as u64,
                length: sg_payload.len() as u64,
                parent: 0,
                parent_offset: 0,
            };
            let sg_data_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let sg_offsets_addr = (sg_data_addr
                + current_task
                    .write_memory(sg_data_addr, buf_obj.as_bytes())
                    .expect("write binder_buffer_object"))
            .unwrap();
            current_task
                .write_object(UserRef::new(sg_offsets_addr), &offset_zero)
                .expect("write sg offsets");
            let sg_tx = binder_transaction_data_sg {
                transaction_data: binder_transaction_data {
                    code: 11,
                    target: binder_transaction_data__bindgen_ty_1 { handle: target_handle.into() },
                    data_size: buf_obj.as_bytes().len() as u64,
                    offsets_size: std::mem::size_of::<binder_uintptr_t>() as u64,
                    data: binder_transaction_data__bindgen_ty_2 {
                        ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                            buffer: sg_data_addr.ptr() as u64,
                            offsets: sg_offsets_addr.ptr() as u64,
                        },
                    },
                    ..binder_transaction_data::default()
                },
                buffers_size: sg_payload.len() as u64,
            };

            let wait_guard = receiver.thread.lock().begin_wait();
            let ctx = sender.context(current_task);
            ctx.set_allow_swap_staging(true);
            device
                .handle_transaction(&ctx, &mut Vec::new(), sg_tx)
                .expect("handle_transaction with BINDER_TYPE_PTR");
            assert!(!ctx.has_staged_swap_call());
            assert_eq!(wait_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
            receiver.thread.lock().command_queue.commands.clear();
            sender.thread.lock().command_queue.commands.clear();
            let _ = sender.thread.lock().transactions.pop();

            // 3. A 0-object `BC_TRANSACTION` still stages `StagedSwap::Call`.
            let wait_guard = receiver.thread.lock().begin_wait();
            let ctx = sender.context(current_task);
            ctx.set_allow_swap_staging(true);
            device
                .handle_transaction(&ctx, &mut Vec::new(), make_empty_tx(target_handle, 12))
                .expect("handle_transaction 0-object");
            assert!(ctx.has_staged_swap_call());
            ctx.flush_staged_swaps();
            assert_eq!(wait_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
            let _ = receiver.thread.lock().command_queue.pop_front();
            let _ = sender.thread.lock().command_queue.pop_front();
            let _ = sender.thread.lock().transactions.pop();
        })
        .await;
    }

    #[fuchsia::test]
    async fn deferred_reply_capable_gate_latches_without_poisoning_mixed_servers() {
        spawn_kernel_and_run(async |current_task| {
            let device = BinderDevice::default();
            let sender = LocalBinderFixture::new_current(current_task, &device);
            let receiver = LocalBinderFixture::new_current(current_task, &device);
            receiver.thread.lock().registration = RegistrationState::Main;
            let target_handle = register_target_handle(&sender, &receiver);

            assert!(receiver.proc.deferred_reply_capable.load(Ordering::Relaxed));

            // 1. An object-bearing reply (`offsets_size > 0`) without `TF_DEFER_COMPLETE` must NOT
            // poison `deferred_reply_capable` for subsequent 0-object calls.
            let binder_obj_bytes = struct_with_union_into_bytes!(flat_binder_object {
                hdr.type_: BINDER_TYPE_BINDER,
                flags: 0,
                __bindgen_anon_1.binder: 0x5000,
                cookie: 0x6000,
            });
            let obj_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let offsets_addr = (obj_addr
                + current_task
                    .write_memory(obj_addr, &binder_obj_bytes)
                    .expect("write reply flat_binder_object"))
            .unwrap();
            let offset_zero: binder_uintptr_t = 0;
            current_task
                .write_object(UserRef::new(offsets_addr), &offset_zero)
                .expect("write reply offsets");
            let obj_reply = binder_transaction_data_sg {
                transaction_data: binder_transaction_data {
                    code: 20,
                    flags: 0,
                    data_size: binder_obj_bytes.len() as u64,
                    offsets_size: std::mem::size_of::<binder_uintptr_t>() as u64,
                    data: binder_transaction_data__bindgen_ty_2 {
                        ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                            buffer: obj_addr.ptr() as u64,
                            offsets: offsets_addr.ptr() as u64,
                        },
                    },
                    ..binder_transaction_data::default()
                },
                buffers_size: 0,
            };
            push_in_flight_pair(&sender, &receiver);
            let reply_ctx = receiver.context(current_task);
            device
                .handle_reply(&reply_ctx, &mut Vec::new(), obj_reply)
                .expect("handle_reply object-bearing");
            assert!(receiver.proc.deferred_reply_capable.load(Ordering::Relaxed));
            sender.thread.lock().command_queue.commands.clear();
            let _ = sender.thread.lock().transactions.pop();
            receiver.thread.lock().command_queue.commands.clear();

            // 2. A 0-object reply without `TF_DEFER_COMPLETE` when `write_increments_refcount` is
            // set (e.g. `[BC_ACQUIRE, BC_REPLY]`) must also NOT poison `deferred_reply_capable`.
            let plain_reply = binder_transaction_data_sg {
                transaction_data: binder_transaction_data {
                    code: 21,
                    flags: 0,
                    ..binder_transaction_data::default()
                },
                buffers_size: 0,
            };
            push_in_flight_pair(&sender, &receiver);
            let reply_ctx = receiver.context(current_task);
            reply_ctx.set_write_increments_refcount(true);
            device
                .handle_reply(&reply_ctx, &mut Vec::new(), plain_reply)
                .expect("handle_reply with refcount increment");
            assert!(receiver.proc.deferred_reply_capable.load(Ordering::Relaxed));
            let _ = sender.thread.lock().command_queue.pop_front();
            let _ = sender.thread.lock().transactions.pop();
            let _ = receiver.thread.lock().command_queue.pop_front();

            // 0-object call still stages `StagedSwap::Call`.
            let wait_guard = receiver.thread.lock().begin_wait();
            let ctx = sender.context(current_task);
            ctx.set_allow_swap_staging(true);
            device
                .handle_transaction(&ctx, &mut Vec::new(), make_empty_tx(target_handle, 22))
                .expect("handle_transaction still staged");
            assert!(ctx.has_staged_swap_call());
            ctx.flush_staged_swaps();
            assert_eq!(wait_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
            let _ = receiver.thread.lock().command_queue.pop_front();
            let _ = sender.thread.lock().command_queue.pop_front();
            let _ = sender.thread.lock().transactions.pop();

            // 3. A 0-object reply without `TF_DEFER_COMPLETE` and without refcount increments
            // latches `deferred_reply_capable = false` and suppresses subsequent `StagedSwap::Call`.
            push_in_flight_pair(&sender, &receiver);
            let reply_ctx = receiver.context(current_task);
            device
                .handle_reply(&reply_ctx, &mut Vec::new(), plain_reply)
                .expect("handle_reply plain non-deferred");
            assert!(!receiver.proc.deferred_reply_capable.load(Ordering::Relaxed));
            let _ = sender.thread.lock().command_queue.pop_front();
            let _ = sender.thread.lock().transactions.pop();
            let _ = receiver.thread.lock().command_queue.pop_front();

            let wait_guard = receiver.thread.lock().begin_wait();
            let ctx = sender.context(current_task);
            ctx.set_allow_swap_staging(true);
            device
                .handle_transaction(&ctx, &mut Vec::new(), make_empty_tx(target_handle, 23))
                .expect("handle_transaction after non-deferred reply");
            assert!(!ctx.has_staged_swap_call());
            assert_eq!(wait_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
            receiver.thread.lock().command_queue.commands.clear();
            sender.thread.lock().command_queue.commands.clear();
            let _ = sender.thread.lock().transactions.pop();

            // 4. A subsequent `TF_DEFER_COMPLETE` reply re-enables `deferred_reply_capable`.
            let deferred_reply = binder_transaction_data_sg {
                transaction_data: binder_transaction_data {
                    code: 24,
                    flags: transaction_flags_TF_DEFER_COMPLETE,
                    ..binder_transaction_data::default()
                },
                buffers_size: 0,
            };
            push_in_flight_pair(&sender, &receiver);
            let reply_ctx = receiver.context(current_task);
            device
                .handle_reply(&reply_ctx, &mut Vec::new(), deferred_reply)
                .expect("handle_reply TF_DEFER_COMPLETE");
            assert!(receiver.proc.deferred_reply_capable.load(Ordering::Relaxed));
            let _ = sender.thread.lock().command_queue.pop_front();
            let _ = sender.thread.lock().transactions.pop();
            let _ = receiver.thread.lock().command_queue.pop_front();
        })
        .await;
    }

    #[fuchsia::test]
    async fn sched_fifo_caller_wakes_immediately_without_staging_swap() {
        spawn_kernel_and_run(async |current_task| {
            let device = BinderDevice::default();
            let sender = LocalBinderFixture::new_current(current_task, &device);
            let receiver = LocalBinderFixture::new(current_task, &device);
            receiver.thread.lock().registration = RegistrationState::Main;
            let target_handle = register_target_handle(&sender, &receiver);

            // Promote the caller (`current_task`) to `SCHED_FIFO` while keeping the server worker
            // at `SCHED_NORMAL`.
            *current_task.scheduler_state.lock() =
                SchedulerState::for_tests("SCHED_FIFO", 0, 10, 0).expect("SCHED_FIFO state");
            assert!(!has_normal_scheduling_priority(current_task));
            assert!(has_normal_scheduling_priority(receiver.task.as_ref().unwrap()));

            // 1. `SCHED_FIFO` caller does NOT stage `StagedSwap::Call` and wakes the server
            // immediately during `handle_transaction`.
            let wait_guard = receiver.thread.lock().begin_wait();
            let ctx = sender.context(current_task);
            ctx.set_allow_swap_staging(true);
            device
                .handle_transaction(&ctx, &mut Vec::new(), make_empty_tx(target_handle, 30))
                .expect("SCHED_FIFO handle_transaction");
            assert!(!ctx.has_staged_swap_call());
            assert_eq!(wait_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
            let _ = receiver.thread.lock().command_queue.pop_front();
            let _ = sender.thread.lock().command_queue.pop_front();
            let _ = sender.thread.lock().transactions.pop();

            // 2. Reply with `TF_DEFER_COMPLETE` from the normal server back to the `SCHED_FIFO`
            // caller must NOT stage `StagedSwap::Reply` and must notify the caller immediately.
            push_in_flight_pair(&sender, &receiver);
            let sender_wait = sender.thread.lock().begin_wait();
            let deferred_reply = binder_transaction_data_sg {
                transaction_data: binder_transaction_data {
                    code: 31,
                    flags: transaction_flags_TF_DEFER_COMPLETE,
                    ..binder_transaction_data::default()
                },
                buffers_size: 0,
            };
            let reply_ctx = receiver.context(current_task);
            reply_ctx.set_allow_swap_staging(true);
            device
                .handle_reply(&reply_ctx, &mut Vec::new(), deferred_reply)
                .expect("handle_reply to SCHED_FIFO caller");
            assert!(!reply_ctx.has_staged_swap_reply());
            assert_eq!(sender_wait.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
            let _ = sender.thread.lock().command_queue.pop_front();
            let _ = sender.thread.lock().transactions.pop();
            let _ = receiver.thread.lock().command_queue.pop_front();
        })
        .await;
    }
}
