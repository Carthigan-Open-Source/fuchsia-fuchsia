// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::device::kobject::Device;
use crate::security;
use crate::task::{CurrentTask, Kernel};
use crate::vfs::dir_entry::DirEntryChildKey;
use crate::vfs::fs_node_cache::FsNodeCache;
use crate::vfs::{
    DirEntry, DirEntryHandle, FsNode, FsNodeFlags, FsNodeHandle, FsNodeInfo, FsNodeOps, FsStr,
    FsString, RenameContext,
};
use flyweights::FlyByteStr;
use fs_args::MountParams;
use linked_hash_map::LinkedHashMap;
use ref_cast::RefCast;
use smallvec::SmallVec;
use starnix_crypt::CryptService;
use starnix_logging::{log_warn, track_stub};
use starnix_sync::{
    DynamicLockDepMutex, FileSystemEntriesLock, FileSystemPermanentLock, FileSystemReconfigureLock,
    FsRename, FsRenameRecursive, FuseFsRenameLevel, LockDepGuard, LockDepMutex, LockGuarded,
};
use starnix_uapi::arc_key::ArcKey;
use starnix_uapi::as_any::AsAny;
use starnix_uapi::auth::FsCred;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::mode;
use starnix_uapi::mount_flags::{AtomicFileSystemFlags, FileSystemFlags};
use starnix_uapi::{errno, error, ino_t, statfs};
use std::collections::{HashSet, VecDeque};
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

/// High bit of `WriteCounter`, set while the mount or filesystem is sealed read-only.
const WRITER_RDONLY_BIT: usize = 1 << (usize::BITS - 1);

/// Maximum active writer count representable in the lower bits of `WriteCounter`.
const MAX_WRITERS: usize = WRITER_RDONLY_BIT - 1;

/// Atomic active-writer counter with a packed read-only bit.
///
/// Prevents concurrent transitions to read-only while active writers exist and rejects new
/// writers with `EROFS` once sealed read-only.
pub(super) struct WriteCounter {
    state: AtomicUsize,
}

impl WriteCounter {
    pub(super) fn new(read_only: bool) -> Self {
        Self { state: AtomicUsize::new(if read_only { WRITER_RDONLY_BIT } else { 0 }) }
    }

    /// Returns whether the read-only seal bit is currently set.
    pub(super) fn is_readonly(&self) -> bool {
        self.state.load(Ordering::Relaxed) & WRITER_RDONLY_BIT != 0
    }

    /// Increments the active writer count, returning `EROFS` if sealed read-only.
    pub(super) fn try_acquire(&self) -> Result<(), Errno> {
        // `Acquire` on success pairs with `clear_readonly` (`Release`) so writers observe the
        // writable flags published before unsealing; retries and `EROFS` read no synchronized
        // state, so `Relaxed` suffices on failure.
        self.state
            .try_update(Ordering::Acquire, Ordering::Relaxed, |state| {
                if state & WRITER_RDONLY_BIT != 0 {
                    return None;
                }
                assert!(state < MAX_WRITERS, "active writer count overflow");
                Some(state + 1)
            })
            .map(|_| ())
            .map_err(|_| errno!(EROFS))
    }

    /// Decrements the active writer count.
    pub(super) fn release(&self) {
        // `Release` pairs with `try_set_readonly` (`AcqRel`) via the release sequence on `state`
        // so mutations made while holding a writer guard happen-before sealing read-only.
        let prev = self.state.fetch_sub(1, Ordering::Release);
        debug_assert!(prev & WRITER_RDONLY_BIT == 0, "released writer on read-only counter");
        debug_assert!(prev >= 1, "active writer count underflow");
    }

    /// Seals the counter read-only if no active writers are present.
    ///
    /// Returns `Ok(true)` if the counter transitioned from writable to read-only, `Ok(false)` if
    /// it was already read-only, or `Err(EBUSY)` if active writers exist.
    pub(super) fn try_set_readonly(&self) -> Result<bool, Errno> {
        // `AcqRel` on success pairs with prior `release` (`Release`) calls so completed writes
        // happen-before publishing read-only flags; failure returns immediately and reads no
        // synchronized state.
        match self.state.compare_exchange(0, WRITER_RDONLY_BIT, Ordering::AcqRel, Ordering::Relaxed)
        {
            Ok(_) => Ok(true),
            Err(WRITER_RDONLY_BIT) => Ok(false),
            Err(_) => error!(EBUSY),
        }
    }

    /// Clears the read-only bit so new writers may be acquired.
    pub(super) fn clear_readonly(&self) {
        // `Release` pairs with `try_acquire` (`Acquire`) so writable flag stores preceding this
        // call are visible to newly acquired writers.
        self.state.fetch_and(!WRITER_RDONLY_BIT, Ordering::Release);
    }
}

/// Marker state for `FileSystem::reconfigure_lock`, serializing `MS_REMOUNT` superblock
/// reconfiguration and updates to `FileSystem::flags`.
#[derive(Default)]
struct FileSystemReconfigureLockState;

/// Guard returned by [`FileSystem::reconfigure_locked`], holding `reconfigure_lock` across
/// follow-up per-mount flag updates and unsealing filesystem writers on drop when remounting
/// writable.
pub(super) struct ReconfigureGuard<'a> {
    fs: &'a FileSystem,
    _lock: LockDepGuard<'a, FileSystemReconfigureLockState>,
    clear_readonly_on_drop: bool,
}

impl Drop for ReconfigureGuard<'_> {
    fn drop(&mut self) {
        if self.clear_readonly_on_drop {
            // `_lock` is still held until after `drop` returns.
            self.fs.writers.clear_readonly();
        }
    }
}

#[derive(Debug, Default)]
pub struct FileSystemRenameToken {}

/// The type of the filesystem for LockDep purposes.
///
/// `Normal` filesystems use standard lock levels.
/// `Recursive` filesystems (like OverlayFS) use lock levels that precede normal ones,
/// allowing them to lock the underlying filesystem without violating the hierarchy.
/// `Fuse` filesystems do blocking calls while holding locks and require specific lock
/// ordering because of this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsLockDepType {
    Normal,
    Recursive,
    Fuse,
}

