// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// TODO(https://github.com/rust-lang/rust/issues/39371): remove
#![allow(non_upper_case_globals)]

use crate::bpf::check_cap_or_sys_admin;
use crate::mm::memory::MemoryObject;
use crate::mm::{PAGE_SIZE, ProtectionFlags};
use crate::power::EbpfSuspendGuard;
use crate::security;
use crate::task::{CurrentTask, Kernel, register_delayed_release};
use ebpf::{BpfValue, MapFlags, MapReference, MapSchema};
use ebpf_api::{Map, MapError, PinnedMap, compute_map_storage_size};
use fidl_fuchsia_ebpf as febpf;
use starnix_lifecycle::{ObjectReleaser, ReleaserAction};
use starnix_sync::{EbpfMapStateLevel, LockDepGuard, LockDepMutex};
use starnix_types::ownership::{Releasable, ReleaseGuard};
use starnix_uapi::auth::{CAP_BPF, CAP_NET_ADMIN, CAP_PERFMON};
use starnix_uapi::errors::Errno;
use starnix_uapi::math::round_up_to_increment;
use starnix_uapi::{
    bpf_map_type_BPF_MAP_TYPE_ARRAY, bpf_map_type_BPF_MAP_TYPE_ARRAY_OF_MAPS,
    bpf_map_type_BPF_MAP_TYPE_BLOOM_FILTER, bpf_map_type_BPF_MAP_TYPE_CGROUP_STORAGE,
    bpf_map_type_BPF_MAP_TYPE_CGRP_STORAGE, bpf_map_type_BPF_MAP_TYPE_CPUMAP,
    bpf_map_type_BPF_MAP_TYPE_DEVMAP, bpf_map_type_BPF_MAP_TYPE_DEVMAP_HASH,
    bpf_map_type_BPF_MAP_TYPE_HASH_OF_MAPS, bpf_map_type_BPF_MAP_TYPE_INODE_STORAGE,
    bpf_map_type_BPF_MAP_TYPE_LPM_TRIE, bpf_map_type_BPF_MAP_TYPE_LRU_HASH,
    bpf_map_type_BPF_MAP_TYPE_LRU_PERCPU_HASH, bpf_map_type_BPF_MAP_TYPE_PERCPU_CGROUP_STORAGE,
    bpf_map_type_BPF_MAP_TYPE_QUEUE, bpf_map_type_BPF_MAP_TYPE_RINGBUF,
    bpf_map_type_BPF_MAP_TYPE_SK_STORAGE, bpf_map_type_BPF_MAP_TYPE_SOCKHASH,
    bpf_map_type_BPF_MAP_TYPE_SOCKMAP, bpf_map_type_BPF_MAP_TYPE_STACK,
    bpf_map_type_BPF_MAP_TYPE_STACK_TRACE, bpf_map_type_BPF_MAP_TYPE_STRUCT_OPS,
    bpf_map_type_BPF_MAP_TYPE_TASK_STORAGE, bpf_map_type_BPF_MAP_TYPE_XSKMAP, errno, error,
};
use std::ops::Deref;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Weak};

pub type BpfMapId = u32;

