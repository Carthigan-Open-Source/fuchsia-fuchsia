// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Implementation of (e)BPF.
//!
//! BPF stands for Berkeley Packet Filter and is an API introduced in BSD that allows filtering
//! network packets by running little programs in the kernel. eBPF stands for extended BFP and
//! is a Linux extension of BPF that allows hooking BPF programs into many different
//! non-networking-related contexts.

pub mod attachments;
pub mod btf;
pub mod context;
pub mod fs;
pub mod map;
pub mod program;
pub mod syscalls;

use crate::bpf::attachments::EbpfAttachments;
use crate::bpf::btf::{BpfTypeFormatHandle, BtfId, WeakBpfTypeFormatHandle};
use crate::bpf::map::{BpfMapHandle, BpfMapId, WeakBpfMapHandle};
use crate::bpf::program::{ProgramHandle, ProgramId, WeakProgramHandle};
use crate::security;
use crate::task::CurrentTask;
use ebpf::MapFlags;
use fuchsia_rcu::RcuReadScope;
use starnix_rcu::RcuHashMap;
use starnix_uapi::auth::{CAP_SYS_ADMIN, Capabilities};
use starnix_uapi::errors::Errno;
use starnix_uapi::{bpf_map_type_BPF_MAP_TYPE_SK_STORAGE, error};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use zerocopy::IntoBytes as _;

const MIN_BTF_ID: BtfId = 1;
const MAX_BTF_ID: BtfId = i32::MAX as u32 - 1;

/// Checks if `current_task` has either `capability` or [`CAP_SYS_ADMIN`], matching Linux
/// capability auditing behavior.
///
/// In Linux, `capability` is checked first with auditing. If `capability` is absent, an audit
/// denial is generated for `capability`, and [`CAP_SYS_ADMIN`] is checked as a fallback with auditing.
/// If [`CAP_SYS_ADMIN`] is also absent, an audit denial is generated for [`CAP_SYS_ADMIN`].
pub(crate) fn check_cap_or_sys_admin(
    current_task: &CurrentTask,
    capability: Capabilities,
) -> Result<(), Errno> {
    if security::check_task_capable(current_task, capability).is_ok() {
        return Ok(());
    }
    security::check_task_capable(current_task, CAP_SYS_ADMIN)
}

/// Stores global eBPF state.
pub struct EbpfState {
    pub attachments: EbpfAttachments,

    programs: RcuHashMap<ProgramId, WeakProgramHandle>,
    maps: RcuHashMap<BpfMapId, WeakBpfMapHandle>,
    btfs: RcuHashMap<BtfId, WeakBpfTypeFormatHandle>,
    /// Next candidate BTF ID in `[MIN_BTF_ID, MAX_BTF_ID]`; accessed only under `self.btfs.lock()`.
    next_btf_id: AtomicU32,
}

impl Default for EbpfState {
    fn default() -> Self {
        Self {
            attachments: EbpfAttachments::default(),
            programs: RcuHashMap::default(),
            maps: RcuHashMap::default(),
            btfs: RcuHashMap::default(),
            next_btf_id: AtomicU32::new(MIN_BTF_ID),
        }
    }
}

impl EbpfState {
    fn register_program(&self, program: &ProgramHandle) {
        self.programs.insert(program.id(), Arc::downgrade(program));
    }

    fn unregister_program(&self, id: ProgramId) {
        self.programs.remove(&id).expect("Missing eBPF program");
    }

    fn get_next_program_id(&self, start_id: ProgramId) -> Option<ProgramId> {
        let scope = RcuReadScope::new();
        self.programs.keys(&scope).copied().filter(|&id| id > start_id).min()
    }

    fn get_program_by_id(&self, id: ProgramId) -> Option<ProgramHandle> {
        let scope = RcuReadScope::new();
        self.programs.get(&scope, &id).and_then(|p| p.upgrade())
    }

    fn register_map(&self, map: &BpfMapHandle) {
        self.maps.insert(map.id(), Arc::downgrade(map));
    }

    fn unregister_map(&self, id: BpfMapId) {
        self.maps.remove(&id).expect("Missing eBPF map");
    }

    fn get_next_map_id(&self, start_id: BpfMapId) -> Option<BpfMapId> {
        let scope = RcuReadScope::new();
        self.maps.keys(&scope).copied().filter(|&id| id > start_id).min()
    }

    fn get_map_by_id(&self, id: BpfMapId) -> Option<BpfMapHandle> {
        let scope = RcuReadScope::new();
        self.maps.get(&scope, &id).and_then(|m| m.upgrade())
    }

