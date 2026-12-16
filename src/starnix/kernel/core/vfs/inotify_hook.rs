// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::vfs::{FileHandleKey, FileSystem, FsStr, WdNumber, WeakFileHandle};
use starnix_sync::{InotifyWatchersLock, LockDepMutex, LockGuarded};
use starnix_uapi::error;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::FileMode;
use starnix_uapi::inotify_mask::InotifyMask;
use std::collections::BTreeMap;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone)]
pub struct InotifyWatcher {
    pub watch_id: WdNumber,
    pub mask: InotifyMask,
}

type InotifyWatcherMap = BTreeMap<FileHandleKey, InotifyWatcher>;

pub struct InotifyWatchers {
    fs: Weak<FileSystem>,
    /// Whether `watchers` is currently non-empty.
    ///
    /// Maintained under `watchers` so callers can skip notification dispatch and locking on nodes
    /// with no active watchers even when rare node data is initialized. Accessed with relaxed
    /// ordering because this flag only gates slow-path entry; `watchers` synchronizes map
    /// contents.
    has_watchers: LockGuarded<AtomicBool, InotifyWatcherMap>,
    watchers: LockDepMutex<InotifyWatcherMap, InotifyWatchersLock>,
}

impl InotifyWatchers {
    pub fn new(fs: Weak<FileSystem>) -> Self {
        Self {
            fs,
            has_watchers: LockGuarded::new(AtomicBool::new(false)),
            watchers: Default::default(),
        }
    }

    #[inline]
    pub fn has_watchers(&self) -> bool {
        self.has_watchers.load(Ordering::Relaxed)
    }

    pub fn add(&self, mask: InotifyMask, watch_id: WdNumber, inotify: FileHandleKey) {
        // Increment under the lock so the count never trails the map. Upgrade before locking and
        // drop `fs` after unlocking so the last `Arc<FileSystem>` never drops under the terminal
        // `InotifyWatchersLock`.
        let fs = self.fs.upgrade();
        {
            let mut watchers = self.watchers.lock();
            if watchers.insert(inotify, InotifyWatcher { watch_id, mask }).is_none() {
                self.has_watchers.write(&watchers).store(true, Ordering::Relaxed);
                if let Some(fs) = &fs {
                    fs.increment_inotify_watches();
                }
            }
        }
    }

    // Checks if inotify is already part of watchers. Replaces mask if found and returns the WdNumber.
    // Combines mask if IN_MASK_ADD is specified in mask. Returns None if no present in watchers.
    //
    // Errors if:
    //  - both IN_MASK_ADD and IN_MASK_CREATE are specified in mask, or
    //  - IN_MASK_CREATE is specified and existing entry is found.
    pub fn maybe_update(
        &self,
        mask: InotifyMask,
        inotify: &FileHandleKey,
    ) -> Result<Option<WdNumber>, Errno> {
        let combine_existing = mask.contains(InotifyMask::MASK_ADD);
        let create_new = mask.contains(InotifyMask::MASK_CREATE);
        if combine_existing && create_new {
            return error!(EINVAL);
        }

        let mut watchers = self.watchers.lock();
        if let Some(watcher) = watchers.get_mut(inotify) {
            if create_new {
                return error!(EEXIST);
            }

            if combine_existing {
                watcher.mask.insert(mask);
            } else {
                watcher.mask = mask;
            }
            Ok(Some(watcher.watch_id))
        } else {
            Ok(None)
        }
    }

    pub fn get(&self, inotify: &FileHandleKey) -> Option<InotifyWatcher> {
        self.watchers.lock().get(inotify).cloned()
    }

    pub fn len(&self) -> usize {
        self.watchers.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.watchers.lock().is_empty()
    }

    pub fn remove(&self, inotify: &FileHandleKey) {
        let removed = {
            let mut watchers = self.watchers.lock();
            let removed = watchers.remove(inotify).is_some();
            if removed && watchers.is_empty() {
                self.has_watchers.write(&watchers).store(false, Ordering::Relaxed);
            }
            removed
        };
        if removed {
            if let Some(fs) = self.fs.upgrade() {
                fs.decrement_inotify_watches(1);
            }
        }
    }

    pub fn remove_by_ref(&self, inotify: &WeakFileHandle) {
        self.retain(|weak_key, _| weak_key.0.strong_count() > 0 && weak_key != inotify);
    }