/// Policy for how inode `ctime` and `mtime` timestamps are maintained for a [`FileSystem`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TimestampPolicy {
    /// Starnix VFS updates `ctime` and `mtime` locally in [`FsNodeInfo`] on writes, truncates,
    /// directory mutations, and attribute changes.
    #[default]
    VfsManaged,
    /// Starnix VFS skips local `ctime` and `mtime` updates on file writes (`write`, `write_at`,
    /// `splice_write`, `async_write`), while keeping local updates on attribute changes, metadata
    /// `ctime` updates, truncates (`truncate`, `O_TRUNC`), `fallocate`, and directory mutations.
    /// Intended for virtual filesystems (such as `tracefs`) whose writable files do not advance
    /// `mtime`/`ctime` on write.
    SkipWriteUpdates,
    /// Backing filesystem manages inode timestamps itself and refreshes [`FsNodeInfo`] via
    /// [`FsNodeOps::fetch_and_refresh_info`], so Starnix skips local `ctime`/`mtime` updates.
    FilesystemManaged,
}

/// A file system that can be mounted in a namespace.
pub struct FileSystem {
    pub kernel: Weak<Kernel>,
    root: OnceLock<DirEntryHandle>,
    ops: Box<dyn FileSystemOps>,

    /// The source string passed as the first argument to mount(), e.g. a block device. Saved here
    /// for display in /proc/[pid]/mountinfo.
    pub source: FlyByteStr,

    /// Filesystem options passed as the last argument to mount(). Saved here for display in
    /// /proc/[pid]/mountinfo.
    params: MountParams,

    /// Flags kept per-superblock, updated under `reconfigure_lock` and read lock-free.
    flags: LockGuarded<AtomicFileSystemFlags, FileSystemReconfigureLockState>,

    /// Serializes `MS_REMOUNT` superblock reconfiguration and updates to `flags`.
    reconfigure_lock: LockDepMutex<FileSystemReconfigureLockState, FileSystemReconfigureLock>,

    /// Active writers on this filesystem, packed with a read-only seal bit.
    pub(super) writers: WriteCounter,

    /// The device ID of this filesystem. Returned in the st_dev field when stating an inode in
    /// this filesystem.
    pub dev_id: DeviceId,

    /// Backing device info (`bdi`) class device registered under `/sys/class/bdi/<dev_id>`, if any.
    bdi_device: Option<Device>,

    /// A file-system global mutex to serialize rename operations.
    ///
    /// This mutex is useful because the invariants enforced during a rename
    /// operation involve many DirEntry objects. In the future, we might be
    /// able to remove this mutex, but we will need to think carefully about
    /// how rename operations can interleave.
    ///
    /// See DirEntry::rename.
    pub rename_mutex: DynamicLockDepMutex<FileSystemRenameToken>,

    /// The FsNode cache for this file system.
    ///
    /// When two directory entries are hard links to the same underlying inode,
    /// this cache lets us re-use the same FsNode object for both directory
    /// entries.
    ///
    /// Rather than calling FsNode::new directly, file systems should call
    /// FileSystem::get_or_create_node to see if the FsNode already exists in
    /// the cache.
    node_cache: Arc<FsNodeCache>,

    /// DirEntryHandle cache for the filesystem. Holds strong references to DirEntry objects. For
    /// filesystems with permanent entries, this will hold a strong reference to every node to make
    /// sure it doesn't get freed without being explicitly unlinked. Otherwise, entries are
    /// maintained in an LRU cache.
    dcache: DirEntryCache,

    /// Holds security state for this file system, which is created and used by the Linux Security
    /// Modules subsystem hooks.
    pub security_state: security::FileSystemState,

    /// Number of active inotify watcher entries registered on nodes in this filesystem.
    ///
    /// Maintained by [`crate::vfs::inotify_hook::InotifyWatchers`] so file operations can skip
    /// parent traversal and locking when a filesystem has no active watches. Accessed with
    /// relaxed ordering because this counter only gates slow-path entry; per-node watcher locks
    /// synchronize watcher map contents.
    inotify_watch_count: AtomicUsize,
}

impl std::fmt::Debug for FileSystem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FileSystem")
    }
}

#[derive(Clone, Debug, Default)]
pub struct FileSystemOptions {
    /// The source string passed as the first argument to mount(), e.g. a block device.
    pub source: FlyByteStr,
    /// Initial per-superblock flags.
    pub flags: FileSystemFlags,
    /// Filesystem options passed as the last argument to mount().
    pub params: MountParams,
}

/// A bounded cache holding strong references to the entries that were used most recently.
///
/// Entries are evicted from the front of `entries` once it holds more than `capacity` of them.
/// Uses of an entry are recorded with a flag on the entry (`DirEntryFlags::DCACHE_REFERENCED`)
/// instead of moving it to the back, and an entry that has the flag set when it reaches the front
/// gets a second chance (see `FileSystem::purge_old_entries`). This approximates
/// least-recently-used eviction without taking the lock and rehashing the entry on every use.
struct LruCache {
    capacity: usize,
    entries: LockDepMutex<LinkedHashMap<ArcKey<DirEntry>, ()>, FileSystemEntriesLock>,
    /// FIFO queue of cached negative child keys `(parent_dir, key)` bounded by `capacity`. Stale
    /// entries (for replaced, removed, or dropped dirs) are harmlessly skipped on eviction or
    /// purge.
    negative_entries:
        LockDepMutex<VecDeque<(Weak<DirEntry>, DirEntryChildKey)>, FileSystemEntriesLock>,
}

fn remove_negative_entries_from_dirs(
    entries: impl IntoIterator<Item = (Weak<DirEntry>, DirEntryChildKey)>,
) {
    for (weak_dir, key) in entries {
        if let Some(dir) = weak_dir.upgrade() {
            dir.remove_negative_child(&key);
        }
    }
}

/// The maximum number of entries `FileSystem::purge_old_entries` gives a second chance to in one
/// call, which bounds the time spent holding the cache lock.
const MAX_DCACHE_SECOND_CHANCES_PER_PURGE: usize = 32;

enum DirEntryCache {
    Permanent(LockDepMutex<HashSet<ArcKey<DirEntry>>, FileSystemPermanentLock>),
    Lru(LruCache),
    Uncached,
}