/// Counter for map identifiers.
static MAP_IDS: AtomicU32 = AtomicU32::new(1);
fn new_map_id() -> BpfMapId {
    MAP_IDS.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn map_error_to_errno(e: MapError) -> Errno {
    match e {
        MapError::InvalidParam => errno!(EINVAL),
        MapError::InvalidKey => errno!(ENOENT),
        MapError::EntryExists => errno!(EEXIST),
        MapError::NoMemory => errno!(ENOMEM),
        MapError::SizeLimit => errno!(E2BIG),
        MapError::MapTypeNotSupported | MapError::NotSupported => errno!(ENOSYS),
        MapError::InvalidVmo | MapError::Internal => errno!(EIO),
    }
}

fn check_map_create_access(current_task: &CurrentTask, schema: &MapSchema) -> Result<(), Errno> {
    let cap_bpf_always_required = matches!(
        schema.map_type,
        bpf_map_type_BPF_MAP_TYPE_LPM_TRIE
            | bpf_map_type_BPF_MAP_TYPE_LRU_HASH
            | bpf_map_type_BPF_MAP_TYPE_LRU_PERCPU_HASH
            | bpf_map_type_BPF_MAP_TYPE_QUEUE
            | bpf_map_type_BPF_MAP_TYPE_STACK
            | bpf_map_type_BPF_MAP_TYPE_ARRAY_OF_MAPS
            | bpf_map_type_BPF_MAP_TYPE_HASH_OF_MAPS
            | bpf_map_type_BPF_MAP_TYPE_BLOOM_FILTER
            | bpf_map_type_BPF_MAP_TYPE_SK_STORAGE
            | bpf_map_type_BPF_MAP_TYPE_INODE_STORAGE
            | bpf_map_type_BPF_MAP_TYPE_TASK_STORAGE
            | bpf_map_type_BPF_MAP_TYPE_CGROUP_STORAGE
            | bpf_map_type_BPF_MAP_TYPE_PERCPU_CGROUP_STORAGE
            | bpf_map_type_BPF_MAP_TYPE_CGRP_STORAGE
    );

    if cap_bpf_always_required || !current_task.kernel().allow_unprivileged_bpf() {
        check_cap_or_sys_admin(current_task, CAP_BPF)?;
    }

    match schema.map_type {
        bpf_map_type_BPF_MAP_TYPE_DEVMAP
        | bpf_map_type_BPF_MAP_TYPE_DEVMAP_HASH
        | bpf_map_type_BPF_MAP_TYPE_CPUMAP
        | bpf_map_type_BPF_MAP_TYPE_SOCKMAP
        | bpf_map_type_BPF_MAP_TYPE_SOCKHASH
        | bpf_map_type_BPF_MAP_TYPE_XSKMAP => {
            check_cap_or_sys_admin(current_task, CAP_NET_ADMIN)?;
        }
        bpf_map_type_BPF_MAP_TYPE_STACK_TRACE => {
            check_cap_or_sys_admin(current_task, CAP_PERFMON)?;
        }
        bpf_map_type_BPF_MAP_TYPE_STRUCT_OPS => {
            return error!(EPERM);
        }
        _ => {}
    }
    Ok(())
}

/// An opaque reference to an eBPF map used only when linking into an [`ebpf::EbpfProgram`].
///
/// Unlike [`PinnedMap`], this wrapper does not implement `Deref<Target = Map>` and does not expose
/// any lock-acquiring map methods to Starnix code. It only implements [`MapReference`] (whose
/// methods are lock-free) so linked programs can keep the underlying [`Map`] pinned and pass its
/// pointer to `ebpf_api` helpers. Every `ebpf_api` helper invokes
/// [`ebpf_api::MapsContext::on_map_access`] to acquire `ebpf_suspend_lock` before touching any
/// shared-VMO map lock.
#[derive(Debug, Clone)]
pub struct LinkedBpfMap(PinnedMap);

impl MapReference for LinkedBpfMap {
    fn schema(&self) -> &MapSchema {
        self.0.schema()
    }

    fn as_bpf_value(&self) -> BpfValue {
        self.0.as_bpf_value()
    }

    fn get_data_ptr(&self) -> Option<BpfValue> {
        self.0.get_data_ptr()
    }
}

#[derive(Debug, Default)]
struct BpfMapState {
    memory_object: Option<Arc<MemoryObject>>,
    readonly_memory_object: Option<Arc<MemoryObject>>,
    is_frozen: bool,
}

/// A BPF map and Starnix-specific metadata.
///
/// Lock-free metadata and VMO handle accessors (`schema`, `vmo`, `share`) are exposed directly.
/// Operations that may acquire shared-VMO `RwMapLock`s are accessible only through [`Self::locked`],
/// which requires an [`EbpfSuspendGuard`] so container suspension cannot freeze a Starnix thread
/// while it holds a shared-VMO map lock.
#[derive(Debug)]
pub struct BpfMap {
    id: BpfMapId,
    map: PinnedMap,

    /// The internal state of the map object.
    state: LockDepMutex<BpfMapState, EbpfMapStateLevel>,

    /// The security state associated with this bpf Map.
    pub security_state: security::BpfMapState,

    /// Reference to the `Kernel`. Used to unregister `self` on drop.
    kernel: Weak<Kernel>,
}

impl BpfMap {
    pub fn new(
        current_task: &CurrentTask,
        schema: MapSchema,
        name: &str,
        security_state: security::BpfMapState,
    ) -> Result<BpfMapHandle, Errno> {
        check_map_create_access(current_task, &schema)?;

        let map = Map::new(schema, name).map_err(map_error_to_errno)?;
        let map = BpfMapHandle::new(
            Self {
                id: new_map_id(),
                map,
                state: Default::default(),
                security_state,
                kernel: Arc::downgrade(current_task.kernel()),
            }
            .into(),
        );
        current_task.kernel().ebpf_state.register_map(&map);
        Ok(map)
    }

    pub fn id(&self) -> BpfMapId {
        self.id
    }

    pub fn schema(&self) -> &MapSchema {
        &self.map.schema
    }

    pub fn vmo(&self) -> &Arc<zx::Vmo> {
        self.map.vmo()
    }

    pub fn share(&self) -> Result<febpf::Map, MapError> {
        self.map.share()
    }

    /// Returns a reference to the underlying [`Map`] for operations that may acquire `RwMapLock`.
    ///
    /// Requiring an [`EbpfSuspendGuard`] enforces at compile time that `ebpf_suspend_lock` is held
    /// for the entire lifetime of the returned `&Map` and any [`ebpf_api::MapValueRef`] borrowed
    /// from it (whose `Drop` may also acquire `RwMapLock`). Returning `&Map` (which is `!Clone`)
    /// rather than `&PinnedMap` prevents callers from cloning the handle to outlive `_guard`.
    pub(crate) fn locked<'a>(&'a self, _guard: &'a EbpfSuspendGuard<'_>) -> &'a Map {
        &self.map
    }

    /// Returns an opaque [`LinkedBpfMap`] reference for linking into an [`ebpf::EbpfProgram`].
    ///
    /// Linked programs access maps exclusively through `ebpf_api` helpers, which invoke
    /// [`ebpf_api::MapsContext::on_map_access`] before acquiring any shared-VMO map lock.
    pub(super) fn linked_map(&self) -> LinkedBpfMap {
        LinkedBpfMap(self.map.clone())
    }

    pub(crate) fn frozen<'a>(&'a self) -> impl Deref<Target = bool> + 'a {
        let guard = self.state.lock();
        LockDepGuard::map(guard, |s| &mut s.is_frozen)
    }

    pub(crate) fn freeze(&self) -> Result<(), Errno> {
        let mut state = self.state.lock();
        if state.is_frozen {
            return error!(EPERM);
        }
        if let Some(memory) = state.memory_object.take() {
            // The memory has been computed, check whether it is still in use.
            if let Err(memory) = Arc::try_unwrap(memory) {
                // There is other user of the memory. freeze must fail.
                state.memory_object = Some(memory);
                return error!(EBUSY);
            }
        }
        state.is_frozen = true;
        return Ok(());
    }

    pub(crate) fn get_memory(
        &self,
        length: usize,
        prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        let mut state = self.state.lock();
        let writable = prot.contains(ProtectionFlags::WRITE);
        if state.is_frozen && writable {
            return error!(EPERM);
        }

        let page_size = *PAGE_SIZE as usize;
        let schema = self.schema();
        match schema.map_type {
            bpf_map_type_BPF_MAP_TYPE_RINGBUF => {
                // Only the first page of a ring buffer can be mapped as writable.
                if length > page_size && writable {
                    return error!(EPERM);
                }
                if length > 2 * page_size + 2 * schema.max_entries as usize {
                    return error!(EINVAL);
                }
            }

            bpf_map_type_BPF_MAP_TYPE_ARRAY => {
                if !schema.flags.contains(MapFlags::Mmapable) {
                    return error!(EPERM);
                }

                let array_size = round_up_to_increment(
                    compute_map_storage_size(schema).map_err(|_| errno!(EINVAL))?,
                    page_size,
                )?;
                if length > array_size {
                    return error!(EINVAL);
                }

                if schema.flags.contains(MapFlags::ProgReadOnly) && writable {
                    return error!(EACCES);
                }
            }

            _ => return error!(ENODEV),
        };

        let memory_object =
            if writable { &mut state.memory_object } else { &mut state.readonly_memory_object };
        if let Some(memory) = memory_object.as_ref() {
            return Ok(memory.clone());
        }

        let new_memory_object = match schema.map_type {
            bpf_map_type_BPF_MAP_TYPE_RINGBUF => {
                if writable {
                    MemoryObject::from(
                        self.vmo()
                            .create_child(
                                zx::VmoChildOptions::SLICE,
                                page_size as u64,
                                page_size as u64,
                            )
                            .map_err(|_| errno!(EIO))?,
                    )
                } else {
                    let clone_size = 2 * page_size + schema.max_entries as usize;
                    MemoryObject::RingBuf(
                        self.vmo()
                            .create_child(
                                zx::VmoChildOptions::SLICE | zx::VmoChildOptions::NO_WRITE,
                                page_size as u64,
                                clone_size as u64,
                            )
                            .map_err(|_| errno!(EIO))?
                            .into(),
                    )
                }
            }

            bpf_map_type_BPF_MAP_TYPE_ARRAY => {
                let rights = if writable {
                    zx::Rights::SAME_RIGHTS
                } else {
                    self.vmo().basic_info().map_err(|_| errno!(EIO))?.rights - zx::Rights::WRITE
                };
                MemoryObject::from(self.vmo().duplicate_handle(rights).map_err(|_| errno!(EIO))?)
            }
            _ => return error!(ENODEV),
        };

        let memory = Arc::new(new_memory_object);
        *memory_object = Some(memory.clone());
        Ok(memory)
    }
}

