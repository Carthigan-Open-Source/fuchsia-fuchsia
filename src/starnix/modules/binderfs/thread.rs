// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::objects::{LocalBinderObject, TransactionData};
use crate::process::{AvailableThreads, BinderProcess, BinderProcessGuard};

use starnix_core::mm::{MemoryAccessor, MemoryAccessorExt};

use starnix_core::task::{EventHandler, Kernel, Pid, Task, WaitCanceler, WaitQueue, Waiter};

use starnix_logging::{log_trace, log_warn};
use starnix_sync::{
    BinderThreadStateLock, EventWaitGuard, InterruptibleEvent, LockDepGuard, LockDepMutex,
    LockGuarded, ordered_lock,
};
use starnix_uapi::vfs::FdEvents;

use starnix_types::ownership::{OwnedRef, Releasable, TempRef, WeakRef};
use starnix_types::user_buffer::UserBuffer;
use starnix_uapi::errors::{EACCES, EPERM, ESRCH, Errno, errno};
use starnix_uapi::user_address::UserRef;
use starnix_uapi::{
    IOCSIZE_MASK, IOCSIZE_SHIFT, binder_driver_return_protocol,
    binder_driver_return_protocol_BR_ACQUIRE,
    binder_driver_return_protocol_BR_CLEAR_DEATH_NOTIFICATION_DONE,
    binder_driver_return_protocol_BR_CLEAR_FREEZE_NOTIFICATION_DONE,
    binder_driver_return_protocol_BR_DEAD_BINDER, binder_driver_return_protocol_BR_DEAD_REPLY,
    binder_driver_return_protocol_BR_DECREFS, binder_driver_return_protocol_BR_FAILED_REPLY,
    binder_driver_return_protocol_BR_FROZEN_BINDER, binder_driver_return_protocol_BR_FROZEN_REPLY,
    binder_driver_return_protocol_BR_INCREFS, binder_driver_return_protocol_BR_RELEASE,
    binder_driver_return_protocol_BR_REPLY, binder_driver_return_protocol_BR_SPAWN_LOOPER,
    binder_driver_return_protocol_BR_TRANSACTION,
    binder_driver_return_protocol_BR_TRANSACTION_COMPLETE,
    binder_driver_return_protocol_BR_TRANSACTION_PENDING_FROZEN,
    binder_driver_return_protocol_BR_TRANSACTION_SEC_CTX, binder_extended_error,
    binder_frozen_state_info, binder_ptr_cookie, binder_transaction_data, binder_uintptr_t, error,
};
use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use zerocopy::{Immutable, IntoBytes};

/// A binder command queued with its associated tracing span ID.
#[derive(Debug)]
pub struct QueuedCommand {
    pub command: Command,
    pub trace_id: fuchsia_trace::Id,
}

impl QueuedCommand {
    pub fn new(command: Command, trace_id: fuchsia_trace::Id) -> Self {
        Self { command, trace_id }
    }
}

impl From<Command> for QueuedCommand {
    fn from(command: Command) -> Self {
        Self { command, trace_id: fuchsia_trace::Id::new() }
    }
}

#[derive(Debug)]
pub struct CommandQueueWithWaitQueue {
    pub commands: VecDeque<QueuedCommand>,
    /// Event notified when the owning thread is blocked in `handle_thread_read` waiting for work.
    ///
    /// Only an active wait on `command_event` makes the thread available for work (see
    /// `BinderThreadState::is_available`).
    pub command_event: Arc<InterruptibleEvent>,
    /// FD event waiters (poll, select, epoll) on the binder file for the owning thread.
    ///
    /// These are kept separate from `command_event` because a thread that polls the binder file is
    /// not blocked waiting for work: it must not be considered available, and it must not consume
    /// a wake-up meant for a thread blocked in `handle_thread_read`. A poll registration can also
    /// stay in the queue after its handler has fired, e.g. when the registration's process-level
    /// waiter fired first. All these waiters are notified on every new command.
    pub poll_waiters: WaitQueue,
}