/// Configuration for CacheMode::Cached.
pub struct CacheConfig {
    pub capacity: usize,
}

pub enum CacheMode {
    /// Entries are pemanent, instead of a cache of the backing storage. An example is tmpfs: the
    /// DirEntry tree *is* the backing storage, as opposed to ext4, which uses the DirEntry tree as
    /// a cache and removes unused nodes from it.
    Permanent,
    /// Entries are cached.
    Cached(CacheConfig),
    /// Entries are uncached. This can be appropriate in cases where it is difficult for the
    /// filesystem to keep the cache coherent.
    Uncached,
}

impl FileSystem {
    /// Create a new filesystem.
    pub fn new(
        kernel: &Kernel,
        cache_mode: CacheMode,
        ops: impl FileSystemOps,
        mut options: FileSystemOptions,
    ) -> Result<FileSystemHandle, Errno> {
        let uses_external_node_ids = ops.uses_external_node_ids();
        let fs_lockdep_type = ops.fs_lockdep_type();
        let node_cache = Arc::new(FsNodeCache::new(uses_external_node_ids, fs_lockdep_type));
        assert_eq!(ops.uses_external_node_ids(), node_cache.uses_external_node_ids());

        let mount_options = security::sb_eat_lsm_opts(&kernel, &mut options.params)?;
        let security_state = security::file_system_init_security(&mount_options, &ops)?;
        let read_only = options.flags.contains(FileSystemFlags::RDONLY);

        let dev_id = kernel.device_registry.next_anonymous_dev_id();
        let bdi_device =
            ops.has_bdi().then(|| kernel.device_registry.add_bdi_device(dev_id)).transpose()?;

        let file_system = Arc::new(FileSystem {
            kernel: kernel.weak_self.clone(),
            root: OnceLock::new(),
            ops: Box::new(ops),
            source: options.source,
            params: options.params,
            flags: LockGuarded::new(AtomicFileSystemFlags::new(options.flags)),
            reconfigure_lock: Default::default(),
            writers: WriteCounter::new(read_only),
            dev_id,
            bdi_device,
            rename_mutex: match fs_lockdep_type {
                FsLockDepType::Normal => {
                    DynamicLockDepMutex::new::<FsRename>(FileSystemRenameToken::default())
                }
                FsLockDepType::Recursive => {
                    DynamicLockDepMutex::new::<FsRenameRecursive>(FileSystemRenameToken::default())
                }
                FsLockDepType::Fuse => {
                    DynamicLockDepMutex::new::<FuseFsRenameLevel>(FileSystemRenameToken::default())
                }
            },
            node_cache,
            dcache: match cache_mode {
                CacheMode::Permanent => DirEntryCache::Permanent(Default::default()),
                CacheMode::Cached(CacheConfig { capacity }) => DirEntryCache::Lru(LruCache {
                    capacity,
                    entries: Default::default(),
                    negative_entries: Default::default(),
                }),
                CacheMode::Uncached => DirEntryCache::Uncached,
            },
            security_state,
            inotify_watch_count: AtomicUsize::new(0),
        });

        // TODO: https://fxbug.dev/366405587 - Workaround to allow SELinux to note that this
        // `FileSystem` needs labeling, once a policy has been loaded.
        security::file_system_post_init_security(kernel, &file_system);

        Ok(file_system)
    }

    fn set_root(self: &FileSystemHandle, root: FsNodeHandle) {
        // No need to cache the root directory, it is owned by the filesystem.
        let root_dir = DirEntry::new_uncached(root, None, FsString::default());
        assert!(
            self.root.set(root_dir).is_ok(),
            "FileSystem::set_root can't be called more than once"
        );
    }

    /// Returns the superblock flags without acquiring `reconfigure_lock`.
    pub fn flags(&self) -> FileSystemFlags {
        self.flags.load(Ordering::Acquire)
    }

    /// Returns the filesystem source string formatted for `/proc/mounts` and
    /// `/proc/[pid]/mountinfo`.
    pub fn source_for_display(&self) -> &FsStr {
        if self.source.is_empty() {
            return "none".into();
        }
        self.source.as_ref()
    }

    pub fn has_permanent_entries(&self) -> bool {
        matches!(self.dcache, DirEntryCache::Permanent(_))
    }

    /// Returns whether this filesystem supports casefolded directory lookups.
    pub fn has_casefold_support(&self) -> bool {
        self.ops.has_casefold_support()
    }

    /// Returns whether this filesystem supports POSIX.1e ACLs (`system.posix_acl_access` and
    /// `system.posix_acl_default`).
    pub fn supports_posix_acl(&self) -> bool {
        self.ops.supports_posix_acl()
    }

    /// Returns whether any node in this filesystem currently has an active inotify watch.
    #[inline]
    pub fn has_inotify_watches(&self) -> bool {
        self.inotify_watch_count.load(Ordering::Relaxed) > 0
    }

