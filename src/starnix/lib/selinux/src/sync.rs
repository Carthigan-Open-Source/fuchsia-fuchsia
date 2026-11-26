// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

std::cfg_select! {
    feature = "selinux_starnix" => {
        pub(super) use starnix_sync::{
            LockDepGuard, LockDepMutex, LockDepRwLock, LockGuarded, SeLinuxQueryCacheResetLock,
            SeLinuxSecurityServerStateLock, SeLinuxStatusLock,
        };
    }
    _ => {
        // Placeholder lock levels and lock aliases for non-Fuchsia builds.
        use std::marker::PhantomData;
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

        pub(super) enum SeLinuxQueryCacheResetLock {}

        pub(super) enum SeLinuxSecurityServerStateLock {}

        pub(super) enum SeLinuxStatusLock {}

        pub(super) type LockDepMutex<T, _L> = parking_lot::Mutex<T>;

        pub(super) type LockDepRwLock<T, _L> = parking_lot::RwLock<T>;

        pub(super) type LockDepGuard<'a, T> = parking_lot::MutexGuard<'a, T>;

        /// Minimal host stand-in for `starnix_sync::LockGuarded`.
        pub(super) struct LockGuarded<T, S> {
            inner: T,
            _state: PhantomData<fn(&mut S)>,
        }

        impl<T, S> LockGuarded<T, S> {
            pub(super) const fn new(inner: T) -> Self {
                Self { inner, _state: PhantomData }
            }

            pub(super) fn write<'a>(&'a self, _guard: &'a LockDepGuard<'_, S>) -> &'a T {
                &self.inner
            }
        }

        impl<S> LockGuarded<AtomicBool, S> {
            pub(super) fn load(&self, order: Ordering) -> bool {
                self.inner.load(order)
            }
        }

        impl<S> LockGuarded<AtomicU32, S> {
            pub(super) fn load(&self, order: Ordering) -> u32 {
                self.inner.load(order)
            }
        }
    }
}