impl CommandQueueWithWaitQueue {
    /// Creates a command queue backed by `command_event`, which must be a clone of the owning
    /// [`BinderThread::command_event`] so that process-level notifications (e.g. `close`,
    /// `kick_all_threads`, and `wake_process_and_available_thread`) reach the blocked thread.
    pub fn new(command_event: Arc<InterruptibleEvent>) -> Self {
        Self { commands: VecDeque::new(), command_event, poll_waiters: WaitQueue::default() }
    }

    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.commands.len()
    }

    pub fn front(&self) -> Option<&QueuedCommand> {
        self.commands.front()
    }

    /// Whether the queue has a command that is read without waiting for the next command, i.e.
    /// any command but a `DeferredTransactionComplete`.
    pub fn has_non_deferred_commands(&self) -> bool {
        self.commands
            .iter()
            .any(|queued| !matches!(queued.command, Command::DeferredTransactionComplete))
    }

    /// Turns any queued `DeferredTransactionComplete` into a `TransactionComplete`, so that it is
    /// read without waiting for the next command.
    ///
    /// The `TransactionComplete` makes the binder readable, so this notifies the waiters that
    /// `push_back` did not notify for the `DeferredTransactionComplete`.
    pub fn undefer_transaction_complete(&mut self) {
        let mut undeferred = false;
        for queued in self.commands.iter_mut() {
            if matches!(queued.command, Command::DeferredTransactionComplete) {
                crate::trace::on_command_dequeued(&queued.command, queued.trace_id);
                queued.command = Command::TransactionComplete;
                crate::trace::on_command_enqueued(&queued.command, queued.trace_id);
                undeferred = true;
            }
        }
        if undeferred {
            self.notify_waiters();
        }
    }

    /// Returns whether this queue contains only the `TwoWayTransactionComplete` enqueued by
    /// `complete_begin_transaction` for the current 2-way call (and no earlier unread commands).
    pub fn only_has_two_way_complete(&self) -> bool {
        self.commands.len() == 1
            && matches!(
                self.commands.front(),
                Some(QueuedCommand { command: Command::TwoWayTransactionComplete, .. })
            )
    }

    pub fn pop_front(&mut self) -> Option<QueuedCommand> {
        let queued = self.commands.pop_front()?;
        crate::trace::on_command_dequeued(&queued.command, queued.trace_id);
        Some(queued)
    }

    /// Enqueues `command` without notifying waiters.
    ///
    /// Returns `true` if waiters should be notified (i.e., `command` is not
    /// `DeferredTransactionComplete`), in which case callers must notify `command_event` and
    /// `poll_waiters` after dropping outer locks.
    pub fn push_back_without_notify(&mut self, command: QueuedCommand) -> bool {
        let notify = !matches!(command.command, Command::DeferredTransactionComplete);
        crate::trace::on_command_enqueued(&command.command, command.trace_id);
        self.commands.push_back(command);
        notify
    }

    /// Enqueues `command` and notifies the waiters, unless `command` is a
    /// `DeferredTransactionComplete`: it is only read along with the next command, so it does not
    /// make the binder readable on its own.
    pub fn push_back(&mut self, command: QueuedCommand) {
        if self.push_back_without_notify(command) {
            self.notify_waiters();
        }
    }

    /// Notifies the owning thread, if it is blocked waiting for work, and the FD event waiters that
    /// a command is readable.
    fn notify_waiters(&self) {
        self.command_event.notify();
        self.poll_waiters.notify_fd_events(FdEvents::POLLIN);
    }

    pub fn push_back_batch(&mut self, commands: impl IntoIterator<Item = QueuedCommand>) {
        let mut pushed_any = false;
        for command in commands {
            crate::trace::on_command_enqueued(&command.command, command.trace_id);
            self.commands.push_back(command);
            pushed_any = true;
        }
        if pushed_any {
            self.command_event.notify();
            self.poll_waiters.notify_fd_events(FdEvents::POLLIN);
        }
    }

    /// Enqueues `command` and notifies FD pollers, deferring `command_event.notify()` so the
    /// caller can wake `command_event` via `InterruptibleEvent::notify_and_wait` (`zx_futex_swap`).
    pub fn push_back_without_command_notify(&mut self, command: QueuedCommand) {
        // As in `push_back`, `DeferredTransactionComplete` does not make the binder FD readable on
        // its own.
        let notify_poll = !matches!(command.command, Command::DeferredTransactionComplete);
        crate::trace::on_command_enqueued(&command.command, command.trace_id);
        self.commands.push_back(command);
        if notify_poll {
            self.poll_waiters.notify_fd_events(FdEvents::POLLIN);
        }
    }

    /// Puts a dequeued command back at the front of the queue, so that it is dequeued next.
    ///
    /// Unlike `push_back`, this does not notify waiters: only the thread owning the queue dequeues
    /// from it, and it only puts back commands while reading, so it is not waiting for them.
    pub fn push_front(&mut self, command: QueuedCommand) {
        crate::trace::on_command_enqueued(&command.command, command.trace_id);
        self.commands.push_front(command);
    }

    pub fn retain<F>(&mut self, mut f: F)
    where
        F: FnMut(&QueuedCommand) -> bool,
    {
        self.commands.retain(|cmd| {
            let keep = f(cmd);
            if !keep {
                crate::trace::on_command_dequeued(&cmd.command, cmd.trace_id);
            }
            keep
        });
    }

    /// Whether the owning thread is blocked waiting for work. FD event waiters are not counted.
    pub fn has_waiters(&self) -> bool {
        self.command_event.is_waiting()
    }

    /// Registers an FD event waiter (poll, select, epoll) for new commands.
    pub fn wait_async_fd_events(
        &self,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> WaitCanceler {
        self.poll_waiters.wait_async_fd_events(waiter, events, handler)
    }
}

/// transaction's `sender_thread`.
pub(crate) fn generate_dead_replies(
    commands: impl IntoIterator<Item = QueuedCommand>,
    target_proc: u64,
    target_thread: Option<&Pid>,
) {
    // Notify all callers that had transactions scheduled for this process that the recipient is
    // dead.
    for queued in commands {
        if let Command::Transaction { sender, .. } = queued.command {
            if let Some(sender_thread) = sender.thread.upgrade() {
                let sender_thread = &mut sender_thread.lock();

                generate_dead_replies_for_transactions(sender_thread, target_proc, target_thread);
            }
        }
    }
}

/// Generates dead replies for all the `sender_thread`'s transactions targeting `target_thread`
/// and `target_proc`.
///
/// If a transaction has a target thread specified, it must match `target_thread` in order to be
/// marked dead. If a transaction does not specify a target thread, it is marked dead if the
/// target process matches `target_proc`.
///
/// If the top transaction of the transaction's `sender_thread` is targeting `target_thread` or
/// `target_proc`, the transaction is popped and a `DeadReply` command is enqueued on the
/// transaction's `sender_thread`.
pub(crate) fn generate_dead_replies_for_transactions(
    sender_thread: &mut BinderThreadState,
    target_proc: u64,
    target_thread: Option<&Pid>,
) {
    if let Some((top_transaction, remaining_transactions)) =
        sender_thread.transactions.split_last_mut()
    {
        // Check if the currently active transaction of the sender_thread is
        // targeting this process. If it is, that means that we might need
        // to pop the transaction and schedule a dead reply.
        let top_transaction_was_marked_dead = top_transaction.mark_dead(target_proc, target_thread);

        // Mark all other sender_thread transactions as dead if they are targeting
        // a dead process.
        for transaction in remaining_transactions {
            transaction.mark_dead(target_proc, target_thread);
        }

        // If the top transaction is targeting this process, then pop the
        // transaction and enqueue the `DeadReply`.
        if top_transaction_was_marked_dead {
            if let Some(TransactionRole::Sender(sender)) = sender_thread.transactions.pop() {
                sender_thread
                    .enqueue_command(QueuedCommand::new(Command::DeadReply, sender.trace_id));
            }
        }
    }
}

#[derive(Debug)]
pub struct BinderThread {
    /// Weak reference to self.
    pub weak_self: WeakRef<BinderThread>,

    /// Weak reference to the owning `BinderProcess`.
    pub binder_proc: WeakRef<BinderProcess>,

    pub tid: Pid,

    // The underlying Zircon thread which backs this binder thread.
    pub thread: Arc<zx::Thread>,

    /// The mutable state of the binder thread, protected by a single lock.
    pub state: LockDepMutex<BinderThreadState, BinderThreadStateLock>,

    /// A hint as to the registration state of the thread. This is eventually consistent with the
    /// state protected by the lock.
    pub registration: LockGuarded<AtomicU8, BinderThreadState>,

    /// Event notified when this thread is blocked in `handle_thread_read` waiting for commands.
    /// Allows other threads to wake or assign PI ownership to this thread without acquiring
    /// `state`.
    pub command_event: Arc<InterruptibleEvent>,

    /// A reference to the FD event wait queue for the command queue. This allows other threads to
    /// notify pollers of this thread without acquiring the lock.
    pub command_queue_poll_waiters: WaitQueue,

    /// Waiters waiting for all pending transactions in the owning `BinderProcess` to complete.
    pub freeze_waiters: WaitQueue,

