// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::{MemoryAccessor, MemoryAccessorExt};
use crate::task::{CurrentTask, Pid, Task, ThreadGroupReadGuard, WaitQueue};
use crate::time::IntervalTimerHandle;
use fuchsia_rcu::RcuDroppable;
use fuchsia_trace::{TraceCategoryContext, trace_site_t};

use starnix_logging::track_stub;
use starnix_sync::{LockDepRwLock, SignalActionsLock};
use starnix_uapi::errors::Errno;
use starnix_uapi::signals::{SigSet, Signal, UNBLOCKABLE_SIGNALS, UncheckedSignal};
use starnix_uapi::union::struct_with_union_into_bytes;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::{
    __WALL, __WCLONE, __WNOTHREAD, SI_KERNEL, SI_MAX_SIZE, SI_TKILL, SIG_DFL, SIG_IGN, SIGEV_NONE,
    SIGEV_SIGNAL, SIGEV_THREAD, SIGEV_THREAD_ID, WCONTINUED, WEXITED, WNOHANG, WNOWAIT, WSTOPPED,
    WUNTRACED, c_int, c_uint, errno, error, sigaction_t, sigaltstack, sigevent, sigval_t, tid_t,
    uaddr, uapi, uid_t,
};
use static_assertions::const_assert_eq;
use std::cmp::Ordering;
use std::collections::VecDeque;
use std::sync::{Arc, Weak};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

const TRACE_CATEGORY: &'static str = "starnix:signals";

pub const SI_HEADER_SIZE: usize = std::mem::size_of::<SignalInfoHeader>();

// Rust will let us do this cast in a const assignment but not in a const generic constraint.
pub const SI_MAX_SIZE_AS_USIZE: usize = SI_MAX_SIZE as usize;
pub const SI_DETAIL_SIZE: usize = SI_MAX_SIZE_AS_USIZE - SI_HEADER_SIZE;

/// Internal signal that cannot be masked, blocked or ignored.
#[derive(Debug)]
pub enum KernelSignal {
    Freeze,
}

/// Signal info wrapper around user and internal signals.
pub enum KernelSignalInfo {
    User(SignalInfo),
    Freeze,
}

impl From<KernelSignal> for KernelSignalInfo {
    fn from(value: KernelSignal) -> Self {
        match value {
            KernelSignal::Freeze => KernelSignalInfo::Freeze,
        }
    }
}

impl From<SignalInfo> for KernelSignalInfo {
    fn from(value: SignalInfo) -> Self {
        KernelSignalInfo::User(value)
    }
}

/// Wraps the foreign `sigaction_t` array so `#[rcu_droppable(copy)]` can be used without a manual
/// `unsafe impl RcuDroppable`.
#[derive(Clone, Copy, Debug, RcuDroppable)]
#[rcu_droppable(copy)]
struct SignalActionTable([sigaction_t; Signal::NUM_SIGNALS as usize + 1]);

/// Table of `sigaction_t` dispositions for each valid signal.
#[derive(Debug, RcuDroppable)]
pub struct SignalActions {
    actions: LockDepRwLock<SignalActionTable, SignalActionsLock>,
}

impl SignalActions {
    /// Returns a collection of `sigaction_t`s that contains default values for each signal.
    pub fn default() -> Arc<SignalActions> {
        Arc::new(SignalActions {
            actions: SignalActionTable([sigaction_t::default(); Signal::NUM_SIGNALS as usize + 1])
                .into(),
        })
    }

    /// Returns the `sigaction_t` that is currently set for `signal`.
    pub fn get(&self, signal: Signal) -> sigaction_t {
        // This is safe, since the actions always contain a value for each signal.
        self.actions.read().0[signal.number() as usize]
    }

    /// Update the action for `signal`. Returns the previously configured action.
    pub fn set(&self, signal: Signal, new_action: sigaction_t) -> sigaction_t {
        let mut actions = self.actions.write();
        let old_action = actions.0[signal.number() as usize];
        actions.0[signal.number() as usize] = new_action;
        old_action
    }

    /// Returns the sets of signals that are ignored (`SIG_IGN`) and caught (a user handler,
    /// i.e. neither `SIG_IGN` nor `SIG_DFL`), reading the action table once under a single
    /// read lock. These back the `SigIgn` and `SigCgt` lines of `/proc/[pid]/status`.
    pub fn ignored_and_caught(&self) -> (SigSet, SigSet) {
        let actions = self.actions.read();
        let mut ignored = SigSet::default();
        let mut caught = SigSet::default();
        for (number, action) in actions.0.iter().enumerate() {
            // Index 0 is unused and does not map to a valid signal, so it is skipped here.
            let Ok(signal) = Signal::try_from(UncheckedSignal::new(number as u64)) else {
                continue;
            };
            if action.sa_handler == SIG_IGN {
                ignored = ignored | signal.into();
            } else if action.sa_handler != SIG_DFL {
                caught = caught | signal.into();
            }
        }
        (ignored, caught)
    }

    /// Creates an independent copy of this signal actions table.
    pub fn fork(&self) -> Arc<SignalActions> {
        Arc::new(SignalActions { actions: (*self.actions.read()).into() })
    }

    /// Returns an independent copy of this table with caught signals reset to `SIG_DFL` and
    /// ignored signals preserved with all other fields cleared, matching `execve(2)` and
    /// `CLONE_CLEAR_SIGHAND`.
    pub fn fork_for_exec(&self) -> Arc<SignalActions> {
        let mut actions = *self.actions.read();
        for action in actions.0.iter_mut() {
            let handler = action.sa_handler;
            *action = sigaction_t::default();
            if handler == SIG_IGN {
                action.sa_handler = SIG_IGN;
            }
        }
        Arc::new(SignalActions { actions: actions.into() })
    }

