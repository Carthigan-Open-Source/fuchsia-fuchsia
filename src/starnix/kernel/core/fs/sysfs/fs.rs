// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fs::sysfs::device_tree::DevicetreeDirectory;
use crate::fs::sysfs::{build_kernel_directory, build_power_directory};
use crate::mm::PAGE_SIZE;
use crate::task::{CurrentTask, Kernel};
use crate::vfs::pseudo::simple_directory::SimpleDirectoryMutator;
use crate::vfs::{
    CacheMode, DirEntry, FileSystem, FileSystemHandle, FileSystemOps, FileSystemOptions, FsStr,
};
use starnix_logging::{Level, track_stub_log};
use starnix_types::vfs::default_statfs;
use starnix_uapi::errors::Errno;
use starnix_uapi::{SYSFS_MAGIC, errno, statfs};

struct SysFs;
impl FileSystemOps for SysFs {
    fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
        Ok(default_statfs(SYSFS_MAGIC))
    }
    fn name(&self) -> &'static FsStr {
        "sysfs".into()
    }
    fn is_kernfs(&self) -> bool {
        true
    }

    /// Like Linux, report regular sysfs attributes as one page long, whatever they contain when
    /// read. Some userspace tools seek to the end of an attribute to size their read buffer and
    /// skip reading it if that returns 0.
    ///
    /// Binary attributes, such as devicetree properties, are created with their real size
    /// directly via `FsNode::new_uncached` (see [`DevicetreeDirectory`]).
    fn default_file_size(&self) -> Option<usize> {
        Some(*PAGE_SIZE as usize)
    }
}

/// Reports lookups of missing `/sys` entries via `track_stub_log!`, to surface sysfs nodes that
/// userspace expects but which Starnix does not (yet) provide.
///
/// Each distinct missing path is logged once, and counted in the kernel's Inspect `stubs` node.
pub(super) fn sysfs_not_found_handler(entry: &DirEntry, name: &FsStr) -> Errno {
    let message = format!("Looking for {name} in {entry:?}");
    track_stub_log!(Level::Warn, TODO("https://fxbug.dev/493488790"), &message);
    errno!(ENOENT, message)
}

impl SysFs {
    fn new_fs(kernel: &Kernel, options: FileSystemOptions) -> FileSystemHandle {
        let fs =
            FileSystem::new(kernel, CacheMode::Cached(kernel.fs_cache_config()), SysFs, options)
                .expect("sysfs constructed with valid options");

        fn empty_dir(_: &SimpleDirectoryMutator) {}

        let registry = &kernel.device_registry;
        let root = &registry.objects.root;
        fs.create_root(fs.allocate_ino(), root.clone());
        if kernel.features.log_sysfs_lookup_misses {
            root.set_not_found_handler(sysfs_not_found_handler);
        }
        let dir = SimpleDirectoryMutator::new(fs.clone(), root.clone());

        let dir_mode = 0o755;
        dir.subdir("fs", dir_mode, |dir| {
            dir.subdir("selinux", dir_mode, empty_dir);
            dir.subdir("bpf", dir_mode, empty_dir);
            dir.subdir("cgroup", dir_mode, empty_dir);
            dir.subdir("fuse", dir_mode, |dir| {
                dir.subdir("connections", dir_mode, empty_dir);
            });
            dir.subdir("pstore", dir_mode, empty_dir);
        });

        dir.subdir("block", dir_mode, empty_dir);
        dir.subdir("bus", dir_mode, empty_dir);

        dir.subdir("dev", dir_mode, |dir| {
            dir.subdir("char", dir_mode, empty_dir);
            dir.subdir("block", dir_mode, empty_dir);
        });
        dir.subdir("firmware", dir_mode, |dir| {
            if let Some(device_tree) = &kernel.device_tree {
                dir.subdir("devicetree", dir_mode, |dir| {
                    dir.node(
                        "base".into(),
                        DevicetreeDirectory::new_root(&fs, device_tree.clone()),
                    );
                });
            }
        });

        dir.subdir("kernel", dir_mode, |dir| {
            build_kernel_directory(kernel, dir);
        });

        dir.subdir("power", 0o755, |dir| {
            build_power_directory(kernel, dir);
        });

        dir.subdir("module", dir_mode, empty_dir);
        dir.subdir("devices", dir_mode, empty_dir);

        fs
    }
}

struct SysFsHandle(FileSystemHandle);

pub fn sys_fs(
    current_task: &CurrentTask,
    _options: FileSystemOptions,
) -> Result<FileSystemHandle, Errno> {
    Ok(get_sysfs(current_task.kernel()))
}