    /// A shared queue of available threads for the `BinderProcess`.
    pub available_threads: Arc<AvailableThreads>,
}

impl BinderThread {
    pub fn new(binder_proc: &BinderProcess, tid: Pid, thread: Arc<zx::Thread>) -> OwnedRef<Self> {
        let command_event = InterruptibleEvent::new();
        let inner_state = BinderThreadState::new(
            tid.clone(),
            binder_proc.identifier(),
            Arc::clone(&command_event),
        );
        let command_queue_poll_waiters = inner_state.command_queue.poll_waiters.clone();
        let freeze_waiters = binder_proc.freeze_waiters.clone();
        let available_threads = binder_proc.available_threads.clone();
        let weak_binder_proc = binder_proc.weak_self.clone();
        let state = inner_state.into();

        OwnedRef::new_cyclic(|weak_self| Self {
            weak_self,
            binder_proc: weak_binder_proc,
            tid,
            thread,
            state,
            registration: LockGuarded::new(AtomicU8::new(RegistrationState::Unregistered.to_u8())),
            command_event,
            command_queue_poll_waiters,
            freeze_waiters,
            available_threads,
        })
    }

    /// Assigns `worker_thread` as the PI owner of `command_event` if this thread is currently
    /// waiting in [`BinderThreadGuard::begin_wait_requeueable`] (or in
    /// [`BinderThreadGuard::begin_wait`] after `EventWaitGuard::allow_requeue` is called) on an
    /// unscheduled process-queue transaction.
    pub fn try_assign_owner(&self, worker_thread: &Arc<zx::Thread>) {
        let _ = self.command_event.assign_new_owner(worker_thread);
    }

    /// Notifies this thread and its FD pollers that a command is readable.
    pub fn notify_command_waiters(&self) {
        self.command_event.notify();
        self.command_queue_poll_waiters.notify_fd_events(FdEvents::POLLIN);
    }

    /// Acquire the lock to the binder thread's mutable state.
    pub fn lock(&self) -> BinderThreadGuard<'_> {
        let guard = self.state.lock();
        let had_pending_transactions = guard.has_pending_transactions();
        BinderThreadGuard { guard, thread: self, had_pending_transactions }
    }

    pub fn ordered_lock<'a>(
        t1: &'a Self,
        t2: &'a Self,
    ) -> (BinderThreadGuard<'a>, BinderThreadGuard<'a>) {
        let (g1, g2) = ordered_lock(&t1.state, &t2.state);
        let had_pending_1 = g1.has_pending_transactions();
        let had_pending_2 = g2.has_pending_transactions();
        (
            BinderThreadGuard { guard: g1, thread: t1, had_pending_transactions: had_pending_1 },
            BinderThreadGuard { guard: g2, thread: t2, had_pending_transactions: had_pending_2 },
        )
    }

    /// Returns the task associated with this thread, if it is running and has an intact file
    /// table.
    pub fn get_task(&self) -> Option<Arc<Task>> {
        self.tid.get_task().ok().filter(|task| task.is_running() && task.files().is_ok())
    }
}

/// Returns whether `task` runs under a non-real-time Linux scheduling policy (`SCHED_NORMAL`,
/// `SCHED_BATCH`, or `SCHED_IDLE`, where `task_priority() >= 0`).
///
/// Deferred `zx_futex_swap` handoffs only donate fair slices between fair threads. Real-time tasks
/// (`task_priority() < 0`) instead use EDF scheduling and `OwnedWaitQueue` priority inheritance, so
/// when either the caller or peer is real-time, waking the peer immediately during the write phase
/// avoids one-sided Call-only half-swaps and lets EDF schedule it on another CPU right away rather
/// than waiting for `handle_thread_read`. Note that `SCHED_NORMAL` tasks mapped to Zircon deadline
/// profiles via `RoleOverrides` still return `true` here; `zx_futex_swap` checks the actual Zircon
/// scheduler discipline and safely falls back to synchronous-wake placement (for calls) and
/// `OwnedWaitQueue` priority inheritance.
#[inline]
pub(crate) fn has_normal_scheduling_priority(task: &Task) -> bool {
    task.scheduler_state.lock().task_priority() >= 0
}

impl Releasable for BinderThread {
    type Context<'a> = &'a Kernel;

    fn release<'a>(self, context: Self::Context<'a>) {
        let state = self.state.into_inner();
        let releasing_with_pending = state.releasing_with_pending_transactions;
        let mut had_pending_transactions =
            releasing_with_pending || state.has_pending_transactions();
        let command_addresses = state
            .command_queue
            .commands
            .iter()
            .filter_map(|queued| match &queued.command {
                Command::Transaction { data, .. } => Some(data.buffers.data.address),
                _ => None,
            })
            .collect::<smallvec::SmallVec<[_; 4]>>();
        state.release(context);
        let notify_freeze_waiters = if let Some(proc) = self.binder_proc.upgrade() {
            let mut proc_state = proc.lock();
            if releasing_with_pending {
                proc_state.releasing_threads_with_pending_transactions =
                    proc_state.releasing_threads_with_pending_transactions.checked_sub(1).expect(
                        "Attempt to decrement releasing_threads_with_pending_transactions below 0",
                    );
            }
            for address in command_addresses {
                if let Some(active) = proc_state.active_transactions.get_mut(&address) {
                    had_pending_transactions |= std::mem::replace(&mut active.is_pending, false);
                }
            }
            had_pending_transactions && !proc.has_pending_transactions(&proc_state)
        } else {
            had_pending_transactions
        };
        if notify_freeze_waiters {
            self.freeze_waiters.notify_all();
        }
    }
}

/// A 2-way `Command::Transaction` staged during `BINDER_WRITE_READ` to be dispatched via
/// `InterruptibleEvent::notify_and_wait` (`zx_futex_swap`) in `handle_thread_read`.
#[derive(Debug)]
pub struct StagedSwapCall {
    pub target_proc: WeakRef<BinderProcess>,
    pub target_thread: Option<WeakRef<BinderThread>>,
    pub target_thread_tid: Option<Pid>,
    pub queued: QueuedCommand,
    pub expected_len: usize,
}

/// The mutable state of a binder thread.
#[derive(Debug)]
pub struct BinderThreadState {
    pub tid: Pid,

