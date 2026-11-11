// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{
    ExclusiveLockPolicy, LockPolicy, LockToken, RawAssertHeldLock, RawLock, RawUntrackedIrqLock,
    RawUntrackedLock, RawUntrackedStatefulLock, TryLockPolicy,
};
use core::marker::{PhantomData, PhantomPinned};
use core::pin::Pin;
use core::ptr::addr_of_mut;
use lockdep::LockClass;
use pin_init::{PinInit, pin_data, pin_init, pin_init_from_closure, pinned_drop};

/// A safe, Zircon-compatible mutual exclusion lock supporting compile-time order validation.
///
/// `KMutex` wraps a platform-specific `RawLock` abstraction. It is pinned in memory to support FFI
/// loop-detector active list registrations safely under the lock class `Class`.
#[repr(transparent)] // Ensure KMutex has the same layout as the underlying RawLock M.
#[pin_data]
pub struct KMutex<Class: LockClass, M> {
    #[pin]
    mutex: M,
    _marker: PhantomData<Class>,
}

impl<Class: LockClass, M> KMutex<Class, M> {
    /// Create a new KMutex with a pre-initialized raw lock.
    pub const fn new(mutex: M) -> Self {
        Self { mutex, _marker: PhantomData }
    }
}

impl<Class: LockClass, M: RawLock> KMutex<Class, M> {
    /// Safe dynamic initialization of the validation lock inside pin context.
    pub fn init() -> impl PinInit<Self, core::convert::Infallible> {
        pin_init!(Self {
            // SAFETY: `Self::class_id()` is either null or a valid static `LockClassId`.
            mutex <- unsafe { M::init(Self::class_id()) },
            _marker: PhantomData,
        })
    }

    /// Acquires the lock, using the default policy, and registers the active loop node.
    #[inline]
    pub fn lock(&self) -> impl PinInit<KMutexGuard<'_, Class, M>, core::convert::Infallible>
    where
        <M as RawLock>::DefaultPolicy: ExclusiveLockPolicy<M, AcquireArgs = ()>,
    {
        KMutexGuard::new(self)
    }

    /// Acquires the lock with arguments, using the default policy, and registers the active loop
    /// node.
    #[inline]
    pub fn lock_with(
        &self,
        args: <<M as RawLock>::DefaultPolicy as LockPolicy<M>>::AcquireArgs,
    ) -> impl PinInit<KMutexGuard<'_, Class, M>, core::convert::Infallible> {
        KMutexGuard::new_with_args(self, args)
    }

    /// Acquires the lock, using the specified policy, and registers the active loop node.
    #[inline]
    pub fn lock_policy<P: ExclusiveLockPolicy<M, AcquireArgs = ()>>(
        &self,
    ) -> impl PinInit<KMutexGuard<'_, Class, M, P>, core::convert::Infallible> {
        KMutexGuard::new(self)
    }

    /// Acquires the lock with arguments, using the specified policy, and registers the active loop
    /// node.
    #[inline]
    pub fn lock_policy_with<P: ExclusiveLockPolicy<M>>(
        &self,
        args: P::AcquireArgs,
    ) -> impl PinInit<KMutexGuard<'_, Class, M, P>, core::convert::Infallible> {
        KMutexGuard::new_with_args(self, args)
    }

    /// Acquires this lock and aliases it with `alias`, returning a guard that proves ownership
    /// of both `Class` and `AliasClass`.
    #[inline]
    pub fn aliased_lock<'a, AliasClass: LockClass, M2: RawLock>(
        &'a self,
        alias: &'a KMutex<AliasClass, M2>,
    ) -> impl PinInit<KMutexAliasedGuard<'a, Class, AliasClass, M, M2>, core::convert::Infallible>
    where
        <M as RawLock>::DefaultPolicy: ExclusiveLockPolicy<M, AcquireArgs = ()>,
    {
        KMutexAliasedGuard::new(self, alias)
    }

    /// Acquires this lock with arguments and aliases it with `alias`, returning a guard that proves
    /// ownership of both `Class` and `AliasClass`.
    #[inline]
    pub fn aliased_lock_with<'a, AliasClass: LockClass, M2: RawLock>(
        &'a self,
        alias: &'a KMutex<AliasClass, M2>,
        args: <<M as RawLock>::DefaultPolicy as LockPolicy<M>>::AcquireArgs,
    ) -> impl PinInit<KMutexAliasedGuard<'a, Class, AliasClass, M, M2>, core::convert::Infallible>
    {
        KMutexAliasedGuard::new_with_args(self, alias, args)
    }

    /// Acquires this lock with policy `P` and aliases it with `alias`.
    #[inline]
    pub fn aliased_lock_policy<
        'a,
        AliasClass: LockClass,
        M2: RawLock,
        P: ExclusiveLockPolicy<M, AcquireArgs = ()>,
    >(
        &'a self,
        alias: &'a KMutex<AliasClass, M2>,
    ) -> impl PinInit<KMutexAliasedGuard<'a, Class, AliasClass, M, M2, P>, core::convert::Infallible>
    {
        KMutexAliasedGuard::new(self, alias)
    }

    /// Acquires this lock with policy `P` and arguments and aliases it with `alias`.
    #[inline]
    pub fn aliased_lock_policy_with<
        'a,
        AliasClass: LockClass,
        M2: RawLock,
        P: ExclusiveLockPolicy<M>,
    >(
        &'a self,
        alias: &'a KMutex<AliasClass, M2>,
        args: P::AcquireArgs,
    ) -> impl PinInit<KMutexAliasedGuard<'a, Class, AliasClass, M, M2, P>, core::convert::Infallible>
    {
        KMutexAliasedGuard::new_with_args(self, alias, args)
    }

    /// Acquires multiple locks of the same class and type in ascending memory address order,
    /// using the default policy.
    #[inline]
    pub fn lock_multiple<'a, const N: usize>(
        locks: [&'a Self; N],
    ) -> impl PinInit<KMutexGuardMultiple<'a, N, Class, M>, core::convert::Infallible>
    where
        <M as RawLock>::DefaultPolicy: ExclusiveLockPolicy<M, AcquireArgs = ()>,
    {
        KMutexGuardMultiple::new(locks)
    }

    /// Acquires multiple locks of the same class and type in ascending memory address order with
    /// arguments, using the default policy.
    #[inline]
    pub fn lock_multiple_with<'a, const N: usize>(
        locks: [&'a Self; N],
        args: <<M as RawLock>::DefaultPolicy as LockPolicy<M>>::AcquireArgs,
    ) -> impl PinInit<KMutexGuardMultiple<'a, N, Class, M>, core::convert::Infallible> {
        KMutexGuardMultiple::new_with_args(locks, args)
    }

    /// Acquires multiple locks of the same class and type in ascending memory address order,
    /// using policy `P`.
    #[inline]
    pub fn lock_multiple_policy<'a, const N: usize, P: ExclusiveLockPolicy<M, AcquireArgs = ()>>(
        locks: [&'a Self; N],
    ) -> impl PinInit<KMutexGuardMultiple<'a, N, Class, M, P>, core::convert::Infallible> {
        KMutexGuardMultiple::new(locks)
    }

    /// Acquires multiple locks of the same class and type in ascending memory address order with
    /// policy `P` and arguments.
    #[inline]
    pub fn lock_multiple_policy_with<'a, const N: usize, P: ExclusiveLockPolicy<M>>(
        locks: [&'a Self; N],
        args: P::AcquireArgs,
    ) -> impl PinInit<KMutexGuardMultiple<'a, N, Class, M, P>, core::convert::Infallible> {
        KMutexGuardMultiple::new_with_args(locks, args)
    }

    /// Returns a reference to the underlying raw lock.
    #[inline]
    pub fn raw_mutex(&self) -> &M {
        &self.mutex
    }

    const fn class_id() -> *const core::ffi::c_void {
        if cfg!(any(feature = "lock_dep", feature = "lock_metadata_only")) {
            Class::ID
        } else {
            core::ptr::null()
        }
    }
}

impl<Class: LockClass, M: RawAssertHeldLock> KMutex<Class, M> {
    /// Asserts (in debug builds) that this lock is held by the caller and returns a [`LockToken`]
    /// witnessing ownership of `Class`, mirroring C++ `AssertHeld() TA_ASSERT()`.
    ///
    /// # Safety
    ///
    /// - This lock must currently be exclusively held by the caller, satisfying any platform
    ///   preconditions of [`M::assert_held`](RawAssertHeldLock::assert_held) (such as interrupts
    ///   being disabled for a spinlock).
    /// - The returned [`LockToken`] must not outlive that lock acquisition.
    /// - Uses of the returned [`LockToken`] must not overlap any conflicting borrows (shared or
    ///   mutable) derived from another [`LockToken`] or guard for `Class` on the same guarded
    ///   instance (in particular, if used mutably, no other shared or mutable borrows of data
    ///   guarded by `Class` on that instance may be live).
    #[inline]
    pub unsafe fn assert_held(&self) -> LockToken<'_, Class> {
        self.mutex.assert_held();
        // SAFETY: The caller guarantees that this lock is exclusively held, that the returned
        // token will not outlive that acquisition, and that uses of the token will not overlap any
        // conflicting shared or mutable borrows for `Class` on the same guarded instance.
        unsafe { LockToken::new() }
    }
}

impl<Class: LockClass, M: RawUntrackedLock> KMutex<Class, M> {
    /// Releases the underlying untracked lock without restoring interrupt state, consuming `token`
    /// (`TA_REL()`).
    ///
    /// # Safety
    ///
    /// - This lock must currently be exclusively held by the caller via a non-interrupt-saving
    ///   acquisition that `token` witnesses, satisfying any platform preconditions of
    ///   [`M::release`](RawUntrackedLock::release) (such as interrupts being disabled for a
    ///   spinlock).
    /// - No borrows of data guarded by this acquisition (derived from `token` or any other
    ///   [`LockToken`]) may remain live.
    /// - The allocation backing `self` must remain live until this call returns (see
    ///   [`RawUntrackedLock::release`]).
    #[inline]
    pub unsafe fn release(&self, token: LockToken<'_, Class>) {
        let _ = token;
        // SAFETY: The caller guarantees that this lock is held exclusively with any platform
        // preconditions satisfied, that no borrows of data guarded by this acquisition remain
        // live, and that `self` stays live until the call returns.
        unsafe {
            self.mutex.release();
        }
    }
}