    /// Resets all signal actions to the default.
    pub fn reset_to_default(&self) {
        for action in self.actions.write().0.iter_mut() {
            *action = sigaction_t::default();
        }
    }
}

#[derive(Default)]
pub struct QueuedSignals {
    /// The queue of standard signals for the task.
    queue: VecDeque<SignalInfo>,

    /// Real-time signals queued for the task. Unlike standard signals there may be more than one
    /// instance of the same real-time signal in the queue. POSIX requires real-time signals
    /// with lower values to be delivered first. `enqueue()` ensures proper ordering when adding
    /// new elements. There are no ordering requirements for standard signals. We always dequeue
    /// standard signals first. This matches Linux behavior.
    rt_queue: VecDeque<SignalInfo>,
}

impl QueuedSignals {
    pub fn clear(&mut self) {
        for siginfo in self.queue.drain(..).chain(self.rt_queue.drain(..)) {
            siginfo.on_signal_discarded();
        }
    }

    fn purge_stale_timers(&mut self) {
        self.queue.retain(|info| !info.is_stale_timer());
        self.rt_queue.retain(|info| !info.is_stale_timer());
    }

    pub fn enqueue(&mut self, siginfo: SignalInfo) -> bool {
        if !siginfo.on_signal_queued() {
            return false;
        }
        self.purge_stale_timers();
        // Per POSIX (and Linux), duplicate non-timer standard signals coalesce, and only a single
        // signal can be queued for a given POSIX timer at any point in time (even for real-time
        // signals; subsequent expirations increment the timer's overrun count above).
        if self.iter().any(|info| siginfo.coalesces_with(info)) {
            return false;
        }
        if siginfo.signal.is_real_time() {
            // Real-time signals are stored in `rt_queue` in the order they will be delivered,
            // i.e. they sorted by the signal number. Signals with the same number must be
            // delivered in the order they were queued. Use binary search to find the right
            // position to insert the signal. Note that the comparator return `Less` when the
            // signal is the same.
            let pos = self
                .rt_queue
                .binary_search_by(|v| {
                    if v.signal.number() <= siginfo.signal.number() {
                        Ordering::Less
                    } else {
                        Ordering::Greater
                    }
                })
                .expect_err("Invalid result from binary_search_by()");
            self.rt_queue.insert(pos, siginfo);
        } else {
            self.queue.push_back(siginfo);
        }
        true
    }

    /// Used by ptrace to provide a replacement for the signal that might have been
    /// delivered when the task entered signal-delivery-stop.
    pub fn jump_queue(&mut self, siginfo: SignalInfo) {
        self.queue.retain(|info| !siginfo.coalesces_with(info));
        self.queue.push_front(siginfo);
    }

    /// Finds the next queued signal where the given function returns true, removes it from the
    /// queue, and returns it.
    pub fn take_next_where<F>(&mut self, predicate: F) -> Option<SignalInfo>
    where
        F: Fn(&SignalInfo) -> bool,
    {
        self.purge_stale_timers();
        loop {
            // Find the first signal passing `predicate`, prioritizing standard signals.
            let mut siginfo = if let Some(index) = self.queue.iter().position(&predicate) {
                self.queue.remove(index)
            } else if let Some(index) = self.rt_queue.iter().position(&predicate) {
                self.rt_queue.remove(index)
            } else {
                None
            }?;
            if siginfo.on_signal_delivered() {
                return Some(siginfo);
            }
        }
    }

    /// Removes all queued signals for which `predicate` returns `true`.
    pub fn remove_where<F>(&mut self, predicate: F)
    where
        F: Fn(&SignalInfo) -> bool,
    {
        for queue in [&mut self.queue, &mut self.rt_queue] {
            queue.retain(|info| {
                if predicate(info) {
                    info.on_signal_discarded();
                    false
                } else {
                    true
                }
            });
        }
    }

    pub fn is_empty(&self) -> bool {
        self.iter().next().is_none()
    }

    /// Returns whether any signals are queued and not blocked by the given mask.
    pub fn is_any_allowed_by_mask(&self, mask: SigSet) -> bool {
        self.iter().any(|sig| !mask.has_signal(sig.signal))
    }

    /// Returns whether any signals are queued and either forced or allowed by the given mask.
    pub fn is_any_deliverable(&self, mask: SigSet) -> bool {
        self.iter().any(|sig| !mask.has_signal(sig.signal) || sig.force)
    }

    /// Returns an iterator over all the pending signals.
    pub fn iter(&self) -> impl Iterator<Item = &SignalInfo> {
        self.queue.iter().chain(self.rt_queue.iter()).filter(|sig| !sig.is_stale_timer())
    }

    /// Iterates over queued signals with the given number.
    fn iter_queued_by_number(&self, signal: Signal) -> impl Iterator<Item = &SignalInfo> {
        self.iter().filter(move |info| info.signal == signal)
    }

    /// Returns the set of currently pending signals, both standard and real time.
    pub fn pending(&self) -> SigSet {
        self.iter().fold(SigSet::default(), |pending, signal| pending | signal.signal.into())
    }

    /// Tests whether a signal with the given number is in the queue.
    pub fn has_queued(&self, signal: Signal) -> bool {
        self.iter_queued_by_number(signal).next().is_some()
    }

    pub fn num_queued(&self) -> usize {
        self.iter().count()
    }

    pub(crate) fn queued_count(&self, signal: Signal) -> usize {
        self.iter_queued_by_number(signal).count()
    }
}

/// Per-task signal handling state.
#[derive(Default)]
pub struct SignalState {
    // See https://man7.org/linux/man-pages/man2/sigaltstack.2.html
    pub alt_stack: Option<sigaltstack>,

    /// Wait queue for signalfd and sigtimedwait. Signaled whenever a signal is added to the queue.
    pub signal_wait: WaitQueue,