    /// Records a newly registered inotify watcher entry on a node in this filesystem.
    pub(super) fn increment_inotify_watches(&self) {
        self.inotify_watch_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Removes `count` inotify watcher entries from this filesystem's active count.
    pub(super) fn decrement_inotify_watches(&self, count: usize) {
        let prev = self.inotify_watch_count.fetch_sub(count, Ordering::Relaxed);
        debug_assert!(
            prev >= count,
            "FileSystem::inotify_watch_count underflow: prev={prev}, count={count}"
        );
    }

    /// Returns the `FsLockDepType` of this filesystem, delegated from `FileSystemOps`.
    pub fn fs_lockdep_type(&self) -> FsLockDepType {
        self.ops.fs_lockdep_type()
    }

    /// Returns whether this filesystem assigns external node IDs, delegated from `FileSystemOps`.
    pub fn uses_external_node_ids(&self) -> bool {
        self.ops.uses_external_node_ids()
    }

    /// The root directory entry of this file system.
    ///
    /// Panics if this file system does not have a root directory.
    pub fn root(&self) -> &DirEntryHandle {
        self.root.get().unwrap_or_else(|| panic!("FileSystem {} has no root", self.name()))
    }

    /// The root directory entry of this `FileSystem`, if it has one.
    pub fn maybe_root(&self) -> Option<&DirEntryHandle> {
        self.root.get()
    }

    pub fn get_or_create_node<F>(
        &self,
        node_key: ino_t,
        create_fn: F,
    ) -> Result<FsNodeHandle, Errno>
    where
        F: FnOnce() -> Result<FsNodeHandle, Errno>,
    {
        self.get_and_validate_or_create_node(node_key, |_| true, create_fn)
    }

    /// Returns the cached `FsNode` for `node_key`, if one is still alive.
    pub fn get_node(&self, node_key: ino_t) -> Option<FsNodeHandle> {
        self.node_cache.get_node(node_key)
    }

    /// Get a node that is validated with the callback, or create an FsNode for
    /// this file system.
    ///
    /// If node_id is Some, then this function checks the node cache to
    /// determine whether this node is already open. If so, the function
    /// returns the existing FsNode if it passes the validation check. If no
    /// node exists, or a node does but fails the validation check, the function
    /// calls the given create_fn function to create the FsNode.
    ///
    /// If node_id is None, then this function assigns a new identifier number
    /// and calls the given create_fn function to create the FsNode with the
    /// assigned number.
    ///
    /// Returns Err only if create_fn returns Err.
    pub fn get_and_validate_or_create_node<V, C>(
        &self,
        node_key: ino_t,
        validate_fn: V,
        create_fn: C,
    ) -> Result<FsNodeHandle, Errno>
    where
        V: Fn(&FsNodeHandle) -> bool,
        C: FnOnce() -> Result<FsNodeHandle, Errno>,
    {
        self.node_cache.get_and_validate_or_create_node(node_key, validate_fn, create_fn)
    }

    /// File systems that produce their own IDs for nodes should invoke this
    /// function. The ones who leave to this object to assign the IDs should
    /// call |create_node_and_allocate_node_id|.
    ///
    /// `info.blksize` will be overridden for some virtual filesystems based on
    /// `ops.default_blksize()`, and zero `info.size` on regular files will be overridden based
    /// on `ops.default_file_size()`.
    pub fn create_node_with_flags(
        self: &Arc<Self>,
        ino: Option<ino_t>,
        ops: impl Into<Box<dyn FsNodeOps>>,
        mut info: FsNodeInfo,
        flags: FsNodeFlags,
    ) -> FsNodeHandle {
        if let Some(blksize) = self.ops.default_blksize() {
            info.blksize = blksize;
        }
        if info.mode.is_reg()
            && info.size == 0
            && let Some(size) = self.ops.default_file_size()
        {
            info.size = size;
        }
        let ino = ino.unwrap_or_else(|| self.allocate_ino());
        let node = FsNode::new_uncached(ino, ops, self, info, flags);
        self.node_cache.insert_node(&node);
        node
    }

    pub fn create_node(
        self: &Arc<Self>,
        ino: ino_t,
        ops: impl Into<Box<dyn FsNodeOps>>,
        info: FsNodeInfo,
    ) -> FsNodeHandle {
        self.create_node_with_flags(Some(ino), ops, info, FsNodeFlags::empty())
    }

    pub fn create_node_and_allocate_node_id(
        self: &Arc<Self>,
        ops: impl Into<Box<dyn FsNodeOps>>,
        info: FsNodeInfo,
    ) -> FsNodeHandle {
        self.create_node_with_flags(None, ops, info, FsNodeFlags::empty())
    }

    /// Create a root node for the filesystem.
    ///
    /// This is a convenience function that creates a root node with the default
    /// directory mode and root credentials.
    pub fn create_root(self: &Arc<Self>, ino: ino_t, ops: impl Into<Box<dyn FsNodeOps>>) {
        let info = FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root());
        self.create_root_with_info(ino, ops, info);
    }

    pub fn create_root_with_info(
        self: &Arc<Self>,
        ino: ino_t,
        ops: impl Into<Box<dyn FsNodeOps>>,
        info: FsNodeInfo,
    ) {
        assert!(info.mode.is_dir());
        let node = self.create_node(ino, ops, info);
        self.set_root(node);
    }

    /// Remove the given FsNode from the node cache.
    ///
    /// Called from the Release trait of FsNode.
    pub fn remove_node(&self, node: &FsNode) {
        self.node_cache.remove_node(node);
    }

    pub fn allocate_ino(&self) -> ino_t {
        self.node_cache
            .allocate_ino()
            .expect("allocate_ino called on a filesystem that uses external node IDs")
    }

    /// Allocate a contiguous block of node ids.
    pub fn allocate_ino_range(&self, size: usize) -> Range<ino_t> {
        self.node_cache
            .allocate_ino_range(size)
            .expect("allocate_ino_range called on a filesystem that uses external node IDs")
    }

    /// Move |renamed| that is at |old_name| in |old_parent| to |new_name| in |new_parent|
    /// replacing |replaced|.
    /// If |replaced| exists and is a directory, this function must check that |renamed| is n
    /// directory and that |replaced| is empty.
    pub fn rename(
        &self,
        current_task: &CurrentTask,
        context: &mut RenameContext<'_>,
        old_name: &FsStr,
        new_name: &FsStr,
    ) -> Result<(), Errno> {
        self.ops.rename(self, current_task, context, old_name, new_name)
    }

    /// Exchanges the two nodes identified by `name1` and `name2` in the context.
    /// The parent directories and other metadata are contained within the `context`.
    pub fn exchange(
        &self,
        current_task: &CurrentTask,
        context: &mut RenameContext<'_>,
        name1: &FsStr,
        name2: &FsStr,
    ) -> Result<(), Errno> {
        self.ops.exchange(self, current_task, context, name1, name2)
    }

    /// Forces a FileSystem unmount.
    // TODO(https://fxbug.dev/394694891): kernel shutdown should ideally unmount FileSystems via
    // their drop impl, which should be triggered by Mount.unmount().
    pub fn force_unmount_ops(&self) {
        self.ops.unmount();
    }

    /// Returns the `statfs` for this filesystem.
    ///
    /// Each `FileSystemOps` impl is expected to override this to return the specific statfs for
    /// the filesystem.
    ///
    /// Returns `ENOSYS` if the `FileSystemOps` don't implement `stat`.
    pub fn statfs(&self, current_task: &CurrentTask) -> Result<statfs, Errno> {
        security::sb_statfs(current_task, &self)?;
        let mut stat = self.ops.statfs(self, current_task)?;
        if stat.f_frsize == 0 {
            stat.f_frsize = stat.f_bsize as i64;
        }
        Ok(stat)
    }