impl<Class: LockClass, M: RawUntrackedIrqLock> KMutex<Class, M> {
    /// Releases the underlying untracked lock and restores saved interrupt state `state`, consuming
    /// `token` (`TA_REL()`).
    ///
    /// # Safety
    ///
    /// - This lock must currently be exclusively held by the caller via an interrupt-saving
    ///   acquisition that produced `state`, and `token` must witness that acquisition.
    /// - No borrows of data guarded by this acquisition (derived from `token` or any other
    ///   [`LockToken`]) may remain live.
    /// - The allocation backing `self` must remain live until this call returns (see
    ///   [`RawUntrackedIrqLock::release_irq_restore`]).
    #[inline]
    pub unsafe fn release_irq_restore(
        &self,
        state: M::InterruptState,
        token: LockToken<'_, Class>,
    ) {
        let _ = token;
        // SAFETY: The caller guarantees that this lock is held with saved interrupt state `state`,
        // that no borrows of data guarded by this acquisition remain live, and that `self` stays
        // live until the call returns.
        unsafe {
            self.mutex.release_irq_restore(state);
        }
    }
}

impl<Class: LockClass, M: RawUntrackedStatefulLock> KMutex<Class, M> {
    /// Releases the underlying untracked lock with per-acquisition `state`, consuming `token`
    /// (`TA_REL()`).
    ///
    /// # Safety
    ///
    /// - This lock must currently be exclusively held by the caller via an acquisition that
    ///   produced `state`, and `token` must witness that acquisition, satisfying any platform
    ///   preconditions of [`M::release_with`](RawUntrackedStatefulLock::release_with).
    /// - No borrows of data guarded by this acquisition (derived from `token` or any other
    ///   [`LockToken`]) may remain live.
    /// - The allocation backing `self` must remain live until this call returns (see
    ///   [`RawUntrackedStatefulLock::release_with`]).
    #[inline]
    pub unsafe fn release_with(&self, state: M::State, token: LockToken<'_, Class>) {
        let _ = token;
        // SAFETY: The caller guarantees that this lock is held with `state` and any platform
        // preconditions satisfied, that no borrows of data guarded by this acquisition remain
        // live, and that `self` stays live until the call returns.
        unsafe {
            self.mutex.release_with(state);
        }
    }
}

impl<Class: LockClass, M> core::fmt::Debug for KMutex<Class, M> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("KMutex").field("class", &core::any::type_name::<Class>()).finish()
    }
}

/// A validation guard representing exclusive lock ownership and active list participation.
///
/// The guard is pinned in memory to ensure that its `state` remains safe and valid
/// inside the C++ loop detector active thread list.
#[repr(C)]
pub struct KMutexGuard<
    'a,
    Class: LockClass,
    M: RawLock,
    P: ExclusiveLockPolicy<M> = <M as RawLock>::DefaultPolicy,
> {
    mutex: Option<&'a KMutex<Class, M>>,

    state: P::GuardState,

    token: LockToken<'a, Class>,

    _pin: PhantomPinned,
}

impl<'a, Class: LockClass, M: RawLock, P: ExclusiveLockPolicy<M>> KMutexGuard<'a, Class, M, P> {
    /// Creates a new stack-pinned validation guard initialization block.
    #[inline(always)]
    pub fn new(mutex: &'a KMutex<Class, M>) -> impl PinInit<Self, core::convert::Infallible>
    where
        P: ExclusiveLockPolicy<M, AcquireArgs = ()>,
    {
        Self::new_with_args(mutex, ())
    }

    /// Creates a new stack-pinned validation guard initialization block with policy acquire
    /// arguments.
    #[inline(always)]
    pub fn new_with_args(
        mutex: &'a KMutex<Class, M>,
        args: P::AcquireArgs,
    ) -> impl PinInit<Self, core::convert::Infallible> {
        const {
            lockdep::validate_lock_flags(Class::FLAGS);
            assert!(
                !P::EXTERNAL_ORDER || (Class::FLAGS & lockdep::LOCK_FLAGS_NESTABLE) != 0,
                "Externally ordered lock policies require a nestable lock class"
            );
        }
        KMutexGuardInit { mutex, args, _policy: PhantomData }
    }

    /// Initializes an uninitialized pinned `this` slot in place.
    ///
    /// # Safety
    ///
    /// `this` must be valid for writes of `Self`, properly aligned, and pinned in memory until its
    /// destructor completes.
    #[inline(always)]
    unsafe fn init_slot(
        this: *mut Self,
        mutex: &'a KMutex<Class, M>,
        args: P::AcquireArgs,
    ) -> Result<(), core::convert::Infallible> {
        // SAFETY: `this` is valid for writes and properly aligned per `# Safety`, so each field
        // projection is valid and non-overlapping. `acquire` is called with `&mut *state_addr`
        // pinned in place, after which the mutex is held for `'a`, justifying `LockToken::new`.
        unsafe {
            let mutex_addr = addr_of_mut!((*this).mutex);
            core::ptr::write(mutex_addr, Some(mutex));

            let state_addr = addr_of_mut!((*this).state);
            core::ptr::write(state_addr, P::GuardState::default());

            P::acquire(&mutex.mutex, &mut *state_addr, args);

            let token_addr = addr_of_mut!((*this).token);
            core::ptr::write(token_addr, LockToken::new());

            let pin_addr = addr_of_mut!((*this)._pin);
            core::ptr::write(pin_addr, PhantomPinned);
        }

        Ok(())
    }

    /// Attempts to create a new stack-pinned validation guard without blocking.
    ///
    /// # Errors
    ///
    /// Returns `Err(())` if the lock cannot be immediately acquired.
    #[inline(always)]
    pub fn try_new(mutex: &'a KMutex<Class, M>) -> impl PinInit<Self, ()>
    where
        P: TryLockPolicy<M, AcquireArgs = ()>,
    {
        Self::try_new_with_args(mutex, ())
    }

    /// Attempts to create a new stack-pinned validation guard with policy acquire arguments
    /// without blocking.
    ///
    /// # Errors
    ///
    /// Returns `Err(())` if the lock cannot be immediately acquired.
    #[inline(always)]
    pub fn try_new_with_args(
        mutex: &'a KMutex<Class, M>,
        args: P::AcquireArgs,
    ) -> impl PinInit<Self, ()>
    where
        P: TryLockPolicy<M>,
    {
        const {
            lockdep::validate_lock_flags(Class::FLAGS);
            assert!(
                !P::EXTERNAL_ORDER || (Class::FLAGS & lockdep::LOCK_FLAGS_NESTABLE) != 0,
                "Externally ordered lock policies require a nestable lock class"
            );
        }

        KMutexGuardTryInit { mutex, args, _policy: PhantomData }
    }

    /// Attempts to initialize an uninitialized pinned `this` slot in place without blocking.
    ///
    /// # Safety
    ///
    /// `this` must be valid for writes of `Self`, properly aligned, and pinned in memory until its
    /// destructor completes if `Ok(())` is returned.
    #[inline(always)]
    unsafe fn try_init_slot(
        this: *mut Self,
        mutex: &'a KMutex<Class, M>,
        args: P::AcquireArgs,
    ) -> Result<(), ()>
    where
        P: TryLockPolicy<M>,
    {
        // SAFETY: `this` is valid for writes and properly aligned per `# Safety`. If `try_acquire`
        // fails, `state_addr` is dropped in place before returning `Err(())` with no other fields
        // initialized; otherwise every field is initialized and the mutex is held for `'a`.
        unsafe {
            let state_addr = addr_of_mut!((*this).state);
            core::ptr::write(state_addr, P::GuardState::default());

            if !P::try_acquire(&mutex.mutex, &mut *state_addr, args) {
                core::ptr::drop_in_place(state_addr);
                return Err(());
            }

            let mutex_addr = addr_of_mut!((*this).mutex);
            core::ptr::write(mutex_addr, Some(mutex));

            let token_addr = addr_of_mut!((*this).token);
            core::ptr::write(token_addr, LockToken::new());

            let pin_addr = addr_of_mut!((*this)._pin);
            core::ptr::write(pin_addr, PhantomPinned);
        }

        Ok(())
    }

    /// Returns a shared reference to the lock proof `LockToken`.
    #[inline]
    pub fn token(&self) -> &LockToken<'a, Class> {
        assert!(self.mutex.is_some(), "cannot access token of a released KMutexGuard");
        &self.token
    }

    /// Returns a mutable reference to the lock proof `LockToken` inside this pinned projection.
    #[inline]
    pub fn token_mut(self: Pin<&mut Self>) -> &mut LockToken<'a, Class> {
        // SAFETY: Modifying the non-pinned raw `token` field does not violate pinning invariants
        // since the token has no drop logic or pointer-location sensitivity.
        let me = unsafe { self.get_unchecked_mut() };
        assert!(me.mutex.is_some(), "cannot access token of a released KMutexGuard");
        &mut me.token
    }

