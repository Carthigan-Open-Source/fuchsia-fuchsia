// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Helper for verifying that REE CPU reads from a secure/protected VMO either fault or return zero.

use crate::death::assert_death;
use crate::nanosleep_duration;
use fuchsia_sync::Mutex;
use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng as _};
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

struct SecureVmoReadTesterShared {
    /// Held in an `Option` behind a mutex so [`SecureVmoReadTester::drop`] can `.take()`, destroy,
    /// and deterministically close the `zx::Vmar` kernel handle even when the faulting death-test
    /// thread leaked its `Arc<SecureVmoReadTesterShared>` clone via `ZX_EXCEPTION_STATE_THREAD_EXIT`.
    child_vmar: Mutex<Option<zx::Vmar>>,
    map_addr: usize,
    /// Set to `true` before `is_read_from_secure_attempted` when `let_die_thread` must NOT strip
    /// VMAR permissions (non-secure read check or early `Drop` without a read attempt).
    expect_read_success: AtomicBool,
    /// Set to `true` just before the attempt to read.
    is_read_from_secure_attempted: AtomicBool,
    is_read_from_secure_a_thing: AtomicBool,
    is_let_die_started: AtomicBool,
}

/// Private handle used inside [`SecureVmoReadTester::assert_cannot_read_secure`] to execute
/// `attempt_read_from_secure` inside `assert_death` while `&SecureVmoReadTester` remains
/// borrowed on the caller thread.
///
/// Keeping this type private prevents external callers from cloning it or invoking
/// `attempt_read_from_secure` after [`SecureVmoReadTester`] has been dropped.
struct SecureVmoReader {
    shared: Arc<SecureVmoReadTesterShared>,
}

impl SecureVmoReader {
    /// Attempts to write, flush, and read every byte of the mapped page.
    ///
    /// When trying to read from an actual secure VMO, `expect_read_success` is `false`.
    /// When trying to read from a non-secure/aux VMO, `expect_read_success` is `true`.
    fn attempt_read_from_secure(&self, expect_read_success: bool) {
        assert!(self.shared.is_let_die_started.load(Ordering::SeqCst));
        if expect_read_success && !self.shared.is_read_from_secure_attempted.load(Ordering::SeqCst)
        {
            self.shared.expect_read_success.store(true, Ordering::SeqCst);
        }
        assert!(
            !self.shared.is_read_from_secure_attempted.swap(true, Ordering::SeqCst),
            "attempt_read_from_secure called more than once"
        );

        // This attempt to read from a vaddr that's mapped to a secure paddr won't succeed. For now
        // the read gets stuck while mapped to secure memory, and then faults when we've removed
        // read permissions from the VMO mapping. This address is in a child VMAR so we know
        // nothing else will be getting mapped to the vaddr.
        //
        // The loop is mainly for the benefit of debugging/fixing the test should the very first
        // write, flush, read not force and fence a fault.
        let page_size = zx::system_get_page_size() as usize;
        let base_ptr = self.shared.map_addr as *mut u8;
        for i in 0..page_size {
            // SAFETY: `base_ptr` points to a single page mapped inside `child_vmar` (which stays
            // alive until `SecureVmoReadTester` drops, and `SecureVmoReader` is only ever used
            // while `&SecureVmoReadTester` is borrowed until `ZX_THREAD_TERMINATED`). Volatile
            // accesses ensure the read/write actually execute even though the value may be
            // discarded, and any fault induced by secure memory or `child_vmar.protect(empty)` is
            // expected when `!expect_read_success`.
            let value = unsafe {
                let byte_ptr = base_ptr.add(i);
                std::ptr::write_volatile(byte_ptr, 0xF0);
                let flush_status = zx::sys::zx_cache_flush(
                    byte_ptr as *const u8,
                    1,
                    zx::sys::ZX_CACHE_FLUSH_DATA | zx::sys::ZX_CACHE_FLUSH_INVALIDATE,
                );
                zx::Status::ok(flush_status).expect("zx_cache_flush");
                std::ptr::read_volatile(byte_ptr)
            };
            // Despite the flush above often causing the fault to be sync, sometimes the fault
            // doesn't happen but we read zero. For now, only complain if we read back something
            // other than zero.
            if value != 0 {
                self.shared.is_read_from_secure_a_thing.store(true, Ordering::SeqCst);
            }
            const DUMP_PAGE_CONTENTS: bool = false;
            if !expect_read_success && DUMP_PAGE_CONTENTS {
                if i % 64 == 0 {
                    print!("{i:08x}: ");
                }
                print!("{value:02x} ");
                if (i + 1) % 64 == 0 {
                    println!();
                }
            }
        }
        if !expect_read_success {
            // If we made it through the whole page without faulting, yet only read zero, consider
            // that success in the sense that we weren't able to read anything in secure memory.
            // Log the one-line breadcrumb and trap directly via `std::process::abort()` rather than
            // `panic!()` so `assert_death` catches the architectural exception without running the
            // Rust panic hook (which would unwind and emit verbose backtrace/symbolizer markup on
            // every iteration).
            println!("didn't fault, but also didn't read non-zero, so pretend to fault");
            std::process::abort();
        }
    }
}