    /// The process identifier of the `BinderProcess` to which this thread belongs. Note that this
    /// is not the same as the actual `pid` of the process.
    pub process_identifier: u64,
    /// The registered state of the thread.
    pub registration: RegistrationState,
    /// The stack of transactions that are active for this thread.
    pub transactions: Vec<TransactionRole>,
    /// The binder driver uses this queue to communicate with a binder thread. When a binder thread
    /// issues a [`uapi::BINDER_WRITE_READ`] ioctl, it will read from this command queue.
    pub command_queue: CommandQueueWithWaitQueue,
    /// The thread should finish waiting without returning anything, then reset the flag. Used by
    /// kick_all_threads by flush.
    pub request_kick: bool,
    /// Tracks whether this thread is registered as an available thread.
    pub available: bool,
    /// The extended error recorded for the calling thread since it last started a transaction or
    /// reply, or `None` if no error has been recorded. Reported by `BINDER_GET_EXTENDED_ERROR`.
    pub extended_error: Option<binder_extended_error>,
    /// Whether `unregister_thread` incremented
    /// `BinderProcessState::releasing_threads_with_pending_transactions` for this thread.
    pub releasing_with_pending_transactions: bool,
    /// Whether this thread is currently in the middle of initiating a synchronous transaction
    /// before pushing `TransactionRole::Sender` onto `transactions`.
    transaction_in_flight: bool,
    /// Whether this thread is currently in the middle of sending a reply after popping the
    /// `TransactionRole::Receiver` from `transactions` and before completing the reply.
    reply_in_flight: bool,
}

/// Guard returned by [`BinderThreadGuard::begin_transaction`] that keeps the thread marked as
/// having an outgoing synchronous transaction in flight until it is consumed by
/// [`BinderThreadGuard::complete_begin_transaction`] or dropped on error.
#[must_use]
pub struct InFlightTransactionGuard<'a> {
    thread: &'a BinderThread,
}

impl InFlightTransactionGuard<'_> {
    fn deactivate(self) {
        // Do not call the destructor.
        std::mem::forget(self);
    }
}

impl Drop for InFlightTransactionGuard<'_> {
    fn drop(&mut self) {
        self.thread.lock().transaction_in_flight = false;
    }
}

/// Token returned by [`BinderThreadGuard::pop_transaction_caller`] that keeps the thread marked as
/// having a reply in flight until [`BinderThreadGuard::complete_reply`] is called (or the guard is
/// dropped).
#[must_use]
pub struct InFlightReplyGuard<'a> {
    thread: &'a BinderThread,
}

impl InFlightReplyGuard<'_> {
    fn deactivate(self) {
        // Do not call the destructor.
        std::mem::forget(self);
    }
}

impl Drop for InFlightReplyGuard<'_> {
    fn drop(&mut self) {
        self.thread.lock().reply_in_flight = false;
    }
}

pub struct BinderThreadGuard<'a> {
    guard: LockDepGuard<'a, BinderThreadState>,
    thread: &'a BinderThread,
    had_pending_transactions: bool,
}

impl<'a> BinderThreadGuard<'a> {
    /// Marks this thread as initiating an outgoing synchronous transaction while its lock is
    /// released to copy transaction buffers.
    pub fn begin_transaction(mut self) -> InFlightTransactionGuard<'a> {
        debug_assert!(!self.guard.transaction_in_flight);
        self.guard.transaction_in_flight = true;
        InFlightTransactionGuard { thread: self.thread }
    }

    /// Enqueues `Command::TwoWayTransactionComplete` without notifying `command_event` and pushes
    /// `sender` onto `transactions`, consuming the [`InFlightTransactionGuard`] token.
    pub fn complete_begin_transaction(
        &mut self,
        in_flight: InFlightTransactionGuard<'_>,
        sender: TransactionSender,
    ) {
        debug_assert!(std::ptr::eq(self.thread, in_flight.thread));
        debug_assert!(self.guard.transaction_in_flight);
        in_flight.deactivate();
        self.guard.transaction_in_flight = false;
        self.guard.enqueue_command_without_notify(Command::TwoWayTransactionComplete.into());
        self.guard.transactions.push(TransactionRole::Sender(sender));
    }

    /// Pops the transaction this thread is replying to, and returns the peer that sent it (which
    /// may be dead) along with an [`InFlightReplyGuard`] token that keeps the reply marked as in
    /// flight until [`BinderThreadGuard::complete_reply`] is called. Fails if this thread is not
    /// handling a transaction.
    pub fn pop_transaction_caller(
        mut self,
    ) -> Result<(WeakBinderPeer, fuchsia_trace::Id, InFlightReplyGuard<'a>), TransactionError> {
        match self.guard.transactions.pop() {
            Some(TransactionRole::Receiver { peer, trace_id }) => {
                log_trace!(
                    "binder transaction popped from thread {} for peer {:?}",
                    self.guard.tid,
                    peer
                );
                debug_assert!(!self.guard.reply_in_flight);
                self.guard.reply_in_flight = true;
                Ok((peer, trace_id, InFlightReplyGuard { thread: self.thread }))
            }
            Some(transaction @ TransactionRole::Sender(_)) => {
                // The thread is waiting for the reply to its own transaction, which must stay on
                // its transaction stack.
                self.guard.transactions.push(transaction);
                log_warn!("caller got confused, nothing to reply to!");
                Err(TransactionError::Malformed(errno!(EPROTO)))
            }
            None => Err(TransactionError::Malformed(errno!(EPROTO))),
        }
    }

    /// Completes an in-flight reply by clearing `reply_in_flight` and enqueuing
    /// `Command::TransactionComplete`, or `Command::DeferredTransactionComplete` if
    /// `defer_complete` (the reply was sent with `TF_DEFER_COMPLETE`), without notifying
    /// `command_event`, consuming the [`InFlightReplyGuard`] token.
    pub fn complete_reply(&mut self, in_flight: InFlightReplyGuard<'_>, defer_complete: bool) {
        debug_assert!(std::ptr::eq(self.thread, in_flight.thread));
        debug_assert!(self.guard.reply_in_flight);
        in_flight.deactivate();
        self.guard.reply_in_flight = false;
        let command = if defer_complete {
            Command::DeferredTransactionComplete
        } else {
            Command::TransactionComplete
        };
        self.guard.enqueue_command_without_notify(command.into());
    }

    /// Initiates a non-requeueable wait (unless [`EventWaitGuard::allow_requeue`] is called) on
    /// this thread's `command_event` while holding
    /// `BinderThreadGuard`, so dropping the guard immediately afterward observes the waiting state
    /// and registers the thread in `available_threads` if eligible.
    ///
    /// `available` is cleared first, so that dropping the guard queues the thread at the top of
    /// `available_threads` even if `available` is still set, e.g. if its previous wait ended
    /// without its state being locked since.
    ///
    /// Calls to [`BinderThread::try_assign_owner`] during this wait are rejected unless
    /// [`EventWaitGuard::allow_requeue`] is called, preserving any known PI owner passed to
    /// `block_until`.
    ///
    /// # Panics
    ///
    /// Panics if a previous [`EventWaitGuard`] for this `BinderThread`'s `command_event` has not
    /// yet been dropped. In production, at most one wait is active per `BinderThread` because
    /// `BinderThread` instances are keyed by the calling task's `tid` and only that task calls
    /// `handle_thread_read`.
    pub fn begin_wait(&mut self) -> EventWaitGuard<'a> {
        self.guard.available = false;
        self.thread.command_event.begin_wait()
    }

    /// Initiates a requeueable wait on this thread's `command_event` while holding
    /// `BinderThreadGuard`, allowing a worker thread that dequeues this thread's unscheduled
    /// process-queue transaction to dynamically assign itself as PI owner via
    /// [`BinderThread::try_assign_owner`].
    ///
    /// Requeue eligibility is part of `command_event`'s futex state and is cleared automatically
    /// when the returned [`EventWaitGuard`] is dropped.
    ///
    /// # Panics
    ///
    /// Panics if a previous [`EventWaitGuard`] for this `BinderThread`'s `command_event` has not
    /// yet been dropped (see [`Self::begin_wait`]).
    pub fn begin_wait_requeueable(&self) -> EventWaitGuard<'a> {
        self.thread.command_event.begin_wait_requeueable()
    }
}

