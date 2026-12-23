// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_scheduler::{
    RoleManagerMarker, RoleManagerSetRoleRequest, RoleManagerSynchronousProxy, RoleName, RoleTarget,
};
use rustc_hash::FxHashMap;
use starnix_logging::log_warn;
use starnix_sync::{LockDepMutex, ShadowProcessPinCountsLock};
use starnix_uapi::errors::Errno;
use starnix_uapi::{errno, from_status_like_fdio};
use std::collections::hash_map::Entry;
use std::sync::{Arc, Weak};

/// A high-priority memory profile that (as of writing) disables reclamation for any mappings it
/// contains.
const MEMORY_ROLE: &str = "fuchsia.starnix.pinned_memory";

type PinCountsMap = LockDepMutex<FxHashMap<zx::Koid, u64>, ShadowProcessPinCountsLock>;

#[derive(Debug)]
struct ShadowProcessInner {
    vmar: Arc<zx::Vmar>,
    pin_counts: PinCountsMap,
}

/// Provides a hack for truly pinning memory in the absence of partial VMAR profiles or an
/// analogous feature (https://fxbug.dev/446265172). The pins produced by this type will stay
/// pinned even under critical memory pressure levels and should be used with extreme care.
///
/// Requires access to the `fuchsia.scheduler.RoleManager` protocol capability to actually pin
/// memory.
#[derive(Debug)]
pub struct ShadowProcess {
    // Keep the process alive but we're never going to start it.
    process: zx::Process,
    inner: Arc<ShadowProcessInner>,
}

impl ShadowProcess {
    /// Create a new shadow process for pinning memory. Connects to `fuchsia.scheduler.RoleManager`
    /// in the process' namespace.
    pub fn new(name: zx::Name) -> Result<Self, zx::Status> {
        let role_manager =
            fuchsia_component::client::connect_to_protocol_sync::<RoleManagerMarker>()
                .expect("this can only fail if a process' namespace is broken");
        Self::from_role_manager(name, role_manager)
    }

    fn from_role_manager(
        name: zx::Name,
        role_manager: RoleManagerSynchronousProxy,
    ) -> Result<Self, zx::Status> {
        let (process, vmar) =
            zx::Process::create(&fuchsia_runtime::job_default(), name, Default::default())?;
        let vmar_dupe = vmar.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
        if let Err(e) = role_manager.set_role(
            RoleManagerSetRoleRequest {
                target: Some(RoleTarget::Vmar(vmar_dupe)),
                role: Some(RoleName { role: MEMORY_ROLE.to_string() }),
                ..Default::default()
            },
            zx::MonotonicInstant::INFINITE,
        ) {
            log_warn!(e:%, name:%; "Unable to set role for memory pin shadow process' vmar.");
        }

        Ok(Self {
            process,
            inner: Arc::new(ShadowProcessInner {
                vmar: Arc::new(vmar),
                pin_counts: LockDepMutex::new(FxHashMap::default()),
            }),
        })
    }

    /// Pin the provided range of the provided VMO to ensure those pages stay resident under
    /// memory pressure.
    pub fn pin_pages(
        &self,
        vmo: &zx::Vmo,
        offset: u64,
        length: usize,
    ) -> Result<Arc<PinnedMapping>, Errno> {
        pin_in_vmar(&self.inner, Arc::downgrade(&self.inner), vmo, offset, length)
    }

    /// Returns whether at least one active [`PinnedMapping`] is currently pinning `koid` in this
    /// shadow process.
    ///
    /// Tracks mappings created via [`Self::pin_pages`] and [`PinnedMapping::pin_in_same_vmar`],
    /// not raw mappings added directly to [`Self::vmar`]. Because all pins live in one shadow
    /// address space, this corresponds to at most `+1` in Zircon's `ZX_INFO_VMO` `share_count`.
    pub fn is_vmo_pinned(&self, koid: zx::Koid) -> bool {
        self.inner.pin_counts.lock().contains_key(&koid)
    }

    #[cfg(test)]
    fn pinned_vmo_count(&self, koid: zx::Koid) -> u64 {
        self.inner.pin_counts.lock().get(&koid).copied().unwrap_or(0)
    }

