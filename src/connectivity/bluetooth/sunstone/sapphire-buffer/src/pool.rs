// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fixed-size byte buffer pools built on [`sapphire_async::pool`].
//!
//! [`BufferPool`] hands out exclusive [`BufferMut`] views backed by a [`GuardedPool`].
//! [`RcBufferPool`] hands out typed [`RwSlotGuard`]s backed by an [`RcPool`]; callers fill the
//! slot and freeze it into a cloneable shared [`Buffer`] via `Buffer::from(guard.share())`.

use core::fmt;

use sapphire_async::pool::{
    GuardedPool, ObjectGuard, PoolCfg, RcPool, RcPoolCfg, RoSlotGuard, RwSlotGuard,
};
use sapphire_collections::AllocError;
use sapphire_collections::storage::{ArrayStorage, DefaultStorageFamily};

use crate::buffer::{Buffer, BufferMut, Share};

impl<const N: usize, Cfg: RcPoolCfg> Share for RoSlotGuard<'_, [u8; N], Cfg> {
    fn share(&self) -> Self {
        self.clone()
    }
}

impl<'a, const N: usize, Cfg: PoolCfg> From<ObjectGuard<'a, [u8; N], Cfg>> for BufferMut<'a> {
    fn from(guard: ObjectGuard<'a, [u8; N], Cfg>) -> Self {
        Self::new(guard)
    }
}

impl<'a, const N: usize, Cfg: RcPoolCfg> From<RoSlotGuard<'a, [u8; N], Cfg>> for Buffer<'a> {
    fn from(guard: RoSlotGuard<'a, [u8; N], Cfg>) -> Self {
        Self::new(guard)
    }
}

/// A fixed-size byte buffer pool yielding exclusive [`BufferMut`] handles.
///
/// Each slot holds `[u8; N]` bytes. Dropping a claimed [`BufferMut`] returns its slot to the pool
/// and wakes the next task awaiting [`claim`](Self::claim).
///
/// # Examples
///
/// ```
/// use sapphire_buffer::BufferPool;
/// # use sapphire_async::pool::PoolCfg;
/// # use sapphire_collections::storage::ArrayStorage;
/// # use sapphire_sync::mutex::raw::SingleThreadMutex;
/// # struct Cfg;
/// # impl PoolCfg for Cfg {
/// #     type Storage = ArrayStorage<2>;
/// #     type Mutex = SingleThreadMutex;
/// # }
///
/// let pool = BufferPool::<8, Cfg>::default();
/// let mut buf = pool.try_claim().unwrap();
/// buf[..4].copy_from_slice(b"test");
/// buf.truncate_to(4).unwrap();
/// assert_eq!(buf.as_slice(), b"test");
/// ```
pub struct BufferPool<const N: usize, Cfg: PoolCfg> {
    inner: GuardedPool<[u8; N], Cfg>,
}

impl<const N: usize, const M: usize, Cfg: PoolCfg<Storage = ArrayStorage<M>>> Default
    for BufferPool<N, Cfg>
{
    fn default() -> Self {
        const {
            assert!(M > 0, "buffer pool must have at least one slot");
        }
        Self::new(M).expect("ArrayStorage<M> allocates M slots")
    }
}

impl<const N: usize, Cfg: PoolCfg> BufferPool<N, Cfg> {
    /// Creates a buffer pool with `count` slots of `N` zero-initialized bytes each.
    ///
    /// # Panics
    ///
    /// Panics if `count == 0`.
    ///
    /// # Errors
    ///
    /// Returns [`AllocError`] if the backing storage cannot allocate `count` slots.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::BufferPool;
    /// # use sapphire_async::pool::PoolCfg;
    /// # use sapphire_collections::storage::ArrayStorage;
    /// # use sapphire_sync::mutex::raw::SingleThreadMutex;
    /// # struct Cfg;
    /// # impl PoolCfg for Cfg {
    /// #     type Storage = ArrayStorage<4>;
    /// #     type Mutex = SingleThreadMutex;
    /// # }
    ///
    /// let pool = BufferPool::<64, Cfg>::new(3).unwrap();
    /// assert_eq!(pool.buffer_count(), 3);
    /// ```
    pub fn new(count: usize) -> Result<Self, AllocError>
    where
        Cfg::Storage: DefaultStorageFamily,
    {
        assert!(count > 0, "buffer pool must have at least one slot");
        Ok(Self { inner: GuardedPool::new_with(count, || [0u8; N])? })
    }

