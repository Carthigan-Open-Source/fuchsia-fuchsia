// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::security;
use crate::task::CurrentTask;
use crate::vfs::{FileSystem, FileSystemHandle, FileSystemOptions, FsStr, FsString};
use starnix_sync::{FsRegistryLock, FsRegistrySingletonLock, LockDepMutex};
use starnix_uapi::errors::Errno;
use starnix_uapi::fs_type::FileSystemTypeFlags;
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

type CreateFs = Arc<
    dyn Fn(&CurrentTask, FileSystemOptions) -> Result<FileSystemHandle, Errno>
        + Send
        + Sync
        + 'static,
>;

#[derive(Default)]
struct SingletonState {
    fs: Weak<FileSystem>,
    generation: u64,
}

type SingletonCache = Arc<LockDepMutex<SingletonState, FsRegistrySingletonLock>>;

#[derive(Clone)]
struct FsRegistryEntry {
    flags: FileSystemTypeFlags,
    create_fs: CreateFs,
    singleton: Option<SingletonCache>,
}

impl FsRegistryEntry {
    fn create(
        &self,
        current_task: &CurrentTask,
        fs_type: &FsStr,
        options: FileSystemOptions,
    ) -> Result<FileSystemHandle, Errno> {
        let kernel = current_task.kernel();
        // Parse LSM mount options upfront so cached or option-ignoring filesystems
        // (e.g., `sysfs`, `selinuxfs`, or cached singletons) cannot bypass option validation
        // or superblock-compatibility checks.
        let mount_options = security::sb_eat_lsm_opts(kernel, &mut options.params.clone())?;
        let create_instance = |options| -> Result<FileSystemHandle, Errno> {
            let fs = (self.create_fs)(current_task, options)?;
            assert_eq!(fs_type, fs.name(), "FileSystem::name() must match the registered name.");
            security::file_system_check_mount_options(kernel, &fs, &mount_options)?;
            security::file_system_resolve_security(current_task, &fs)?;
            Ok(fs)
        };
        let Some(singleton) = &self.singleton else {
            return create_instance(options);
        };

        loop {
            let (existing, expected_generation) = {
                let cached = singleton.lock();
                (cached.fs.upgrade(), cached.generation)
            };
            if let Some(existing) = existing {
                security::file_system_check_mount_options(kernel, &existing, &mount_options)?;
                security::file_system_resolve_security(current_task, &existing)?;
                return Ok(existing);
            }

            let fs = create_instance(options.clone())?;

            let existing = {
                let mut cached = singleton.lock();
                if let Some(existing) = cached.fs.upgrade() {
                    Some(existing)
                } else if cached.generation == expected_generation {
                    cached.fs = Arc::downgrade(&fs);
                    cached.generation = cached.generation.wrapping_add(1);
                    return Ok(fs);
                } else {
                    None
                }
            };
            if let Some(existing) = existing {
                security::file_system_check_mount_options(kernel, &existing, &mount_options)?;
                return Ok(existing);
            }
            // Another mount superseded `expected_generation` and was unmounted before this
            // constructor returned, so `fs` may hold stale state; discard it and retry.
        }
    }
}

#[derive(Default)]
pub struct FsRegistry {
    registry: LockDepMutex<BTreeMap<FsString, FsRegistryEntry>, FsRegistryLock>,
}

impl FsRegistry {
    pub fn register<F>(&self, fs_type: &FsStr, flags: FileSystemTypeFlags, create_fs: F)
    where
        F: Fn(&CurrentTask, FileSystemOptions) -> Result<FileSystemHandle, Errno>
            + Send
            + Sync
            + 'static,
    {
        self.register_inner(fs_type, flags, Arc::new(create_fs), None);
    }

    /// Registers a filesystem type whose live superblock is shared across active mounts in the same
    /// kernel and released once all references drop.
    ///
    /// Mount `options` are passed to `create_fs` only when constructing a new superblock (when no
    /// cached singleton exists); subsequent mounts while a superblock is live reuse the cached
    /// instance. Concurrent mounts with no live superblock may invoke `create_fs` in parallel,
    /// discard losing instances once the first succeeds, and retry if a winning mount is
    /// installed and released before insertion completes.
    ///
    /// # Panics
    ///
    /// Panics if `fs_type` is already registered.
    pub fn register_singleton<F>(&self, fs_type: &FsStr, flags: FileSystemTypeFlags, create_fs: F)
    where
        F: Fn(&CurrentTask, FileSystemOptions) -> Result<FileSystemHandle, Errno>
            + Send
            + Sync
            + 'static,
    {
        self.register_inner(fs_type, flags, Arc::new(create_fs), Some(Arc::default()));
    }

    fn register_inner(
        &self,
        fs_type: &FsStr,
        flags: FileSystemTypeFlags,
        create_fs: CreateFs,
        singleton: Option<SingletonCache>,
    ) {
        let entry = FsRegistryEntry { flags, create_fs, singleton };
        let existing = self.registry.lock().insert(fs_type.into(), entry);
        assert!(existing.is_none(), "filesystem type {fs_type} is already registered");
    }