impl Deref for BinderThreadGuard<'_> {
    type Target = BinderThreadState;

    fn deref(&self) -> &Self::Target {
        self.guard.deref()
    }
}

impl DerefMut for BinderThreadGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard.deref_mut()
    }
}

impl Drop for BinderThreadGuard<'_> {
    fn drop(&mut self) {
        let was_available = self.guard.available;
        let is_available = self.guard.is_available();
        self.guard.available = is_available;
        if is_available && !was_available {
            self.thread.available_threads.push(self.thread.weak_self.clone());
        }
        if self.had_pending_transactions && !self.guard.has_pending_transactions() {
            self.thread.freeze_waiters.notify_all();
        }
        self.thread
            .registration
            .write(&self.guard)
            .store(self.guard.registration.to_u8(), Ordering::Release);
    }
}

impl BinderThreadState {
    pub fn new(tid: Pid, process_identifier: u64, command_event: Arc<InterruptibleEvent>) -> Self {
        Self {
            tid,
            process_identifier,
            registration: RegistrationState::default(),
            transactions: Default::default(),
            command_queue: CommandQueueWithWaitQueue::new(command_event),
            request_kick: false,
            available: false,
            extended_error: None,
            releasing_with_pending_transactions: false,
            transaction_in_flight: false,
            reply_in_flight: false,
        }
    }

    pub fn reset_extended_error(&mut self) {
        self.extended_error = None;
    }

    pub fn take_extended_error(&mut self) -> Option<binder_extended_error> {
        self.extended_error.take()
    }

    pub fn is_main_or_registered(&self) -> bool {
        self.registration != RegistrationState::Unregistered
    }

    pub fn is_available(&self) -> bool {
        if !self.is_main_or_registered() {
            log_trace!("thread {:?} not registered {:?}", self.tid, self.registration);
            return false;
        }
        if !self.command_queue.is_empty() {
            log_trace!("thread {:?} has non empty queue", self.tid);
            return false;
        }
        if !self.command_queue.has_waiters() {
            log_trace!("thread {:?} is not waiting", self.tid);
            return false;
        }
        if !self.transactions.is_empty() || self.transaction_in_flight || self.reply_in_flight {
            log_trace!("thread {:?} is in a transaction {:?}", self.tid, self.transactions);
            return false;
        }
        log_trace!("thread {:?} is available", self.tid);
        true
    }

    /// Handle a binder thread's request to register itself with the binder driver.
    /// This makes the binder thread eligible for receiving commands from the driver.
    pub fn handle_looper_registration(
        &mut self,
        binder_process: &mut BinderProcessGuard<'_>,
        registration: RegistrationState,
    ) -> Result<(), Errno> {
        log_trace!("BinderThreadState id={} looper registration", self.tid);
        if self.is_main_or_registered() {
            // This thread is already registered.
            error!(EINVAL)
        } else {
            if registration == RegistrationState::Auxiliary {
                binder_process.thread_requested = false;
                binder_process.auxiliary_threads_count += 1;
            }
            self.registration = registration;
            Ok(())
        }
    }

    /// Enqueues `command` for the thread and wakes it up if necessary.
    pub fn enqueue_command(&mut self, command: QueuedCommand) {
        log_trace!("BinderThreadState id={} enqueuing command {:?}", self.tid, command.command);
        self.command_queue.push_back(command);
    }

    /// Enqueues `command` for the thread and notifies FD pollers, deferring
    /// `command_event.notify()` so the caller can wake `command_event` via
    /// `InterruptibleEvent::notify_and_wait` (`zx_futex_swap`).
    pub fn enqueue_command_without_notify(&mut self, command: QueuedCommand) {
        self.command_queue.push_back_without_command_notify(command);
    }

    /// Notifies this thread that the reply to the transaction it sent to `target_proc` could not
    /// be delivered because of `error`, and pops that transaction from its transaction stack.
    ///
    /// Does nothing if this thread is not waiting for the reply to a transaction sent to
    /// `target_proc`, e.g. if the transaction already completed with a `DeadReply`.
    pub fn deliver_failed_reply(
        &mut self,
        target_proc: u64,
        error: &TransactionError,
        trace_id: fuchsia_trace::Id,
    ) {
        if !matches!(
            self.transactions.last(),
            Some(TransactionRole::Sender(sender)) if sender.target_proc == target_proc
        ) {
            log_trace!(
                "binder thread {} is not waiting for a reply from process {}",
                self.tid,
                target_proc
            );
            return;
        }
        self.transactions.pop();
        if self.extended_error.is_none() {
            self.extended_error = Some(error.extended_error());
        }
        self.enqueue_command(QueuedCommand::new(error.to_command(), trace_id));
    }

    pub fn has_pending_transactions(&self) -> bool {
        !self.transactions.is_empty()
            || self.transaction_in_flight
            || self.reply_in_flight
            || self
                .command_queue
                .commands
                .iter()
                .any(|queued| matches!(queued.command, Command::Transaction { .. }))
    }

