// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

mod cache_stats;
mod concurrent_access_cache;
mod concurrent_cache;
mod local_cache;

use crate::kernel::{
    KernelAccessDecision, KernelClass, KernelPermission, KernelXpermsAccessDecision,
};
use crate::policy::XpermsKind;
use crate::{HashStats, SecurityId};
use concurrent_access_cache::{ConcurrentSidCache, ConcurrentXpermsCache};
use zerocopy::{ByteEq, Immutable, IntoBytes};

pub use cache_stats::CacheStats;
pub use concurrent_access_cache::{AccessCacheStorage, ConcurrentAccessCache};
pub use local_cache::PerThreadCache;

/// Interface used internally by the [`SecurityServer`](crate::SecurityServer) implementation to
/// implement policy queries such as looking up the set of permissions to grant, or the Security
/// Context to apply to new files, etc.
///
/// This trait allows layering of caching, delegation, and thread-safety between the policy-backed
/// calculations, and the caller-facing permission-check interface.
pub(crate) trait Query {
    /// Computes the [`KernelAccessDecision`] permitted to `source_sid` for accessing `target_sid`,
    /// an object of type `target_class`.
    fn compute_access_decision(
        &self,
        source_sid: SecurityId,
        target_sid: SecurityId,
        target_class: KernelClass,
    ) -> KernelAccessDecision;

    /// Returns the security identifier (SID) with which to label a new object of `target_class`.
    /// The label is calculated based on the creating `source_sid` and the `target_sid` of the
    /// container (e.g. file-system, parent file node, process, etc) and optional `name`.
    /// For named objects (e.g. directory entries or named `anon_inode` files), a non-empty
    /// `name` is passed so filename-dependent transition rules are evaluated; for unnamed
    /// objects (e.g. processes, sockets, `memfd`s, or filesystem root/anonymous nodes), `name`
    /// is empty.
    fn compute_create_sid(
        &self,
        source_sid: SecurityId,
        target_sid: SecurityId,
        target_class: KernelClass,
        name: &[u8],
    ) -> Result<SecurityId, anyhow::Error>;

    /// Computes the [`KernelXpermsAccessDecision`] permitted to `source_sid` for accessing
    /// `target_sid` with base `permission`, for xperms of kind `xperms_kind` with high byte
    /// `xperms_prefix`.
    fn compute_xperms_access_decision(
        &self,
        xperms_kind: XpermsKind,
        source_sid: SecurityId,
        target_sid: SecurityId,
        permission: KernelPermission,
        xperms_prefix: u8,
    ) -> KernelXpermsAccessDecision;
}

#[derive(Clone, ByteEq, IntoBytes, Immutable)]
#[repr(C)]
pub struct AccessQueryArgs {
    pub source_sid: SecurityId,
    pub target_sid: SecurityId,
    pub target_class: KernelClass,
    _padding: [u8; 3],
}

impl AccessQueryArgs {
    #[inline(always)]
    pub const fn new(
        source_sid: SecurityId,
        target_sid: SecurityId,
        target_class: KernelClass,
    ) -> Self {
        Self { source_sid, target_sid, target_class, _padding: [0; 3] }
    }
}

#[derive(Clone, ByteEq, IntoBytes, Immutable)]
#[repr(C)]
struct XpermsAccessQueryArgs {
    source_sid: SecurityId,
    target_sid: SecurityId,
    permission: KernelPermission,
    xperms_kind: XpermsKind,
    xperms_prefix: u8,
}

/// Concurrent set-associative access vector cache with capacity defined at construction and CLOCK
/// eviction.
pub(crate) struct AccessVectorCache {
    access_cache: ConcurrentAccessCache,
    create_sid_cache: ConcurrentSidCache,
    xperms_access_cache: ConcurrentXpermsCache,
}

#[derive(Copy, Clone, Debug)]
pub struct QueryCacheCapacity {
    /// Capacities for the different caches. Due to limitations of the cache implementation,
    /// these will be rounded up so the number of buckets is a power of two.
    pub access_cache_capacity: usize,
    pub sid_cache_capacity: usize,
    pub xperms_cache_capacity: usize,
}

impl AccessVectorCache {
    /// Constructs a fixed-size access vector cache.
    fn new(capacity: QueryCacheCapacity) -> Self {
        Self {
            access_cache: ConcurrentAccessCache::new(capacity.access_cache_capacity),
            create_sid_cache: ConcurrentSidCache::new(capacity.sid_cache_capacity),
            xperms_access_cache: ConcurrentXpermsCache::new(capacity.xperms_cache_capacity),
        }
    }