    /// # Safety
    ///
    /// The guard has not been released.
    #[inline]
    pub unsafe fn token_unchecked(&self) -> &LockToken<'a, Class> {
        debug_assert!(self.mutex.is_some(), "cannot access token of a released KMutexGuard");
        &self.token
    }

    /// # Safety
    ///
    /// The guard has not been released.
    #[inline]
    pub unsafe fn token_mut_unchecked(self: Pin<&mut Self>) -> &mut LockToken<'a, Class> {
        // SAFETY: Modifying the non-pinned raw `token` field does not violate pinning invariants
        // since the token has no drop logic or pointer-location sensitivity.
        let me = unsafe { self.get_unchecked_mut() };
        debug_assert!(me.mutex.is_some(), "cannot access token of a released KMutexGuard");
        &mut me.token
    }

    /// Returns true if this guard currently holds the given `target` mutex instance.
    #[inline]
    pub fn is_locked_by(&self, target: &KMutex<Class, M>) -> bool {
        core::mem::size_of::<M>() > 0 && self.mutex.is_some_and(|m| core::ptr::eq(m, target))
    }

    /// Explicitly releases the lock before the guard is dropped.
    ///
    /// If the lock has already been released, this is a no-op.
    #[inline]
    pub fn release(self: Pin<&mut Self>) {
        // SAFETY: `state` is pinned on the stack and valid.
        unsafe {
            let me = self.get_unchecked_mut();
            if let Some(mutex) = me.mutex.take() {
                P::release(&mutex.mutex, &mut me.state);
            }
        }
    }

    /// Temporarily releases the lock before executing the given callable `f` and then
    /// re-acquires the lock.
    #[inline]
    pub fn call_unlocked<R, F: FnOnce() -> R>(self: Pin<&mut Self>, f: F) -> R {
        // SAFETY: `state` is pinned on the stack and valid.
        unsafe {
            let me = self.get_unchecked_mut();
            let mutex = me.mutex.expect("cannot call_unlocked on a released KMutexGuard");
            P::release(&mutex.mutex, &mut me.state);
            let result = f();
            P::reacquire(&mutex.mutex, &mut me.state);
            result
        }
    }

    /// Calls a closure while temporarily disabling lockdep tracking for the lock held by this
    /// guard.
    #[inline]
    pub fn call_untracked<R, F: FnOnce(&mut LockToken<'a, Class>) -> R>(
        self: Pin<&mut Self>,
        f: F,
    ) -> R {
        // SAFETY: `state` is pinned on the stack and valid.
        unsafe {
            let me = self.get_unchecked_mut();
            let mutex = me.mutex.expect("cannot call_untracked on a released KMutexGuard");
            P::untrack(&mutex.mutex, &mut me.state);
            let result = f(&mut me.token);
            P::retrack(&mutex.mutex, &mut me.state);
            result
        }
    }
}

struct KMutexGuardInit<'a, Class: LockClass, M: RawLock, P: ExclusiveLockPolicy<M>> {
    mutex: &'a KMutex<Class, M>,
    args: P::AcquireArgs,
    _policy: PhantomData<fn() -> P>,
}

// SAFETY: `KMutexGuard::init_slot` initializes all fields of `KMutexGuard` in place.
unsafe impl<'a, Class: LockClass, M: RawLock, P: ExclusiveLockPolicy<M>>
    PinInit<KMutexGuard<'a, Class, M, P>, core::convert::Infallible>
    for KMutexGuardInit<'a, Class, M, P>
{
    #[inline(always)]
    unsafe fn __pinned_init(
        self,
        slot: *mut KMutexGuard<'a, Class, M, P>,
    ) -> Result<(), core::convert::Infallible> {
        // SAFETY: Forwarded from `PinInit::__pinned_init`.
        unsafe { KMutexGuard::init_slot(slot, self.mutex, self.args) }
    }
}

struct KMutexGuardTryInit<'a, Class: LockClass, M: RawLock, P: TryLockPolicy<M>> {
    mutex: &'a KMutex<Class, M>,
    args: P::AcquireArgs,
    _policy: PhantomData<fn() -> P>,
}

// SAFETY: `KMutexGuard::try_init_slot` initializes all fields of `KMutexGuard` on `Ok(())` and
// drops `state` in place before returning `Err(())` on failure.
unsafe impl<'a, Class: LockClass, M: RawLock, P: TryLockPolicy<M>>
    PinInit<KMutexGuard<'a, Class, M, P>, ()> for KMutexGuardTryInit<'a, Class, M, P>
{
    #[inline(always)]
    unsafe fn __pinned_init(self, slot: *mut KMutexGuard<'a, Class, M, P>) -> Result<(), ()> {
        // SAFETY: Forwarded from `PinInit::__pinned_init`.
        unsafe { KMutexGuard::try_init_slot(slot, self.mutex, self.args) }
    }
}

// Not `#[pin_data(PinnedDrop)]`, whose generated `Drop` is not `#[inline]`.
impl<'a, Class: LockClass, M: RawLock, P: ExclusiveLockPolicy<M>> Drop
    for KMutexGuard<'a, Class, M, P>
{
    #[inline(always)]
    fn drop(&mut self) {
        // SAFETY: A guard is only created pinned, by `new_with_args`, and `self` is not moved
        // after it is dropped.
        unsafe { Pin::new_unchecked(self) }.release();
    }
}

/// Guards simultaneous acquisitions of multiple locks of the same class and type.
///
/// Locks are automatically sorted in-place by ascending memory address before acquisition to
/// preserve the intra-class ordering invariant and prevent AB/BA deadlocks, matching C++
/// `lockdep::GuardMultiple`.
///
/// Unlike `GuardMultiple`, which passes each lock's address to lockdep as its order, every lock
/// is currently acquired with lockdep order 0, so lockdep does not validate the address ordering
/// itself and, for `N > 1`, a tracked lock class must be `LOCK_FLAGS_MULTI_ACQUIRE` for the
/// second acquisition not to be reported as an invalid re-acquisition. This is not checked at
/// compile time because untracked classes (and `N <= 1`) are unaffected.
///
/// TODO: Pass the physical lock address as the lockdep order like C++ `GuardMultiple`, which
/// removes the `LOCK_FLAGS_MULTI_ACQUIRE` requirement and lets lockdep validate the ordering.
///
/// Nestable lock classes and externally ordered policies are rejected at compile time. The check
/// is against [`LockClass::FLAGS`], i.e. the member's flags as well as the raw lock type's, where
/// C++ `GuardMultiple` only inspects the lock type's flags.
#[repr(C)]
#[pin_data(PinnedDrop)]
pub struct KMutexGuardMultiple<
    'a,
    const N: usize,
    Class: LockClass,
    M: RawLock,
    P: ExclusiveLockPolicy<M> = <M as RawLock>::DefaultPolicy,