    /// Records the `zx_thread` handle of the pool thread selected to serve the outgoing 2-way
    /// transaction at `expected_len` on `self.transactions` targeting `target_proc_id`, for
    /// priority inheritance. The frame's `target_thread` is left unset, so the frame stays bound
    /// to the target process.
    pub fn set_sender_target_thread(
        &mut self,
        expected_len: usize,
        target_proc_id: u64,
        zx_thread: Arc<zx::Thread>,
    ) {
        // If in the time between us dropping the thread lock and reacquiring
        // it, if target has died, generate_dead_replies could have popped the
        // transaction from our stack.
        if self.transactions.len() == expected_len
            && let Some(&mut TransactionRole::Sender(TransactionSender {
                target_proc: ref id,
                is_alive: true,
                target_thread_handle: ref mut t_handle,
                ..
            })) = self.transactions.last_mut()
            && *id == target_proc_id
        {
            *t_handle = Some(zx_thread);
        }
    }

    /// Marks the staged outgoing 2-way `TransactionRole::Sender` frame at `expected_len` as dead
    /// and enqueues `Command::DeadReply` if it is still the top alive sender frame targeting
    /// `target_proc_id` (and `target_thread_tid`, if thread-targeted).
    pub fn generate_dead_reply_for_staged_call(
        &mut self,
        expected_len: usize,
        target_proc_id: u64,
        target_thread_tid: Option<&Pid>,
    ) {
        if self.transactions.len() == expected_len
            && let Some(top_transaction) = self.transactions.last_mut()
            && matches!(
                top_transaction,
                TransactionRole::Sender(TransactionSender {
                    target_proc,
                    is_alive: true,
                    ..
                }) if *target_proc == target_proc_id
            )
            && top_transaction.mark_dead(target_proc_id, target_thread_tid)
            && let Some(TransactionRole::Sender(sender)) = self.transactions.pop()
        {
            self.enqueue_command(QueuedCommand::new(Command::DeadReply, sender.trace_id));
        }
    }
}

impl Releasable for BinderThreadState {
    type Context<'a> = &'a Kernel;

    fn release<'a>(self, _context: Self::Context<'a>) {
        log_trace!("Dropping BinderThreadState id={}", self.tid);
        // If there are any transactions queued, we need to tell the caller that this thread is now
        // dead.
        let command_queue = self.command_queue.commands;
        generate_dead_replies(command_queue, self.process_identifier, Some(&self.tid));

        // If there are any transactions that this thread was processing, we need to tell the caller
        // that this thread is now dead and to not expect a reply.
        for transaction in self.transactions {
            if let TransactionRole::Receiver { peer, .. } = transaction {
                if let Some(peer_thread) = peer.thread.upgrade() {
                    let sender_thread = &mut peer_thread.lock();
                    generate_dead_replies_for_transactions(
                        sender_thread,
                        self.process_identifier,
                        Some(&self.tid),
                    );
                }
            }
        }
    }
}

/// The registration state of a thread.
#[derive(Debug, PartialEq, Eq)]
pub enum RegistrationState {
    /// The thread is not registered.
    Unregistered,
    /// The thread is the main binder thread.
    Main,
    /// The thread is an auxiliary binder thread.
    Auxiliary,
}

impl RegistrationState {
    pub fn to_u8(&self) -> u8 {
        match self {
            Self::Unregistered => 0,
            Self::Main => 1,
            Self::Auxiliary => 2,
        }
    }
}

impl Default for RegistrationState {
    fn default() -> Self {
        Self::Unregistered
    }
}

/// A pair of weak references to the process and thread of a binder transaction peer.
#[derive(Debug)]
pub struct WeakBinderPeer {
    pub proc: WeakRef<BinderProcess>,
    pub thread: WeakRef<BinderThread>,
}

impl WeakBinderPeer {
    pub fn new(proc: &BinderProcess, thread: &BinderThread) -> Self {
        Self { proc: proc.weak_self.clone(), thread: thread.weak_self.clone() }
    }

    /// Upgrades the process and thread weak references as a tuple.
    pub fn upgrade(
        &self,
    ) -> Option<(TempRef<'static, BinderProcess>, TempRef<'static, BinderThread>)> {
        self.proc
            .upgrade()
            .map(TempRef::into_static)
            .zip(self.thread.upgrade().map(TempRef::into_static))
    }
}

/// Commands for a binder thread to execute.
#[derive(Debug)]
pub enum Command {
    /// Notifies a binder thread that a remote process acquired a strong reference to the specified
    /// binder object. The object should not be destroyed until a [`Command::ReleaseRef`] is
    /// delivered.
    AcquireRef(LocalBinderObject),
    /// Notifies a binder thread that there are no longer any remote processes holding strong
    /// references to the specified binder object. The object may still have references within the
    /// owning process.
    ReleaseRef(LocalBinderObject),
    /// Notifies a binder thread that a remote process acquired a weak reference to the specified
    /// binder object. The object should not be destroyed until a [`Command::DecRef`] is
    /// delivered.
    IncRef(LocalBinderObject),
    /// Notifies a binder thread that there are no longer any remote processes holding weak
    /// references to the specified binder object. The object may still have references within the
    /// owning process.
    DecRef(LocalBinderObject),
    /// Commands a binder thread to start processing an incoming oneway transaction, which requires
    /// no reply.
    OnewayTransaction(TransactionData),
    /// Commands a binder thread to start processing an incoming synchronous transaction from
    /// another binder process.
    /// Sent from the client to the server.
    Transaction {
        /// The binder peer that sent this transaction.
        sender: WeakBinderPeer,
        /// The transaction payload.
        data: TransactionData,
    },
    /// Commands a binder thread to process an incoming reply to its transaction.
    /// Sent from the server to the client.
    Reply(TransactionData),
    /// Notifies a binder thread that its reply has been sent.
    /// Sent from binder to the server.
    TransactionComplete,
    /// Notifies a binder thread that its reply, sent with `TF_DEFER_COMPLETE`, has been sent. It
    /// is followed by the next command for the thread, e.g. the next incoming transaction.
    /// Sent from binder to the server.
    DeferredTransactionComplete,
    /// Notifies a binder thread that its two-way transaction has been sent. It is followed by the
    /// outcome of the transaction, e.g. a [`Command::Reply`].
    /// Sent from binder to the client.
    TwoWayTransactionComplete,
    /// Notifies a binder thread that a oneway transaction has been sent.
    /// Sent from binder to the client.
    OnewayTransactionComplete,
    /// Notifies a binder thread that a transaction or reply failed (for example, due to malformed
    /// data, a nonexistent handle, or insufficient buffer memory).
    FailedReply,
    /// Notifies the initiator of a transaction that the recipient is dead.
    DeadReply,
    /// Notifies a binder process that a binder object has died.
    DeadBinder(binder_uintptr_t),
    /// Notifies the initiator of a sync transaction that the recipient is frozen.
    FrozenReply,
    /// Notifies the initiator of an async transaction that the recipient is frozen and transaction
    /// is queued.
    PendingFrozen,
    /// Notifies a binder process that the death notification has been cleared.
    ClearDeathNotificationDone(binder_uintptr_t),
    /// Notified the binder process that it should spawn a new looper.
    SpawnLooper,
    /// Notifies a binder process whether it is transitioned into a frozen state.
    FrozenBinder(binder_frozen_state_info),
    /// Notifies a binder process that the freeze notification has been cleared.
    ClearFreezeNotificationDone(binder_uintptr_t),
}