    /// Attempts to claim a mutable buffer without waiting.
    ///
    /// Returns `None` if all slots are currently claimed. Reclaimed buffers retain unspecified
    /// bytes from prior uses and are not re-zeroed when returned to the pool.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::BufferPool;
    /// # use sapphire_async::pool::PoolCfg;
    /// # use sapphire_collections::storage::ArrayStorage;
    /// # use sapphire_sync::mutex::raw::SingleThreadMutex;
    /// # struct Cfg;
    /// # impl PoolCfg for Cfg {
    /// #     type Storage = ArrayStorage<1>;
    /// #     type Mutex = SingleThreadMutex;
    /// # }
    ///
    /// let pool = BufferPool::<16, Cfg>::default();
    /// let buf = pool.try_claim().unwrap();
    /// assert_eq!(buf.len(), 16);
    /// assert!(pool.try_claim().is_none());
    /// drop(buf);
    /// assert!(pool.try_claim().is_some());
    /// ```
    pub fn try_claim(&self) -> Option<BufferMut<'_>> {
        self.inner.try_claim().map(BufferMut::from)
    }

    /// Asynchronously waits for a free slot and returns it as a [`BufferMut`].
    ///
    /// Reclaimed buffers retain unspecified bytes from prior uses and are not re-zeroed when
    /// returned to the pool.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::BufferPool;
    /// # use sapphire_async::executor::BoundedExecutor;
    /// # use sapphire_async::pool::PoolCfg;
    /// # use sapphire_async::testing::TestExecutor;
    /// # use sapphire_collections::storage::ArrayStorage;
    /// # use sapphire_sync::mutex::raw::SingleThreadMutex;
    /// # struct Cfg;
    /// # impl PoolCfg for Cfg {
    /// #     type Storage = ArrayStorage<1>;
    /// #     type Mutex = SingleThreadMutex;
    /// # }
    ///
    /// let pool = BufferPool::<8, Cfg>::default();
    /// BoundedExecutor::new(TestExecutor::new(), |s| {
    ///     s.block_on(async {
    ///         let mut buf = pool.claim().await;
    ///         buf[0] = 0xAB;
    ///         assert_eq!(buf[0], 0xAB);
    ///     });
    /// });
    /// ```
    pub async fn claim(&self) -> BufferMut<'_> {
        BufferMut::from(self.inner.claim().await)
    }

    /// Returns the total number of buffer slots managed by the pool.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::BufferPool;
    /// # use sapphire_async::pool::PoolCfg;
    /// # use sapphire_collections::storage::ArrayStorage;
    /// # use sapphire_sync::mutex::raw::SingleThreadMutex;
    /// # struct Cfg;
    /// # impl PoolCfg for Cfg {
    /// #     type Storage = ArrayStorage<2>;
    /// #     type Mutex = SingleThreadMutex;
    /// # }
    ///
    /// let pool = BufferPool::<16, Cfg>::default();
    /// assert_eq!(pool.buffer_count(), 2);
    /// ```
    pub fn buffer_count(&self) -> usize {
        self.inner.len()
    }
}

impl<const N: usize, Cfg: PoolCfg> fmt::Debug for BufferPool<N, Cfg> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BufferPool")
            .field("buffer_size", &N)
            .field("buffer_count", &self.buffer_count())
            .finish()
    }
}