    /// The signal mask of the task.
    ///
    /// It is the set of signals whose delivery is currently blocked for the caller.
    /// See https://man7.org/linux/man-pages/man7/signal.7.html
    mask: SigSet,

    /// The signal mask that should be restored by the signal handling machinery, after dequeuing
    /// a signal.
    ///
    /// Some syscalls apply a temporary signal mask by setting `SignalState.mask` during the wait.
    /// This means that the mask must be set to the temporary mask when the signal is dequeued,
    /// which is done by the syscall dispatch loop before returning to userspace. After the signal
    /// is dequeued `mask` can be reset to `saved_mask`.
    saved_mask: Option<SigSet>,

    /// The queue of signals for the task.
    queue: QueuedSignals,
}

impl SignalState {
    pub fn with_mask(mask: SigSet) -> Self {
        Self { mask, ..Default::default() }
    }

    /// Sets the signal mask of the state, and returns the old signal mask.
    pub fn set_mask(&mut self, signal_mask: SigSet) -> SigSet {
        let old_mask = self.mask;
        self.mask = signal_mask & !UNBLOCKABLE_SIGNALS;
        old_mask
    }

    /// Sets the signal mask of the state temporarily, until the signal machinery has completed its
    /// next dequeue operation. This can be used by syscalls that want to change the signal mask
    /// during a wait, but want the signal mask to be reset before returning back to userspace after
    /// the wait.
    pub fn set_temporary_mask(&mut self, signal_mask: SigSet) {
        assert!(self.saved_mask.is_none());
        self.saved_mask = Some(self.mask);
        self.mask = signal_mask & !UNBLOCKABLE_SIGNALS;
    }

    /// Restores the signal mask to what it was before the previous call to `set_temporary_mask`.
    /// If there is no saved mask, the mask is left alone.
    pub fn restore_mask(&mut self) {
        if let Some(mask) = self.saved_mask {
            self.mask = mask;
            self.saved_mask = None;
        }
    }

    pub fn mask(&self) -> SigSet {
        self.mask
    }

    pub fn saved_mask(&self) -> Option<SigSet> {
        self.saved_mask
    }

    pub fn enqueue(&mut self, siginfo: SignalInfo) -> bool {
        if self.queue.enqueue(siginfo) {
            self.signal_wait.notify_all();
            true
        } else {
            false
        }
    }

    /// Used by ptrace to provide a replacement for the signal that might have been
    /// delivered when the task entered signal-delivery-stop.
    pub fn jump_queue(&mut self, siginfo: SignalInfo) {
        self.queue.jump_queue(siginfo);
        self.signal_wait.notify_all();
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Finds the next queued signal where the given function returns true, removes it from the
    /// queue, and returns it.
    pub fn take_next_where<F>(&mut self, predicate: F) -> Option<SignalInfo>
    where
        F: Fn(&SignalInfo) -> bool,
    {
        self.queue.take_next_where(predicate)
    }

    /// Removes all queued signals for which `predicate` returns `true`.
    pub fn remove_where<F>(&mut self, predicate: F)
    where
        F: Fn(&SignalInfo) -> bool,
    {
        self.queue.remove_where(predicate);
    }

    /// Returns whether any signals are pending (queued and either forced or not blocked).
    pub fn is_any_pending(&self) -> bool {
        self.queue.is_any_deliverable(self.mask)
    }

    /// Returns whether any signals are queued and not blocked by the given mask.
    pub fn is_any_allowed_by_mask(&self, mask: SigSet) -> bool {
        self.queue.is_any_allowed_by_mask(mask)
    }

    pub fn iter_queued(&self) -> impl Iterator<Item = &SignalInfo> {
        self.queue.iter()
    }

    pub fn pending(&self) -> SigSet {
        self.queue.pending()
    }

    /// Tests whether a signal with the given number is in the queue.
    pub fn has_queued(&self, signal: Signal) -> bool {
        self.queue.has_queued(signal)
    }

    pub fn num_queued(&self) -> usize {
        self.queue.num_queued()
    }

    pub fn is_default(&self) -> bool {
        let Self { alt_stack, signal_wait: _, mask, saved_mask, queue } = self;
        alt_stack.is_none()
            && *mask == SigSet::default()
            && saved_mask.is_none()
            && queue.is_empty()
    }

    pub fn reset_to_default(&mut self) {
        let Self { alt_stack, signal_wait: _, mask, saved_mask, queue } = self;
        *alt_stack = None;
        *mask = SigSet::default();
        *saved_mask = None;
        queue.clear();
    }

    pub(crate) fn queued_count(&self, signal: Signal) -> usize {
        self.queue.queued_count(signal)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, IntoBytes, KnownLayout, FromBytes, Immutable)]
#[repr(C)]
pub struct SignalInfoHeader {
    pub signo: u32,
    pub errno: i32,
    pub code: i32,
}

/// Represents a `siginfo_t` structure that has been read from userspace but not yet validated.
pub struct UncheckedSignalInfo {
    header: SignalInfoHeader,
    data: [u8; SI_DETAIL_SIZE],