impl Command {
    /// The size of the largest serialized command: a `BR_TRANSACTION_SEC_CTX`, i.e. the return
    /// code followed by a `binder_transaction_data` and a security context pointer.
    ///
    /// A read only dequeues a command after another one if the rest of the read buffer has room
    /// for `MAX_SIZE` bytes, so that the dequeued command always fits and is never dropped.
    pub const MAX_SIZE: usize = std::mem::size_of::<binder_driver_return_protocol>()
        + std::mem::size_of::<binder_transaction_data>()
        + std::mem::size_of::<binder_uintptr_t>();

    /// Returns the command's BR_* code for serialization.
    pub fn driver_return_code(&self) -> binder_driver_return_protocol {
        match self {
            Self::AcquireRef(..) => binder_driver_return_protocol_BR_ACQUIRE,
            Self::ReleaseRef(..) => binder_driver_return_protocol_BR_RELEASE,
            Self::IncRef(..) => binder_driver_return_protocol_BR_INCREFS,
            Self::DecRef(..) => binder_driver_return_protocol_BR_DECREFS,
            Self::OnewayTransaction(data) | Self::Transaction { data, .. } => {
                if data.buffers.security_context.is_none() {
                    binder_driver_return_protocol_BR_TRANSACTION
                } else {
                    binder_driver_return_protocol_BR_TRANSACTION_SEC_CTX
                }
            }
            Self::Reply(..) => binder_driver_return_protocol_BR_REPLY,
            Self::TransactionComplete
            | Self::DeferredTransactionComplete
            | Self::TwoWayTransactionComplete
            | Self::OnewayTransactionComplete => {
                binder_driver_return_protocol_BR_TRANSACTION_COMPLETE
            }
            Self::FailedReply => binder_driver_return_protocol_BR_FAILED_REPLY,
            Self::DeadReply { .. } => binder_driver_return_protocol_BR_DEAD_REPLY,
            Self::DeadBinder(..) => binder_driver_return_protocol_BR_DEAD_BINDER,
            Self::FrozenReply => binder_driver_return_protocol_BR_FROZEN_REPLY,
            Self::PendingFrozen => binder_driver_return_protocol_BR_TRANSACTION_PENDING_FROZEN,
            Self::ClearDeathNotificationDone(..) => {
                binder_driver_return_protocol_BR_CLEAR_DEATH_NOTIFICATION_DONE
            }
            Self::SpawnLooper => binder_driver_return_protocol_BR_SPAWN_LOOPER,
            Self::FrozenBinder(..) => binder_driver_return_protocol_BR_FROZEN_BINDER,
            Self::ClearFreezeNotificationDone(..) => {
                binder_driver_return_protocol_BR_CLEAR_FREEZE_NOTIFICATION_DONE
            }
        }
    }

    /// Returns the minimum buffer size in bytes required to write this command into memory.
    pub fn required_buffer_size(&self) -> usize {
        // The size of the parameters of a command is encoded in its return code, which
        // `write_command` asserts.
        std::mem::size_of::<binder_driver_return_protocol>() + ioc_size(self.driver_return_code())
    }

    /// Returns true if this command terminates a read batch in `handle_thread_read`: a terminal
    /// command is only read as the first command of a batch, and ends it.
    ///
    /// After a `TwoWayTransactionComplete`, `handle_thread_read` may still wait for the outcome of
    /// the transaction and return it in the same read, as the first command of a new batch. After
    /// a `DeferredTransactionComplete`, it waits for the next command for the thread in the same
    /// way.
    pub fn is_terminal(&self) -> bool {
        match self {
            Self::Transaction { .. }
            | Self::Reply(..)
            | Self::TransactionComplete
            | Self::DeferredTransactionComplete
            | Self::TwoWayTransactionComplete
            | Self::OnewayTransaction(..)
            | Self::OnewayTransactionComplete
            | Self::PendingFrozen
            | Self::DeadReply
            | Self::FailedReply
            | Self::FrozenReply
            | Self::DeadBinder(..)
            | Self::FrozenBinder(..)
            | Self::SpawnLooper => true,
            Self::AcquireRef(..)
            | Self::ReleaseRef(..)
            | Self::IncRef(..)
            | Self::DecRef(..)
            | Self::ClearDeathNotificationDone(..)
            | Self::ClearFreezeNotificationDone(..) => false,
        }
    }

    /// Serializes and writes the command into userspace memory at `buffer`.
    pub fn write_to_memory(
        &self,
        memory_accessor: &dyn MemoryAccessor,
        buffer: &UserBuffer,
    ) -> Result<usize, Errno> {
        match self {
            Self::AcquireRef(obj)
            | Self::ReleaseRef(obj)
            | Self::IncRef(obj)
            | Self::DecRef(obj) => self.write_command(
                memory_accessor,
                buffer,
                binder_ptr_cookie {
                    ptr: obj.weak_ref_addr.ptr() as binder_uintptr_t,
                    cookie: obj.strong_ref_addr.ptr() as binder_uintptr_t,
                },
            ),
            Self::OnewayTransaction(data) | Self::Transaction { data, .. } | Self::Reply(data) => {
                if let Some(security_context_buffer) = data.buffers.security_context.as_ref() {
                    #[repr(C, packed)]
                    #[derive(IntoBytes, Immutable)]
                    struct TransactionDataSecCtx {
                        data: [u8; std::mem::size_of::<binder_transaction_data>()],
                        secctx: binder_uintptr_t,
                    }

                    self.write_command(
                        memory_accessor,
                        buffer,
                        TransactionDataSecCtx {
                            data: data.as_bytes(),
                            secctx: security_context_buffer.address.ptr() as binder_uintptr_t,
                        },
                    )
                } else {
                    self.write_command(memory_accessor, buffer, data.as_bytes())
                }
            }
            Self::TransactionComplete
            | Self::DeferredTransactionComplete
            | Self::TwoWayTransactionComplete
            | Self::OnewayTransactionComplete
            | Self::FailedReply
            | Self::FrozenReply
            | Self::PendingFrozen
            | Self::DeadReply { .. }
            | Self::SpawnLooper => self.write_command(memory_accessor, buffer, ()),
            Self::DeadBinder(cookie)
            | Self::ClearDeathNotificationDone(cookie)
            | Self::ClearFreezeNotificationDone(cookie) => {
                self.write_command(memory_accessor, buffer, *cookie)
            }
            Self::FrozenBinder(state) => self.write_command(memory_accessor, buffer, *state),
        }
    }