    pub(crate) fn cache_stats(&self) -> CacheStats {
        let stats = &self.access_cache.cache_stats() + &self.create_sid_cache.cache_stats();
        &stats + &self.xperms_access_cache.cache_stats()
    }

    pub(crate) fn hash_stats(&self) -> HashStats {
        let stats = &self.access_cache.hash_stats() + &self.create_sid_cache.hash_stats();
        &stats + &self.xperms_access_cache.hash_stats()
    }

    pub(crate) fn compute_access_decision(
        &self,
        delegate: &impl Query,
        source_sid: SecurityId,
        target_sid: SecurityId,
        target_class: KernelClass,
    ) -> KernelAccessDecision {
        let query_args = AccessQueryArgs::new(source_sid, target_sid, target_class);
        self.access_cache.get_or_insert(&query_args, move || {
            delegate.compute_access_decision(source_sid, target_sid, target_class)
        })
    }

    pub(crate) fn compute_create_sid(
        &self,
        delegate: &impl Query,
        source_sid: SecurityId,
        target_sid: SecurityId,
        target_class: KernelClass,
        name: &[u8],
    ) -> Result<SecurityId, anyhow::Error> {
        if !name.is_empty() {
            delegate.compute_create_sid(source_sid, target_sid, target_class, name)
        } else {
            let query_args = AccessQueryArgs::new(source_sid, target_sid, target_class);
            self.create_sid_cache.get_or_try_insert(&query_args, move || {
                delegate.compute_create_sid(source_sid, target_sid, target_class, name)
            })
        }
    }

    pub(crate) fn compute_xperms_access_decision(
        &self,
        delegate: &impl Query,
        xperms_kind: XpermsKind,
        source_sid: SecurityId,
        target_sid: SecurityId,
        permission: KernelPermission,
        xperms_prefix: u8,
    ) -> KernelXpermsAccessDecision {
        let query_args = XpermsAccessQueryArgs {
            xperms_kind,
            source_sid,
            target_sid,
            permission,
            xperms_prefix,
        };
        self.xperms_access_cache.get_or_insert(&query_args, move || {
            delegate.compute_xperms_access_decision(
                xperms_kind,
                source_sid,
                target_sid,
                permission,
                xperms_prefix,
            )
        })
    }

    pub(crate) fn reset(&self) {
        self.access_cache.reset();
        self.create_sid_cache.reset();
        self.xperms_access_cache.reset();
    }

    /// Returns true if the main access decision cache has reached capacity.
    #[cfg(test)]
    fn access_cache_is_full(&self) -> bool {
        self.access_cache.is_full()
    }
}

/// Default size of an access vector cache shared by all threads in the system.
pub const DEFAULT_SHARED_SIZE: QueryCacheCapacity = QueryCacheCapacity {
    // This was empirically determined to be a good default,
    access_cache_capacity: 2048,
    // The following were determined as a fraction of the access cache capacity.
    sid_cache_capacity: 2048,
    xperms_cache_capacity: 512,
};