    /// The task that sent this signal. None for kernel-originated signals.
    sender: Option<Weak<Task>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntoSignalInfoOptions {
    /// Do not check the signo field of the siginfo_t structure.
    None,

    /// Check that the signo field of the siginfo_t structure matches the given signal.
    /// Returns EINVAL if they do not match.
    CheckSigno,
}

impl UncheckedSignalInfo {
    /// Reads a `siginfo_t` structure from the given userspace address.
    ///
    /// # Args
    /// * `current_task`: The task from which to read the memory.
    /// * `siginfo_ref`: The userspace address of the `siginfo_t` structure.
    ///
    /// # Returns
    /// The `UncheckedSignalInfo` structure read from userspace.
    pub fn read_from_siginfo(
        current_task: &CurrentTask,
        siginfo_ref: UserAddress,
    ) -> Result<Self, Errno> {
        let siginfo_mem = current_task.read_memory_to_array::<SI_MAX_SIZE_AS_USIZE>(siginfo_ref)?;
        let header = SignalInfoHeader::read_from_bytes(&siginfo_mem[..SI_HEADER_SIZE]).unwrap();
        let sifields_offset =
            std::mem::offset_of!(uapi::siginfo_t, __bindgen_anon_1.__bindgen_anon_1._sifields);
        let mut data = [0u8; SI_DETAIL_SIZE];
        let payload = &siginfo_mem[sifields_offset..];
        data[..payload.len()].copy_from_slice(payload);
        Ok(Self { header, data, sender: Some(current_task.weak_task()) })
    }

    pub fn signo(&self) -> u32 {
        self.header.signo
    }

    pub fn code(&self) -> i32 {
        self.header.code
    }

    /// Rejects a `siginfo_t` payload that impersonates the kernel when sent to another task or
    /// process.
    ///
    /// Only the kernel generates `si_code >= 0` (e.g. `SI_USER` from `kill(2)`) or `SI_TKILL`
    /// (`tgkill(2)`), so userspace may queue such a payload only to itself.
    pub fn check_code(&self) -> Result<(), Errno> {
        if self.code() >= 0 || self.code() == SI_TKILL {
            return error!(EPERM);
        }
        Ok(())
    }

    /// Converts this unchecked signal info into a `SignalInfo` with the given signal.
    ///
    /// Some syscalls pass in a signal number as well as a siginfo_t structure. Depending on the
    /// syscall, the signo field of the siginfo_t structure is either ignored, or checked for
    /// consistency with the signal number passed in.
    #[track_caller]
    pub fn into_signal_info(
        self,
        signal: Signal,
        options: IntoSignalInfoOptions,
    ) -> Result<SignalInfo, Errno> {
        if matches!(options, IntoSignalInfoOptions::CheckSigno) && self.signo() != signal.number() {
            return error!(EINVAL);
        }
        Ok(SignalInfo::new(
            signal,
            self.header.errno,
            self.header.code,
            SignalDetail::Raw { data: self.data },
            false,
            self.sender,
        ))
    }
}

impl TryFrom<UncheckedSignalInfo> for SignalInfo {
    type Error = Errno;

    #[track_caller]
    fn try_from(siginfo: UncheckedSignalInfo) -> Result<Self, Self::Error> {
        let signal = Signal::try_from(UncheckedSignal::from(siginfo.signo()))?;
        siginfo.into_signal_info(signal, IntoSignalInfoOptions::None)
    }
}

#[derive(Debug)]
pub struct SignalInfo {
    pub signal: Signal,
    pub errno: i32,
    pub code: i32,
    pub detail: SignalDetail,

    /// Force delivery of the signal even if the target process has the signal blocked, and forces
    /// the default action for the signal.
    pub force: bool,

    /// The source code location where this signal was generated.
    source: SignalSource,

    /// The task that sent this signal. None for kernel-originated signals.
    sender: Option<Weak<Task>>,

    /// The trace id associated with this signal. Used to end the instaflow event when SignalInfo is
    /// dropped.
    trace_id: Option<fuchsia_trace::Id>,
}

impl PartialEq for SignalInfo {
    fn eq(&self, other: &Self) -> bool {
        self.signal == other.signal
            && self.errno == other.errno
            && self.code == other.code
            && self.detail == other.detail
            && self.force == other.force
            && self.source == other.source
            && match (&self.sender, &other.sender) {
                (Some(lhs), Some(rhs)) => Weak::ptr_eq(lhs, rhs),
                (None, None) => true,
                _ => false,
            }
            && self.trace_id == other.trace_id
    }
}

impl Eq for SignalInfo {}

impl Drop for SignalInfo {
    fn drop(&mut self) {
        if let Some(trace_id) = self.trace_id.take() {
            fuchsia_trace::instaflow_end!(
                TRACE_CATEGORY,
                "SignalFlow",
                self.signal.name(),
                trace_id
            );
        }
    }
}

impl Clone for SignalInfo {
    // Cloning a SignalInfo creates a new source, and a new trace id if tracing is enabled.
    #[track_caller]
    fn clone(&self) -> Self {
        Self::new(
            self.signal.clone(),
            self.errno,
            self.code,
            self.detail.clone(),
            self.force,
            self.sender.clone(),
        )
    }
}

macro_rules! make_siginfo {
            ($self:ident $(, $( $sifield:ident ).*, $value:expr)?) => {
                {
                struct_with_union_into_bytes!(uapi_path::siginfo_t {
                    __bindgen_anon_1.__bindgen_anon_1.si_signo: $self.signal.number() as i32,
                    __bindgen_anon_1.__bindgen_anon_1.si_errno: $self.errno,
                    __bindgen_anon_1.__bindgen_anon_1.si_code: $self.code,
                    $(
                        __bindgen_anon_1.__bindgen_anon_1._sifields.$( $sifield ).*: $value,
                    )?
                })
                }
            };
        }

macro_rules! signal_info_as_siginfo_bytes {
    ($ns:path, $self:ident) => {{
        use $ns as uapi_path;
        match $self.detail {
            SignalDetail::None => make_siginfo!($self),
            SignalDetail::Kill { ref pid, uid } => {
                make_siginfo!(
                    $self,
                    _kill,
                    uapi_path::__sifields__bindgen_ty_1 { _pid: pid.id, _uid: uid }
                )
            }
            SignalDetail::SIGCHLD { ref pid, uid, status } => make_siginfo!(
                $self,
                _sigchld,
                uapi_path::__sifields__bindgen_ty_4 {
                    _pid: pid.id,
                    _uid: uid,
                    _status: status,
                    ..Default::default()
                }
            ),
            SignalDetail::SigFault { addr } => {
                make_siginfo!(
                    $self,
                    _sigfault._addr,
                    uapi::uaddr { addr }.try_into().map_err(|_| errno!(EINVAL))?
                )
            }
            SignalDetail::SIGSYS { call_addr, syscall, arch } => make_siginfo!(
                $self,
                _sigsys,
                uapi_path::__sifields__bindgen_ty_7 {
                    _call_addr: uaddr::from(call_addr).try_into().map_err(|_| errno!(EINVAL))?,
                    _syscall: syscall as c_int,
                    _arch: arch as c_uint,
                }
            ),
            SignalDetail::Timer { ref timer, overrun, .. } => {
                let sigval: uapi_path::sigval =
                    if timer.signal_event.notify == SignalEventNotify::None {
                        Default::default()
                    } else {
                        uapi::sigval::from(timer.signal_event.value)
                            .try_into()
                            .map_err(|_| errno!(EINVAL))?
                    };

                make_siginfo!(
                    $self,
                    _timer,
                    uapi_path::__sifields__bindgen_ty_2 {
                        _tid: timer.timer_id,
                        _overrun: overrun.unwrap_or(0),
                        _sigval: sigval,
                        ..Default::default()
                    }
                )
            }
            SignalDetail::Raw { data } => {
                let header = SignalInfoHeader {
                    signo: $self.signal.number(),
                    errno: $self.errno,
                    code: $self.code,
                };
                let mut array: [u8; SI_MAX_SIZE as usize] = [0; SI_MAX_SIZE as usize];
                let _ = header.write_to(&mut array[..SI_HEADER_SIZE]);
                let sifields_offset = std::mem::offset_of!(
                    uapi_path::siginfo_t,
                    __bindgen_anon_1.__bindgen_anon_1._sifields
                );
                let sifields_len = SI_MAX_SIZE as usize - sifields_offset;
                array[sifields_offset..SI_MAX_SIZE as usize].copy_from_slice(&data[..sifields_len]);
                array
            }
        }
    }};
}

impl SignalInfo {
    /// Returns whether this signal is a POSIX timer expiration (`SI_TIMER`).
    pub fn is_timer(&self) -> bool {
        matches!(self.detail, SignalDetail::Timer { .. })
    }