    /// Return a handle to the VMAR where all mappings are pinned.
    ///
    /// Raw mappings added directly to the returned VMAR are not tracked by
    /// [`Self::is_vmo_pinned`]; prefer [`Self::pin_pages`] and
    /// [`PinnedMapping::pin_in_same_vmar`].
    pub fn vmar(&self) -> Arc<zx::Vmar> {
        self.inner.vmar.clone()
    }
}

fn pin_in_vmar(
    inner: &ShadowProcessInner,
    weak_inner: Weak<ShadowProcessInner>,
    vmo: &zx::Vmo,
    offset: u64,
    length: usize,
) -> Result<Arc<PinnedMapping>, Errno> {
    // `ZX_INFO_HANDLE_BASIC` (used by `koid()`) requires no handle rights, so this succeeds even
    // for VMOs holding only `ZX_RIGHT_MAP`.
    let vmo_koid = vmo.koid().map_err(|e| from_status_like_fdio!(e))?;
    // The shadow process never accesses the mapping, so map with no permissions to allow pinning
    // VMOs holding only `ZX_RIGHT_MAP` (lacking `ZX_RIGHT_READ`). Keep the syscall outside the
    // leaf `pin_counts` lock.
    let base = inner
        .vmar
        .map(0, vmo, offset, length, zx::VmarFlags::empty())
        .map_err(|e| from_status_like_fdio!(e))?;
    *inner.pin_counts.lock().entry(vmo_koid).or_insert(0) += 1;
    Ok(Arc::new(PinnedMapping { inner: weak_inner, vmo_koid, base, length }))
}

impl Drop for ShadowProcess {
    fn drop(&mut self) {
        use zx::Task;

        // Ensure the process exits so that it doesn't confuse the kernel's shutdown logic.
        self.process.kill().expect("must be able to kill process we created");
    }
}

/// A token for a region of pinned memory. Will unpin the memory when dropped.
#[derive(Debug)]
pub struct PinnedMapping {
    inner: Weak<ShadowProcessInner>,
    vmo_koid: zx::Koid,
    base: usize,
    length: usize,
}

impl PinnedMapping {
    /// Pins `[offset, offset + length)` of `vmo` in the same shadow-process VMAR.
    pub fn pin_in_same_vmar(
        &self,
        vmo: &zx::Vmo,
        offset: u64,
        length: usize,
    ) -> Result<Arc<PinnedMapping>, Errno> {
        let inner = self.inner.upgrade().ok_or_else(|| errno!(ENOMEM))?;
        pin_in_vmar(&inner, self.inner.clone(), vmo, offset, length)
    }
}

impl Drop for PinnedMapping {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            // Decrement before unmapping (symmetric with incrementing after mapping in
            // `pin_in_vmar`) so the map and unmap windows avoid false positives: whenever
            // `is_vmo_pinned(koid)` returns `true`, a shadow mapping is currently present in
            // `inner.vmar`. Keep the `unmap` syscall outside the leaf `pin_counts` lock.
            {
                let mut counts = inner.pin_counts.lock();
                match counts.entry(self.vmo_koid) {
                    Entry::Occupied(mut entry) => {
                        if *entry.get() <= 1 {
                            entry.remove();
                        } else {
                            *entry.get_mut() -= 1;
                        }
                    }
                    Entry::Vacant(_) => {
                        debug_assert!(
                            false,
                            "PinnedMapping dropped without a matching pin_counts entry"
                        );
                    }
                }
            }
            // SAFETY: this address is not observable outside this module and it is just a key into
            // the high priority VMAR for this module's purposes. No pointers or references have
            // been created pointing into this mapping which makes it sound to unmap.
            if let Err(e) = unsafe { inner.vmar.unmap(self.base, self.length) } {
                log_warn!(e:%; "Failed to unmap mlock() pin mapping.");
            }
        }
    }
}