/// Faulting on write to a mapping to the VMO can't be checked currently because maybe it goes into
/// CPU cache without faulting because 34580?
pub struct SecureVmoReadTester<'a> {
    _owned_vmo: Option<zx::Vmo>,
    _marker: PhantomData<&'a zx::Vmo>,
    shared: Arc<SecureVmoReadTesterShared>,
    let_die_thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for SecureVmoReadTester<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecureVmoReadTester")
            .field("map_addr", &format_args!("{:#x}", self.shared.map_addr))
            .field(
                "is_read_from_secure_attempted",
                &self.shared.is_read_from_secure_attempted.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl SecureVmoReadTester<'static> {
    /// Creates a tester taking ownership of `secure_vmo`.
    pub fn from_owned_vmo(secure_vmo: zx::Vmo) -> Self {
        let (shared, let_die_thread) = Self::init(&secure_vmo);
        Self {
            _owned_vmo: Some(secure_vmo),
            _marker: PhantomData,
            shared,
            let_die_thread: Some(let_die_thread),
        }
    }
}

impl<'a> SecureVmoReadTester<'a> {
    /// Creates a tester borrowing `secure_vmo`.
    ///
    /// While Zircon's VMAR mapping retains its own kernel reference to the VMO, the `'a` lifetime
    /// ensures the borrowed VMO handle stays alive until the tester is dropped so sysmem does not
    /// observe `ZX_VMO_ZERO_CHILDREN` and recycle the underlying secure buffer prematurely.
    pub fn from_vmo_ref(secure_vmo: &'a zx::Vmo) -> Self {
        let (shared, let_die_thread) = Self::init(secure_vmo);
        Self {
            _owned_vmo: None,
            _marker: PhantomData,
            shared,
            let_die_thread: Some(let_die_thread),
        }
    }