    /// Returns whether this signal is an undelivered POSIX timer expiration whose timer has since
    /// been re-armed, disarmed, or deleted.
    fn is_stale_timer(&self) -> bool {
        if let SignalDetail::Timer { timer, generation, overrun: None, .. } = &self.detail {
            !timer.is_signal_valid(*generation)
        } else {
            false
        }
    }

    /// Records this signal as queued, returning `false` if it was invalidated before queueing.
    fn on_signal_queued(&self) -> bool {
        if let SignalDetail::Timer { timer, generation, expirations, overrun: None } = &self.detail
        {
            return timer.on_signal_queued(*generation, *expirations);
        }
        true
    }

    /// Finalizes state when this signal is dequeued for delivery, returning `false` if the signal
    /// has been invalidated since queueing and must be dropped.
    fn on_signal_delivered(&mut self) -> bool {
        if let SignalDetail::Timer { timer, generation, overrun: overrun @ None, .. } =
            &mut self.detail
        {
            let Some(latched_overrun) = timer.on_signal_delivered(*generation) else {
                return false;
            };
            *overrun = Some(latched_overrun);
        }
        true
    }

    /// Releases any external state associated with a queued signal when it is discarded without
    /// delivery.
    pub(crate) fn on_signal_discarded(&self) {
        if let SignalDetail::Timer { timer, generation, overrun: None, .. } = &self.detail {
            timer.on_signal_discarded(*generation);
        }
    }

    /// Returns whether this signal and `other` coalesce into a single queued entry (either as
    /// duplicate non-timer standard signals, or as expirations of the same POSIX timer).
    fn coalesces_with(&self, other: &Self) -> bool {
        match (&self.detail, &other.detail) {
            (
                SignalDetail::Timer { timer: lhs, overrun: None, .. },
                SignalDetail::Timer { timer: rhs, overrun: None, .. },
            ) => Arc::ptr_eq(lhs, rhs),
            (SignalDetail::Timer { .. }, _) | (_, SignalDetail::Timer { .. }) => false,
            _ => self.signal == other.signal && !self.signal.is_real_time(),
        }
    }

    /// Signal that originates from the Kernel.
    #[track_caller]
    pub fn kernel(signal: Signal) -> Self {
        Self::new(signal, 0, SI_KERNEL as i32, SignalDetail::None, false, None)
    }

    #[track_caller]
    pub fn forced(signal: Signal) -> Self {
        Self::new(signal, 0, SI_KERNEL as i32, SignalDetail::None, true, None)
    }

    #[track_caller]
    pub fn with_detail(signal: Signal, code: i32, detail: SignalDetail) -> Self {
        Self::new(signal, 0, code, detail, false, None)
    }

    #[track_caller]
    pub fn with_sender(
        signal: Signal,
        code: i32,
        detail: SignalDetail,
        sender: Option<Weak<Task>>,
    ) -> Self {
        Self::new(signal, 0, code, detail, false, sender)
    }

    #[track_caller]
    pub fn new(
        signal: Signal,
        errno: i32,
        code: i32,
        detail: SignalDetail,
        force: bool,
        sender: Option<Weak<Task>>,
    ) -> Self {
        static CACHE: trace_site_t = trace_site_t::new(0);
        let trace_id = TraceCategoryContext::acquire_cached(TRACE_CATEGORY, &CACHE).map(|_context| {
            let id = fuchsia_trace::Id::new();
            fuchsia_trace::instaflow_begin!(TRACE_CATEGORY, "SignalFlow", signal.name(), id, "code" => code);
            id
        });
        Self {
            signal,
            errno,
            code,
            detail,
            force,
            source: SignalSource::capture(),
            sender,
            trace_id,
        }
    }