/// A fixed-size reference-counted byte buffer pool.
///
/// Claiming returns a typed [`RwSlotGuard`] for populating the slot in place. Call
/// `Buffer::new(guard.share())` to freeze the populated slot into a type-erased, cloneable
/// [`Buffer`] whose underlying slot returns to the pool once all clones drop.
///
/// # Examples
///
/// ```
/// use sapphire_buffer::{Buffer, RcBufferPool};
/// # use sapphire_async::pool::{PoolCfg, RcPoolCfg};
/// # use sapphire_collections::storage::ArrayStorage;
/// # use sapphire_sync::atomic::SingleThreadAtomics;
/// # use sapphire_sync::mutex::raw::SingleThreadMutex;
/// # struct Cfg;
/// # impl PoolCfg for Cfg {
/// #     type Storage = ArrayStorage<1>;
/// #     type Mutex = SingleThreadMutex;
/// # }
/// # impl RcPoolCfg for Cfg {
/// #     type Atomics = SingleThreadAtomics;
/// # }
///
/// let pool = RcBufferPool::<8, Cfg>::default();
/// let mut slot = pool.try_claim().unwrap();
/// slot[..4].copy_from_slice(&[1, 2, 3, 4]);
/// let mut shared = Buffer::new(slot.share());
/// shared.truncate_to(4).unwrap();
/// let clone = shared.clone();
/// assert_eq!(&*clone, &[1, 2, 3, 4]);
/// ```
pub struct RcBufferPool<const N: usize, Cfg: RcPoolCfg> {
    inner: RcPool<[u8; N], Cfg>,
}

impl<const N: usize, const M: usize, Cfg: RcPoolCfg<Storage = ArrayStorage<M>>> Default
    for RcBufferPool<N, Cfg>
{
    fn default() -> Self {
        const {
            assert!(M > 0, "buffer pool must have at least one slot");
        }
        Self::new(M).expect("ArrayStorage<M> allocates M slots")
    }
}

impl<const N: usize, Cfg: RcPoolCfg> RcBufferPool<N, Cfg> {
    /// Creates a reference-counted buffer pool with `count` slots of `N` zero-initialized bytes.
    ///
    /// # Panics
    ///
    /// Panics if `count == 0`.
    ///
    /// # Errors
    ///
    /// Returns [`AllocError`] if the backing storage cannot allocate `count` slots.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::RcBufferPool;
    /// # use sapphire_async::pool::{PoolCfg, RcPoolCfg};
    /// # use sapphire_collections::storage::ArrayStorage;
    /// # use sapphire_sync::atomic::SingleThreadAtomics;
    /// # use sapphire_sync::mutex::raw::SingleThreadMutex;
    /// # struct Cfg;
    /// # impl PoolCfg for Cfg {
    /// #     type Storage = ArrayStorage<4>;
    /// #     type Mutex = SingleThreadMutex;
    /// # }
    /// # impl RcPoolCfg for Cfg {
    /// #     type Atomics = SingleThreadAtomics;
    /// # }
    ///
    /// let pool = RcBufferPool::<32, Cfg>::new(2).unwrap();
    /// assert_eq!(pool.buffer_count(), 2);
    /// ```
    pub fn new(count: usize) -> Result<Self, AllocError>
    where
        Cfg::Storage: DefaultStorageFamily,
    {
        assert!(count > 0, "buffer pool must have at least one slot");
        Ok(Self { inner: RcPool::new_with(count, || [0u8; N])? })
    }