    /// Writes the command's `BR_*` return code followed by `parameters` into userspace memory at
    /// `buffer`, asserting that the size of `parameters` matches the payload size encoded in the
    /// return code.
    fn write_command<A: IntoBytes + Immutable>(
        &self,
        memory_accessor: &dyn MemoryAccessor,
        buffer: &UserBuffer,
        parameters: A,
    ) -> Result<usize, Errno> {
        assert_eq!(std::mem::size_of::<A>(), ioc_size(self.driver_return_code()));

        #[repr(C, packed)]
        #[derive(IntoBytes, Immutable)]
        struct Data<A> {
            command: binder_driver_return_protocol,
            parameters: A,
        }
        // `handle_thread_read` relies on `MAX_SIZE` being an upper bound of the size of any
        // command, so that a command it dequeues always fits in the rest of the read buffer. This
        // fails to compile if a larger command is added without updating `MAX_SIZE`.
        const {
            assert!(std::mem::size_of::<Data<A>>() <= Self::MAX_SIZE);
        }

        if buffer.length < std::mem::size_of::<Data<A>>() {
            return error!(ENOMEM);
        }

        memory_accessor.write_object(
            UserRef::new(buffer.address),
            &Data { command: self.driver_return_code(), parameters },
        )
    }
}

/// A binder thread's role (sender or receiver) in a synchronous transaction. Oneway transactions
/// do not record roles, since they end as soon as they begin.
#[derive(Debug)]
pub enum TransactionRole {
    /// The binder thread initiated the transaction and is awaiting a reply from a peer.
    Sender(TransactionSender),

    /// The binder thread is receiving a transaction and is expected to reply to the peer binder
    /// process and thread.
    Receiver { peer: WeakBinderPeer, trace_id: fuchsia_trace::Id },
}

#[derive(Debug)]
pub struct TransactionSender {
    /// The target process of the transaction. Used to determine whether or not this transaction is
    /// still alive.
    pub target_proc: u64,

    /// The target thread of the transaction. Used to determine whether or not this transaction is
    /// still alive. If `None`, the transaction will be marked dead when the handling thread in
    /// `target_proc` is released.
    pub target_thread: Option<Pid>,

    /// Whether or not the target of this transaction is still alive. Used to determine whether or
    /// not a `DeadReply` should be inserted into the command queue when a thread is waiting for
    /// this transaction to complete.
    pub is_alive: bool,

    // The underlying zircon thread for the target. Used to arrange futex priority inheritance if
    // available.
    pub target_thread_handle: Option<Arc<zx::Thread>>,

    /// The trace ID associated with this transaction flow.
    pub trace_id: fuchsia_trace::Id,
}

impl TransactionRole {
    /// Marks the transaction as dead if it is a `Sender` targeting `thread` or `process`.
    fn mark_dead(&mut self, process: u64, thread: Option<&Pid>) -> bool {
        match (thread, self) {
            (
                // If a thread is provided to `mark_dead`, it means that the transaction should
                // only be marked dead if the `target_thread` actually matches `thread`.
                Some(thread),
                TransactionRole::Sender(TransactionSender {
                    target_thread: Some(target),
                    is_alive,
                    ..
                }),
            ) if target == thread => {
                *is_alive = false;
                true
            }
            (
                // If there is no target thread for the transaction, the transaction is process
                // bound. This means that the transaction should be marked dead if the
                // `target_proc` matches `process`, regardless of whether or not a `thread` was
                // provided to `mark_dead`.
                _,
                TransactionRole::Sender(TransactionSender {
                    target_thread: None,
                    target_proc,
                    is_alive,
                    ..
                }),
            ) if *target_proc == process => {
                *is_alive = false;
                true
            }
            // The transaction specifies a `target_thread` that does not match `thread`, or the
            // transaction is targeting a different `target_proc`.
            _ => false,
        }
    }
}

/// An error that occurred while processing a transaction that should be communicated back to the
/// calling thread.
#[derive(Debug, PartialEq, Eq)]
pub enum TransactionError {
    /// The transaction had malformed data or commands.
    Malformed(Errno),

    /// A general failure, e.g. the transaction could not be allocated, or was rejected by SELinux.
    Failure(Errno),

    /// The target process is dead, with an optional errno for `BINDER_GET_EXTENDED_ERROR`.
    Dead(Option<Errno>),

    /// The target process is frozen.
    Frozen,
}

impl TransactionError {
    /// Dispatches the error, by potentially queueing a command to `binder_thread` and/or returning
    /// an error.
    pub fn dispatch(&self, binder_thread: &BinderThread) -> Result<(), Errno> {
        log_trace!("Dispatching transaction error {:?} for thread {}", self, binder_thread.tid);
        if let TransactionError::Malformed(err) = self {
            log_warn!(
                "binder thread {} sent a malformed transaction: {:?}",
                binder_thread.tid,
                &err
            );
        }
        let mut thread_state = binder_thread.lock();
        thread_state.extended_error = Some(self.extended_error());
        thread_state.enqueue_command(self.to_command().into());
        Ok(())
    }

    pub fn extended_error(&self) -> binder_extended_error {
        let param = match self {
            TransactionError::Malformed(err)
            | TransactionError::Failure(err)
            | TransactionError::Dead(Some(err)) => err.return_value() as i32,
            TransactionError::Dead(None) | TransactionError::Frozen => 0,
        };
        binder_extended_error { id: 0, command: self.to_command().driver_return_code(), param }
    }

    /// Returns the command that notifies a binder thread of the error.
    fn to_command(&self) -> Command {
        match self {
            TransactionError::Malformed(_) | TransactionError::Failure(_) => Command::FailedReply,
            TransactionError::Dead(_) => Command::DeadReply,
            TransactionError::Frozen => Command::FrozenReply,
        }
    }
}

impl From<Errno> for TransactionError {
    fn from(errno: Errno) -> TransactionError {
        match errno.code {
            EACCES | EPERM => TransactionError::Failure(errno),
            ESRCH => TransactionError::Dead(None),
            _ => TransactionError::Malformed(errno),
        }
    }
}

// Returns the size of an ioctl command build with the standard bit scheme.
fn ioc_size(n: u32) -> usize {
    ((n & IOCSIZE_MASK) >> IOCSIZE_SHIFT) as usize
}