    pub fn write<MA: MemoryAccessor>(
        &self,
        ma: &MA,
        addr: UserRef<uapi::siginfo_t>,
    ) -> Result<(), Errno> {
        ma.write_memory(addr.addr(), &self.as_siginfo_bytes()?)?;
        Ok(())
    }

    /// Zeroes out a `siginfo_t` at the given user address.
    pub fn zero<MA: MemoryAccessor>(ma: &MA, addr: UserRef<uapi::siginfo_t>) -> Result<(), Errno> {
        let size = std::mem::size_of::<uapi::siginfo_t>();
        if ma.zero(addr.addr(), size)? != size {
            return error!(EFAULT);
        }
        Ok(())
    }

    // TODO(tbodt): Add a bound requiring siginfo_t to be FromBytes. This will help ensure the
    // Linux side won't get an invalid siginfo_t.
    pub fn as_siginfo_bytes(&self) -> Result<[u8; std::mem::size_of::<uapi::siginfo_t>()], Errno> {
        Ok(signal_info_as_siginfo_bytes!(uapi, self))
    }

    /// Returns true if the signal was sent by the given task.
    pub fn is_sent_by(&self, weak_task: &Weak<Task>) -> bool {
        self.sender.as_ref().map_or(false, |sender| Weak::ptr_eq(sender, weak_task))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SignalDetail {
    None,
    Kill {
        pid: Pid,
        uid: uid_t,
    },
    SIGCHLD {
        pid: Pid,
        uid: uid_t,
        status: i32,
    },
    SigFault {
        addr: u64,
    },
    SIGSYS {
        call_addr: UserAddress,
        syscall: i32,
        arch: u32,
    },
    /// POSIX timer
    Timer {
        /// Timer where the signal comes from.
        timer: IntervalTimerHandle,
        /// Timer generation at the time this signal was generated.
        generation: u64,
        /// Number of timer expirations represented by this signal event.
        expirations: u32,
        /// Overrun count latched when this signal was dequeued, or `None` while still queued.
        overrun: Option<i32>,
    },
    Raw {
        data: [u8; SI_DETAIL_SIZE],
    },
}

impl Default for SignalDetail {
    fn default() -> Self {
        Self::None
    }
}

#[derive(Debug)]
pub struct SignalEvent {
    pub value: SignalEventValue,
    pub signo: Option<Signal>,
    pub notify: SignalEventNotify,
}

impl SignalEvent {
    pub fn new(value: SignalEventValue, signo: Signal, notify: SignalEventNotify) -> Self {
        Self { value, signo: Some(signo), notify }
    }

    pub fn none() -> Self {
        Self { value: Default::default(), signo: None, notify: SignalEventNotify::None }
    }

    pub fn is_valid(&self, thread_group: &ThreadGroupReadGuard<'_>) -> bool {
        if self.notify != SignalEventNotify::None && self.signo.is_none() {
            return false;
        }

        if let SignalEventNotify::ThreadId(tid) = self.notify {
            if !thread_group.contains_task(tid) {
                return false;
            }
        }

        return true;
    }
}

impl TryFrom<sigevent> for SignalEvent {
    type Error = Errno;

    fn try_from(value: sigevent) -> Result<Self, Self::Error> {
        // SAFETY: _sigev_un was created with FromBytes so it's safe to access any variant
        // because all variants must be valid with all bit patterns.
        #[allow(
            clippy::undocumented_unsafe_blocks,
            reason = "Force documented unsafe blocks in Starnix"
        )]
        let notify = match value.sigev_notify as u32 {
            SIGEV_SIGNAL => SignalEventNotify::Signal,
            SIGEV_NONE => SignalEventNotify::None,
            SIGEV_THREAD => unsafe {
                SignalEventNotify::Thread {
                    function: value._sigev_un._sigev_thread._function.into(),
                    attribute: value._sigev_un._sigev_thread._attribute.into(),
                }
            },
            SIGEV_THREAD_ID => SignalEventNotify::ThreadId(unsafe { value._sigev_un._tid }),
            _ => return error!(EINVAL),
        };

        Ok(match notify {
            SignalEventNotify::None => SignalEvent::none(),
            _ => SignalEvent::new(
                value.sigev_value.into(),
                UncheckedSignal::new(value.sigev_signo as u64).try_into()?,
                notify,
            ),
        })
    }
}

#[derive(Debug, PartialEq)]
/// Specifies how notification is to be performed.
pub enum SignalEventNotify {
    /// Notify the process by sending the signal specified in `SignalInfo::Signal`.
    Signal,
    /// Don't do anything when the event occurs.
    None,
    /// Notify the process by invoking the `function` as if it were the start function of
    /// a new thread.
    Thread { function: UserAddress, attribute: UserAddress },
    /// Similar to `SignalNotify::Signal`, but the signal is targeted at the thread ID.
    ThreadId(tid_t),
}

impl From<SignalEventNotify> for i32 {
    fn from(value: SignalEventNotify) -> Self {
        match value {
            SignalEventNotify::Signal => SIGEV_SIGNAL as i32,
            SignalEventNotify::None => SIGEV_NONE as i32,
            SignalEventNotify::Thread { .. } => SIGEV_THREAD as i32,
            SignalEventNotify::ThreadId(_) => SIGEV_THREAD_ID as i32,
        }
    }
}

/// Data passed with signal event notification.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub struct SignalEventValue(pub u64);

impl From<sigval_t> for SignalEventValue {
    fn from(value: sigval_t) -> Self {
        SignalEventValue(zerocopy::transmute!(value))
    }
}

impl From<SignalEventValue> for sigval_t {
    fn from(value: SignalEventValue) -> Self {
        Self { _bindgen_opaque_blob: zerocopy::transmute!(value.0) }
    }
}

#[cfg(not(feature = "debug_and_trace_logs_enabled"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignalSource {}

#[cfg(not(feature = "debug_and_trace_logs_enabled"))]
impl SignalSource {
    pub fn capture() -> Self {
        Self {}
    }
}

#[cfg(feature = "debug_and_trace_logs_enabled")]
#[derive(Clone, PartialEq, Eq)]
pub struct SignalSource {
    location: &'static std::panic::Location<'static>,
    task: String,
}

#[cfg(feature = "debug_and_trace_logs_enabled")]
impl std::fmt::Debug for SignalSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignalSource")
            .field("location", &format_args!("{}", self.location))
            .field("task", &self.task)
            .finish()
    }
}