    pub fn create(
        &self,
        current_task: &CurrentTask,
        fs_type: &FsStr,
        options: FileSystemOptions,
    ) -> Option<Result<FileSystemHandle, Errno>> {
        let entry = self.registry.lock().get(fs_type).cloned()?;
        Some(entry.create(current_task, fs_type, options))
    }

    pub fn list_all(&self) -> Vec<(FsString, FileSystemTypeFlags)> {
        self.registry.lock().iter().map(|(name, entry)| (name.clone(), entry.flags)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{create_testfs, spawn_kernel_and_run, spawn_kernel_with_selinux_and_run};
    use crate::vfs::{CacheMode, FileSystemOps};
    use assert_matches::assert_matches;
    use fs_args::MountParams;
    use starnix_types::vfs::default_statfs;
    use starnix_uapi::{errno, statfs};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn test_fs_registry_list_all_flags() {
        let registry = FsRegistry::default();
        registry.register(
            b"test_nodev".into(),
            FileSystemTypeFlags::empty(),
            |_task, _options| unreachable!(),
        );
        registry.register(
            b"test_dev".into(),
            FileSystemTypeFlags::REQUIRES_DEV,
            |_task, _options| unreachable!(),
        );

        let list = registry.list_all();
        assert_eq!(
            list,
            vec![
                (b"test_dev".into(), FileSystemTypeFlags::REQUIRES_DEV),
                (b"test_nodev".into(), FileSystemTypeFlags::empty()),
            ]
        );
    }

    struct TestSingletonFs;

    impl FileSystemOps for TestSingletonFs {
        fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
            Ok(default_statfs(0))
        }
        fn name(&self) -> &'static FsStr {
            "test".into()
        }
    }

    #[::fuchsia::test]
    async fn test_fs_registry_singleton_weak_cache() {
        const TEST_SELINUX_POLICY: &[u8] = include_bytes!(
            "../../../lib/selinux/testdata/policies/prebuilt/bounded_transition_policy"
        );

        spawn_kernel_with_selinux_and_run(async |current_task, _security_server| {
            security::selinuxfs_load_policy(current_task, TEST_SELINUX_POLICY.to_vec())
                .expect("load policy");

            let create_calls = Arc::new(AtomicUsize::new(0));
            let create_calls_clone = Arc::clone(&create_calls);
            let registry = FsRegistry::default();
            registry.register_singleton(
                b"test".into(),
                FileSystemTypeFlags::empty(),
                move |task, options| {
                    create_calls_clone.fetch_add(1, Ordering::Relaxed);
                    FileSystem::new(task.kernel(), CacheMode::Uncached, TestSingletonFs, options)
                },
            );

            // Conflicting SELinux options must fail upfront before calling `create_fs`.
            let mut conflicting = FileSystemOptions::default();
            conflicting.params = MountParams::parse(
                "context=system_u:object_r:unconfined_t:s0,\
                 defcontext=system_u:object_r:unconfined_t:s0"
                    .into(),
            )
            .expect("parse conflicting mount params");
            assert_matches!(
                registry.create(current_task, b"test".into(), conflicting),
                Some(Err(e)) if e == errno!(EINVAL)
            );
            assert_eq!(create_calls.load(Ordering::Relaxed), 0);

            // Failed security resolution (invalid context) must fail without caching `fs`.
            let mut invalid = FileSystemOptions::default();
            invalid.params =
                MountParams::parse("context=test_u:object_r:invalid_context_t:s0".into())
                    .expect("parse invalid mount params");
            assert_matches!(
                registry.create(current_task, b"test".into(), invalid),
                Some(Err(e)) if e == errno!(EINVAL)
            );
            assert_eq!(create_calls.load(Ordering::Relaxed), 1);

            // Subsequent mount creates a fresh instance and shares it while live.
            let fs1 = registry
                .create(current_task, b"test".into(), FileSystemOptions::default())
                .expect("registered")
                .expect("create fs1");
            let fs2 = registry
                .create(current_task, b"test".into(), FileSystemOptions::default())
                .expect("registered")
                .expect("create fs2");
            assert!(Arc::ptr_eq(&fs1, &fs2));
            assert_eq!(create_calls.load(Ordering::Relaxed), 2);

            // Mismatched SELinux options on a live singleton must be rejected without calling
            // `create_fs`.
            let mut mismatched = FileSystemOptions::default();
            mismatched.params =
                MountParams::parse("context=system_u:object_r:unconfined_t:s0".into())
                    .expect("parse mismatched mount params");
            assert_matches!(
                registry.create(current_task, b"test".into(), mismatched),
                Some(Err(e)) if e == errno!(EINVAL)
            );
            assert_eq!(create_calls.load(Ordering::Relaxed), 2);

            // Dropping all live handles releases the cached weak superblock so the next mount
            // allocates a new one.
            drop(fs2);
            let weak = Arc::downgrade(&fs1);
            drop(fs1);
            assert!(weak.upgrade().is_none());

            let _fs3 = registry
                .create(current_task, b"test".into(), FileSystemOptions::default())
                .expect("registered")
                .expect("create fs3");
            assert_eq!(create_calls.load(Ordering::Relaxed), 3);
        })
        .await;
    }