impl Default for AccessVectorCache {
    fn default() -> Self {
        Self::new(DEFAULT_SHARED_SIZE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{AccessVector, XpermsBitmap};
    use crate::{KernelClass, ProcessPermission, assert_no_alloc};

    use std::num::NonZeroU32;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// SID to use where any value will do.
    const A_TEST_SID: SecurityId = SecurityId(NonZeroU32::new(1000).unwrap());

    /// Default fixed cache capacity to request in tests.
    const TEST_CAPACITY: QueryCacheCapacity = QueryCacheCapacity {
        access_cache_capacity: 16,
        sid_cache_capacity: 16,
        xperms_cache_capacity: 4,
    };

    /// No-op policy query delegate that allows all permissions and maintains no internal state, for testing.
    #[derive(Default)]
    struct TestDelegate {
        query_count: AtomicUsize,
    }

    impl TestDelegate {
        fn query_count(&self) -> usize {
            self.query_count.load(Ordering::Relaxed)
        }
    }

    impl Query for TestDelegate {
        fn compute_access_decision(
            &self,
            _source_sid: SecurityId,
            _target_sid: SecurityId,
            _target_class: KernelClass,
        ) -> KernelAccessDecision {
            self.query_count.fetch_add(1, Ordering::Relaxed);
            KernelAccessDecision::ALLOW_ALL
        }

        fn compute_create_sid(
            &self,
            _source_sid: SecurityId,
            _target_sid: SecurityId,
            _target_class: KernelClass,
            _name: &[u8],
        ) -> Result<SecurityId, anyhow::Error> {
            unreachable!()
        }

        fn compute_xperms_access_decision(
            &self,
            _xperms_kind: XpermsKind,
            _source_sid: SecurityId,
            _target_sid: SecurityId,
            _permission: KernelPermission,
            _xperms_prefix: u8,
        ) -> KernelXpermsAccessDecision {
            self.query_count.fetch_add(1, Ordering::Relaxed);
            KernelXpermsAccessDecision::ALLOW_ALL
        }
    }

    #[test]
    fn fixed_access_vector_cache_add_entry() {
        let delegate = TestDelegate::default();
        let avc = AccessVectorCache::new(TEST_CAPACITY);
        assert_eq!(0, delegate.query_count());
        assert_eq!(
            AccessVector::ALL,
            avc.compute_access_decision(&delegate, A_TEST_SID, A_TEST_SID, KernelClass::Process)
                .allow
        );
        assert_eq!(1, delegate.query_count());
        assert_eq!(
            AccessVector::ALL,
            assert_no_alloc(|| avc.compute_access_decision(
                &delegate,
                A_TEST_SID,
                A_TEST_SID,
                KernelClass::Process
            ))
            .allow
        );
        assert_eq!(1, delegate.query_count());
        assert_eq!(false, avc.access_cache_is_full());
    }

    #[test]
    fn fixed_access_vector_cache_reset() {
        let delegate = TestDelegate::default();
        let avc = AccessVectorCache::new(TEST_CAPACITY);

        avc.reset();
        assert_eq!(false, avc.access_cache_is_full());

        assert_eq!(0, delegate.query_count());
        assert_eq!(
            AccessVector::ALL,
            avc.compute_access_decision(&delegate, A_TEST_SID, A_TEST_SID, KernelClass::Process)
                .allow
        );
        assert_eq!(1, delegate.query_count());
        assert_eq!(false, avc.access_cache_is_full());

        avc.reset();
        assert_eq!(false, avc.access_cache_is_full());
    }

    #[test]
    fn access_vector_cache_ioctl_hit() {
        let delegate = TestDelegate::default();
        let avc = AccessVectorCache::new(TEST_CAPACITY);
        assert_eq!(0, delegate.query_count());
        assert_eq!(
            XpermsBitmap::ALL,
            avc.compute_xperms_access_decision(
                &delegate,
                XpermsKind::Ioctl,
                A_TEST_SID,
                A_TEST_SID,
                ProcessPermission::Fork.into(),
                0x0,
            )
            .allow
        );
        assert_eq!(1, delegate.query_count());
        // The second request for the same key is a cache hit.
        assert_eq!(
            XpermsBitmap::ALL,
            assert_no_alloc(|| avc.compute_xperms_access_decision(
                &delegate,
                XpermsKind::Ioctl,
                A_TEST_SID,
                A_TEST_SID,
                ProcessPermission::Fork.into(),
                0x0,
            ))
            .allow
        );
        assert_eq!(1, delegate.query_count());
    }

    #[test]
    fn access_vector_cache_nlmsg_hit() {
        let delegate = TestDelegate::default();
        let avc = AccessVectorCache::new(TEST_CAPACITY);
        assert_eq!(0, delegate.query_count());
        assert_eq!(
            XpermsBitmap::ALL,
            avc.compute_xperms_access_decision(
                &delegate,
                XpermsKind::Nlmsg,
                A_TEST_SID,
                A_TEST_SID,
                ProcessPermission::Fork.into(),
                0x0,
            )
            .allow
        );
        assert_eq!(1, delegate.query_count());
        // The second request for the same key is a cache hit.
        assert_eq!(
            XpermsBitmap::ALL,
            assert_no_alloc(|| avc.compute_xperms_access_decision(
                &delegate,
                XpermsKind::Nlmsg,
                A_TEST_SID,
                A_TEST_SID,
                ProcessPermission::Fork.into(),
                0x0,
            ))
            .allow
        );
        assert_eq!(1, delegate.query_count());
    }

    #[test]
    fn access_vector_cache_nlmsg_and_ioctl() {
        let delegate = TestDelegate::default();
        let avc = AccessVectorCache::new(TEST_CAPACITY);

        avc.compute_xperms_access_decision(
            &delegate,
            XpermsKind::Ioctl,
            A_TEST_SID,
            A_TEST_SID,
            ProcessPermission::Fork.into(),
            0x0,
        );
        assert_eq!(avc.cache_stats().allocs, 1);

        // Query for an `nlmsg` extended permission for the same source, target, class,
        // and prefix. This should cause a new allocation.
        avc.compute_xperms_access_decision(
            &delegate,
            XpermsKind::Nlmsg,
            A_TEST_SID,
            A_TEST_SID,
            ProcessPermission::Fork.into(),
            0x0,
        );
        assert_eq!(avc.cache_stats().allocs, 2);
    }
}