#[cfg(feature = "debug_and_trace_logs_enabled")]
impl SignalSource {
    #[track_caller]
    pub fn capture() -> Self {
        let location = std::panic::Location::caller();
        let task = starnix_logging::with_current_task_info(|info| info.to_string());
        Self { location, task }
    }
}

/// The generic options for both waitid and wait4.
#[derive(Debug)]
pub struct WaitingOptions {
    /// Wait for a process that has exited.
    pub wait_for_exited: bool,
    /// Wait for a process in the stop state.
    pub wait_for_stopped: bool,
    /// Wait for a process that was continued.
    pub wait_for_continued: bool,
    /// Do not block if no child has exited.
    pub wnohang: bool,
    /// Block the wait until a process matches.
    pub block: bool,
    /// Do not clear the waitable state.
    pub keep_waitable_state: bool,
    /// Wait for all children processes.
    pub wait_for_all: bool,
    /// Wait for children who deliver no signal or a signal other than SIGCHLD, ignored if wait_for_all is true
    pub wait_for_clone: bool,
}

impl WaitingOptions {
    fn new(options: u32) -> Self {
        const_assert_eq!(WUNTRACED, WSTOPPED);
        if options & __WNOTHREAD != 0 {
            track_stub!(TODO("https://fxbug.dev/509926462"), "wait options wnothread");
        }
        Self {
            wait_for_exited: options & WEXITED > 0,
            wait_for_stopped: options & WSTOPPED > 0,
            wait_for_continued: options & WCONTINUED > 0,
            wnohang: options & WNOHANG > 0,
            block: options & WNOHANG == 0,
            keep_waitable_state: options & WNOWAIT > 0,
            wait_for_all: options & __WALL > 0,
            wait_for_clone: options & __WCLONE > 0,
        }
    }

    /// Build a `WaitingOptions` from the waiting flags of waitid.
    pub fn new_for_waitid(options: u32) -> Result<Self, Errno> {
        if options & !(__WCLONE | __WALL | WNOHANG | WNOWAIT | WSTOPPED | WEXITED | WCONTINUED) != 0
        {
            track_stub!(TODO("https://fxbug.dev/322874788"), "waitid options", options);
            return error!(EINVAL);
        }
        if options & (WEXITED | WSTOPPED | WCONTINUED) == 0 {
            return error!(EINVAL);
        }
        Ok(Self::new(options))
    }