    struct SnapshottingSingletonFs {
        snapshot: usize,
    }

    impl FileSystemOps for SnapshottingSingletonFs {
        fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
            Ok(default_statfs(0))
        }
        fn name(&self) -> &'static FsStr {
            "test".into()
        }
    }

    #[::fuchsia::test]
    async fn test_fs_registry_singleton_retries_after_concurrent_unmount() {
        spawn_kernel_and_run(async |current_task| {
            let state_version = Arc::new(AtomicUsize::new(0));
            let create_calls = Arc::new(AtomicUsize::new(0));
            let registry = Arc::new(FsRegistry::default());

            let state_version_clone = Arc::clone(&state_version);
            let create_calls_clone = Arc::clone(&create_calls);
            let weak_registry = Arc::downgrade(&registry);
            registry.register_singleton(
                b"test".into(),
                FileSystemTypeFlags::empty(),
                move |task, options| {
                    let call = create_calls_clone.fetch_add(1, Ordering::SeqCst);
                    let snapshot = state_version_clone.load(Ordering::SeqCst);
                    if call == 0 {
                        // Simulate another mount installing, mutating shared kernel state, and
                        // unmounting while this mount still holds its pre-mutation snapshot.
                        let inner_registry = weak_registry.upgrade().expect("registry is live");
                        let winning_fs = inner_registry
                            .create(task, b"test".into(), FileSystemOptions::default())
                            .expect("registered")
                            .expect("create winning fs");
                        state_version_clone.store(1, Ordering::SeqCst);
                        drop(winning_fs);
                    }
                    FileSystem::new(
                        task.kernel(),
                        CacheMode::Uncached,
                        SnapshottingSingletonFs { snapshot },
                        options,
                    )
                },
            );

            let fs = registry
                .create(current_task, b"test".into(), FileSystemOptions::default())
                .expect("registered")
                .expect("create retried fs");
            assert_eq!(create_calls.load(Ordering::SeqCst), 3);
            assert_eq!(fs.downcast_ops::<SnapshottingSingletonFs>().expect("downcast").snapshot, 1);

            let cached = registry
                .create(current_task, b"test".into(), FileSystemOptions::default())
                .expect("registered")
                .expect("reuse retried fs");
            assert!(Arc::ptr_eq(&fs, &cached));
            assert_eq!(create_calls.load(Ordering::SeqCst), 3);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fs_registry_validates_selinux_options_for_cached_fs() {
        const TEST_SELINUX_POLICY: &[u8] = include_bytes!(
            "../../../lib/selinux/testdata/policies/prebuilt/bounded_transition_policy"
        );

        spawn_kernel_with_selinux_and_run(async |current_task, _security_server| {
            security::selinuxfs_load_policy(current_task, TEST_SELINUX_POLICY.to_vec())
                .expect("load policy");

            let cached_fs = create_testfs(current_task.kernel());
            let fs_name = cached_fs.name();
            security::file_system_resolve_security(current_task, &cached_fs)
                .expect("resolve cached fs security");
            let create_calls = Arc::new(AtomicUsize::new(0));
            let create_calls_clone = Arc::clone(&create_calls);
            let registry = FsRegistry::default();
            registry.register(fs_name, FileSystemTypeFlags::empty(), move |_task, _options| {
                create_calls_clone.fetch_add(1, Ordering::Relaxed);
                Ok(cached_fs.clone())
            });

            // Conflicting SELinux options must be rejected upfront before invoking `create_fs`.
            let mut conflicting = FileSystemOptions::default();
            conflicting.params = MountParams::parse(
                "context=system_u:object_r:unconfined_t:s0,\
                 defcontext=system_u:object_r:unconfined_t:s0"
                    .into(),
            )
            .expect("parse conflicting mount params");
            assert_matches!(
                registry.create(current_task, fs_name, conflicting),
                Some(Err(e)) if e == errno!(EINVAL)
            );
            assert_eq!(create_calls.load(Ordering::Relaxed), 0);

            // Non-conflicting SELinux options that differ from the cached superblock's options
            // must be rejected after `create_fs` returns the cached handle.
            let mut mismatched = FileSystemOptions::default();
            mismatched.params =
                MountParams::parse("context=system_u:object_r:unconfined_t:s0".into())
                    .expect("parse mismatched mount params");
            assert_matches!(
                registry.create(current_task, fs_name, mismatched),
                Some(Err(e)) if e == errno!(EINVAL)
            );
            assert_eq!(create_calls.load(Ordering::Relaxed), 1);

            // Matching (empty) SELinux mount options succeed on the cached filesystem.
            assert_matches!(
                registry.create(current_task, fs_name, FileSystemOptions::default()),
                Some(Ok(_))
            );
            assert_eq!(create_calls.load(Ordering::Relaxed), 2);
        })
        .await;
    }
}