    fn init(vmo: &zx::Vmo) -> (Arc<SecureVmoReadTesterShared>, JoinHandle<()>) {
        let page_size = zx::system_get_page_size() as usize;
        // We need a child VMAR so we can clean up robustly without relying on a fault to occur at a
        // location where a VMO was recently mapped but which theoretically something else could be
        // mapped unless we're specific with a VMAR that isn't letting something else get mapped
        // there yet.
        let (child_vmar, child_vaddr) = fuchsia_runtime::vmar_root_self()
            .allocate(
                0,
                page_size,
                zx::VmarFlags::CAN_MAP_READ
                    | zx::VmarFlags::CAN_MAP_WRITE
                    | zx::VmarFlags::CAN_MAP_SPECIFIC,
            )
            .expect("allocate child VMAR for SecureVmoReadTester");

        let vmo_size = vmo.get_size().expect("vmo.get_size") as usize;
        assert_eq!(vmo_size % page_size, 0);
        let mut prng = StdRng::seed_from_u64(0);
        let page_count = vmo_size / page_size;
        assert!(page_count > 0);
        let vmo_offset = ((prng.random::<u32>() as usize) % page_count) * page_size;

        let map_addr = child_vmar
            .map(
                0,
                vmo,
                vmo_offset as u64,
                page_size,
                zx::VmarFlags::PERM_READ
                    | zx::VmarFlags::PERM_WRITE
                    | zx::VmarFlags::SPECIFIC
                    | zx::VmarFlags::MAP_RANGE,
            )
            .expect("map secure VMO page into child VMAR");
        assert_eq!(child_vaddr, map_addr);

        // No data should be in CPU cache for a secure VMO; no fault should happen here.
        // SAFETY: `map_addr` is a valid `page_size`-byte mapping inside `child_vmar`.
        let flush_status = unsafe {
            zx::sys::zx_cache_flush(
                map_addr as *const u8,
                page_size,
                zx::sys::ZX_CACHE_FLUSH_DATA | zx::sys::ZX_CACHE_FLUSH_INVALIDATE,
            )
        };
        zx::Status::ok(flush_status).expect("zx_cache_flush");

        let shared = Arc::new(SecureVmoReadTesterShared {
            child_vmar: Mutex::new(Some(child_vmar)),
            map_addr,
            expect_read_success: AtomicBool::new(false),
            is_read_from_secure_attempted: AtomicBool::new(false),
            is_read_from_secure_a_thing: AtomicBool::new(false),
            is_let_die_started: AtomicBool::new(false),
        });

        // Currently the read doesn't visibly fault while the vaddr is mapped to a secure page.
        // Instead the read gets stuck and doesn't complete (perhaps internally faulting from
        // kernel's point of view). While that's not ideal, we can check that the thread doing the
        // reading doesn't get anything from the read while mapped to a secure page, and then let
        // the thread fault normally by removing permissions on the mapping.
        let shared_for_thread = Arc::clone(&shared);
        let let_die_thread = std::thread::Builder::new()
            .name("secure-vmo-let-die".to_string())
            .spawn(move || {
                shared_for_thread.is_let_die_started.store(true, Ordering::SeqCst);
                // Ensure `is_read_from_secure_attempted` becomes true before we start waiting. This
                // just increases the likelihood that we wait long enough for the read itself to
                // potentially execute (expected to fault instead).
                while !shared_for_thread.is_read_from_secure_attempted.load(Ordering::SeqCst) {
                    nanosleep_duration(zx::MonotonicDuration::from_millis(10));
                }
                if !shared_for_thread.expect_read_success.load(Ordering::SeqCst) {
                    // Wait 10ms for the read attempt to succeed; the read attempt should not
                    // succeed. The read attempt may fail immediately or may get stuck. It's
                    // possible we might very occasionally not wait long enough for the read to have
                    // actually started - if that occurs the test will "pass" without having
                    // actually attempted the read.
                    nanosleep_duration(zx::MonotonicDuration::from_millis(10));
                    // Let the thread running the read die if it hasn't already (if it got stuck,
                    // let it no longer be stuck).
                    //
                    // By removing `PERM_READ`, if the read is stuck, the read will cause a
                    // process-visible fault instead. We don't `vmar.unmap()` here because the
                    // syscall docs aren't completely clear on whether `zx_vmar_unmap()` might make
                    // the vaddr page available for other uses.
                    if let Some(child_vmar) = shared_for_thread.child_vmar.lock().as_ref() {
                        // SAFETY: `map_addr` is a mapped page in `child_vmar`, and changing
                        // permissions to empty is intentionally used to fault any stuck read in
                        // `attempt_read_from_secure` when `!expect_read_success`.
                        unsafe {
                            child_vmar.protect(
                                shared_for_thread.map_addr,
                                page_size,
                                zx::VmarFlags::empty(),
                            )
                        }
                        .expect("child_vmar.protect(empty)");
                    }
                }
            })
            .expect("spawn secure-vmo-let-die thread");

        while !shared.is_let_die_started.load(Ordering::SeqCst) {
            nanosleep_duration(zx::MonotonicDuration::from_millis(10));
        }

        (shared, let_die_thread)
    }

    fn reader(&self) -> SecureVmoReader {
        SecureVmoReader { shared: Arc::clone(&self.shared) }
    }