> {
    mutexes: [Option<&'a KMutex<Class, M>>; N],

    #[pin]
    states: [P::GuardState; N],

    tokens: [LockToken<'a, Class>; N],
}

impl<'a, const N: usize, Class: LockClass, M: RawLock, P: ExclusiveLockPolicy<M>>
    KMutexGuardMultiple<'a, N, Class, M, P>
{
    /// Sorts an array of lock references in-place by ascending memory address using insertion sort,
    /// matching C++ `GuardMultiple::InsertionSortPointers`.
    #[inline]
    fn insertion_sort_locks(locks: &mut [&'a KMutex<Class, M>; N]) {
        let mut i = 1;
        while i < N {
            let x = locks[i];
            let x_addr = x.mutex.as_mut_ptr() as usize;
            let mut j = i;
            while j > 0 && (locks[j - 1].mutex.as_mut_ptr() as usize) > x_addr {
                locks[j] = locks[j - 1];
                j -= 1;
            }
            locks[j] = x;
            i += 1;
        }
    }

    /// Creates a new stack-pinned multi-lock validation guard initialization block.
    pub fn new(locks: [&'a KMutex<Class, M>; N]) -> impl PinInit<Self, core::convert::Infallible>
    where
        P: ExclusiveLockPolicy<M, AcquireArgs = ()>,
    {
        Self::new_with_args(locks, ())
    }

    /// Creates a new stack-pinned multi-lock validation guard initialization block with policy
    /// acquire arguments.
    pub fn new_with_args(
        mut locks: [&'a KMutex<Class, M>; N],
        args: P::AcquireArgs,
    ) -> impl PinInit<Self, core::convert::Infallible> {
        const {
            lockdep::validate_lock_flags(Class::FLAGS);
            // Prevent passing nestable locks to `KMutexGuardMultiple` to avoid inconsistency
            // due to mixing external ordering and address ordering.
            assert!(
                (Class::FLAGS & lockdep::LOCK_FLAGS_NESTABLE) == 0 && !P::EXTERNAL_ORDER,
                "Nestable lock classes and externally ordered policies cannot be used with \
                 KMutexGuardMultiple"
            );
        }
        Self::insertion_sort_locks(&mut locks);
        assert!(
            N <= 1 || core::mem::size_of::<M>() > 0,
            "KMutexGuardMultiple requires physical locks with non-zero size"
        );
        for i in 1..N {
            assert_ne!(
                locks[i - 1].mutex.as_mut_ptr(),
                locks[i].mutex.as_mut_ptr(),
                "KMutexGuardMultiple requires all locks to be distinct instances"
            );
        }
        // SAFETY: The closure initializes all fields of `KMutexGuardMultiple` in-place.
        unsafe {
            pin_init_from_closure(move |this: *mut Self| -> Result<(), core::convert::Infallible> {
                let mutexes_ptr =
                    addr_of_mut!((*this).mutexes) as *mut Option<&'a KMutex<Class, M>>;
                let states_ptr = addr_of_mut!((*this).states) as *mut P::GuardState;

                for (i, lock) in locks.into_iter().enumerate() {
                    core::ptr::write(mutexes_ptr.add(i), Some(lock));
                    let state_addr = states_ptr.add(i);
                    core::ptr::write(state_addr, P::GuardState::default());
                    P::acquire(&lock.mutex, &mut *state_addr, args);
                }

                core::ptr::write(
                    addr_of_mut!((*this).tokens),
                    core::array::from_fn(|_| LockToken::new()),
                );

                Ok(())
            })
        }
    }

    /// Returns shared references to the lock proof tokens.
    #[inline]
    pub fn tokens(&self) -> &[LockToken<'a, Class>; N] {
        assert!(
            N == 0 || self.mutexes[0].is_some(),
            "cannot access tokens of a released KMutexGuardMultiple"
        );
        &self.tokens
    }

    /// Returns mutable references to the lock proof tokens.
    #[inline]
    pub fn tokens_mut(self: Pin<&mut Self>) -> &mut [LockToken<'a, Class>; N] {
        // SAFETY: Modifying the non-pinned `tokens` field does not violate pinning invariants.
        let me = unsafe { self.get_unchecked_mut() };
        assert!(
            N == 0 || me.mutexes[0].is_some(),
            "cannot access tokens of a released KMutexGuardMultiple"
        );
        &mut me.tokens
    }

    /// Explicitly releases all held locks in reverse order before the guard is dropped.
    ///
    /// If the locks have already been released, this is a no-op.
    #[inline]
    pub fn release(self: Pin<&mut Self>) {
        // SAFETY: `states` are pinned on the stack and valid. Locks are released in reverse
        // acquisition order (matching C++ `GuardMultiple` destruction order).
        unsafe {
            let me = self.get_unchecked_mut();
            for i in (0..N).rev() {
                if let Some(mutex) = me.mutexes[i].take() {
                    P::release(&mutex.mutex, &mut me.states[i]);
                }
            }
        }
    }
}

#[pinned_drop]
impl<'a, const N: usize, Class: LockClass, M: RawLock, P: ExclusiveLockPolicy<M>> PinnedDrop
    for KMutexGuardMultiple<'a, N, Class, M, P>
{
    fn drop(self: Pin<&mut Self>) {
        self.release();
    }
}

/// Acquires multiple `KMutex` instances of the same class and type in ascending memory address
/// order, using the default policy.
#[inline]
pub fn guard_multiple<'a, const N: usize, Class: LockClass, M: RawLock>(
    locks: [&'a KMutex<Class, M>; N],
) -> impl PinInit<KMutexGuardMultiple<'a, N, Class, M>, core::convert::Infallible>
where
    <M as RawLock>::DefaultPolicy: ExclusiveLockPolicy<M, AcquireArgs = ()>,
{
    KMutexGuardMultiple::new(locks)
}

/// Acquires multiple `KMutex` instances of the same class and type in ascending memory address
/// order with arguments, using the default policy.
#[inline]
pub fn guard_multiple_with<'a, const N: usize, Class: LockClass, M: RawLock>(
    locks: [&'a KMutex<Class, M>; N],
    args: <<M as RawLock>::DefaultPolicy as LockPolicy<M>>::AcquireArgs,
) -> impl PinInit<KMutexGuardMultiple<'a, N, Class, M>, core::convert::Infallible> {
    KMutexGuardMultiple::new_with_args(locks, args)
}

/// Acquires multiple `KMutex` instances of the same class and type in ascending memory address
/// order, using policy `P`.
#[inline]
pub fn guard_multiple_policy<
    'a,
    const N: usize,
    Class: LockClass,
    M: RawLock,
    P: ExclusiveLockPolicy<M, AcquireArgs = ()>,
>(
    locks: [&'a KMutex<Class, M>; N],
) -> impl PinInit<KMutexGuardMultiple<'a, N, Class, M, P>, core::convert::Infallible> {
    KMutexGuardMultiple::new(locks)
}

/// Acquires multiple `KMutex` instances of the same class and type in ascending memory address
/// order with policy `P` and arguments.
#[inline]
pub fn guard_multiple_policy_with<
    'a,
    const N: usize,
    Class: LockClass,
    M: RawLock,
    P: ExclusiveLockPolicy<M>,
>(
    locks: [&'a KMutex<Class, M>; N],
    args: P::AcquireArgs,
) -> impl PinInit<KMutexGuardMultiple<'a, N, Class, M, P>, core::convert::Infallible> {
    KMutexGuardMultiple::new_with_args(locks, args)
}

/// Type tag to indicate aliased lock acquisition.
pub struct AliasedLock;

/// Acquires an aliased lock on two `KMutex` instances that reference the same underlying lock.
///
/// Only `lock1` is physically acquired, but the resulting guard holds proof tokens for both
/// `Class1` and `Class2`.
#[inline]
pub fn aliased_lock<'a, Class1: LockClass, Class2: LockClass, M1: RawLock, M2: RawLock>(
    lock1: &'a KMutex<Class1, M1>,
    lock2: &'a KMutex<Class2, M2>,
) -> impl PinInit<KMutexAliasedGuard<'a, Class1, Class2, M1, M2>, core::convert::Infallible>
where
    <M1 as RawLock>::DefaultPolicy: ExclusiveLockPolicy<M1, AcquireArgs = ()>,
{
    KMutexAliasedGuard::new(lock1, lock2)
}

/// Acquires an aliased lock with arguments on two `KMutex` instances that reference the same
/// underlying lock.
#[inline]
pub fn aliased_lock_with<'a, Class1: LockClass, Class2: LockClass, M1: RawLock, M2: RawLock>(
    lock1: &'a KMutex<Class1, M1>,
    lock2: &'a KMutex<Class2, M2>,
    args: <<M1 as RawLock>::DefaultPolicy as LockPolicy<M1>>::AcquireArgs,
) -> impl PinInit<KMutexAliasedGuard<'a, Class1, Class2, M1, M2>, core::convert::Infallible> {
    KMutexAliasedGuard::new_with_args(lock1, lock2, args)
}

/// Acquires an aliased lock with a specific policy on two `KMutex` instances that reference the
/// same underlying lock.
#[inline]
pub fn aliased_lock_policy<
    'a,
    Class1: LockClass,
    Class2: LockClass,
    M1: RawLock,
    M2: RawLock,
    P: ExclusiveLockPolicy<M1, AcquireArgs = ()>,
>(
    lock1: &'a KMutex<Class1, M1>,
    lock2: &'a KMutex<Class2, M2>,
) -> impl PinInit<KMutexAliasedGuard<'a, Class1, Class2, M1, M2, P>, core::convert::Infallible> {
    KMutexAliasedGuard::new(lock1, lock2)
}

/// Acquires an aliased lock with a specific policy and arguments on two `KMutex` instances that
/// reference the same underlying lock.
#[inline]
pub fn aliased_lock_policy_with<
    'a,
    Class1: LockClass,
    Class2: LockClass,
    M1: RawLock,
    M2: RawLock,
    P: ExclusiveLockPolicy<M1>,
>(
    lock1: &'a KMutex<Class1, M1>,
    lock2: &'a KMutex<Class2, M2>,
    args: P::AcquireArgs,
) -> impl PinInit<KMutexAliasedGuard<'a, Class1, Class2, M1, M2, P>, core::convert::Infallible> {
    KMutexAliasedGuard::new_with_args(lock1, lock2, args)
}

/// A validation guard representing ownership of two aliased locks simultaneously.
///
/// Only the first lock is physically acquired, but proof tokens for both lock classes (`Class1` and
/// `Class2`) are provided.
#[pin_data]
pub struct KMutexAliasedGuard<
    'a,
    Class1: LockClass,
    Class2: LockClass,
    M1: RawLock,
    M2: RawLock = M1,
    P: ExclusiveLockPolicy<M1> = <M1 as RawLock>::DefaultPolicy,
> {
    #[pin]
    inner: KMutexGuard<'a, Class1, M1, P>,

    token2: LockToken<'a, Class2>,

    _phantom: PhantomData<&'a KMutex<Class2, M2>>,
}

impl<'a, Class1: LockClass, Class2: LockClass, M1: RawLock, M2: RawLock, P: ExclusiveLockPolicy<M1>>
    KMutexAliasedGuard<'a, Class1, Class2, M1, M2, P>
{
    /// Creates a new stack-pinned aliased validation guard initialization block.
    pub fn new(
        lock1: &'a KMutex<Class1, M1>,
        lock2: &'a KMutex<Class2, M2>,
    ) -> impl PinInit<Self, core::convert::Infallible>
    where
        P: ExclusiveLockPolicy<M1, AcquireArgs = ()>,
    {
        Self::new_with_args(lock1, lock2, ())
    }

    /// Creates a new stack-pinned aliased validation guard initialization block with policy acquire
    /// arguments.
    pub fn new_with_args(
        lock1: &'a KMutex<Class1, M1>,
        _lock2: &'a KMutex<Class2, M2>,
        args: P::AcquireArgs,
    ) -> impl PinInit<Self, core::convert::Infallible> {
        const {
            // `Class1` is checked by the inner `KMutexGuard`. `Class2` aliases the same physical
            // lock and must mirror its flags, so it is held to the same requirements (stricter
            // than C++ `Guard(AssertOrderedAliasedLock, ...)`, which only asserts the physical
            // lock's class).
            lockdep::validate_lock_flags(Class2::FLAGS);
            assert!(
                !P::EXTERNAL_ORDER || (Class2::FLAGS & lockdep::LOCK_FLAGS_NESTABLE) != 0,
                "Externally ordered lock policies require a nestable lock class"
            );
        }
        assert!(
            core::mem::size_of::<M1>() > 0 && core::mem::size_of::<M2>() > 0,
            "AliasedLock requires physical locks with non-zero size"
        );
        assert_eq!(
            lock1.mutex.as_mut_ptr(),
            _lock2.mutex.as_mut_ptr(),
            "AliasedLock requires lock1 and lock2 to point to the same physical lock"
        );
        pin_init!(Self {
            inner <- KMutexGuard::new_with_args(lock1, args),
            // SAFETY: `inner` holds the underlying mutex, which is aliased to represent `Class2`.
            token2: unsafe { LockToken::new() },
            _phantom: PhantomData,
        })
    }

    /// Returns shared references to both lock proof tokens `(Class1, Class2)`.
    #[inline]
    pub fn tokens(&self) -> (&LockToken<'a, Class1>, &LockToken<'a, Class2>) {
        (self.inner.token(), &self.token2)
    }

    /// Returns simultaneous mutable references to both proof tokens `(Class1, Class2)`.
    ///
    /// # Safety
    ///
    /// Both returned tokens are backed by a single physical lock acquisition. The caller must
    /// ensure that the two mutable tokens are not used to obtain aliasing mutable references to
    /// the same `KCell` or `KOnceCell` (for example, by passing both tokens to `guard_<lock>_mut`
    /// on the same struct instance).
    #[inline]
    pub unsafe fn tokens_mut(
        self: Pin<&mut Self>,
    ) -> (&mut LockToken<'a, Class1>, &mut LockToken<'a, Class2>) {
        // SAFETY: `get_unchecked_mut` and `Pin::new_unchecked` project the pinned `inner` field.
        let (inner_pin, token2) = unsafe {
            let me = self.get_unchecked_mut();
            (Pin::new_unchecked(&mut me.inner), &mut me.token2)
        };
        (inner_pin.token_mut(), token2)
    }

    /// Returns a shared reference to the primary lock proof token (`Class1`).
    #[inline]
    pub fn token(&self) -> &LockToken<'a, Class1> {
        self.inner.token()
    }

    /// Returns a mutable reference to the primary lock proof token (`Class1`).
    #[inline]
    pub fn token_mut(self: Pin<&mut Self>) -> &mut LockToken<'a, Class1> {
        self.inner_guard().token_mut()
    }

    /// Returns a pinned mutable reference to the primary inner `KMutexGuard`.
    #[inline]
    pub fn inner_guard(self: Pin<&mut Self>) -> Pin<&mut KMutexGuard<'a, Class1, M1, P>> {
        // SAFETY: `inner` is structurally pinned inside `Self`.
        unsafe { Pin::new_unchecked(&mut self.get_unchecked_mut().inner) }
    }

    /// Explicitly releases the underlying lock before the guard is dropped.
    ///
    /// If the lock has already been released, this is a no-op.
    #[inline]
    pub fn release(self: Pin<&mut Self>) {
        self.inner_guard().release();
    }

    /// Temporarily releases the lock before executing the given callable `f` and then
    /// re-acquires the lock.
    #[inline]
    pub fn call_unlocked<R, F: FnOnce() -> R>(self: Pin<&mut Self>, f: F) -> R {
        self.inner_guard().call_unlocked(f)
    }

    /// Calls a closure while temporarily disabling lockdep tracking for the lock held by this
    /// guard.
    #[inline]
    pub fn call_untracked<R, F: FnOnce(&mut LockToken<'a, Class1>) -> R>(
        self: Pin<&mut Self>,
        f: F,
    ) -> R {
        self.inner_guard().call_untracked(f)
    }
}