pub fn get_sysfs(kernel: &Kernel) -> FileSystemHandle {
    kernel
        .expando
        .get_or_init(|| SysFsHandle(SysFs::new_fs(kernel, FileSystemOptions::default())))
        .0
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::kobject::{Device, DeviceMetadata, UEventAction, UEventContext};
    use crate::device::mem::DevNull;
    use crate::device::{DeviceMode, simple_device_ops};
    use crate::task::KernelFeatures;
    use crate::testing::{spawn_kernel_and_run, spawn_kernel_with_features_and_run};
    use crate::vfs::buffers::{VecInputBuffer, VecOutputBuffer};
    use crate::vfs::pseudo::simple_file::BytesFile;
    use crate::vfs::{
        DirEntryHandle, FsNodeFlags, FsNodeInfo, MountInfo, NamespaceNode, SeekTarget,
    };
    use starnix_sync::Mutex;
    use starnix_uapi::auth::FsCred;
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::file_mode::{FileMode, mode};
    use starnix_uapi::off_t;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::vfs::ResolveFlags;
    use std::sync::Arc;

    #[::fuchsia::test]
    async fn soc_device_lazily_registers_platform_and_soc_devices() {
        spawn_kernel_and_run(async |current_task| {
            let objects = &current_task.kernel().device_registry.objects;
            let root = &objects.root;

            assert!(root.lookup("devices/platform".into()).is_none());
            assert!(root.lookup("devices/platform/soc".into()).is_none());
            assert!(root.lookup("bus/platform/devices/soc".into()).is_none());

            let _soc = objects.soc_device();
            let soc_uevent = root
                .lookup("devices/platform/soc/uevent".into())
                .expect("soc uevent node should exist after soc_device()");
            // Calling soc_device() again should return the cached Device without replacing its
            // sysfs entries.
            let _soc = objects.soc_device();
            let soc_uevent_after = root
                .lookup("devices/platform/soc/uevent".into())
                .expect("soc uevent node should still exist");
            assert!(Arc::ptr_eq(&soc_uevent, &soc_uevent_after));

            assert!(root.lookup("devices/platform/uevent".into()).is_some());
            assert!(root.lookup("bus/platform/devices/soc".into()).is_some());

            // SoC identification device is only registered when the `soc` module is enabled.
            assert!(root.lookup("bus/soc/devices/soc0".into()).is_none());
            assert!(root.lookup("devices/soc0".into()).is_none());
        })
        .await;
    }

    #[track_caller]
    fn lookup_sysfs(current_task: &CurrentTask, path: &str) -> DirEntryHandle {
        let mount = MountInfo::detached();
        let mut entry = get_sysfs(current_task.kernel()).root().clone();
        for component in path.split('/') {
            entry = entry.component_lookup(current_task, &mount, component.into()).expect(path);
        }
        entry
    }

    /// Checks that the sysfs file at `path` reports `expected_size` from `stat()` and from
    /// `lseek(SEEK_END)`, and returns what `read()` returns from offset 0 up to EOF.
    #[track_caller]
    fn check_size_and_read(
        current_task: &CurrentTask,
        path: &str,
        expected_size: usize,
    ) -> Vec<u8> {
        let entry = lookup_sysfs(current_task, path);
        assert_eq!(entry.node.stat(current_task).expect("stat").st_size, expected_size as i64);

        let file = entry.open_anonymous(current_task, OpenFlags::RDONLY).expect("open");
        assert_eq!(
            file.seek(current_task, SeekTarget::End(0)).expect("seek end"),
            expected_size as off_t
        );
        assert_eq!(file.seek(current_task, SeekTarget::Set(0)).expect("seek set"), 0);

        let mut buffer = VecOutputBuffer::new(2 * *PAGE_SIZE as usize);
        let read = file.read(current_task, &mut buffer).expect("read");
        assert_eq!(file.read(current_task, &mut VecOutputBuffer::new(16)).expect("read eof"), 0);
        buffer.data()[..read].to_vec()
    }

    #[::fuchsia::test]
    async fn sysfs_attributes_report_page_size() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let contents = check_size_and_read(
                current_task,
                "kernel/mm/transparent_hugepage/enabled",
                page_size,
            );
            assert!(!contents.is_empty());
            assert!(contents.len() < page_size);
            assert_eq!(contents.last(), Some(&b'\n'));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn sysfs_uevent_accepts_appending_and_truncating_writes() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let registry = &kernel.device_registry;
            let page_size = *PAGE_SIZE as usize;

            let events = Arc::new(Mutex::new(Vec::new()));
            let listener_events = events.clone();
            let key = registry.register_listener(
                move |action: UEventAction, device: Device, _context: UEventContext| {
                    listener_events.lock().push((action, device.path_from_depth(0)));
                },
            );

            let dev = registry
                .add_device(
                    kernel,
                    "test_uevent".into(),
                    DeviceMetadata::new(
                        "test_uevent".into(),
                        DeviceId::new(240, 0),
                        DeviceMode::Char,
                    ),
                    registry.objects.mem_class(),
                    simple_device_ops::<DevNull>,
                )
                .expect("add_device");
            let expected_path = dev.path_from_depth(0);
            events.lock().clear();

            let uevent_path = "devices/virtual/mem/test_uevent/uevent";
            let contents = check_size_and_read(current_task, uevent_path, page_size);
            let contents_str = std::str::from_utf8(&contents).expect("utf8 uevent");
            assert!(contents_str.contains("MAJOR=240\n"), "got: {contents_str}");
            assert!(contents_str.contains("MINOR=0\n"), "got: {contents_str}");
            assert!(contents_str.contains("DEVNAME=test_uevent\n"), "got: {contents_str}");

            let uevent = lookup_sysfs(current_task, uevent_path);
            let file = uevent
                .open_anonymous(current_task, OpenFlags::RDWR | OpenFlags::APPEND)
                .expect("open append");
            let command = b"change\n";
            assert_eq!(
                file.write(current_task, &mut VecInputBuffer::new(command)).expect("write append"),
                command.len()
            );
            assert_eq!(*events.lock(), vec![(UEventAction::Change, expected_path.clone())]);

            // Seeking to the end returns the nominal page size, and reading there returns EOF.
            assert_eq!(
                file.seek(current_task, SeekTarget::End(0)).expect("seek end"),
                page_size as off_t
            );
            assert_eq!(file.read(current_task, &mut VecOutputBuffer::new(16)).expect("read"), 0);

            // Opening `uevent` with `O_WRONLY | O_TRUNC` must succeed through open-time truncation.
            let sysfs_root = NamespaceNode::new_anonymous(get_sysfs(kernel).root().clone());
            let trunc_file = current_task
                .open_namespace_node_at(
                    sysfs_root,
                    uevent_path.into(),
                    OpenFlags::WRONLY | OpenFlags::TRUNC,
                    FileMode::EMPTY,
                    ResolveFlags::empty(),
                )
                .expect("open trunc");
            assert_eq!(
                trunc_file.node().stat(current_task).expect("stat trunc").st_size,
                page_size as i64
            );
            let remove_cmd = b"remove\n";
            assert_eq!(
                trunc_file
                    .write(current_task, &mut VecInputBuffer::new(remove_cmd))
                    .expect("write trunc"),
                remove_cmd.len()
            );
            assert_eq!(
                *events.lock(),
                vec![
                    (UEventAction::Change, expected_path.clone()),
                    (UEventAction::Remove, expected_path),
                ]
            );

            registry.unregister_listener(&key);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn sysfs_non_attribute_nodes_keep_their_size() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as i64;
            let devices = lookup_sysfs(current_task, "devices");
            assert_eq!(devices.node.stat(current_task).expect("stat dir").st_size, 0);

            let _soc = current_task.kernel().device_registry.objects.soc_device();
            let symlink = lookup_sysfs(current_task, "bus/platform/devices/soc");
            assert_eq!(
                symlink.node.stat(current_task).expect("stat symlink").st_size,
                b"../../../devices/platform/soc".len() as i64
            );

            let sysfs = get_sysfs(current_task.kernel());
            let mut info = FsNodeInfo::new(mode!(IFREG, 0o444), FsCred::root());
            info.size = 13;
            let explicit_node = sysfs.create_node_with_flags(
                None,
                BytesFile::new_node(b"explicit size".to_vec()),
                info,
                FsNodeFlags::empty(),
            );
            let explicit_size = explicit_node.stat(current_task).expect("stat explicit").st_size;
            assert_eq!(explicit_size, 13);
            assert_ne!(explicit_size, page_size);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_log_sysfs_lookup_misses() {
        for (log_sysfs_lookup_misses, name) in
            [(false, "missing_when_disabled"), (true, "missing_when_enabled")]
        {
            spawn_kernel_with_features_and_run(
                async move |current_task| {
                    let sysfs = get_sysfs(current_task.kernel());
                    let res = sysfs.root().component_lookup(
                        current_task,
                        &MountInfo::detached(),
                        name.into(),
                    );
                    assert_eq!(res.unwrap_err(), errno!(ENOENT));
                },
                KernelFeatures { log_sysfs_lookup_misses, ..Default::default() },
            )
            .await;

            let inspector =
                starnix_logging::track_stub_lazy_node_callback().await.expect("lazy node callback");
            let hierarchy = fuchsia_inspect::reader::read(&inspector).await.expect("read inspect");
            let expected =
                format!(r#"Looking for {name} in DirEntry {{ fs: "sysfs", path: "/" }}"#);
            assert_eq!(hierarchy.get_child(&expected).is_some(), log_sysfs_lookup_misses);
        }
    }
}