    fn allocate_and_register_btf(
        &self,
        build: impl FnOnce(BtfId) -> BpfTypeFormatHandle,
    ) -> Result<BpfTypeFormatHandle, Errno> {
        self.allocate_and_register_btf_with_max(MAX_BTF_ID, build)
    }

    fn allocate_and_register_btf_with_max(
        &self,
        max_id: BtfId,
        build: impl FnOnce(BtfId) -> BpfTypeFormatHandle,
    ) -> Result<BpfTypeFormatHandle, Errno> {
        debug_assert!((MIN_BTF_ID..=MAX_BTF_ID).contains(&max_id));
        let mut btfs = self.btfs.lock();
        if btfs.len() >= max_id as usize {
            return error!(ENOSPC);
        }
        let start = self.next_btf_id.load(Ordering::Relaxed);
        let mut candidate = if (MIN_BTF_ID..=max_id).contains(&start) { start } else { MIN_BTF_ID };
        for _ in 0..max_id {
            let next = if candidate == max_id { MIN_BTF_ID } else { candidate + 1 };
            // Skip both live objects and dropped objects awaiting delayed release so
            // `unregister_btf` cannot remove a newly registered entry or panic later.
            if btfs.get(&candidate).is_none() {
                let handle = build(candidate);
                let prev = btfs.insert(candidate, Arc::downgrade(&handle));
                debug_assert!(prev.is_none());
                self.next_btf_id.store(next, Ordering::Relaxed);
                return Ok(handle);
            }
            candidate = next;
        }
        error!(ENOSPC)
    }

    fn unregister_btf(&self, id: BtfId) {
        self.btfs.remove(&id).expect("Missing eBPF BTF object");
    }

    fn get_next_btf_id(&self, start_id: BtfId) -> Option<BtfId> {
        let scope = RcuReadScope::new();
        self.btfs
            .iter(&scope)
            .filter(|&(&id, btf)| id > start_id && btf.strong_count() > 0)
            .map(|(&id, _)| id)
            .min()
    }

    fn get_btf_by_id(&self, id: BtfId) -> Option<BpfTypeFormatHandle> {
        let scope = RcuReadScope::new();
        self.btfs.get(&scope, &id).and_then(|b| b.upgrade())
    }

    /// Removes the socket with the specified `cookie` from all `sk_storage` maps.
    // TODO(https://fxbug.dev/508735530): Move sk_storage cleanup to Netstack.
    pub fn remove_sk_storage_entries(&self, current_task: &CurrentTask, cookie: u64) {
        if self.maps.is_empty() {
            return;
        }
        let suspend_lock = current_task.kernel().suspend_resume_manager.acquire_ebpf_suspend_lock();
        let scope = RcuReadScope::new();
        for weak_map in self.maps.values(&scope) {
            if let Some(map) = weak_map.upgrade()
                && map.schema().map_type == bpf_map_type_BPF_MAP_TYPE_SK_STORAGE
            {
                let _ = map.locked(&suspend_lock).delete(cookie.as_bytes());
            }
        }
    }