    pub fn sync(&self, current_task: &CurrentTask) -> Result<(), Errno> {
        self.ops.sync(self, current_task)
    }

    pub fn did_create_dir_entry(&self, entry: &DirEntryHandle) {
        match &self.dcache {
            DirEntryCache::Permanent(p) => {
                p.lock().insert(ArcKey(entry.clone()));
            }
            DirEntryCache::Lru(LruCache { entries, .. }) => {
                entries.lock().insert(ArcKey(entry.clone()), ());
            }
            DirEntryCache::Uncached => {}
        }
    }

    pub fn will_destroy_dir_entry(&self, entry: &DirEntryHandle) {
        match &self.dcache {
            DirEntryCache::Permanent(p) => {
                p.lock().remove(ArcKey::ref_cast(entry));
            }
            DirEntryCache::Lru(LruCache { entries, .. }) => {
                entries.lock().remove(ArcKey::ref_cast(entry));
            }
            DirEntryCache::Uncached => {}
        };
    }

    /// Forgets the uses recorded for the entries in the cache, so that none of them gets a second
    /// chance unless it is used again, and clears cached negative directory entries so locked
    /// directories do not retain unusable negative entries in memory.
    ///
    /// Called when an encryption key is removed. Uses of entries in a locked directory are not
    /// recorded, so entries in directories that became locked must not keep the uses that were
    /// recorded while the directories were unlocked.
    pub fn forget_dir_entry_uses(&self) {
        if let DirEntryCache::Lru(LruCache { entries, negative_entries, .. }) = &self.dcache {
            for entry in entries.lock().keys() {
                entry.clear_dcache_referenced();
            }
            let negative = std::mem::take(&mut *negative_entries.lock());
            remove_negative_entries_from_dirs(negative);
        }
    }

    /// Purges old entries from the cache. This is done as a separate step to avoid potential
    /// deadlocks that could occur if done at admission time (where locks might be held that are
    /// required when dropping old entries). This should be called after any new entries are
    /// admitted with no locks held that might be required for dropping entries.
    ///
    /// Entries that were used since they were inserted, or since their last second chance, are
    /// moved to the back instead of being evicted. At most `MAX_DCACHE_SECOND_CHANCES_PER_PURGE`
    /// entries are moved per call; after that, the oldest entries are evicted even if they were
    /// used. The uses recorded for an entry are cleared whether it is moved or evicted.
    pub fn purge_old_entries(&self) {
        if let DirEntryCache::Lru(l) = &self.dcache {
            let mut purged = SmallVec::<[DirEntryHandle; 4]>::new();
            {
                let mut entries = l.entries.lock();
                let mut second_chances = 0;
                while entries.len() > l.capacity {
                    let (entry, ()) = entries.pop_front().unwrap();
                    let referenced = entry.clear_dcache_referenced();
                    if referenced && second_chances < MAX_DCACHE_SECOND_CHANCES_PER_PURGE {
                        second_chances += 1;
                        entries.insert(entry, ());
                    } else {
                        purged.push(entry.0);
                    }
                }
            }
            // Entries will get dropped here whilst we're not holding a lock.
            std::mem::drop(purged);
        }
    }