    /// Consumes `self` and runs a scoped death-test read attempt against the mapped secure VMO
    /// page, guaranteeing [`Self::drop`] cannot destroy `child_vmar` until `assert_death` has
    /// observed `ZX_THREAD_TERMINATED` on the faulting thread.
    ///
    /// Taking `self` by value and verifying preconditions on the caller thread before entering
    /// `assert_death` prevents a double-use precondition panic from falsely satisfying the
    /// death test.
    pub fn assert_cannot_read_secure(self) {
        assert!(
            self.shared.is_let_die_started.load(Ordering::SeqCst),
            "let_die_thread must be started before assert_cannot_read_secure"
        );
        assert!(
            !self.shared.is_read_from_secure_attempted.load(Ordering::SeqCst),
            "assert_cannot_read_secure called after a read was already attempted"
        );
        let reader = self.reader();
        assert_death(move || reader.attempt_read_from_secure(false));
        assert!(!self.is_read_from_secure_a_thing());
    }

    /// Performs a read/write/cache-flush check expecting the mapping to succeed (e.g. for a
    /// non-secure VMO) without `let_die_thread` stripping VMAR permissions mid-read.
    #[cfg(test)]
    fn attempt_read_from_nonsecure(&self) {
        self.reader().attempt_read_from_secure(true);
    }

    fn is_read_from_secure_a_thing(&self) -> bool {
        assert!(self.shared.is_let_die_started.load(Ordering::SeqCst));
        assert!(self.shared.is_read_from_secure_attempted.load(Ordering::SeqCst));
        self.shared.is_read_from_secure_a_thing.load(Ordering::SeqCst)
    }
}

impl Drop for SecureVmoReadTester<'_> {
    fn drop(&mut self) {
        // Unblock and join `let_die_thread` BEFORE destroying `child_vmar`, so `let_die_thread`
        // cannot race a `child_vmar.protect()` call against `child_vmar.destroy()` (or block
        // forever if the test exited early before attempting a read).
        if !self.shared.is_read_from_secure_attempted.load(Ordering::SeqCst) {
            self.shared.expect_read_success.store(true, Ordering::SeqCst);
        }
        self.shared.is_read_from_secure_attempted.store(true, Ordering::SeqCst);
        if let Some(handle) = self.let_die_thread.take() {
            let _ = handle.join();
        }
        // Take `child_vmar` out of `shared` so the `zx::Vmar` kernel handle is deterministically
        // destroyed and closed here even when a faulted `assert_death` thread exited via
        // `ZX_EXCEPTION_STATE_THREAD_EXIT` and leaked its `Arc<SecureVmoReadTesterShared>` clone.
        if let Some(child_vmar) = self.shared.child_vmar.lock().take() {
            // SAFETY: `let_die_thread` has been joined above, and `SecureVmoReader` is private and
            // only ever executed inside `assert_cannot_read_secure(self)` (which waits for
            // `ZX_THREAD_TERMINATED` before dropping `self`) or synchronously on `&self` in
            // `attempt_read_from_nonsecure(&self)`, so no dereferences of `map_addr` can occur
            // after destroying `child_vmar`.
            let _ = unsafe { child_vmar.destroy() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonsecure_read_succeeds_without_stripping_vmar_permissions() {
        let page_size = u64::from(zx::system_get_page_size());
        let vmo = zx::Vmo::create(page_size).expect("create vmo");
        let tester = SecureVmoReadTester::from_owned_vmo(vmo);
        tester.attempt_read_from_nonsecure();
        assert!(tester.is_read_from_secure_a_thing());
    }

    #[test]
    fn nonsecure_read_via_vmo_ref_succeeds() {
        let page_size = u64::from(zx::system_get_page_size());
        let vmo = zx::Vmo::create(page_size).expect("create vmo");
        let tester = SecureVmoReadTester::from_vmo_ref(&vmo);
        tester.attempt_read_from_nonsecure();
        assert!(tester.is_read_from_secure_a_thing());
    }

    #[test]
    fn early_drop_without_read_does_not_hang() {
        let page_size = u64::from(zx::system_get_page_size());
        let vmo = zx::Vmo::create(page_size).expect("create vmo");
        let tester = SecureVmoReadTester::from_owned_vmo(vmo);
        drop(tester);
    }

    #[test]
    fn assert_cannot_read_secure_panics_on_readable_vmo() {
        let page_size = u64::from(zx::system_get_page_size());
        let vmo = zx::Vmo::create(page_size).expect("create vmo");
        assert_death(move || {
            let tester = SecureVmoReadTester::from_owned_vmo(vmo);
            tester.assert_cannot_read_secure();
        });
    }
}