    /// Clones `sk_storage` map entries with `BPF_F_CLONE` from `parent_cookie` socket to
    /// `child_cookie` socket.
    pub fn clone_sk_storage_entries(
        &self,
        current_task: &CurrentTask,
        parent_cookie: u64,
        child_cookie: u64,
    ) {
        if self.maps.is_empty() {
            return;
        }
        let suspend_lock = current_task.kernel().suspend_resume_manager.acquire_ebpf_suspend_lock();
        let scope = RcuReadScope::new();
        for weak_map in self.maps.values(&scope) {
            if let Some(map) = weak_map.upgrade()
                && map.schema().map_type == bpf_map_type_BPF_MAP_TYPE_SK_STORAGE
                && map.schema().flags.contains(MapFlags::Clone)
            {
                let locked_map = map.locked(&suspend_lock);
                if let Some(mut val) = locked_map.load(parent_cookie.as_bytes()) {
                    let _ = locked_map.update(child_cookie.as_bytes(), (&mut val[..]).into(), 0);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bpf::btf::BpfTypeFormat;
    use crate::bpf::map::BpfMap;
    use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
    use crate::testing::spawn_kernel_and_run;
    use ebpf::MapSchema;
    use ebpf_api::btf::BtfTypes;
    use starnix_uapi::{
        BTF_KIND_PTR, BTF_MAGIC, BTF_VERSION, bpf_map_type_BPF_MAP_TYPE_ARRAY, btf_header, errno,
    };
    use std::sync::atomic::AtomicBool;

    const PARENT_COOKIE_BASE: u64 = 10_000;
    const CHILD_COOKIE_BASE: u64 = 20_000;
    const STRESS_WRITER_ITERATIONS: usize = 50;
    const STRESS_READER_THREADS: u64 = 2;
    const RELEASER_DRAIN_INTERVAL: u32 = 16;

    fn create_sk_storage_map(current_task: &CurrentTask, clone_flag: bool) -> BpfMapHandle {
        let mut flags = MapFlags::NoPrealloc;
        if clone_flag {
            flags |= MapFlags::Clone;
        }
        let schema = MapSchema {
            map_type: bpf_map_type_BPF_MAP_TYPE_SK_STORAGE,
            key_size: 4,
            value_size: 8,
            max_entries: 0,
            flags,
        };
        BpfMap::new(current_task, schema, "sk_map", security::bpf_map_alloc(current_task))
            .expect("create sk_storage map")
    }

    #[::fuchsia::test]
    async fn test_sk_storage_clone_and_remove() {
        spawn_kernel_and_run(async |current_task| {
            let ebpf_state = &current_task.kernel().ebpf_state;
            let cloneable_map = create_sk_storage_map(current_task, true);
            let non_cloneable_map = create_sk_storage_map(current_task, false);
            let array_map = BpfMap::new(
                current_task,
                MapSchema {
                    map_type: bpf_map_type_BPF_MAP_TYPE_ARRAY,
                    key_size: 4,
                    value_size: 8,
                    max_entries: 1,
                    flags: MapFlags::empty(),
                },
                "arr_map",
                security::bpf_map_alloc(current_task),
            )
            .expect("create array map");

            assert_eq!(ebpf_state.maps.len(), 3);
            assert!(ebpf_state.get_map_by_id(cloneable_map.id()).is_some());
            assert_eq!(
                ebpf_state.get_next_map_id(cloneable_map.id()),
                Some(non_cloneable_map.id())
            );
            assert_eq!(ebpf_state.get_next_map_id(non_cloneable_map.id()), Some(array_map.id()));
            assert_eq!(ebpf_state.get_next_map_id(array_map.id()), None);

            let parent_cookie: u64 = 1001;
            let child_cookie: u64 = 1002;
            let mut val1 = 0xdeadbeef_u64.to_ne_bytes();
            let mut val2 = 0xcafebabe_u64.to_ne_bytes();

            {
                let suspend_lock =
                    current_task.kernel().suspend_resume_manager.acquire_ebpf_suspend_lock();
                cloneable_map
                    .locked(&suspend_lock)
                    .update(parent_cookie.as_bytes(), (&mut val1[..]).into(), 0)
                    .expect("insert parent in cloneable_map");
                non_cloneable_map
                    .locked(&suspend_lock)
                    .update(parent_cookie.as_bytes(), (&mut val2[..]).into(), 0)
                    .expect("insert parent in non_cloneable_map");
            }

            // Hold `ebpf_state.maps.lock()` on another thread while invoking
            // `clone_sk_storage_entries` and `remove_sk_storage_entries` to verify that neither
            // method acquires `self.maps.lock()` (held on a separate thread because
            // `RcuHashMapLock` is terminal and cannot be held on the same thread while acquiring
            // `EbpfSuspendLock`).
            fn run_while_maps_locked(ebpf_state: &EbpfState, f: impl FnOnce()) {
                let locked = std::sync::Barrier::new(2);
                let done = std::sync::Barrier::new(2);
                std::thread::scope(|s| {
                    s.spawn(|| {
                        let _maps_guard = ebpf_state.maps.lock();
                        locked.wait();
                        done.wait();
                    });
                    locked.wait();
                    scopeguard::defer! {
                        done.wait();
                    }
                    f();
                });
            }

            run_while_maps_locked(ebpf_state, || {
                ebpf_state.clone_sk_storage_entries(current_task, parent_cookie, child_cookie);
            });

            {
                let suspend_lock =
                    current_task.kernel().suspend_resume_manager.acquire_ebpf_suspend_lock();
                assert_eq!(
                    cloneable_map.locked(&suspend_lock).load(child_cookie.as_bytes()).as_deref(),
                    Some(&val1[..])
                );
                assert!(
                    non_cloneable_map.locked(&suspend_lock).load(child_cookie.as_bytes()).is_none()
                );
            }

            run_while_maps_locked(ebpf_state, || {
                ebpf_state.remove_sk_storage_entries(current_task, parent_cookie);
            });
            {
                let suspend_lock =
                    current_task.kernel().suspend_resume_manager.acquire_ebpf_suspend_lock();
                assert!(
                    cloneable_map.locked(&suspend_lock).load(parent_cookie.as_bytes()).is_none()
                );
                assert!(
                    non_cloneable_map
                        .locked(&suspend_lock)
                        .load(parent_cookie.as_bytes())
                        .is_none()
                );
                assert_eq!(
                    cloneable_map.locked(&suspend_lock).load(child_cookie.as_bytes()).as_deref(),
                    Some(&val1[..])
                );
            }

            drop(array_map);
            drop(cloneable_map);
            drop(non_cloneable_map);
            current_task.trigger_delayed_releaser();
            fuchsia_rcu::rcu_run_callbacks();

            assert!(ebpf_state.maps.is_empty());

            // Calling both helpers with no registered maps is a no-op.
            ebpf_state.clone_sk_storage_entries(current_task, parent_cookie, child_cookie);
            ebpf_state.remove_sk_storage_entries(current_task, parent_cookie);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_concurrent_sk_storage_register_unregister_and_lookup() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let done = Arc::new(AtomicBool::new(false));

            let mut reader_results = Vec::new();
            for reader_idx in 0..STRESS_READER_THREADS {
                let done_clone = done.clone();
                let (res_fn, req) = SpawnRequestBuilder::new()
                    .with_sync_closure(move |task: &CurrentTask| {
                        let ebpf_state = &task.kernel().ebpf_state;
                        let parent_cookie = PARENT_COOKIE_BASE + reader_idx;
                        let child_cookie = CHILD_COOKIE_BASE + reader_idx;
                        let mut iteration = 0u32;
                        while !done_clone.load(Ordering::Relaxed) {
                            ebpf_state.clone_sk_storage_entries(task, parent_cookie, child_cookie);
                            ebpf_state.remove_sk_storage_entries(task, child_cookie);
                            iteration = iteration.wrapping_add(1);
                            if iteration % RELEASER_DRAIN_INTERVAL == 0 {
                                task.trigger_delayed_releaser();
                            }
                        }
                        task.trigger_delayed_releaser();
                    })
                    .build_with_sync_result();
                kernel.kthreads.spawner().spawn_from_request(req);
                reader_results.push(res_fn);
            }

            for _ in 0..STRESS_WRITER_ITERATIONS {
                let sk_map = create_sk_storage_map(current_task, true);
                let array_map = BpfMap::new(
                    current_task,
                    MapSchema {
                        map_type: bpf_map_type_BPF_MAP_TYPE_ARRAY,
                        key_size: 4,
                        value_size: 8,
                        max_entries: 1,
                        flags: MapFlags::empty(),
                    },
                    "arr_map",
                    security::bpf_map_alloc(current_task),
                )
                .expect("create array map");

                let mut value = 1234u64.to_ne_bytes();
                {
                    let suspend_lock =
                        current_task.kernel().suspend_resume_manager.acquire_ebpf_suspend_lock();
                    let locked = sk_map.locked(&suspend_lock);
                    for reader_idx in 0..STRESS_READER_THREADS {
                        let parent_cookie = PARENT_COOKIE_BASE + reader_idx;
                        let _ = locked.update(parent_cookie.as_bytes(), (&mut value[..]).into(), 0);
                    }
                }

                drop(array_map);
                drop(sk_map);
                current_task.trigger_delayed_releaser();
                fuchsia_rcu::rcu_run_callbacks();
            }

            done.store(true, Ordering::Relaxed);
            for res_fn in reader_results {
                res_fn().expect("reader thread completed");
            }
            current_task.trigger_delayed_releaser();
            fuchsia_rcu::rcu_run_callbacks();
        })
        .await;
    }

    fn minimal_btf_types() -> BtfTypes {
        let ptr_record: [u32; 3] = [0, BTF_KIND_PTR << 24, 0];
        let type_len = std::mem::size_of_val(&ptr_record) as u32;
        let header = btf_header {
            magic: BTF_MAGIC as u16,
            version: BTF_VERSION as u8,
            flags: 0,
            hdr_len: std::mem::size_of::<btf_header>() as u32,
            type_off: 0,
            type_len,
            str_off: type_len,
            str_len: 1,
        };
        let mut raw = Vec::with_capacity(std::mem::size_of::<btf_header>() + type_len as usize + 1);
        raw.extend_from_slice(header.as_bytes());
        raw.extend_from_slice(ptr_record.as_bytes());
        raw.push(0);
        BtfTypes::parse(raw).expect("parse minimal BTF")
    }

    #[::fuchsia::test]
    async fn test_btf_lookup_skips_dropped_before_delayed_release() {
        spawn_kernel_and_run(async |current_task| {
            let ebpf_state = &current_task.kernel().ebpf_state;
            let first =
                BpfTypeFormat::new(current_task, minimal_btf_types()).expect("create first BTF");
            let second =
                BpfTypeFormat::new(current_task, minimal_btf_types()).expect("create second BTF");
            let first_id = first.id();
            let second_id = second.id();

            assert_eq!(ebpf_state.btfs.len(), 2);
            assert_eq!(ebpf_state.get_next_btf_id(0), Some(first_id));
            assert!(ebpf_state.get_btf_by_id(first_id).is_some());

            // Dropping the last strong reference leaves a dead weak entry in `self.btfs` until
            // `trigger_delayed_releaser()` runs; lookups must skip it.
            drop(first);
            assert_eq!(ebpf_state.btfs.len(), 2);
            assert!(ebpf_state.get_btf_by_id(first_id).is_none());
            assert_eq!(ebpf_state.get_next_btf_id(0), Some(second_id));

            drop(second);
            assert_eq!(ebpf_state.get_next_btf_id(0), None);
            assert!(ebpf_state.get_btf_by_id(second_id).is_none());

            current_task.trigger_delayed_releaser();
            fuchsia_rcu::rcu_run_callbacks();
            assert!(ebpf_state.btfs.is_empty());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_btf_id_allocation_wraps_and_skips_occupied() {
        spawn_kernel_and_run(async |current_task| {
            let ebpf_state = &current_task.kernel().ebpf_state;
            let first =
                BpfTypeFormat::new(current_task, minimal_btf_types()).expect("create BTF 1");
            let second =
                BpfTypeFormat::new(current_task, minimal_btf_types()).expect("create BTF 2");
            assert_eq!(first.id(), 1);
            assert_eq!(second.id(), 2);

            // Drop `second` without running the delayed releaser so ID 2 remains occupied in
            // `self.btfs` while awaiting `unregister_btf`.
            drop(second);

            {
                let _guard = ebpf_state.btfs.lock();
                ebpf_state.next_btf_id.store(MAX_BTF_ID, Ordering::Relaxed);
            }
            let at_max = BpfTypeFormat::new(current_task, minimal_btf_types())
                .expect("create BTF at MAX_BTF_ID");
            assert_eq!(at_max.id(), MAX_BTF_ID);

            // Wrap past MAX_BTF_ID -> 1, skipping 0, live ID 1, and pending-release ID 2.
            let wrapped =
                BpfTypeFormat::new(current_task, minimal_btf_types()).expect("create wrapped BTF");
            assert_eq!(wrapped.id(), 3);
            assert_eq!(ebpf_state.get_next_btf_id(0), Some(1));
            assert_eq!(ebpf_state.get_next_btf_id(1), Some(3));
            assert_eq!(ebpf_state.get_next_btf_id(3), Some(MAX_BTF_ID));
            assert_eq!(ebpf_state.get_next_btf_id(MAX_BTF_ID), None);

            drop(first);
            drop(at_max);
            drop(wrapped);
            current_task.trigger_delayed_releaser();
            fuchsia_rcu::rcu_run_callbacks();
            assert!(ebpf_state.btfs.is_empty());

            // Exhausting a bounded range returns ENOSPC without inserting a third entry.
            let h1 = BpfTypeFormat::new_with_max_id(current_task, 2, minimal_btf_types())
                .expect("allocate first bounded ID");
            let h2 = BpfTypeFormat::new_with_max_id(current_task, 2, minimal_btf_types())
                .expect("allocate second bounded ID");
            assert_eq!((h1.id(), h2.id()), (1, 2));
            let err = BpfTypeFormat::new_with_max_id(current_task, 2, minimal_btf_types())
                .expect_err("exhausted range must fail");
            assert_eq!(err, errno!(ENOSPC));
            assert_eq!(ebpf_state.btfs.len(), 2);

            drop(h1);
            drop(h2);
            current_task.trigger_delayed_releaser();
            fuchsia_rcu::rcu_run_callbacks();
            assert!(ebpf_state.btfs.is_empty());
        })
        .await;
    }
}