impl std::cmp::PartialEq for PinnedMapping {
    fn eq(&self, rhs: &Self) -> bool {
        Weak::ptr_eq(&self.inner, &rhs.inner) && self.base == rhs.base && self.length == rhs.length
    }
}
impl std::cmp::Eq for PinnedMapping {}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl_fuchsia_scheduler::{RoleManagerRequest, RoleManagerSetRoleResponse};
    use futures::StreamExt;

    #[fuchsia::test]
    fn create_without_role_manager_succeeds() {
        // There's no RoleManager available in the unit test environment.
        let _shadow_process = ShadowProcess::new(zx::Name::new_lossy("noop")).unwrap();
    }

    #[fuchsia::test]
    async fn creation_sets_role() {
        let (role_manager_client, mut role_manager_server) =
            fidl::endpoints::create_sync_proxy_and_stream::<RoleManagerMarker>();

        // Creating a ShadowProcess blocks the calling thread until the role manager replies, spawn
        // a separate thread.
        let (send_vmar_koid, recv_vmar_koid) = futures::channel::oneshot::channel();
        std::thread::spawn(move || {
            let shadow_process = ShadowProcess::from_role_manager(
                zx::Name::new_lossy("role_manager_test"),
                role_manager_client,
            )
            .unwrap();
            send_vmar_koid.send(shadow_process.inner.vmar.koid().unwrap()).unwrap();
        });

        match role_manager_server.next().await.unwrap().unwrap() {
            RoleManagerRequest::SetRole { payload, responder } => {
                responder.send(Ok(RoleManagerSetRoleResponse::default())).unwrap();
                let shadow_vmar_koid: zx::Koid = recv_vmar_koid.await.unwrap();

                let received_vmar_koid = match &payload.target {
                    Some(RoleTarget::Vmar(vmar)) => vmar.koid().unwrap(),
                    other => panic!("unexpected SetRole target {other:#?}"),
                };
                assert_eq!(shadow_vmar_koid, received_vmar_koid);
                assert_eq!(payload.role, Some(RoleName { role: MEMORY_ROLE.to_string() }),);
            }
            other => panic!("unexpected SetRole request {other:?}"),
        }
    }

    #[fuchsia::test]
    fn vmo_is_mapped_in_shadow_vmar() {
        let shadow_process = ShadowProcess::new(zx::Name::new_lossy("vmo_mapping_test")).unwrap();

        let get_shadow_mappings = || {
            shadow_process
                .inner
                .vmar
                .maps_vec()
                .unwrap()
                .into_iter()
                .filter_map(|info| info.details().as_mapping().map(ToOwned::to_owned))
                .collect::<Vec<_>>()
        };
        assert_eq!(get_shadow_mappings(), &[], "VMAR should be empty before any pinning");

        // Initialize a VMO and populate its pages
        let to_map = zx::Vmo::create(8192).unwrap();
        to_map.write(&[1u8; 8192][..], 0).unwrap();
        let koid = to_map.koid().unwrap();
        assert!(!shadow_process.is_vmo_pinned(koid));
        assert_eq!(shadow_process.pinned_vmo_count(koid), 0);

        // Pin the VMO pages
        let pinned_mapping = shadow_process.pin_pages(&to_map, 0, 8192).unwrap();
        assert!(shadow_process.is_vmo_pinned(koid));
        assert_eq!(shadow_process.pinned_vmo_count(koid), 1);
        let mappings_after_pinning = get_shadow_mappings();
        assert_eq!(mappings_after_pinning.len(), 1, "there should only be one mapping in VMAR");

        // Check the mapping in the shadow process' VMAR. It should have no access permissions
        // (so VMOs without `ZX_RIGHT_READ` can be pinned) and be fully committed & populated.
        let pinned_mapping_info = &mappings_after_pinning[0];
        assert_eq!(pinned_mapping_info.mmu_flags, zx::VmarFlagsExtended::empty());
        assert_eq!(pinned_mapping_info.vmo_koid, koid);
        assert_eq!(pinned_mapping_info.vmo_offset, 0);
        assert_eq!(pinned_mapping_info.committed_bytes, 8192);
        assert_eq!(pinned_mapping_info.populated_bytes, 8192);

        drop(pinned_mapping);
        assert_eq!(get_shadow_mappings(), &[], "dropping PinnedMap must clean up");
        assert!(!shadow_process.is_vmo_pinned(koid));
        assert_eq!(shadow_process.pinned_vmo_count(koid), 0);
        assert!(shadow_process.inner.pin_counts.lock().is_empty());

        // Pinning also succeeds for a VMO handle that only has `ZX_RIGHT_MAP` (no `ZX_RIGHT_READ`).
        let map_only = to_map.duplicate_handle(zx::Rights::MAP).unwrap();
        let pinned_map_only = shadow_process.pin_pages(&map_only, 0, 8192).unwrap();
        assert_eq!(get_shadow_mappings().len(), 1);
        assert!(shadow_process.is_vmo_pinned(koid));
        assert_eq!(shadow_process.pinned_vmo_count(koid), 1);
        drop(pinned_map_only);
        assert_eq!(get_shadow_mappings(), &[]);
        assert!(!shadow_process.is_vmo_pinned(koid));
        assert_eq!(shadow_process.pinned_vmo_count(koid), 0);
    }

    #[fuchsia::test]
    fn pinned_vmo_count_tracks_multiple_pins_and_pin_in_same_vmar() {
        let shadow_process =
            ShadowProcess::new(zx::Name::new_lossy("pin_count_tracking_test")).unwrap();
        let page = zx::system_get_page_size() as usize;
        let vmo_a = zx::Vmo::create((2 * page) as u64).unwrap();
        let vmo_b = zx::Vmo::create((2 * page) as u64).unwrap();
        let koid_a = vmo_a.koid().unwrap();
        let koid_b = vmo_b.koid().unwrap();

        let pin_a1 = shadow_process.pin_pages(&vmo_a, 0, page).unwrap();
        assert!(shadow_process.is_vmo_pinned(koid_a));
        assert!(!shadow_process.is_vmo_pinned(koid_b));
        assert_eq!(shadow_process.pinned_vmo_count(koid_a), 1);
        assert_eq!(shadow_process.pinned_vmo_count(koid_b), 0);

        let pin_a2 = pin_a1.pin_in_same_vmar(&vmo_a, page as u64, page).unwrap();
        assert!(shadow_process.is_vmo_pinned(koid_a));
        assert_eq!(shadow_process.pinned_vmo_count(koid_a), 2);

        // Pin a second VMO via a `ZX_RIGHT_MAP`-only handle through `pin_in_same_vmar`.
        let vmo_b_map_only = vmo_b.duplicate_handle(zx::Rights::MAP).unwrap();
        let pin_b1 = pin_a1.pin_in_same_vmar(&vmo_b_map_only, 0, page).unwrap();
        let pin_b2 = shadow_process.pin_pages(&vmo_b_map_only, page as u64, page).unwrap();
        assert_eq!(shadow_process.pinned_vmo_count(koid_a), 2);
        assert_eq!(shadow_process.pinned_vmo_count(koid_b), 2);

        drop(pin_a1);
        assert!(shadow_process.is_vmo_pinned(koid_a));
        assert_eq!(shadow_process.pinned_vmo_count(koid_a), 1);
        assert_eq!(shadow_process.pinned_vmo_count(koid_b), 2);

        drop(pin_a2);
        assert!(!shadow_process.is_vmo_pinned(koid_a));
        assert_eq!(shadow_process.pinned_vmo_count(koid_a), 0);
        assert!(!shadow_process.inner.pin_counts.lock().contains_key(&koid_a));
        assert!(shadow_process.is_vmo_pinned(koid_b));
        assert_eq!(shadow_process.pinned_vmo_count(koid_b), 2);

        drop(pin_b1);
        assert!(shadow_process.is_vmo_pinned(koid_b));
        assert_eq!(shadow_process.pinned_vmo_count(koid_b), 1);
        drop(pin_b2);
        assert!(!shadow_process.is_vmo_pinned(koid_b));
        assert_eq!(shadow_process.pinned_vmo_count(koid_b), 0);
        assert!(shadow_process.inner.pin_counts.lock().is_empty());
    }

    #[fuchsia::test]
    fn drop_pinned_mapping_after_shadow_process_drop() {
        let shadow_process =
            ShadowProcess::new(zx::Name::new_lossy("drop_after_shadow_drop_test")).unwrap();
        let page = zx::system_get_page_size() as usize;
        let vmo = zx::Vmo::create(page as u64).unwrap();
        let koid = vmo.koid().unwrap();

        let pin = shadow_process.pin_pages(&vmo, 0, page).unwrap();
        assert_eq!(shadow_process.pinned_vmo_count(koid), 1);

        drop(shadow_process);
        assert_eq!(pin.pin_in_same_vmar(&vmo, 0, page), Err(errno!(ENOMEM)));
        drop(pin);
    }
}