    /// Attempts to claim a writable slot guard without waiting.
    ///
    /// Returns `None` if all slots are currently claimed. Reclaimed slots retain unspecified bytes
    /// from prior uses and are not re-zeroed when returned to the pool.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::RcBufferPool;
    /// # use sapphire_async::pool::{PoolCfg, RcPoolCfg};
    /// # use sapphire_collections::storage::ArrayStorage;
    /// # use sapphire_sync::atomic::SingleThreadAtomics;
    /// # use sapphire_sync::mutex::raw::SingleThreadMutex;
    /// # struct Cfg;
    /// # impl PoolCfg for Cfg {
    /// #     type Storage = ArrayStorage<1>;
    /// #     type Mutex = SingleThreadMutex;
    /// # }
    /// # impl RcPoolCfg for Cfg {
    /// #     type Atomics = SingleThreadAtomics;
    /// # }
    ///
    /// let pool = RcBufferPool::<8, Cfg>::default();
    /// let mut slot = pool.try_claim().unwrap();
    /// slot[0] = 7;
    /// assert!(pool.try_claim().is_none());
    /// drop(slot);
    /// assert!(pool.try_claim().is_some());
    /// ```
    pub fn try_claim(&self) -> Option<RwSlotGuard<'_, [u8; N], Cfg>> {
        self.inner.try_claim()
    }

    /// Asynchronously waits for a free slot and returns a writable [`RwSlotGuard`].
    ///
    /// Reclaimed slots retain unspecified bytes from prior uses and are not re-zeroed when
    /// returned to the pool.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::{Buffer, RcBufferPool};
    /// # use sapphire_async::executor::BoundedExecutor;
    /// # use sapphire_async::pool::{PoolCfg, RcPoolCfg};
    /// # use sapphire_async::testing::TestExecutor;
    /// # use sapphire_collections::storage::ArrayStorage;
    /// # use sapphire_sync::atomic::SingleThreadAtomics;
    /// # use sapphire_sync::mutex::raw::SingleThreadMutex;
    /// # struct Cfg;
    /// # impl PoolCfg for Cfg {
    /// #     type Storage = ArrayStorage<1>;
    /// #     type Mutex = SingleThreadMutex;
    /// # }
    /// # impl RcPoolCfg for Cfg {
    /// #     type Atomics = SingleThreadAtomics;
    /// # }
    ///
    /// let pool = RcBufferPool::<8, Cfg>::default();
    /// BoundedExecutor::new(TestExecutor::new(), |s| {
    ///     s.block_on(async {
    ///         let mut slot = pool.claim().await;
    ///         slot[0] = 9;
    ///         let buf = Buffer::new(slot.share());
    ///         assert_eq!(buf[0], 9);
    ///     });
    /// });
    /// ```
    pub async fn claim(&self) -> RwSlotGuard<'_, [u8; N], Cfg> {
        self.inner.claim().await
    }

    /// Returns the total number of buffer slots managed by the pool.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::RcBufferPool;
    /// # use sapphire_async::pool::{PoolCfg, RcPoolCfg};
    /// # use sapphire_collections::storage::ArrayStorage;
    /// # use sapphire_sync::atomic::SingleThreadAtomics;
    /// # use sapphire_sync::mutex::raw::SingleThreadMutex;
    /// # struct Cfg;
    /// # impl PoolCfg for Cfg {
    /// #     type Storage = ArrayStorage<3>;
    /// #     type Mutex = SingleThreadMutex;
    /// # }
    /// # impl RcPoolCfg for Cfg {
    /// #     type Atomics = SingleThreadAtomics;
    /// # }
    ///
    /// let pool = RcBufferPool::<16, Cfg>::default();
    /// assert_eq!(pool.buffer_count(), 3);
    /// ```
    pub fn buffer_count(&self) -> usize {
        self.inner.len()
    }
}