    /// Returns the `FileSystem`'s `FileSystemOps` as a `&T`, or `None` if the downcast fails.
    pub fn downcast_ops<T: 'static>(&self) -> Option<&T> {
        self.ops.as_ref().as_any().downcast_ref()
    }

    pub fn name(&self) -> &'static FsStr {
        self.ops.name()
    }

    pub fn format_unmounted_name(&self, local_name: &FsStr) -> Option<FsString> {
        self.ops.format_unmounted_name(local_name)
    }

    pub fn is_storage_backed(&self) -> bool {
        self.ops.is_storage_backed()
    }

    pub fn is_kernfs(&self) -> bool {
        self.ops.is_kernfs()
    }

    /// Returns the filesystem-specific mount options for display in /proc/mounts and
    /// /proc/[pid]/mountinfo, each preceded by a comma: the LSM options followed by the remaining
    /// mount parameters.
    pub fn format_options(&self, kernel: &Kernel) -> Result<FsString, Errno> {
        let mut result = FsString::from(security::sb_show_options(kernel, self)?.to_string());
        result.extend_from_slice(&self.show_options()?);
        Ok(result)
    }

    pub fn timestamp_policy(&self) -> TimestampPolicy {
        self.ops.timestamp_policy()
    }

    /// Returns the crypt service associated with this filesystem, if any. The crypt service
    /// implements the fuchsia.fxfs.Crypt protocol and maintains an internal structure that maps
    /// each encryption key id to the actual key.
    pub fn crypt_service(&self) -> Option<Arc<CryptService>> {
        self.ops.crypt_service()
    }

    /// Returns true if this filesystem supports hardware-wrapped fscrypt keys
    /// (`__FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED`).
    pub fn supports_hw_wrapped_keys(&self) -> bool {
        self.ops.supports_hw_wrapped_keys()
    }

    /// Reconfigures the filesystem with `flags` and `params` during `MS_REMOUNT`, serializing
    /// concurrent superblock remounts and centrally publishing and returning the effective
    /// [`FileSystemFlags`] from [`FileSystemOps::reconfigure`].
    ///
    /// Fails with `EBUSY` if `flags` (or the effective flags returned by
    /// [`FileSystemOps::reconfigure`]) sets [`FileSystemFlags::RDONLY`] while writers are active
    /// on this filesystem, or propagates any error returned by [`FileSystemOps::reconfigure`].
    pub fn reconfigure(
        &self,
        current_task: &CurrentTask,
        flags: FileSystemFlags,
        params: &MountParams,
    ) -> Result<FileSystemFlags, Errno> {
        let (_guard, flags) = self.reconfigure_locked(current_task, flags, params)?;
        Ok(flags)
    }

    /// Reconfigures the filesystem with `flags` and `params` during `MS_REMOUNT`, returning a
    /// [`ReconfigureGuard`] alongside the effective [`FileSystemFlags`] so callers can perform
    /// follow-up per-mount flag updates while holding `reconfigure_lock` and before unsealing
    /// superblock writers.
    pub(super) fn reconfigure_locked(
        &self,
        current_task: &CurrentTask,
        flags: FileSystemFlags,
        params: &MountParams,
    ) -> Result<(ReconfigureGuard<'_>, FileSystemFlags), Errno> {
        let lock = self.reconfigure_lock.lock();
        let requesting_ro = flags.contains(FileSystemFlags::RDONLY);
        let sealed_ro = if requesting_ro { self.writers.try_set_readonly()? } else { false };
        let effective_flags = match self.ops.reconfigure(current_task, flags, params) {
            Ok(effective_flags) => effective_flags,
            Err(e) => {
                if sealed_ro {
                    self.writers.clear_readonly();
                }
                return Err(e);
            }
        };
        let clear_readonly_on_drop = if effective_flags.contains(FileSystemFlags::RDONLY) {
            if !requesting_ro {
                // `ops.reconfigure` forced `RDONLY` even though the caller did not request it;
                // seal the writer counter before publishing the read-only flag.
                self.writers.try_set_readonly()?;
            }
            false
        } else {
            // Defer unsealing superblock writers until the returned guard drops so callers
            // updating/unsealing a mount finish before new writers observe the superblock as
            // writable.
            true
        };
        self.flags.write(&lock).store(effective_flags, Ordering::Release);
        Ok((ReconfigureGuard { fs: self, _lock: lock, clear_readonly_on_drop }, effective_flags))
    }

    /// Returns filesystem-specific mount options to display in `/proc/mounts` and
    /// `/proc/[pid]/mountinfo`.
    pub fn show_options(&self) -> Result<FsString, Errno> {
        self.ops.show_options(self)
    }

    pub fn sub_filesystems(&self) -> Vec<Arc<FileSystem>> {
        self.ops.sub_filesystems()
    }

    /// Returns the filesystem stacking depth (equivalent to Linux `super_block::s_stack_depth`).
    pub fn stack_depth(&self) -> u32 {
        self.ops.stack_depth()
    }

    /// Returns whether this filesystem has a non-empty LRU dentry cache and opts in to caching
    /// negative directory entries (`ENOENT`).
    pub(super) fn can_cache_negative_dentries(&self) -> bool {
        matches!(self.dcache, DirEntryCache::Lru(ref l) if l.capacity > 0)
            && self.ops.can_cache_negative_dentries()
    }

    /// Records a negative child key `(dir, key)` in the bounded FIFO queue. Returns `true` if
    /// the queue now exceeds `LruCache::capacity` and the caller should call
    /// [`Self::purge_old_negative_entries`] after releasing `children` locks.
    pub(super) fn did_insert_negative_entry(
        &self,
        dir: &DirEntryHandle,
        key: DirEntryChildKey,
    ) -> bool {
        let DirEntryCache::Lru(l) = &self.dcache else {
            return false;
        };
        let mut negative = l.negative_entries.lock();
        negative.push_back((Arc::downgrade(dir), key));
        negative.len() > l.capacity
    }

    /// Evicts oldest negative entries while the queue exceeds `LruCache::capacity`.
    /// Must be called with no `DirEntry::children` locks held.
    pub(super) fn purge_old_negative_entries(&self) {
        if let DirEntryCache::Lru(l) = &self.dcache {
            let mut evicted = SmallVec::<[(Weak<DirEntry>, DirEntryChildKey); 4]>::new();
            {
                let mut negative = l.negative_entries.lock();
                while negative.len() > l.capacity {
                    evicted.push(negative.pop_front().unwrap());
                }
            }
            remove_negative_entries_from_dirs(evicted);
        }
    }

    pub(super) fn purge_dcache(&self) {
        if let DirEntryCache::Lru(l) = &self.dcache {
            let entries = std::mem::take(&mut *l.entries.lock());
            let negative = std::mem::take(&mut *l.negative_entries.lock());
            // Drop positive entries first outside the lock so freed directories skip upgrade below.
            std::mem::drop(entries);
            remove_negative_entries_from_dirs(negative);
        }
    }

    pub(super) fn drop_backend_caches(&self) {
        if let Err(e) = self.ops.drop_caches(self) {
            log_warn!("drop_caches failed for filesystem {:?}: {:?}", self.name(), e);
        }
    }
}

/// Maximum allowed filesystem stacking depth (matches Linux `FILESYSTEM_MAX_STACK_DEPTH`).
pub const FILESYSTEM_MAX_STACK_DEPTH: u32 = 2;