    /// Build a `WaitingOptions` from the waiting flags of wait4.
    pub fn new_for_wait4(options: u32) -> Result<Self, Errno> {
        if options & !(__WCLONE | __WNOTHREAD | __WALL | WNOHANG | WUNTRACED | WCONTINUED) != 0 {
            track_stub!(TODO("https://fxbug.dev/322874017"), "wait4 options", options);
            return error!(EINVAL);
        }
        Ok(Self::new(options | WEXITED))
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::task::{PidEntry, Waiter};
    use starnix_uapi::signals::{SIGCHLD, SIGPWR, SIGUSR1, SIGUSR2};
    use starnix_uapi::{CLD_EXITED, SA_NOCLDWAIT, SA_RESTART};

    #[test]
    fn test_signal_event_value_conversion() {
        for value in
            [0, u64::MAX, 0x0123_4567_89ab_cdef].into_iter().chain((0..64).map(|bit| 1u64 << bit))
        {
            let native: sigval_t = SignalEventValue(value).into();
            assert_eq!(native.as_bytes(), value.to_ne_bytes());
            assert_eq!(SignalEventValue::from(native), SignalEventValue(value));
        }
    }

    #[::fuchsia::test]
    fn test_signal() {
        assert!(Signal::try_from(UncheckedSignal::from(0)).is_err());
        assert!(Signal::try_from(UncheckedSignal::from(1)).is_ok());
        assert!(Signal::try_from(UncheckedSignal::from(Signal::NUM_SIGNALS)).is_ok());
        assert!(Signal::try_from(UncheckedSignal::from(Signal::NUM_SIGNALS + 1)).is_err());
        assert!(!SIGCHLD.is_real_time());
        assert!(
            Signal::try_from(UncheckedSignal::from(uapi::SIGRTMIN + 12)).unwrap().is_real_time()
        );
        assert_eq!(format!("{SIGPWR}"), "SIGPWR(30)");
        assert_eq!(
            format!("{}", Signal::try_from(UncheckedSignal::from(uapi::SIGRTMIN + 10)).unwrap()),
            "SIGRTMIN+10(42)"
        );
    }

    #[::fuchsia::test]
    fn test_ignored_and_caught() {
        let actions = SignalActions::default();
        assert_eq!(actions.ignored_and_caught(), (SigSet::default(), SigSet::default()));

        // The highest signal number checks the top bit of the mask.
        let last_signal = Signal::try_from(UncheckedSignal::from(Signal::NUM_SIGNALS)).unwrap();
        actions.set(SIGPWR, sigaction_t { sa_handler: SIG_IGN, ..sigaction_t::default() });
        actions.set(last_signal, sigaction_t { sa_handler: SIG_IGN, ..sigaction_t::default() });
        actions.set(
            SIGCHLD,
            sigaction_t { sa_handler: uaddr { addr: 0xDEADBEEF }, ..sigaction_t::default() },
        );
        // An explicit `SIG_DFL` action is neither ignored nor caught.
        actions.set(SIGUSR1, sigaction_t { sa_handler: SIG_DFL, ..sigaction_t::default() });

        let (ignored, caught) = actions.ignored_and_caught();
        // Signal N maps to bit N - 1, as in the `SigIgn` and `SigCgt` lines of Linux procfs.
        assert_eq!(ignored, SigSet((1 << (SIGPWR.number() - 1)) | (1 << 63)));
        assert_eq!(caught, SigSet(1 << (SIGCHLD.number() - 1)));
    }

    #[::fuchsia::test]
    fn test_fork_for_exec() {
        let actions = SignalActions::default();
        let caught = sigaction_t {
            sa_handler: uaddr { addr: 0x1234 },
            sa_flags: SA_RESTART as u64,
            sa_mask: SigSet::from(SIGUSR2).into(),
            #[cfg(not(target_arch = "riscv64"))]
            sa_restorer: uaddr { addr: 0x5678 },
            ..sigaction_t::default()
        };
        let ignored = sigaction_t {
            sa_handler: SIG_IGN,
            sa_flags: SA_RESTART as u64,
            sa_mask: SigSet::from(SIGUSR1).into(),
            #[cfg(not(target_arch = "riscv64"))]
            sa_restorer: uaddr { addr: 0x9abc },
            ..sigaction_t::default()
        };
        let default_with_flags = sigaction_t {
            sa_handler: SIG_DFL,
            sa_flags: SA_NOCLDWAIT as u64,
            sa_mask: SigSet::from(SIGUSR1).into(),
            ..sigaction_t::default()
        };
        actions.set(SIGUSR1, caught);
        actions.set(SIGUSR2, ignored);
        actions.set(SIGCHLD, default_with_flags);

        let forked = actions.fork_for_exec();
        assert!(!Arc::ptr_eq(&actions, &forked));

        // Original table must remain untouched.
        assert_eq!(actions.get(SIGUSR1).as_bytes(), caught.as_bytes());
        assert_eq!(actions.get(SIGUSR2).as_bytes(), ignored.as_bytes());
        assert_eq!(actions.get(SIGCHLD).as_bytes(), default_with_flags.as_bytes());

        // Caught and default signals reset to default with all other fields cleared; `SIG_IGN` is
        // preserved with all other fields cleared.
        assert_eq!(forked.get(SIGUSR1).as_bytes(), sigaction_t::default().as_bytes());
        assert_eq!(
            forked.get(SIGUSR2).as_bytes(),
            sigaction_t { sa_handler: SIG_IGN, ..sigaction_t::default() }.as_bytes()
        );
        assert_eq!(forked.get(SIGCHLD).as_bytes(), sigaction_t::default().as_bytes());

        // Subsequent mutations to either table must remain isolated.
        actions.set(SIGUSR1, sigaction_t { sa_handler: SIG_IGN, ..sigaction_t::default() });
        assert_eq!(forked.get(SIGUSR1).sa_handler, SIG_DFL);
    }

    #[::fuchsia::test]
    fn test_siginfo_bytes() {
        let mut sigchld_bytes =
            vec![17, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 123, 0, 0, 0, 200, 1, 0, 0, 2];
        sigchld_bytes.resize(std::mem::size_of::<uapi::siginfo_t>(), 0);
        assert_eq!(
            &SignalInfo::with_detail(
                SIGCHLD,
                CLD_EXITED as i32,
                SignalDetail::SIGCHLD { pid: PidEntry::new_for_test(123), uid: 456, status: 2 }
            )
            .as_siginfo_bytes()
            .expect("as_siginfo_bytes"),
            sigchld_bytes.as_slice()
        );
    }

    #[::fuchsia::test]
    fn test_signal_state_reset_to_default_in_place_preserves_signal_wait() {
        let mut signals = SignalState::default();
        let wait_key = signals.signal_wait.key();

        signals.alt_stack = Some(sigaltstack { ss_size: 4096, ..Default::default() });
        signals.set_mask(SigSet::from(SIGUSR2));
        signals.set_temporary_mask(SigSet::from(SIGUSR1));
        assert!(signals.enqueue(SignalInfo::kernel(SIGUSR1)));
        let rt_signal = Signal::try_from(UncheckedSignal::from(uapi::SIGRTMIN)).unwrap();
        assert!(signals.enqueue(SignalInfo::kernel(rt_signal)));

        let waiter = Waiter::new();
        let _canceler = signals.signal_wait.wait_async(&waiter);
        assert_eq!(signals.signal_wait.len(), 1);
        assert_eq!(waiter.wait_queues_len(), 1);

        assert!(!signals.is_default());
        signals.reset_to_default();

        assert!(signals.is_default());
        assert_eq!(signals.signal_wait.key(), wait_key);
        assert!(signals.alt_stack.is_none());
        assert_eq!(signals.mask(), SigSet::default());
        assert_eq!(signals.saved_mask(), None);
        assert!(signals.is_empty());
        assert_eq!(signals.pending(), SigSet::default());
        assert_eq!(signals.signal_wait.len(), 1);
        assert_eq!(waiter.wait_queues_len(), 1);

        // Enqueuing after reset wakes the existing waiter registered on `signal_wait`.
        assert!(signals.enqueue(SignalInfo::kernel(SIGUSR2)));
        assert_eq!(waiter.wait_queues_len(), 0);
        assert!(signals.signal_wait.is_empty());
    }
}