impl<const N: usize, Cfg: RcPoolCfg> fmt::Debug for RcBufferPool<N, Cfg> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RcBufferPool")
            .field("buffer_size", &N)
            .field("buffer_count", &self.buffer_count())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::Buffer;
    use sapphire_async::executor::BoundedExecutor;
    use sapphire_async::testing::TestExecutor;
    use sapphire_sync::atomic::SingleThreadAtomics;
    use sapphire_sync::mutex::raw::SingleThreadMutex;

    struct ArrayCfg<const M: usize>;
    impl<const M: usize> PoolCfg for ArrayCfg<M> {
        type Storage = ArrayStorage<M>;
        type Mutex = SingleThreadMutex;
    }
    impl<const M: usize> RcPoolCfg for ArrayCfg<M> {
        type Atomics = SingleThreadAtomics;
    }

    /// Verifies synchronous claiming, exhaustion, truncation, and slot reclamation on `BufferPool`.
    #[test]
    fn buffer_pool_claim_and_reclaim() {
        let pool = BufferPool::<64, ArrayCfg<2>>::default();
        assert_eq!(pool.buffer_count(), 2);

        let mut b1 = pool.try_claim().expect("first claim succeeds");
        let mut b2 = pool.try_claim().expect("second claim succeeds");
        assert!(pool.try_claim().is_none());

        b1[0] = 0xAA;
        b1[63] = 0xBB;
        b2.fill(0xCC);
        b1.truncate_front(1).unwrap();
        b1.truncate_back(1).unwrap();
        assert_eq!(b1.len(), 62);

        drop(b1);
        let b3 = pool.try_claim().expect("slot reclaimed after drop");
        assert_eq!(b3.len(), 64);
        assert_eq!(b3[0], 0xAA);
        assert_eq!(b3[63], 0xBB);
        drop(b2);
        drop(b3);
    }

    /// Verifies that async `BufferPool::claim` stalls while exhausted and resumes once a buffer drops.
    #[test]
    fn buffer_pool_async_claim_wakes_on_drop() {
        let pool = BufferPool::<16, ArrayCfg<1>>::default();
        let held = pool.try_claim().expect("initial claim succeeds");

        BoundedExecutor::new(TestExecutor::new(), |s| {
            let mut waiter = s.spawn(async {
                let mut buf = pool.claim().await;
                buf[0] = 42;
                buf[0]
            });

            s.run_until_stalled();
            assert!(!waiter.is_finished());

            drop(held);
            s.run_until_stalled();
            assert!(waiter.is_finished());
            assert_eq!(waiter.get(), Some(42));
        });
    }

    /// Verifies that `RcBufferPool` holds its slot until all cloned and split `Buffer` views drop.
    #[test]
    fn rc_buffer_pool_shared_lifecycle_and_async_wake() {
        let pool = RcBufferPool::<32, ArrayCfg<1>>::default();
        assert_eq!(pool.buffer_count(), 1);

        let mut rw = pool.try_claim().expect("claim succeeds");
        rw[..6].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        let mut shared = Buffer::new(rw.share());
        shared.truncate_to(6).unwrap();

        let head = shared.split_to(2).unwrap();
        let tail = shared.split_off(2).unwrap();
        assert_eq!(&*head, &[1, 2]);
        assert_eq!(&*shared, &[3, 4]);
        assert_eq!(&*tail, &[5, 6]);
        assert!(pool.try_claim().is_none());

        BoundedExecutor::new(TestExecutor::new(), |s| {
            let mut waiter = s.spawn(async {
                let slot = pool.claim().await;
                slot[0]
            });

            s.run_until_stalled();
            assert!(!waiter.is_finished());

            drop(head);
            s.run_until_stalled();
            assert!(!waiter.is_finished());

            drop(shared);
            s.run_until_stalled();
            assert!(!waiter.is_finished());

            drop(tail);
            s.run_until_stalled();
            assert!(waiter.is_finished());
            assert_eq!(waiter.get(), Some(1));
        });
    }

    /// Verifies `BufferPool::new(0)` panics because a pool must have at least one slot.
    #[test]
    #[should_panic(expected = "buffer pool must have at least one slot")]
    fn buffer_pool_zero_count_panics() {
        let _ = BufferPool::<16, ArrayCfg<2>>::new(0);
    }

    /// Verifies `RcBufferPool::new(0)` panics because a pool must have at least one slot.
    #[test]
    #[should_panic(expected = "buffer pool must have at least one slot")]
    fn rc_buffer_pool_zero_count_panics() {
        let _ = RcBufferPool::<16, ArrayCfg<2>>::new(0);
    }

    /// Verifies `From` conversions for pool guards and `Share` on `RoSlotGuard`.
    #[test]
    fn guard_from_and_share_conversions() {
        let raw_pool = GuardedPool::<[u8; 4], ArrayCfg<1>>::new_with(1, || [1, 2, 3, 4]).unwrap();
        let guard = raw_pool.try_claim().unwrap();
        let mut buf_mut = BufferMut::from(guard);
        buf_mut[0] = 9;
        assert_eq!(buf_mut.as_slice(), &[9, 2, 3, 4]);
        drop(buf_mut);
        assert!(raw_pool.try_claim().is_some());

        let rc_pool = RcBufferPool::<4, ArrayCfg<1>>::default();
        let mut rw = rc_pool.try_claim().unwrap();
        rw.copy_from_slice(&[5, 6, 7, 8]);
        let ro = rw.share();
        let ro_shared = Share::share(&ro);
        let b1 = Buffer::from(ro);
        let b2 = Buffer::from(ro_shared);
        assert_eq!(b1.as_slice(), &[5, 6, 7, 8]);
        assert_eq!(b2.as_slice(), &[5, 6, 7, 8]);
        assert_eq!(b1.as_ptr(), b2.as_ptr());
        assert!(rc_pool.try_claim().is_none());
        drop(b1);
        assert!(rc_pool.try_claim().is_none());
        drop(b2);
        assert!(rc_pool.try_claim().is_some());
    }

    /// Verifies `new(count)` rejects `count > M` with `AllocError` and honors `count < M` for both
    /// `BufferPool` and `RcBufferPool`.
    #[test]
    fn pool_new_capacity_bounds_with_array_storage() {
        assert!(BufferPool::<16, ArrayCfg<2>>::new(3).is_err());
        assert!(RcBufferPool::<16, ArrayCfg<2>>::new(3).is_err());

        let pool = BufferPool::<16, ArrayCfg<4>>::new(2).unwrap();
        assert_eq!(pool.buffer_count(), 2);
        let b1 = pool.try_claim().expect("first claim succeeds");
        let b2 = pool.try_claim().expect("second claim succeeds");
        assert!(pool.try_claim().is_none());
        drop((b1, b2));

        let rc_pool = RcBufferPool::<16, ArrayCfg<4>>::new(2).unwrap();
        assert_eq!(rc_pool.buffer_count(), 2);
        let s1 = rc_pool.try_claim().expect("first rc claim succeeds");
        let s2 = rc_pool.try_claim().expect("second rc claim succeeds");
        assert!(rc_pool.try_claim().is_none());
        drop((s1, s2));
    }

    /// Verifies dropping an unshared `RwSlotGuard` directly returns its slot to `RcBufferPool`.
    #[test]
    fn rc_buffer_pool_reclaims_unshared_guard() {
        let pool = RcBufferPool::<8, ArrayCfg<1>>::default();
        let mut guard = pool.try_claim().expect("initial claim succeeds");
        guard[0] = 0x5A;
        assert!(pool.try_claim().is_none());

        drop(guard);
        let reclaimed = pool.try_claim().expect("unshared guard returned slot on drop");
        assert_eq!(reclaimed[0], 0x5A);
    }

    /// Verifies `Debug` formatting reports `buffer_size` and `buffer_count` for both pool types.
    #[test]
    fn pool_debug_formatting() {
        use core::fmt::Write as _;

        struct StackStr<const N: usize> {
            buf: [u8; N],
            len: usize,
        }

        impl<const N: usize> StackStr<N> {
            fn new() -> Self {
                Self { buf: [0; N], len: 0 }
            }

            fn as_str(&self) -> &str {
                core::str::from_utf8(&self.buf[..self.len]).unwrap()
            }
        }

        impl<const N: usize> fmt::Write for StackStr<N> {
            fn write_str(&mut self, s: &str) -> fmt::Result {
                let bytes = s.as_bytes();
                let end = self.len + bytes.len();
                if end > N {
                    return Err(fmt::Error);
                }
                self.buf[self.len..end].copy_from_slice(bytes);
                self.len = end;
                Ok(())
            }
        }

        let pool = BufferPool::<64, ArrayCfg<3>>::new(2).unwrap();
        let mut out = StackStr::<128>::new();
        write!(&mut out, "{pool:?}").unwrap();
        assert_eq!(out.as_str(), "BufferPool { buffer_size: 64, buffer_count: 2 }");

        let rc_pool = RcBufferPool::<32, ArrayCfg<4>>::new(3).unwrap();
        let mut rc_out = StackStr::<128>::new();
        write!(&mut rc_out, "{rc_pool:?}").unwrap();
        assert_eq!(rc_out.as_str(), "RcBufferPool { buffer_size: 32, buffer_count: 3 }");
    }
}