#[cfg(not(feature = "kernel"))]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{KCell, RawMutex, guarded};
    use lockdep::LockClass;
    use pin_init::{pin_init, stack_pin_init};

    struct MyClass;
    impl LockClass for MyClass {
        const ID: *mut core::ffi::c_void = core::ptr::null_mut();
        const FLAGS: lockdep::LockFlags = lockdep::LOCK_FLAGS_NONE;
    }

    #[pin_init::pin_data]
    struct MyStruct {
        #[pin]
        mu: KMutex<MyClass, RawMutex>,
        data1: KCell<u32, MyClass>,
        data2: KCell<i32, MyClass>,
    }

    #[test]
    fn test_basic_token_access() {
        stack_pin_init!(let s = pin_init!(MyStruct {
            mu <- KMutex::init(),
            data1: KCell::new(10),
            data2: KCell::new(-5),
        }));

        lock!(let mut guard = s.mu.lock());

        // SAFETY: `guard` holds `s.mu`, which guards `s.data1` and `s.data2`.
        unsafe {
            assert_eq!(*s.data1.get(guard.token()), 10);
            assert_eq!(*s.data2.get(guard.token()), -5);
        }
        // SAFETY: `guard` holds `s.mu`, which guards `s.data1`.
        unsafe {
            let token_mut = guard.as_mut().token_mut();
            *s.data1.get_mut(token_mut) = 20;
            assert_eq!(*s.data1.get(guard.token()), 20);
        }
    }

    #[guarded]
    struct MyGuardedStruct {
        #[mutex]
        mu: KMutex<RawMutex>,
        #[guarded_by(mu)]
        data1: u32,
        #[guarded_by(mu)]
        data2: i32,
    }

    #[test]
    fn test_macro_guarded() {
        stack_pin_init!(let s = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 100.into(),
            data2: (-50).into(),
        }));

        {
            lock!(let mut guard = s.lock_mu());

            // Safe individual field access
            assert_eq!(*guard.data1(), 100);
            assert_eq!(*guard.data2(), -50);

            *guard.as_mut().data1_mut() = 200;
            assert_eq!(*guard.data1(), 200);

            // Safe disjoint/split access
            let fields = guard.as_mut().fields_mut();
            *fields.data1 += 50;
            *fields.data2 += 50;
        }

        // Verify fields
        lock!(let guard = s.lock_mu());
        assert_eq!(*guard.data1(), 250);
        assert_eq!(*guard.data2(), 0);
    }

    #[test]
    fn test_kmutex_init() {
        stack_pin_init!(let mu = KMutex::<MyClass, RawMutex>::init());
        lock!(mu.lock());
    }

    #[test]
    fn test_lockdep_tracked_as_ref() {
        stack_pin_init!(let mu = KMutex::<MyClass, RawMutex>::init());
        let tracked: &RawMutex = mu.raw_mutex();
        let storage: &crate::RawMutexStorage = tracked.as_ref();
        assert!(core::ptr::eq(storage, &**tracked));
    }

    #[test]
    fn test_kmutex_debug() {
        extern crate std;
        stack_pin_init!(let mu = KMutex::<MyClass, RawMutex>::init());
        let debug_str = std::format!("{:?}", mu);
        assert!(debug_str.contains("KMutex"));
    }

    #[guarded]
    struct MyMultiGuardedStruct {
        #[mutex]
        mu1: KMutex<RawMutex>,
        #[mutex]
        mu2: KMutex<RawMutex>,
        #[guarded_by(mu1)]
        data1: u32,
        #[guarded_by(mu2)]
        data2: i32,
    }

    #[test]
    fn test_macro_multi_guarded() {
        stack_pin_init!(let s = pin_init!(MyMultiGuardedStruct {
            mu1 <- KMutex::init(),
            mu2 <- KMutex::init(),
            data1: 10.into(),
            data2: 20.into(),
        }));

        lock!(let mut guard1 = s.lock_mu1());
        lock!(let mut guard2 = s.lock_mu2());

        assert_eq!(*guard1.data1(), 10);
        assert_eq!(*guard2.data2(), 20);
        *guard1.as_mut().data1_mut() = 15;
        *guard2.as_mut().data2_mut() = 25;
        assert_eq!(*guard1.data1(), 15);
        assert_eq!(*guard2.data2(), 25);
    }

    #[guarded]
    struct MyDefaultGuardedStruct {
        #[mutex]
        mu: KMutex<RawMutex>,
        #[guarded_by(mu)]
        data: u32,
    }

    #[test]
    fn test_derive_default_guarded() {
        stack_pin_init!(let s = pin_init!(MyDefaultGuardedStruct {
            mu <- KMutex::init(),
            data: 0.into(),
        }));
        lock!(let guard = s.lock_mu());
        assert_eq!(*guard.data(), 0);
    }

    #[guarded]
    struct MyGenericLockGuardedStruct<L: RawLock> {
        #[mutex]
        mu: KMutex<L>,
        #[guarded_by(mu)]
        data: u32,
    }

    #[test]
    fn test_macro_generic_lock_guarded() {
        fn lock_generic<L: RawLock>(s: &MyGenericLockGuardedStruct<L>) -> u32
        where
            L::DefaultPolicy: ExclusiveLockPolicy<L>,
            <L::DefaultPolicy as LockPolicy<L>>::AcquireArgs: Default,
        {
            lock!(let guard = s.lock_mu_with(Default::default()));
            *guard.data()
        }

        stack_pin_init!(let s1 = pin_init!(MyGenericLockGuardedStruct::<RawMutex> {
            mu <- KMutex::init(),
            data: 100.into(),
        }));
        assert_eq!(lock_generic(&s1), 100);

        stack_pin_init!(let s2 = pin_init!(MyGenericLockGuardedStruct::<RawMutex> {
            mu <- KMutex::init(),
            data: 200.into(),
        }));
        assert_eq!(lock_generic(&s2), 200);
    }

    #[guarded]
    struct MyGenericGuardedStruct<T> {
        #[mutex]
        mu: KMutex<RawMutex>,
        #[guarded_by(mu)]
        data: T,
    }

    #[test]
    fn test_macro_generic_guarded() {
        stack_pin_init!(let s = pin_init!(MyGenericGuardedStruct::<u32> {
            mu <- KMutex::init(),
            data: 0.into(),
        }));
        lock!(let mut guard = s.lock_mu());
        assert_eq!(*guard.data(), 0);

        *guard.as_mut().data_mut() = 42;
        assert_eq!(*guard.data(), 42);

        let fields = guard.as_mut().fields_mut();
        *fields.data = 100;

        let fields_shared = guard.fields();
        assert_eq!(*fields_shared.data, 100);
    }

    #[guarded]
    struct MyExplicitParentGuardedStruct {
        #[mutex]
        mu: KMutex<RawMutex>,
        #[guarded_by(mu)]
        data: u32,
        pub label: &'static str,
    }

    impl MyExplicitParentGuardedStruct {
        pub fn has_label(&self) -> bool {
            !self.label.is_empty()
        }
    }

    impl<'a> MyExplicitParentGuardedStructMuGuard<'a> {
        pub fn process_with_context(mut self: Pin<&mut Self>) {
            let has_label = self.parent.has_label();
            let label = self.parent.label;
            if has_label && label == "apply_update" {
                let fields = self.as_mut().fields_mut();
                *fields.data = 100;
            }
        }
    }

    #[test]
    fn test_macro_guard_explicit_parent_access() {
        stack_pin_init!(let s = pin_init!(MyExplicitParentGuardedStruct {
            mu <- KMutex::init(),
            data: 0.into(),
            label: "apply_update",
        }));

        {
            lock!(let mut guard = s.lock_mu());
            guard.as_mut().process_with_context();
        }

        lock!(let guard = s.lock_mu());
        assert_eq!(*guard.data(), 100);
    }

    #[test]
    fn test_call_unlocked() {
        stack_pin_init!(let s = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 10.into(),
            data2: 20.into(),
        }));

        lock!(let mut guard = s.lock_mu());
        assert_eq!(*guard.data1(), 10);

        let unlocked_result = guard.as_mut().call_unlocked(|| {
            // During call_unlocked, the lock is temporarily released.
            42
        });
        assert_eq!(unlocked_result, 42);

        // After call_unlocked returns, the lock is held again and fields can be accessed/modified.
        *guard.as_mut().data1_mut() = 99;
        assert_eq!(*guard.data1(), 99);
    }

    #[guarded]
    struct AliasedTargetStruct {
        #[mutex(MyGuardedStructMuClass)]
        mu: KMutex<crate::PhantomMutex>,
        parent: *const MyGuardedStruct,
        #[guarded_by(mu)]
        value: u32,
    }

    impl AliasedTargetStruct {
        fn lock(&self) -> &KMutex<MyGuardedStructMuClass, RawMutex> {
            // SAFETY: `self.parent` points to a live `MyGuardedStruct` in the test scope.
            unsafe { &(*self.parent).mu }
        }
    }

    #[test]
    fn test_aliased_lock_basic() {
        stack_pin_init!(let s = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 100.into(),
            data2: 200.into(),
        }));

        let s_ptr: *const MyGuardedStruct = &*s;
        stack_pin_init!(let target = pin_init!(AliasedTargetStruct {
            mu: KMutex::new(crate::PhantomMutex),
            parent: s_ptr,
            value: 300.into(),
        }));

        {
            lock!(let mut guard = aliased_lock(&s.mu, target.lock()));

            // Access fields of s and target using tokens() pair
            let (t1, t2) = guard.tokens();
            // SAFETY: `t1` and `t2` are backed by `s.mu`, which guards `s` and `target`.
            unsafe {
                assert_eq!(*s.guard_mu(t1).data1(), 100);
                assert_eq!(*s.guard_mu(t1).data2(), 200);
                assert_eq!(*target.guard_mu(t2).value(), 300);
            }

            // Disjoint simultaneous mutable access to both structs
            // SAFETY: `s` and `target` are distinct structs with disjoint `KCell` fields.
            unsafe {
                let (t1_mut, t2_mut) = guard.as_mut().tokens_mut();
                *s.guard_mu_mut(t1_mut).data1_mut() = 101;
                *target.guard_mu_mut(t2_mut).value_mut() = 301;
            }

            // Call unlocked on aliased guard
            let res = guard.as_mut().call_unlocked(|| 1234);
            assert_eq!(res, 1234);

            // Verify mutations persist
            let (t1, t2) = guard.tokens();
            // SAFETY: `t1` and `t2` are backed by `s.mu`, which guards `s` and `target`.
            unsafe {
                assert_eq!(*s.guard_mu(t1).data1(), 101);
                assert_eq!(*target.guard_mu(t2).value(), 301);
            }
        }

        // Verify state with regular lock
        lock!(let guard = s.lock_mu());
        assert_eq!(*guard.data1(), 101);
    }

    #[test]
    fn test_aliased_lock_macro_method() {
        stack_pin_init!(let s = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 10.into(),
            data2: 20.into(),
        }));

        let s_ptr: *const MyGuardedStruct = &*s;
        stack_pin_init!(let target = pin_init!(AliasedTargetStruct {
            mu: KMutex::new(crate::PhantomMutex),
            parent: s_ptr,
            value: 30.into(),
        }));

        {
            lock!(let mut guard = s.lock_mu_aliased(target.lock()));
            let (_t1, t2) = guard.tokens();
            // SAFETY: `target` is guarded by `s.mu` and `_t1_mut` is unused.
            unsafe {
                assert_eq!(*target.guard_mu(t2).value(), 30);
                let (_t1_mut, t2_mut) = guard.as_mut().tokens_mut();
                *target.guard_mu_mut(t2_mut).value_mut() = 35;
            }
        }

        lock!(let guard = s.lock_mu());
        // SAFETY: `guard` holds `s.mu`, which protects `target`.
        unsafe {
            assert_eq!(*target.guard_mu(guard.token()).value(), 35);
        }
    }

    #[guarded]
    struct FlaggedMutexStruct {
        #[mutex(flags = lockdep::LOCK_FLAGS_ACTIVE_LIST_DISABLED)]
        seek_lock: KMutex<RawMutex>,
        #[guarded_by(seek_lock)]
        seek: u64,
    }

    #[test]
    fn test_flagged_mutex_struct() {
        stack_pin_init!(let s = pin_init!(FlaggedMutexStruct {
            seek_lock <- KMutex::init(),
            seek: 0.into(),
        }));

        lock!(let mut guard = s.lock_seek_lock());
        assert_eq!(*guard.seek(), 0);
        *guard.as_mut().seek_mut() = 1024;
        assert_eq!(*guard.seek(), 1024);
    }

    #[guarded]
    struct NestableGuardedStruct {
        #[mutex(flags = lockdep::LOCK_FLAGS_NESTABLE)]
        mu: KMutex<RawMutex>,
        #[guarded_by(mu)]
        data: u32,
    }

    /// `OrderedLockPolicy` over the host `RawMutexPolicy`, through the generated
    /// `lock_<mu>_policy_with` / `lock_<mu>_aliased_policy_with` helpers and
    /// `KMutex::lock_policy_with`, including `call_unlocked` and `call_untracked`.
    #[test]
    fn test_ordered_lock_policy() {
        type Ordered = crate::OrderedLockPolicy<crate::raw_userspace_mutex::RawMutexPolicy>;

        stack_pin_init!(let a = pin_init!(NestableGuardedStruct {
            mu <- KMutex::init(),
            data: 1.into(),
        }));
        stack_pin_init!(let b = pin_init!(NestableGuardedStruct {
            mu <- KMutex::init(),
            data: 2.into(),
        }));

        {
            lock!(let mut ga = a.lock_mu_policy_with::<Ordered>(0));
            lock!(let mut gb = b.lock_mu_policy_with::<Ordered>(1));
            assert_eq!(*ga.data(), 1);
            assert_eq!(*gb.data(), 2);

            let sum = gb.as_mut().call_unlocked(|| *ga.data() + 10);
            *gb.as_mut().data_mut() = sum;

            let data = gb.as_mut().call_untracked(|token| {
                // SAFETY: `token` was acquired from `b.mu`.
                *unsafe { b.guard_mu(token) }.data()
            });
            assert_eq!(data, 11);
            *ga.as_mut().data_mut() = 3;
        }

        {
            lock!(let gb = b.mu.lock_policy_with::<Ordered>(0));
            lock!(let ga = a.lock_mu_aliased_policy_with::<_, _, Ordered>(&a.mu, 1));
            let (t1, _t2) = ga.tokens();
            // SAFETY: `t1` was acquired from `a.mu`.
            let guarded_a = unsafe { a.guard_mu(t1) };
            assert_eq!(*guarded_a.data(), 3);
            assert_eq!(*b.guard_mu_from_guard(&gb).data(), 11);
        }

        lock!(let guard = a.lock_mu());
        assert_eq!(*guard.data(), 3);
    }

    #[test]
    fn test_guard_release() {
        stack_pin_init!(let s = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 10.into(),
            data2: 20.into(),
        }));

        lock!(let mut guard = s.lock_mu());
        *guard.as_mut().data1_mut() = 50;
        guard.as_mut().release();
        // Calling release again is a no-op.
        guard.as_mut().release();

        // Since `guard` was explicitly released, we can re-acquire the lock in the same scope.
        lock!(let guard2 = s.lock_mu());
        assert_eq!(*guard2.data1(), 50);
    }

    #[test]
    fn test_guard_multiple() {
        stack_pin_init!(let s1 = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 1.into(),
            data2: 2.into(),
        }));
        stack_pin_init!(let s2 = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 3.into(),
            data2: 4.into(),
        }));

        // Acquire in [s1, s2] order.
        {
            lock!(let mut guards = MyGuardedStruct::lock_mu_multiple([&*s1, &*s2]));
            let [t1, t2] = guards.as_mut().tokens_mut();
            // SAFETY: Both `s1.mu` and `s2.mu` are held by `guards`, and `s1` and `s2` are
            // distinct instances.
            unsafe {
                *s1.guard_mu_mut(t1).data1_mut() = 10;
                *s2.guard_mu_mut(t2).data1_mut() = 30;
            }
        }

        // Acquire in reverse [s2, s1] order and release early.
        {
            lock!(let mut guards = MyGuardedStruct::lock_mu_multiple([&*s2, &*s1]));
            let [t1, t2] = guards.tokens();
            // SAFETY: Both `s1.mu` and `s2.mu` are held by `guards`.
            unsafe {
                assert_eq!(*s1.guard_mu(t1).data1(), 10);
                assert_eq!(*s2.guard_mu(t2).data1(), 30);
            }
            guards.as_mut().release();

            // Verify both locks were released by re-acquiring them individually.
            lock!(let g1 = s1.lock_mu());
            lock!(let g2 = s2.lock_mu());
            assert_eq!(*g1.data1(), 10);
            assert_eq!(*g2.data1(), 30);
        }
    }

    #[test]
    #[should_panic(expected = "cannot access token of a released KMutexGuard")]
    fn test_released_guard_token_panics() {
        stack_pin_init!(let s = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 1.into(),
            data2: 2.into(),
        }));

        lock!(let mut guard = s.mu.lock());
        guard.as_mut().release();
        let _ = guard.token();
    }

    #[test]
    #[should_panic(expected = "cannot access token of a released KMutexGuard")]
    fn test_released_guard_field_access_panics() {
        stack_pin_init!(let s = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 1.into(),
            data2: 2.into(),
        }));

        lock!(let mut guard = s.lock_mu());
        guard.as_mut().release();
        let _ = guard.as_mut().data1_mut();
    }

    #[test]
    #[should_panic(expected = "cannot access tokens of a released KMutexGuardMultiple")]
    fn test_released_guard_multiple_tokens_panics() {
        stack_pin_init!(let s1 = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 1.into(),
            data2: 2.into(),
        }));
        stack_pin_init!(let s2 = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 3.into(),
            data2: 4.into(),
        }));

        lock!(let mut guards = MyGuardedStruct::lock_mu_multiple([&*s1, &*s2]));
        guards.as_mut().release();
        let _ = guards.tokens();
    }

    #[test]
    #[forbid(unsafe_code)]
    fn test_safe_guard_from_guard_and_token_guard_methods() {
        stack_pin_init!(let s = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 10.into(),
            data2: 20.into(),
        }));

        {
            lock!(let mut guard = s.mu.lock());
            {
                let tg = s.guard_mu_from_guard(&guard);
                assert_eq!(*tg.data1(), 10);
                assert_eq!(*tg.data2(), 20);
                assert!(core::ptr::eq(tg.parent(), &*s));
            }
            {
                let mut tg_mut = s.guard_mu_mut_from_guard(guard.as_mut());
                assert!(core::ptr::eq(tg_mut.parent(), &*s));
                *tg_mut.reborrow().data1_mut() = 11;
                assert_eq!(*tg_mut.as_token_guard().data1(), 11);
            }
        }

        {
            lock!(let mut guard = s.lock_mu());
            assert!(core::ptr::eq(guard.parent(), &*s));
            assert_eq!(*guard.as_token_guard().data1(), 11);
            let mut tg_mut = guard.as_mut().as_token_guard_mut();
            *tg_mut.reborrow().data2_mut() = 22;
            assert_eq!(*tg_mut.as_token_guard().data2(), 22);
        }
    }

    #[test]
    #[should_panic(expected = "KMutexGuard does not belong to this struct's mutex")]
    fn test_guard_mu_from_guard_mismatched_panics() {
        stack_pin_init!(let s1 = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 1.into(),
            data2: 2.into(),
        }));
        stack_pin_init!(let s2 = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 10.into(),
            data2: 20.into(),
        }));

        lock!(let guard2 = s2.mu.lock());
        let _ = s1.guard_mu_from_guard(&guard2);
    }

    #[test]
    #[should_panic(
        expected = "AliasedLock requires lock1 and lock2 to point to the same physical lock"
    )]
    fn test_aliased_lock_mismatched_panics() {
        stack_pin_init!(let s1 = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 1.into(),
            data2: 2.into(),
        }));
        stack_pin_init!(let s2 = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 10.into(),
            data2: 20.into(),
        }));

        lock!(let _guard = aliased_lock(&s1.mu, &s2.mu));
    }

    #[test]
    #[should_panic(expected = "KMutexGuardMultiple requires all locks to be distinct instances")]
    fn test_guard_multiple_duplicate_panics() {
        stack_pin_init!(let s1 = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 1.into(),
            data2: 2.into(),
        }));

        lock!(let _guards = MyGuardedStruct::lock_mu_multiple([&*s1, &*s1]));
    }

    #[guarded]
    struct SharedLockGuardedStruct {
        #[mutex]
        mu1: KMutex<RawMutex>,
        #[mutex]
        mu2: KMutex<RawMutex>,
        #[mutex]
        mu3: KMutex<RawMutex>,
        #[guarded_by(mu1)]
        only1: u32,
        #[guarded_by(mu2)]
        only2: u32,
        #[guarded_by(mu1, mu2)]
        shared12: u32,
        #[guarded_by(mu1)]
        #[guarded_by(mu2)]
        #[pin]
        pinned_shared12: u32,
        #[guarded_by(mu1, mu2)]
        once_shared12: crate::KOnceCell<u32>,
        #[guarded_by(mu1, mu2, mu3)]
        shared123: u32,
    }

    impl SharedLockGuardedStruct {
        fn init() -> impl pin_init::PinInit<Self, core::convert::Infallible> {
            pin_init!(Self {
                mu1 <- KMutex::init(),
                mu2 <- KMutex::init(),
                mu3 <- KMutex::init(),
                only1: 1.into(),
                only2: 2.into(),
                shared12: 12.into(),
                pinned_shared12: 120.into(),
                once_shared12: crate::KOnceCell::new(),
                shared123: 123.into(),
            })
        }
    }

    #[test]
    #[forbid(unsafe_code)]
    fn test_guarded_by_multiple_locks() {
        stack_pin_init!(let s = SharedLockGuardedStruct::init());

        // Reading `shared12`, `pinned_shared12`, `once_shared12`, and `shared123` is allowed when
        // holding only `mu1`.
        {
            lock!(let mut g1 = s.lock_mu1());
            assert_eq!(*g1.only1(), 1);
            assert_eq!(*g1.shared12(), 12);
            assert_eq!(*g1.pinned_shared12(), 120);
            assert_eq!(g1.once_shared12(), None);
            assert_eq!(*g1.shared123(), 123);

            let f1 = g1.fields();
            assert_eq!(*f1.only1, 1);
            assert_eq!(*f1.shared12, 12);
            assert_eq!(*f1.pinned_shared12, 120);
            assert_eq!(f1.once_shared12, None);
            assert_eq!(*f1.shared123, 123);

            // In `fields_mut()`, `only1` is mutable while multi-lock fields are read-only.
            let f1_mut = g1.as_mut().fields_mut();
            *f1_mut.only1 = 10;
            assert_eq!(*f1_mut.shared12, 12);
            assert_eq!(*f1_mut.pinned_shared12, 120);
            assert_eq!(f1_mut.once_shared12, None);
            assert_eq!(*f1_mut.shared123, 123);
        }

        // Reading is also allowed when holding only `mu2`.
        {
            lock!(let g2 = s.lock_mu2());
            assert_eq!(*g2.only2(), 2);
            assert_eq!(*g2.shared12(), 12);
            assert_eq!(*g2.pinned_shared12(), 120);
            assert_eq!(g2.once_shared12(), None);
            assert_eq!(*g2.shared123(), 123);
        }

        // Mutating `shared12`, `pinned_shared12`, and `once_shared12` when holding both `mu1` and
        // `mu2` (via either guard or token guards).
        {
            lock!(let mut g1 = s.lock_mu1());
            lock!(let mut g2 = s.lock_mu2());

            *g1.as_mut().shared12_mut(&mut g2) = 42;
            assert_eq!(*g1.shared12(), 42);
            assert_eq!(*g2.shared12(), 42);

            *g2.as_mut().shared12_mut(&mut g1) = 84;
            assert_eq!(*g1.shared12(), 84);

            *g1.as_mut().pinned_shared12_mut(&mut g2) = 240;
            assert_eq!(*g2.pinned_shared12(), 240);

            let mut cell = g2.as_mut().once_shared12_cell(&mut g1);
            let val = cell.get_or_init(|| 777);
            assert_eq!(*val, 777);
            assert_eq!(g1.once_shared12(), Some(&777));
            assert_eq!(g2.once_shared12(), Some(&777));

            if let Some(v) = g1.as_mut().once_shared12_mut(&mut g2) {
                *v = 888;
            }
            assert_eq!(g2.once_shared12(), Some(&888));

            // TokenGuardMut access for standard, pinned, and KOnceCell multi-lock fields.
            let mut tg1 = g1.as_mut().as_token_guard_mut();
            let mut tg2 = g2.as_mut().as_token_guard_mut();
            *tg1.reborrow().shared12_mut(&mut tg2) = 99;
            assert_eq!(*tg2.shared12(), 99);
            assert_eq!(*tg2.as_token_guard().shared12(), 99);
            *tg2.reborrow().shared12_mut(&mut tg1) = 100;
            assert_eq!(*tg1.shared12(), 100);
            assert_eq!(*tg1.as_token_guard().shared12(), 100);

            assert_eq!(*tg1.pinned_shared12(), 240);
            *tg1.reborrow().pinned_shared12_mut(&mut tg2) = 360;
            assert_eq!(*tg2.pinned_shared12(), 360);
            assert_eq!(*tg2.as_token_guard().pinned_shared12(), 360);

            assert_eq!(tg1.once_shared12(), Some(&888));
            assert_eq!(tg1.as_token_guard().once_shared12(), Some(&888));
            if let Some(v) = tg1.reborrow().once_shared12_mut(&mut tg2) {
                *v = 999;
            }
            assert_eq!(tg2.reborrow().once_shared12_cell(&mut tg1).get(), Some(&999));
            assert_eq!(tg1.fields().once_shared12, Some(&999));
            assert_eq!(tg1.reborrow().fields_mut().once_shared12, Some(&999));
            assert_eq!(g1.as_mut().fields_mut().once_shared12, Some(&999));

            // Mutating 3-lock field `shared123` requires all 3 locks.
            lock!(let mut g3 = s.lock_mu3());
            *g1.as_mut().shared123_mut(&mut g2, &mut g3) = 321;
            assert_eq!(*g3.shared123(), 321);
            *g3.as_mut().shared123_mut(&mut g1, &mut g2) = 654;
            assert_eq!(*g1.shared123(), 654);
        }
    }

    #[test]
    #[should_panic(expected = "Lock guard belongs to a different struct instance")]
    fn test_multi_guarded_wrong_instance_panics() {
        stack_pin_init!(let s1 = SharedLockGuardedStruct::init());
        stack_pin_init!(let s2 = SharedLockGuardedStruct::init());

        lock!(let mut g1 = s1.lock_mu1());
        lock!(let mut g2_wrong = s2.lock_mu2());

        // Passing `g2_wrong` (locked on `s2`) to `g1` (locked on `s1`) must panic.
        *g1.as_mut().shared12_mut(&mut g2_wrong) = 42;
    }

    #[test]
    #[should_panic(expected = "Lock guard belongs to a different struct instance")]
    fn test_multi_guarded_token_guard_wrong_instance_panics() {
        stack_pin_init!(let s1 = SharedLockGuardedStruct::init());
        stack_pin_init!(let s2 = SharedLockGuardedStruct::init());

        lock!(let mut g1 = s1.lock_mu1());
        lock!(let mut g2_wrong = s2.lock_mu2());

        let mut tg1 = g1.as_mut().as_token_guard_mut();
        let mut tg2_wrong = g2_wrong.as_mut().as_token_guard_mut();

        // Passing `tg2_wrong` (bound to `s2`) to `tg1` (bound to `s1`) must panic.
        *tg1.shared12_mut(&mut tg2_wrong) = 42;
    }

    #[ksync::guarded]
    struct GenericMultiLockStruct<'lt, T, const N: usize> {
        #[mutex]
        mu1: KMutex<RawMutex>,
        #[mutex]
        mu2: KMutex<RawMutex>,
        #[guarded_by(mu1)]
        slice_ref: &'lt [T; N],
        #[guarded_by(mu1, mu2)]
        shared: [T; N],
    }

    #[test]
    #[forbid(unsafe_code)]
    fn test_generic_multi_lock_struct() {
        static BACKING: [u32; 2] = [10, 20];
        stack_pin_init!(let s = pin_init!(GenericMultiLockStruct::<u32, 2> {
            mu1 <- KMutex::init(),
            mu2 <- KMutex::init(),
            slice_ref: (&BACKING).into(),
            shared: [1u32, 2u32].into(),
        }));

        lock!(let mut g1 = s.lock_mu1());
        assert_eq!(*g1.slice_ref(), &[10, 20]);
        assert_eq!(*g1.shared(), [1, 2]);
        assert_eq!(*g1.fields().shared, [1, 2]);
        assert_eq!(*g1.as_mut().fields_mut().shared, [1, 2]);

        lock!(let mut g2 = s.lock_mu2());
        assert_eq!(*g2.shared(), [1, 2]);
        *g1.as_mut().shared_mut(&mut g2) = [30, 40];
        assert_eq!(*g2.shared(), [30, 40]);
    }

    #[ksync::guarded]
    struct PhantomMultiLockStruct {
        #[mutex(MyGuardedStructMuClass)]
        phantom_mu: KMutex<crate::PhantomMutex>,
        #[mutex]
        local_mu: KMutex<RawMutex>,
        #[guarded_by(phantom_mu, local_mu)]
        shared: u32,
    }

    #[test]
    fn test_phantom_and_custom_class_multi_lock() {
        stack_pin_init!(let real_obj = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 0.into(),
            data2: 0.into(),
        }));
        stack_pin_init!(let s = pin_init!(PhantomMultiLockStruct {
            phantom_mu: KMutex::new(crate::PhantomMutex),
            local_mu <- KMutex::init(),
            shared: 50.into(),
        }));

        // SAFETY: `real_obj.mu` is the physical lock synchronizing `s.phantom_mu`.
        lock!(let mut pg = unsafe { s.lock_phantom_mu(&real_obj.mu) });
        assert_eq!(*pg.shared(), 50);

        lock!(let mut lg = s.lock_local_mu());
        assert_eq!(*lg.shared(), 50);

        *pg.as_mut().shared_mut(&mut lg) = 60;
        assert_eq!(*lg.shared(), 60);

        *lg.as_mut().shared_mut(&mut pg) = 70;
        assert_eq!(*pg.shared(), 70);
    }

    #[ksync::guarded]
    struct UntrackedGuardedStruct {
        #[mutex]
        mu1: KMutex<crate::RawMutexStorage>,
        #[mutex(untracked)]
        mu2: KMutex<crate::RawMutexStorage>,
        #[guarded_by(mu1)]
        val1: u32,
        #[guarded_by(mu2)]
        val2: u32,
    }

    #[test]
    fn test_untracked_guarded_and_as_mut_ptr() {
        stack_pin_init!(let tracked = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 1.into(),
            data2: 2.into(),
        }));
        assert!(core::ptr::eq(
            <crate::RawMutex as crate::RawLock>::as_mut_ptr(tracked.mu.raw_mutex()),
            <crate::RawMutexStorage as crate::RawLock>::as_mut_ptr(&**tracked.mu.raw_mutex()),
        ));

        stack_pin_init!(let untracked = pin_init!(UntrackedGuardedStruct {
            mu1 <- KMutex::init(),
            mu2 <- KMutex::init(),
            val1: 10.into(),
            val2: 20.into(),
        }));
        assert!(<UntrackedGuardedStructMu1Class as LockClass>::ID.is_null());
        assert!(<UntrackedGuardedStructMu2Class as LockClass>::ID.is_null());

        lock!(let mut g1 = untracked.lock_mu1());
        lock!(let mut g2 = untracked.lock_mu2());
        assert_eq!(*g1.val1(), 10);
        assert_eq!(*g2.val2(), 20);
        *g1.as_mut().val1_mut() = 11;
        *g2.as_mut().val2_mut() = 21;
        assert_eq!(*g1.val1(), 11);
        assert_eq!(*g2.val2(), 21);
    }

    #[pin_init::pin_data]
    struct MockIrqLock {
        held: core::sync::atomic::AtomicBool,
        restored_irq: core::sync::atomic::AtomicU32,
    }

    impl MockIrqLock {
        fn acquire_raw(&self) {
            assert!(!self.held.swap(true, core::sync::atomic::Ordering::Acquire));
        }

        fn acquire_irq_save_raw(&self, saved: u32) -> u32 {
            assert!(!self.held.swap(true, core::sync::atomic::Ordering::Acquire));
            saved
        }

        fn is_held(&self) -> bool {
            self.held.load(core::sync::atomic::Ordering::Relaxed)
        }
    }

    struct MockIrqLockPolicy;

    // SAFETY: Single-threaded test mock enforcing `held` state transitions.
    unsafe impl LockPolicy<MockIrqLock> for MockIrqLockPolicy {
        type AcquireArgs = ();
        type GuardState = ();

        unsafe fn acquire(lock: &MockIrqLock, _state: &mut (), _args: ()) {
            lock.acquire_raw();
        }

        unsafe fn reacquire(lock: &MockIrqLock, _state: &mut ()) {
            lock.acquire_raw();
        }

        unsafe fn release(lock: &MockIrqLock, _state: &mut ()) {
            assert!(lock.held.swap(false, core::sync::atomic::Ordering::Release));
        }
    }

    // SAFETY: `MockIrqLockPolicy` enforces exclusive mutual exclusion in single-threaded tests.
    unsafe impl ExclusiveLockPolicy<MockIrqLock> for MockIrqLockPolicy {}

    // SAFETY: `MockIrqLock` has non-zero size and a unique address per instance.
    unsafe impl RawLock for MockIrqLock {
        type DefaultPolicy = MockIrqLockPolicy;

        unsafe fn init(
            _class_id: *const core::ffi::c_void,
        ) -> impl PinInit<Self, core::convert::Infallible> {
            pin_init!(Self {
                held: core::sync::atomic::AtomicBool::new(false),
                restored_irq: core::sync::atomic::AtomicU32::new(0),
            })
        }

        fn as_mut_ptr(&self) -> *mut core::ffi::c_void {
            core::ptr::from_ref(self).cast_mut().cast()
        }
    }

    impl RawAssertHeldLock for MockIrqLock {
        fn assert_held(&self) {
            assert!(self.is_held());
        }
    }

    impl RawUntrackedLock for MockIrqLock {
        unsafe fn release(&self) {
            assert!(self.held.swap(false, core::sync::atomic::Ordering::Release));
        }
    }

    impl RawUntrackedIrqLock for MockIrqLock {
        type InterruptState = u32;

        unsafe fn release_irq_restore(&self, state: u32) {
            assert!(self.held.swap(false, core::sync::atomic::Ordering::Release));
            self.restored_irq.store(state, core::sync::atomic::Ordering::Relaxed);
        }
    }

    impl RawUntrackedStatefulLock for MockIrqLock {
        type State = u32;

        /// # Safety
        ///
        /// `self` must be held by the caller in this single-threaded test.
        unsafe fn release_with(&self, state: u32) {
            assert!(self.held.swap(false, core::sync::atomic::Ordering::Release));
            self.restored_irq.store(state, core::sync::atomic::Ordering::Relaxed);
        }
    }

    #[ksync::guarded]
    struct MockUntrackedIrqObj {
        #[mutex]
        mu: KMutex<MockIrqLock>,
        #[guarded_by(mu)]
        val: u32,
    }

    #[ksync::guarded]
    struct MockTrackedIrqObj {
        #[mutex]
        mu: KMutex<crate::LockdepTracked<MockIrqLock>>,
        #[guarded_by(mu)]
        val: u32,
    }

    #[test]
    fn test_assert_held_and_untracked_release() {
        stack_pin_init!(let obj = pin_init!(MockUntrackedIrqObj {
            mu <- KMutex::init(),
            val: 7.into(),
        }));

        obj.mu.raw_mutex().acquire_raw();
        {
            // SAFETY: `obj.mu` is held via `acquire_raw` and `token` is consumed by `release`.
            let token = unsafe { obj.mu.assert_held() };
            // SAFETY: `token` witnesses `obj.mu` on `obj`.
            assert_eq!(*unsafe { obj.guard_mu(&token) }.val(), 7);
            // SAFETY: `obj.mu` is held via `acquire_raw` and no guarded borrows remain live.
            unsafe { obj.mu.release(token) };
        }
        assert!(!obj.mu.raw_mutex().is_held());

        let saved = obj.mu.raw_mutex().acquire_irq_save_raw(42);
        {
            // SAFETY: `obj.mu` is held via `acquire_irq_save_raw` and `token` is consumed below.
            let mut token = unsafe { obj.mu.assert_held() };
            // SAFETY: `token` witnesses `obj.mu` on `obj`.
            *unsafe { obj.guard_mu_mut(&mut token) }.val_mut() = 99;
            // SAFETY: `obj.mu` is held with saved state `saved` and no guarded borrows remain live.
            unsafe { obj.mu.release_irq_restore(saved, token) };
        }
        assert!(!obj.mu.raw_mutex().is_held());
        assert_eq!(obj.mu.raw_mutex().restored_irq.load(core::sync::atomic::Ordering::Relaxed), 42);

        let saved = obj.mu.raw_mutex().acquire_irq_save_raw(77);
        {
            // SAFETY: `obj.mu` is held via `acquire_irq_save_raw` and `token` is consumed below.
            let mut token = unsafe { obj.mu.assert_held() };
            // SAFETY: `token` witnesses `obj.mu` on `obj`.
            *unsafe { obj.guard_mu_mut(&mut token) }.val_mut() = 55;
            // SAFETY: `obj.mu` is held with state `saved` and no guarded borrows remain live.
            unsafe { obj.mu.release_with(saved, token) };
        }
        assert!(!obj.mu.raw_mutex().is_held());
        assert_eq!(obj.mu.raw_mutex().restored_irq.load(core::sync::atomic::Ordering::Relaxed), 77);

        stack_pin_init!(let tracked = pin_init!(MockTrackedIrqObj {
            mu <- KMutex::init(),
            val: 123.into(),
        }));
        lock!(let guard = tracked.lock_mu());
        // SAFETY: `guard` holds `tracked.mu` and `token` is only used for shared access while
        // `guard` is live.
        let token = unsafe { tracked.mu.assert_held() };
        // SAFETY: `token` witnesses `tracked.mu` on `tracked`.
        assert_eq!(*unsafe { tracked.guard_mu(&token) }.val(), 123);
        assert_eq!(*guard.val(), 123);
    }

    #[test]
    fn test_try_lock_policy_macro() {
        type DefaultMutexPolicy = <crate::RawMutex as crate::RawLock>::DefaultPolicy;

        stack_pin_init!(let s = pin_init!(MyGuardedStruct {
            mu <- KMutex::init(),
            data1: 7.into(),
            data2: 8.into(),
        }));

        crate::try_lock!(let g = s.try_lock_mu_policy::<DefaultMutexPolicy>());
        let mut g = g.expect("uncontested try_lock_mu_policy should succeed");
        assert_eq!(*g.data1(), 7);
        *g.as_mut().data1_mut() = 9;
        assert_eq!(*g.data1(), 9);

        // A second non-blocking acquisition while `g` holds `s.mu` must fail with `Err(())`.
        crate::try_lock!(let g2 = s.try_lock_mu_policy::<DefaultMutexPolicy>());
        assert!(g2.is_err());

        g.release();

        // After releasing `g`, `try_lock_mu_policy` succeeds again.
        crate::try_lock!(let g3 = s.try_lock_mu_policy::<DefaultMutexPolicy>());
        let g3 = g3.expect("try_lock_mu_policy after release should succeed");
        assert_eq!(*g3.data1(), 9);
    }
}