    /// Retains watchers matching `f`. `f` runs with `InotifyWatchersLock` held and must not
    /// acquire other locks or drop file handles.
    pub fn retain(&self, f: impl FnMut(&FileHandleKey, &mut InotifyWatcher) -> bool) {
        let removed = {
            let mut watchers = self.watchers.lock();
            let before = watchers.len();
            watchers.retain(f);
            let removed = before - watchers.len();
            if removed > 0 && watchers.is_empty() {
                self.has_watchers.write(&watchers).store(false, Ordering::Relaxed);
            }
            removed
        };
        if removed > 0 {
            if let Some(fs) = self.fs.upgrade() {
                fs.decrement_inotify_watches(removed);
            }
        }
    }
}

impl Drop for InotifyWatchers {
    fn drop(&mut self) {
        let remaining = self.watchers.get_mut().len();
        if remaining > 0 {
            if let Some(fs) = self.fs.upgrade() {
                fs.decrement_inotify_watches(remaining);
            }
        }
    }
}

pub trait NotifyHook: Send + Sync + 'static {
    fn notify(
        &self,
        watchers: &InotifyWatchers,
        event_mask: InotifyMask,
        cookie: u32,
        name: &FsStr,
        mode: FileMode,
        is_dead: bool,
    );

    fn get_next_cookie(&self) -> u32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::tmpfs::TmpFs;
    use crate::testing::spawn_kernel_and_run;
    use crate::vfs::buffers::VecInputBuffer;
    use crate::vfs::{DirEntry, NamespaceNode};
    use starnix_uapi::arc_key::WeakKey;
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::file_mode::mode;
    use starnix_uapi::open_flags::OpenFlags;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    struct CountingNotifyHook {
        modify_invocations: AtomicUsize,
        modify_with_watchers: AtomicUsize,
    }

    impl NotifyHook for CountingNotifyHook {
        fn notify(
            &self,
            watchers: &InotifyWatchers,
            event_mask: InotifyMask,
            _cookie: u32,
            _name: &FsStr,
            _mode: FileMode,
            _is_dead: bool,
        ) {
            if event_mask.contains(InotifyMask::MODIFY) {
                self.modify_invocations.fetch_add(1, Ordering::Relaxed);
                if !watchers.is_empty() {
                    self.modify_with_watchers.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        fn get_next_cookie(&self) -> u32 {
            1
        }
    }

    #[::fuchsia::test]
    async fn test_fs_inotify_watch_count_bookkeeping() {
        spawn_kernel_and_run(async |current_task| {
            let root = current_task.fs().root();
            let fs = root.entry.node.fs();
            assert!(!fs.has_inotify_watches());

            let node1 = root
                .create_node(&current_task, "f1".into(), mode!(IFREG, 0o666), DeviceId::NONE)
                .expect("create f1");
            let node2 = root
                .create_node(&current_task, "f2".into(), mode!(IFREG, 0o666), DeviceId::NONE)
                .expect("create f2");
            let file1 = node1.open(&current_task, OpenFlags::RDWR).expect("open f1");
            let file2 = node2.open(&current_task, OpenFlags::RDWR).expect("open f2");
            let key1 = WeakKey::from(&file1);
            let key2 = WeakKey::from(&file2);

            assert!(!node1.entry.node.has_inotify_watchers());
            let watchers = node1.entry.node.ensure_watchers();
            assert!(!watchers.has_watchers());
            assert!(!node1.entry.node.has_inotify_watchers());

            watchers.add(InotifyMask::MODIFY, WdNumber::from_raw(1), key1.clone());
            assert!(fs.has_inotify_watches());
            assert!(watchers.has_watchers());
            assert!(node1.entry.node.has_inotify_watchers());
            assert_eq!(watchers.len(), 1);

            // Adding the same key again replaces the entry without incrementing the fs counter.
            watchers.add(InotifyMask::ACCESS, WdNumber::from_raw(2), key1.clone());
            assert!(watchers.has_watchers());
            assert_eq!(watchers.len(), 1);

            // Removing an absent key leaves `has_watchers` and the fs counter intact.
            watchers.remove(&key2);
            assert!(fs.has_inotify_watches());
            assert!(watchers.has_watchers());
            assert_eq!(watchers.len(), 1);

            watchers.remove(&key1);
            assert!(!fs.has_inotify_watches());
            assert!(!watchers.has_watchers());
            assert!(!node1.entry.node.has_inotify_watchers());
            assert!(watchers.is_empty());

            // Re-adding, retaining without removals, removing by ref, and clearing via retain
            // keep both `has_watchers` and the fs counter accurate.
            watchers.add(InotifyMask::MODIFY, WdNumber::from_raw(3), key1.clone());
            watchers.add(InotifyMask::MODIFY, WdNumber::from_raw(4), key2.clone());
            assert!(fs.has_inotify_watches());
            assert!(watchers.has_watchers());
            assert!(node1.entry.node.has_inotify_watchers());
            assert_eq!(watchers.len(), 2);

            watchers.retain(|_, _| true);
            assert!(fs.has_inotify_watches());
            assert!(watchers.has_watchers());
            assert_eq!(watchers.len(), 2);

            watchers.remove_by_ref(file1.weak_handle());
            assert!(fs.has_inotify_watches());
            assert!(watchers.has_watchers());
            assert_eq!(watchers.len(), 1);

            watchers.retain(|_, _| false);
            assert!(!fs.has_inotify_watches());
            assert!(!watchers.has_watchers());
            assert!(!node1.entry.node.has_inotify_watchers());
            assert!(watchers.is_empty());

            // Re-adding after `retain` emptied the map restores `has_watchers`.
            watchers.add(InotifyMask::MODIFY, WdNumber::from_raw(5), key1.clone());
            assert!(fs.has_inotify_watches());
            assert!(watchers.has_watchers());
            assert!(node1.entry.node.has_inotify_watchers());
            watchers.remove(&key1);
            assert!(!fs.has_inotify_watches());
            assert!(!watchers.has_watchers());
            assert!(!node1.entry.node.has_inotify_watchers());

            // Dropping an `InotifyWatchers` instance with live entries decrements the fs counter.
            {
                let ephemeral = InotifyWatchers::new(Arc::downgrade(&fs));
                assert!(!ephemeral.has_watchers());
                ephemeral.add(InotifyMask::MODIFY, WdNumber::from_raw(6), key1);
                ephemeral.add(InotifyMask::MODIFY, WdNumber::from_raw(7), key2);
                assert!(ephemeral.has_watchers());
                assert!(fs.has_inotify_watches());
            }
            assert!(!fs.has_inotify_watches());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_notify_fast_path_and_cross_fs_parent() {
        spawn_kernel_and_run(async |current_task| {
            let hook = Arc::new(CountingNotifyHook {
                modify_invocations: AtomicUsize::new(0),
                modify_with_watchers: AtomicUsize::new(0),
            });
            let hook_for_expando: Arc<dyn NotifyHook> = hook.clone();
            current_task.kernel().expando.get_or_init(move || hook_for_expando);

            let root = current_task.fs().root();
            let fs = root.entry.node.fs();
            assert!(!fs.has_inotify_watches());

            let child = root
                .create_node(&current_task, "child".into(), mode!(IFREG, 0o666), DeviceId::NONE)
                .expect("create child");
            assert!(!child.entry.has_cross_fs_parent());
            let child_watchers = child.entry.node.ensure_watchers();
            let file = child.open(&current_task, OpenFlags::RDWR).expect("open child");

            // Fast path: temporarily mark `child`'s per-node flag while `fs` still has zero
            // watches so `DirEntry::notify` would invoke `hook` if `FileObjectState::notify`
            // did not short-circuit.
            {
                let watchers = child_watchers.watchers.lock();
                child_watchers.has_watchers.write(&watchers).store(true, Ordering::Relaxed);
            }
            assert!(!fs.has_inotify_watches());
            assert!(child.entry.node.has_inotify_watchers());
            file.write(&current_task, &mut VecInputBuffer::new(b"abcd")).expect("write");
            assert_eq!(hook.modify_invocations.load(Ordering::Relaxed), 0);
            assert_eq!(hook.modify_with_watchers.load(Ordering::Relaxed), 0);

            // Calling `DirEntry::notify` directly does observe the per-node flag.
            child.entry.notify(InotifyMask::MODIFY);
            assert_eq!(hook.modify_invocations.load(Ordering::Relaxed), 1);
            assert_eq!(hook.modify_with_watchers.load(Ordering::Relaxed), 0);
            {
                let watchers = child_watchers.watchers.lock();
                child_watchers.has_watchers.write(&watchers).store(false, Ordering::Relaxed);
            }
            assert!(!child.entry.node.has_inotify_watchers());

            // Slow path with initialized empty `rare_data` on `child`: watching only the parent
            // directory notifies `root` and skips `child` completely.
            let key = WeakKey::from(&file);
            root.entry.node.ensure_watchers().add(
                InotifyMask::MODIFY,
                WdNumber::from_raw(1),
                key.clone(),
            );
            assert!(fs.has_inotify_watches());
            assert!(root.entry.node.has_inotify_watchers());
            assert!(!child.entry.node.has_inotify_watchers());
            file.write(&current_task, &mut VecInputBuffer::new(b"efgh")).expect("write");
            assert_eq!(hook.modify_invocations.load(Ordering::Relaxed), 2);
            assert_eq!(hook.modify_with_watchers.load(Ordering::Relaxed), 1);

            // Direct `FsNode::notify` also skips a node whose rare data has zero watchers.
            child.entry.node.notify(
                InotifyMask::MODIFY,
                0,
                Default::default(),
                FileMode::IFREG,
                false,
            );
            assert_eq!(hook.modify_invocations.load(Ordering::Relaxed), 2);
            assert_eq!(hook.modify_with_watchers.load(Ordering::Relaxed), 1);

            // Adding then removing a watch on `child` while `root` remains watched returns
            // `child` to skipping `FsNode::notify` / `NotifyHook::notify`.
            child_watchers.add(InotifyMask::MODIFY, WdNumber::from_raw(2), key.clone());
            assert!(child.entry.node.has_inotify_watchers());
            file.write(&current_task, &mut VecInputBuffer::new(b"ijkl")).expect("write");
            assert_eq!(hook.modify_invocations.load(Ordering::Relaxed), 4);
            assert_eq!(hook.modify_with_watchers.load(Ordering::Relaxed), 3);

            child_watchers.remove(&key);
            assert!(fs.has_inotify_watches());
            assert!(!child.entry.node.has_inotify_watchers());
            file.write(&current_task, &mut VecInputBuffer::new(b"mnop")).expect("write");
            assert_eq!(hook.modify_invocations.load(Ordering::Relaxed), 5);
            assert_eq!(hook.modify_with_watchers.load(Ordering::Relaxed), 4);

            // Removing the parent watch restores zero watches on `fs`.
            root.entry.node.ensure_watchers().remove(&key);
            assert!(!fs.has_inotify_watches());
            file.write(&current_task, &mut VecInputBuffer::new(b"qrst")).expect("write");
            assert_eq!(hook.modify_invocations.load(Ordering::Relaxed), 5);
            assert_eq!(hook.modify_with_watchers.load(Ordering::Relaxed), 4);

            // Cross-filesystem parent (as in `LayeredFs`): a watch on the parent's filesystem
            // still receives notifications when the child's filesystem has zero watches, while
            // the child with empty rare data is skipped.
            let other_fs = TmpFs::new_fs(current_task.kernel());
            assert!(!other_fs.has_inotify_watches());
            let other_child = NamespaceNode::new_anonymous(other_fs.root().clone())
                .create_node(
                    &current_task,
                    "other_child".into(),
                    mode!(IFREG, 0o666),
                    DeviceId::NONE,
                )
                .expect("create other_child");
            let _ = other_child.entry.node.ensure_watchers();
            let cross_entry = DirEntry::new_uncached(
                other_child.entry.node.clone(),
                Some(root.entry.clone()),
                "other_child".into(),
            );
            assert!(cross_entry.has_cross_fs_parent());
            let cross_ns = NamespaceNode { mount: root.mount.clone(), entry: cross_entry };
            let cross_file = cross_ns.open(&current_task, OpenFlags::RDWR).expect("open cross");

            root.entry.node.ensure_watchers().add(
                InotifyMask::MODIFY,
                WdNumber::from_raw(3),
                key.clone(),
            );
            assert!(fs.has_inotify_watches());
            assert!(!other_fs.has_inotify_watches());

            cross_file.write(&current_task, &mut VecInputBuffer::new(b"uvwx")).expect("write");
            assert_eq!(hook.modify_invocations.load(Ordering::Relaxed), 6);
            assert_eq!(hook.modify_with_watchers.load(Ordering::Relaxed), 5);

            root.entry.node.ensure_watchers().remove(&key);
            assert!(!fs.has_inotify_watches());
        })
        .await;
    }
}