impl Releasable for BpfMap {
    type Context<'a> = &'a CurrentTask;

    fn release<'a>(self, _current_task: &'a CurrentTask) {
        if let Some(kernel) = self.kernel.upgrade() {
            kernel.ebpf_state.unregister_map(self.id);
        }
    }
}

pub enum BpfMapReleaserAction {}
impl ReleaserAction<BpfMap> for BpfMapReleaserAction {
    fn release(map: ReleaseGuard<BpfMap>) {
        register_delayed_release(map);
    }
}
pub type BpfMapReleaser = ObjectReleaser<BpfMap, BpfMapReleaserAction>;
pub type BpfMapHandle = Arc<BpfMapReleaser>;
pub type WeakBpfMapHandle = Weak<BpfMapReleaser>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::spawn_kernel_and_run;
    use starnix_uapi::bpf_map_type_BPF_MAP_TYPE_HASH;

    #[::fuchsia::test]
    async fn test_bpf_map_lock_free_and_locked_accessors() {
        spawn_kernel_and_run(async |current_task| {
            let hash_schema = MapSchema {
                map_type: bpf_map_type_BPF_MAP_TYPE_HASH,
                key_size: 4,
                value_size: 8,
                max_entries: 4,
                flags: MapFlags::empty(),
            };
            let hash_map = BpfMap::new(
                current_task,
                hash_schema,
                "test_hash",
                security::bpf_map_alloc(current_task),
            )
            .expect("create hash map");

            // Lock-free accessors work without acquiring `ebpf_suspend_lock`.
            assert_eq!(*hash_map.schema(), hash_schema);
            let shared = hash_map.share().expect("share hash map");
            assert_eq!(shared.vmo.as_ref().unwrap().koid(), hash_map.vmo().koid());
            let linked_hash = hash_map.linked_map();
            assert_eq!(*linked_hash.schema(), hash_schema);

            // Lock-acquiring operations require an `EbpfSuspendGuard`.
            let key = 42u32.to_ne_bytes();
            let mut val = 0x0102030405060708u64.to_ne_bytes();
            {
                let suspend_lock =
                    current_task.kernel().suspend_resume_manager.acquire_ebpf_suspend_lock();
                let locked = hash_map.locked(&suspend_lock);
                assert_eq!(
                    linked_hash.as_bpf_value().as_u64(),
                    BpfValue::from(locked as *const Map).as_u64()
                );

                locked.update(&key, (&mut val[..]).into(), 0).expect("update hash map");
                assert_eq!(locked.load(&key).as_deref(), Some(&val[..]));
                assert_eq!(locked.get_next_key(None).as_deref(), Ok(&key[..]));

                // Borrow a ref-counted `MapValueRef` and delete the entry while holding it so
                // dropping `value_ref` exercises returning the entry to the free list while
                // `suspend_lock` is still held.
                let value_ref = locked.lookup(&key).expect("lookup hash entry");
                assert!(value_ref.is_ref_counted());
                assert_eq!(&value_ref.ptr().load::<8>()[..], &val[..]);
                locked.delete(&key).expect("delete hash entry");
                drop(value_ref);

                assert_eq!(locked.load(&key), None);
            }

            // Verify `LinkedBpfMap::get_data_ptr` for an array map.
            let array_schema = MapSchema {
                map_type: bpf_map_type_BPF_MAP_TYPE_ARRAY,
                key_size: 4,
                value_size: 8,
                max_entries: 2,
                flags: MapFlags::empty(),
            };
            let array_map = BpfMap::new(
                current_task,
                array_schema,
                "test_array",
                security::bpf_map_alloc(current_task),
            )
            .expect("create array map");
            let linked_array = array_map.linked_map();
            assert_eq!(*linked_array.schema(), array_schema);
            assert!(linked_array.get_data_ptr().is_some());

            // Verify ringbuf lock-free `get_memory` and locked `can_read`.
            let ringbuf_schema = MapSchema {
                map_type: bpf_map_type_BPF_MAP_TYPE_RINGBUF,
                key_size: 0,
                value_size: 0,
                max_entries: *PAGE_SIZE as u32,
                flags: MapFlags::empty(),
            };
            let ringbuf_map = BpfMap::new(
                current_task,
                ringbuf_schema,
                "test_ringbuf",
                security::bpf_map_alloc(current_task),
            )
            .expect("create ringbuf map");
            assert!(ringbuf_map.get_memory(*PAGE_SIZE as usize, ProtectionFlags::READ).is_ok());
            {
                let suspend_lock =
                    current_task.kernel().suspend_resume_manager.acquire_ebpf_suspend_lock();
                assert_eq!(ringbuf_map.locked(&suspend_lock).can_read(), Some(false));
            }

            drop(ringbuf_map);
            drop(array_map);
            drop(hash_map);
            current_task.trigger_delayed_releaser();
            fuchsia_rcu::rcu_run_callbacks();
        })
        .await;
    }
}