/// The filesystem-implementation-specific data for FileSystem.
pub trait FileSystemOps: AsAny + Send + Sync + 'static {
    /// Returns the `FsLockDepType` of this filesystem.
    ///
    /// Defaults to `FsLockDepType::Normal`. Filesystems that can be stacked (like OverlayFS)
    /// should override this to return `FsLockDepType::Recursive`.
    fn fs_lockdep_type(&self) -> FsLockDepType {
        FsLockDepType::Normal
    }

    /// Returns the stacking depth of this filesystem (equivalent to Linux `s_stack_depth`).
    fn stack_depth(&self) -> u32 {
        0
    }

    /// Return information about this filesystem.
    ///
    /// A typical implementation looks like this:
    /// ```
    /// Ok(statfs::default(FILE_SYSTEM_MAGIC))
    /// ```
    /// or, if the filesystem wants to customize fields:
    /// ```
    /// Ok(statfs {
    ///     f_blocks: self.blocks,
    ///     ..statfs::default(FILE_SYSTEM_MAGIC)
    /// })
    /// ```
    fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno>;

    /// Reconfigures the filesystem with `new_flags` and `params`, returning the effective
    /// [`FileSystemFlags`] for [`FileSystem::reconfigure`] to publish.
    ///
    /// Called during `MS_REMOUNT` under `FileSystem::reconfigure_lock`.
    fn reconfigure(
        &self,
        _current_task: &CurrentTask,
        new_flags: FileSystemFlags,
        params: &MountParams,
    ) -> Result<FileSystemFlags, Errno> {
        if !params.is_empty() {
            track_stub!(TODO("https://fxbug.dev/322875506"), "MS_REMOUNT: Updating data");
        }
        Ok(new_flags)
    }

    /// Returns filesystem-specific mount options to display in `/proc/mounts` and
    /// `/proc/[pid]/mountinfo` (each preceded by a leading comma, e.g. `",gid=3009,hidepid=invisible"`).
    fn show_options(&self, fs: &FileSystem) -> Result<FsString, Errno> {
        Ok(fs.params.format_options())
    }

    fn name(&self) -> &'static FsStr;

    /// Formats the path for an unmounted entry with a non-empty `local_name`, if this filesystem
    /// uses a custom label rather than its `/`-prefixed filesystem-relative path.
    fn format_unmounted_name(&self, _local_name: &FsStr) -> Option<FsString> {
        None
    }

    /// Returns whether this filesystem is backed by storage (such as `ext4`) as opposed to an
    /// in-memory or pseudo filesystem (such as `tmpfs` or `procfs`). Used to filter
    /// `starnix:syscalls:fs` syscall tracing.
    fn is_storage_backed(&self) -> bool {
        false
    }

    /// Returns whether this filesystem registers a backing device info (`bdi`) entry under
    /// `/sys/class/bdi/<major>:<minor>`.
    fn has_bdi(&self) -> bool {
        self.is_storage_backed()
    }

    /// Whether this file system uses external node IDs.
    ///
    /// If this is true, then the file system is responsible for assigning node IDs to its nodes.
    /// Otherwise, the VFS will assign node IDs to the nodes.
    fn uses_external_node_ids(&self) -> bool {
        false
    }

    /// Returns whether this filesystem supports casefolded directory lookups.
    fn has_casefold_support(&self) -> bool {
        false
    }

    /// Returns whether this filesystem supports POSIX.1e ACLs (`system.posix_acl_access` and
    /// `system.posix_acl_default`).
    fn supports_posix_acl(&self) -> bool {
        false
    }

    /// Returns whether the VFS may cache negative directory entries (`ENOENT`) for this filesystem.
    ///
    /// Only return `true` for `CacheMode::Cached` filesystems with `DefaultDirEntryOps` whose
    /// directory contents cannot change out of band.
    fn can_cache_negative_dentries(&self) -> bool {
        false
    }

    /// Returns whether this filesystem has Linux `kernfs` labeling semantics (e.g. `sysfs`),
    /// invoking [`crate::security::kernfs_init_security`] when inserting child nodes.
    fn is_kernfs(&self) -> bool {
        false
    }

    /// Returns the default block size (`st_blksize`) for nodes in this filesystem, if any.
    fn default_blksize(&self) -> Option<usize> {
        None
    }

    /// Returns the size (`st_size`) to report for regular files that are created in this
    /// filesystem without a size, if any.
    ///
    /// Filesystems whose regular files generate their contents on read can use this to report a
    /// fixed nominal size. Callers with a known non-zero size can set `FsNodeInfo::size` before
    /// calling `create_node_with_flags`; setting the size afterward (or creating the node via
    /// `FsNode::new_uncached`) is only needed when the real size is `0`.
    fn default_file_size(&self) -> Option<usize> {
        None
    }

    /// Rename the given node.
    ///
    /// The node to be renamed is passed as "renamed". It currently has
    /// old_name in old_parent. After the rename operation, it should have
    /// new_name in new_parent.
    ///
    /// If new_parent already has a child named new_name, that node is passed as
    /// "replaced". In that case, both "renamed" and "replaced" will be
    /// directories and the rename operation should succeed only if "replaced"
    /// is empty. The VFS will check that there are no children of "replaced" in
    /// the DirEntry cache, but the implementation of this function is
    /// responsible for checking that there are no children of replaced that are
    /// known only to the file system implementation (e.g., present on-disk but
    /// not in the DirEntry cache).
    fn rename(
        &self,
        _fs: &FileSystem,
        _current_task: &CurrentTask,
        _context: &mut RenameContext<'_>,
        _old_name: &FsStr,
        _new_name: &FsStr,
    ) -> Result<(), Errno> {
        error!(EROFS)
    }

    /// Exchanges the two nodes identified by `name1` and `name2` in the context.
    ///
    /// Semantically, this is an atomic exchange of two paths (similar to two
    /// renames, one in each direction). It uses `RenameContext` because the
    /// locking requirements and metadata needed (parent directories, node info)
    /// are identical to a rename operation involving two paths.
    fn exchange(
        &self,
        _fs: &FileSystem,
        _current_task: &CurrentTask,
        _context: &mut RenameContext<'_>,
        _name1: &FsStr,
        _name2: &FsStr,
    ) -> Result<(), Errno> {
        error!(EINVAL)
    }

    /// Called when the filesystem is unmounted.
    fn unmount(&self) {}

    /// Indicates how inode timestamps (`ctime` and `mtime`) are managed for this filesystem.
    ///
    /// By default ([`TimestampPolicy::VfsManaged`]), Starnix updates timestamps in `FsNode`'s
    /// `info` directly. Returning [`TimestampPolicy::SkipWriteUpdates`] skips local
    /// `ctime`/`mtime` updates only on file writes (`write`, `write_at`, `splice_write`,
    /// `async_write`) while keeping local updates for attribute and metadata `ctime` changes,
    /// truncates (`truncate`, `O_TRUNC`), `fallocate`, and directory mutations. Returning
    /// [`TimestampPolicy::FilesystemManaged`] disables local `ctime`/`mtime` updates because the
    /// backing filesystem maintains timestamps itself and refreshes `info` via
    /// [`FsNodeOps::fetch_and_refresh_info`].
    ///
    /// The return value must be constant for the lifetime of the filesystem, because `FsNode`
    /// caches it when the node is created.
    fn timestamp_policy(&self) -> TimestampPolicy {
        TimestampPolicy::VfsManaged
    }

    /// Returns the crypt service associated with this filesystem, if any.
    fn crypt_service(&self) -> Option<Arc<CryptService>> {
        None
    }

    /// Returns true if this filesystem supports hardware-wrapped fscrypt keys
    /// (`__FSCRYPT_ADD_KEY_FLAG_HW_WRAPPED`).
    fn supports_hw_wrapped_keys(&self) -> bool {
        false
    }

    fn sync(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<(), Errno> {
        Ok(())
    }

    fn drop_caches(&self, _fs: &FileSystem) -> Result<(), Errno> {
        Ok(())
    }

    /// Returns any underlying filesystems wrapped by this filesystem (e.g. OverlayFs lower/upper).
    fn sub_filesystems(&self) -> Vec<Arc<FileSystem>> {
        Vec::new()
    }
}

impl Drop for FileSystem {
    fn drop(&mut self) {
        if let Some(bdi_device) = self.bdi_device.take()
            && let Some(kernel) = self.kernel.upgrade()
        {
            kernel.device_registry.remove_device_with_kernel(&kernel, bdi_device);
        }
        self.ops.unmount();
    }
}

pub type FileSystemHandle = Arc<FileSystem>;

#[cfg(test)]
mod test {
    use super::*;
    use crate::testing::spawn_kernel_and_run;
    use starnix_types::vfs::default_statfs;
    use starnix_uapi::TMPFS_MAGIC;
    use std::sync::atomic::AtomicU8;

    const MODE_PASSTHROUGH: u8 = 0;
    const MODE_FAIL_EINVAL: u8 = 1;
    const MODE_FORCE_RDONLY: u8 = 2;

    struct ConfigurableTestFs {
        mode: Arc<AtomicU8>,
    }

    impl FileSystemOps for ConfigurableTestFs {
        fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
            Ok(default_statfs(TMPFS_MAGIC))
        }

        fn name(&self) -> &'static FsStr {
            "configurable_test_fs".into()
        }

        fn reconfigure(
            &self,
            _current_task: &CurrentTask,
            new_flags: FileSystemFlags,
            _params: &MountParams,
        ) -> Result<FileSystemFlags, Errno> {
            match self.mode.load(Ordering::Relaxed) {
                MODE_PASSTHROUGH => Ok(new_flags),
                MODE_FAIL_EINVAL => error!(EINVAL),
                MODE_FORCE_RDONLY => Ok(new_flags | FileSystemFlags::RDONLY),
                other => panic!("unexpected test reconfigure mode: {other}"),
            }
        }
    }

    #[::fuchsia::test]
    fn test_write_counter_transitions() {
        let counter = WriteCounter::new(false);
        assert!(!counter.is_readonly());
        assert_eq!(counter.try_acquire(), Ok(()));
        assert_eq!(counter.try_set_readonly(), Err(errno!(EBUSY)));
        counter.release();

        assert_eq!(counter.try_set_readonly(), Ok(true));
        assert!(counter.is_readonly());
        assert_eq!(counter.try_set_readonly(), Ok(false));
        assert_eq!(counter.try_acquire(), Err(errno!(EROFS)));

        counter.clear_readonly();
        assert!(!counter.is_readonly());
        assert_eq!(counter.try_acquire(), Ok(()));
        // Clearing read-only while writers are active must preserve the active writer count.
        counter.clear_readonly();
        assert!(!counter.is_readonly());
        assert_eq!(counter.try_set_readonly(), Err(errno!(EBUSY)));
        counter.release();
        assert_eq!(counter.try_set_readonly(), Ok(true));
        counter.clear_readonly();

        let ro_counter = WriteCounter::new(true);
        assert!(ro_counter.is_readonly());
        assert_eq!(ro_counter.try_acquire(), Err(errno!(EROFS)));
        assert_eq!(ro_counter.try_set_readonly(), Ok(false));
    }

    #[::fuchsia::test]
    async fn test_reconfigure_rollback_and_forced_readonly() {
        spawn_kernel_and_run(async move |current_task| {
            let mode = Arc::new(AtomicU8::new(MODE_FAIL_EINVAL));
            let fs = FileSystem::new(
                current_task.kernel(),
                CacheMode::Uncached,
                ConfigurableTestFs { mode: Arc::clone(&mode) },
                FileSystemOptions::default(),
            )
            .expect("FileSystem::new");

            // A failing writable -> read-only remount must roll back the writer seal.
            assert_eq!(
                fs.reconfigure(current_task, FileSystemFlags::RDONLY, &MountParams::default()),
                Err(errno!(EINVAL))
            );
            assert!(!fs.writers.is_readonly());
            assert_eq!(fs.writers.try_acquire(), Ok(()));
            fs.writers.release();
            assert!(!fs.flags().contains(FileSystemFlags::RDONLY));

            // Transition to read-only, then verify a failing read-only remount keeps the seal.
            mode.store(MODE_PASSTHROUGH, Ordering::Relaxed);
            assert_eq!(
                fs.reconfigure(current_task, FileSystemFlags::RDONLY, &MountParams::default()),
                Ok(FileSystemFlags::RDONLY)
            );
            mode.store(MODE_FAIL_EINVAL, Ordering::Relaxed);
            assert_eq!(
                fs.reconfigure(current_task, FileSystemFlags::RDONLY, &MountParams::default()),
                Err(errno!(EINVAL))
            );
            assert!(fs.writers.is_readonly());
            assert_eq!(fs.writers.try_acquire(), Err(errno!(EROFS)));

            // Remount writable, then verify forced `RDONLY` fails with `EBUSY` while a writer is
            // active and seals writers once the writer is released.
            mode.store(MODE_PASSTHROUGH, Ordering::Relaxed);
            assert_eq!(
                fs.reconfigure(current_task, FileSystemFlags::empty(), &MountParams::default()),
                Ok(FileSystemFlags::empty())
            );
            mode.store(MODE_FORCE_RDONLY, Ordering::Relaxed);

            assert_eq!(fs.writers.try_acquire(), Ok(()));
            assert_eq!(
                fs.reconfigure(current_task, FileSystemFlags::empty(), &MountParams::default()),
                Err(errno!(EBUSY))
            );
            assert!(!fs.flags().contains(FileSystemFlags::RDONLY));
            fs.writers.release();

            assert_eq!(
                fs.reconfigure(current_task, FileSystemFlags::empty(), &MountParams::default()),
                Ok(FileSystemFlags::RDONLY)
            );
            assert!(fs.writers.is_readonly());
            assert_eq!(fs.writers.try_acquire(), Err(errno!(EROFS)));
            assert!(fs.flags().contains(FileSystemFlags::RDONLY));
        })
        .await;
    }
}
