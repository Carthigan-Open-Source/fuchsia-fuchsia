// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "512"]

use starnix_core::device::DeviceMode;
use starnix_core::device::kobject::DeviceMetadata;
pub use starnix_core::device::terminal::DEVPTS_COUNT;
use starnix_core::device::terminal::{Terminal, TerminalSide, TtyState, get_device_type_for_pts};
use starnix_core::fs::sysfs::build_device_directory;
use starnix_core::mm::MemoryAccessorExt;
use starnix_core::task::{CurrentTask, EventHandler, Kernel, WaitCanceler, Waiter};
use starnix_core::vfs::buffers::{InputBuffer, OutputBuffer};
use starnix_core::vfs::pseudo::vec_directory::{VecDirectory, VecDirectoryEntry};
use starnix_core::vfs::{
    CacheMode, DirEntry, DirEntryHandle, DirectoryEntryType, FdFlags, FileHandle, FileObject,
    FileObjectState, FileOps, FileSystem, FileSystemHandle, FileSystemOps, FileSystemOptions,
    FsNode, FsNodeHandle, FsNodeInfo, FsNodeOps, FsStr, FsString, MountInfo, NamespaceNode,
    SpecialNode,
};
use starnix_core::{
    fileops_impl_nonseekable, fileops_impl_noop_sync, fs_node_impl_dir_readonly,
    fs_node_impl_not_dir,
};
use starnix_logging::track_stub;
use starnix_syscalls::{SUCCESS, SyscallArg, SyscallResult};
use starnix_types::vfs::default_statfs;
use starnix_uapi::auth::FsCred;
use starnix_uapi::device_id::{DeviceId, TTY_ALT_MAJOR};
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::mode;
use starnix_uapi::mount_flags::MountFlags;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::signals::SIGWINCH;
use starnix_uapi::termios::{
    into_termio, into_termios2, termios_from_termios2, termios2_from_termios,
};
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    DEVPTS_SUPER_MAGIC, FIOASYNC, FIONREAD, FIOQSIZE, TCFLSH, TCGETA, TCGETS, TCGETS2, TCGETX,
    TCSBRK, TCSBRKP, TCSETA, TCSETAF, TCSETAW, TCSETS, TCSETS2, TCSETSF, TCSETSF2, TCSETSW,
    TCSETSW2, TCSETX, TCSETXF, TCSETXW, TCXONC, TIOCCBRK, TIOCCONS, TIOCEXCL, TIOCGETD,
    TIOCGICOUNT, TIOCGLCKTRMIOS, TIOCGPGRP, TIOCGPTLCK, TIOCGPTN, TIOCGPTPEER, TIOCGRS485,
    TIOCGSERIAL, TIOCGSID, TIOCGSOFTCAR, TIOCGWINSZ, TIOCLINUX, TIOCMBIC, TIOCMBIS, TIOCMGET,
    TIOCMIWAIT, TIOCMSET, TIOCNOTTY, TIOCNXCL, TIOCOUTQ, TIOCPKT, TIOCSBRK, TIOCSCTTY,
    TIOCSERCONFIG, TIOCSERGETLSR, TIOCSERGETMULTI, TIOCSERGSTRUCT, TIOCSERGWILD, TIOCSERSETMULTI,
    TIOCSERSWILD, TIOCSETD, TIOCSLCKTRMIOS, TIOCSPGRP, TIOCSPTLCK, TIOCSRS485, TIOCSSERIAL,
    TIOCSSOFTCAR, TIOCSTI, TIOCSWINSZ, TIOCVHANGUP, errno, error, gid_t, ino_t, pid_t, statfs,
    uapi, uid_t,
};
use std::sync::{Arc, Weak};

// See https://www.kernel.org/doc/Documentation/admin-guide/devices.txt
const DEVPTS_FIRST_MAJOR: u32 = 136;
const DEVPTS_MAJOR_COUNT: u32 = 4;
// The block size of the node in the devpts file system. Value has been taken from
// https://github.com/google/gvisor/blob/master/test/syscalls/linux/pty.cc
const BLOCK_SIZE: usize = 1024;

// The node identifier of the different node in the devpts filesystem.
const ROOT_NODE_ID: ino_t = 1;
const PTMX_NODE_ID: ino_t = 2;
const FIRST_PTS_NODE_ID: ino_t = 3;

pub fn dev_pts_fs(
    current_task: &CurrentTask,
    options: FileSystemOptions,
) -> Result<FileSystemHandle, Errno> {
    new_pts_fs(&current_task.kernel(), options)
}

pub fn new_pts_fs(kernel: &Kernel, options: FileSystemOptions) -> Result<FileSystemHandle, Errno> {
    // Since Linux 4.7, every devpts mount creates an isolated instance; the `newinstance` mount
    // option is accepted for compatibility and has no effect.
    new_pts_fs_with_state(kernel, options, Arc::new(TtyState::default()))
}

pub fn new_pts_fs_with_state(
    kernel: &Kernel,
    options: FileSystemOptions,
    state: Arc<TtyState>,
) -> Result<FileSystemHandle, Errno> {
    let parse_octal = |m: &str| u32::from_str_radix(m, 8);
    let uid = options.params.get_as::<uid_t>(b"uid")?;
    let gid = options.params.get_as::<gid_t>(b"gid")?;
    let mode = options.params.get_with(b"mode", parse_octal)?.unwrap_or(0o600);
    let ptmxmode = options.params.get_with(b"ptmxmode", parse_octal)?.unwrap_or(0);

    let dev_pts_fs = DevPtsFs { state: state.clone(), uid, gid, mode, ptmxmode };

    let fs = FileSystem::new(kernel, CacheMode::Uncached, dev_pts_fs, options)?;
    fs.create_root(ROOT_NODE_ID, DevPtsRootDir { state });
    Ok(fs)
}

/// Creates a terminal and returns the main pty and an associated replica pts.
///
/// This function assumes that `/dev/ptmx` is the `DevPtmxFile` and that devpts
/// is mounted at `/dev/pts`. These assumptions are necessary so that the
/// `FileHandle` objects returned have appropriate `NamespaceNode` objects.
pub fn create_main_and_replica(
    current_task: &CurrentTask,
    window_size: uapi::winsize,
) -> Result<(FileHandle, FileHandle), Errno> {
    let pty_file = current_task.open_file("/dev/ptmx".into(), OpenFlags::RDWR)?;
    let pty = pty_file.downcast_file::<DevPtmxFile>().ok_or_else(|| errno!(ENOTTY))?;
    {
        let mut terminal = pty.terminal.write();
        terminal.line_discipline.locked = false;
        terminal.line_discipline.window_size = window_size;
    }
    let pts_path = FsString::from(format!("/dev/pts/{}", pty.terminal.id));
    let pts_file = current_task.open_file(pts_path.as_ref(), OpenFlags::RDWR)?;
    Ok((pty_file, pts_file))
}

pub fn tty_device_init(kernel: &Kernel) -> Result<(), Errno> {
    let registry = &kernel.device_registry;

    // Register /dev/pts/X device type.
    for n in 0..DEVPTS_MAJOR_COUNT {
        registry
            .register_major(
                "pts".into(),
                DeviceMode::Char,
                DEVPTS_FIRST_MAJOR + n,
                open_dev_pts_device,
            )
            .expect("can register pts{n} device");
    }

    // Register tty and ptmx device types.
    kernel
        .device_registry
        .register_major("/dev/tty".into(), DeviceMode::Char, TTY_ALT_MAJOR, open_dev_pts_device)
        .expect("can register tty device");

    let tty_class = registry.objects.tty_class();
    registry.add_major_device(
        kernel,
        "tty".into(),
        DeviceMetadata::new("tty".into(), DeviceId::TTY, DeviceMode::Char),
        /* parent = */ None,
        tty_class.clone(),
        build_device_directory,
    )?;
    registry.add_major_device(
        kernel,
        "ptmx".into(),
        DeviceMetadata::new("ptmx".into(), DeviceId::PTMX, DeviceMode::Char),
        /* parent = */ None,
        tty_class,
        build_device_directory,
    )?;
    Ok(())
}

struct DevPtsFs {
    state: Arc<TtyState>,
    uid: Option<uid_t>,
    gid: Option<gid_t>,
    mode: u32,
    ptmxmode: u32,
}

impl FileSystemOps for DevPtsFs {
    fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
        Ok(default_statfs(DEVPTS_SUPER_MAGIC))
    }
    fn name(&self) -> &'static FsStr {
        "devpts".into()
    }

    fn uses_external_node_ids(&self) -> bool {
        false
    }
}

impl DevPtsFs {
    fn pty_creds_for(&self, current_task: &CurrentTask) -> FsCred {
        let creds = current_task.current_fscred();
        let uid = self.uid.unwrap_or(creds.uid);
        let gid = self.gid.unwrap_or(creds.gid);
        FsCred { uid, gid }
    }
}

struct DevPtsReplicaNode {
    terminal: Weak<Terminal>,
}

impl FsNodeOps for DevPtsReplicaNode {
    fs_node_impl_not_dir!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        // PTY replica nodes are character devices opened via `open_dev_pts_device`.
        error!(ENOTSUP)
    }
}

struct DevPtsRootDir {
    state: Arc<TtyState>,
}

impl FsNodeOps for DevPtsRootDir {
    fs_node_impl_dir_readonly!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        let mut result = vec![];
        result.push(VecDirectoryEntry {
            entry_type: DirectoryEntryType::CHR,
            name: "ptmx".into(),
            inode: Some(PTMX_NODE_ID),
        });
        // Collect upgraded terminal references in a scoped statement so the `terminals` read lock
        // is dropped before reading terminal state or dropping any `Arc<Terminal>` (dropping the
        // last reference acquires `terminals` for writing in `Terminal::drop`).
        let terminals: Vec<(u32, Arc<Terminal>)> = self
            .state
            .terminals
            .read()
            .iter()
            .filter_map(|(&id, terminal)| terminal.upgrade().map(|terminal| (id, terminal)))
            .collect();
        for (id, terminal) in terminals {
            if !terminal.read().is_main_closed() {
                result.push(VecDirectoryEntry {
                    entry_type: DirectoryEntryType::CHR,
                    name: format!("{id}").into(),
                    inode: Some((id as ino_t) + FIRST_PTS_NODE_ID),
                });
            }
        }
        Ok(VecDirectory::new_file(result))
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        _current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        let fs = entry.node.fs();
        let devptsfs =
            fs.downcast_ops::<DevPtsFs>().expect("DevPts should only handle `DevPtsFs`s");
        let name = std::str::from_utf8(name).map_err(|_| errno!(ENOENT))?;
        if name == "ptmx" {
            let mut info = FsNodeInfo::new(mode!(IFCHR, devptsfs.ptmxmode), FsCred::root());
            info.rdev = DeviceId::PTMX;
            info.blksize = BLOCK_SIZE;
            let node = fs.create_node(PTMX_NODE_ID, SpecialNode, info);
            return Ok(node);
        }
        if matches!(name.as_bytes(), [b'0'] | [b'1'..=b'9', ..])
            && let Ok(id) = name.parse::<u32>()
        {
            let terminal = self.state.terminals.read().get(&id).and_then(Weak::upgrade);
            if let Some(terminal) = terminal {
                if !terminal.read().is_main_closed() {
                    let ino = (id as ino_t) + FIRST_PTS_NODE_ID;
                    let mut info =
                        FsNodeInfo::new(mode!(IFCHR, devptsfs.mode), terminal.fscred.clone());
                    info.rdev = get_device_type_for_pts(id);
                    info.blksize = BLOCK_SIZE;
                    let node = fs.create_node(
                        ino,
                        DevPtsReplicaNode { terminal: Arc::downgrade(&terminal) },
                        info,
                    );
                    return Ok(node);
                }
            }
        }
        error!(ENOENT)
    }
}

/// Resolves the cached sibling `pts` mount under `parent` without following symlinks or enforcing
/// directory search (`EXEC`) permission on `parent`, verifying that the resolved node is the root
/// of a `devpts` filesystem.
fn lookup_sibling_devpts(parent: &NamespaceNode) -> Result<NamespaceNode, Errno> {
    let pts_node = parent.lookup_cached_child("pts".into()).ok_or_else(|| errno!(ENOENT))?;
    let pts_fs = pts_node.entry.node.fs();
    if !Arc::ptr_eq(&pts_node.entry, pts_fs.root()) || pts_fs.downcast_ops::<DevPtsFs>().is_none() {
        return error!(ENODEV);
    }
    Ok(pts_node)
}

fn open_dev_pts_device(
    current_task: &CurrentTask,
    id: DeviceId,
    node: &NamespaceNode,
    flags: OpenFlags,
) -> Result<Box<dyn FileOps>, Errno> {
    match id {
        // /dev/ptmx and /dev/pts/ptmx
        DeviceId::PTMX => {
            let fs = {
                let node_fs = node.entry.node.fs();
                if node_fs.downcast_ops::<DevPtsFs>().is_some() {
                    node_fs
                } else {
                    // The device is not on a `devpts` filesystem; resolve the sibling `pts` mount
                    // without escaping a single-file bind mount.
                    let parent_entry = node.parent_within_mount().ok_or_else(|| errno!(ENOENT))?;
                    let parent = NamespaceNode { mount: node.mount.clone(), entry: parent_entry };
                    lookup_sibling_devpts(&parent)?.entry.node.fs()
                }
            };
            let devpts_fs = fs.downcast_ops::<DevPtsFs>().expect("verified DevPtsFs above");

            let creds = devpts_fs.pty_creds_for(current_task);
            let terminal = devpts_fs.state.get_next_terminal(fs.root().clone(), creds)?;
            let name = FsString::from(terminal.id.to_string());
            let replica_dir_entry =
                fs.root().component_lookup(current_task, &MountInfo::detached(), name.as_ref())?;
            Ok(Box::new(DevPtmxFile::new(
                terminal,
                Some(DevPtmxReplica { entry: replica_dir_entry, fs }),
            )?))
        }
        // /dev/tty
        DeviceId::TTY => {
            let controlling_terminal = current_task.thread_group().controlling_terminal();
            if let Some(controlling_terminal) = controlling_terminal {
                match controlling_terminal.side {
                    TerminalSide::Main => {
                        Ok(Box::new(DevPtmxFile::new(controlling_terminal.terminal, None)?))
                    }
                    TerminalSide::Replica => {
                        Ok(Box::new(TtyFile::new(controlling_terminal.terminal)?))
                    }
                }
            } else {
                error!(ENXIO)
            }
        }
        _ if id.major() < DEVPTS_FIRST_MAJOR
            || id.major() >= DEVPTS_FIRST_MAJOR + DEVPTS_MAJOR_COUNT =>
        {
            error!(ENODEV)
        }
        // /dev/pts/??
        _ => {
            let fs = node.entry.node.fs();
            if fs.downcast_ops::<DevPtsFs>().is_none() {
                return error!(ENOTSUP);
            }
            let Some(replica) = node.entry.node.downcast_ops::<DevPtsReplicaNode>() else {
                return error!(EIO);
            };
            let terminal = replica.terminal.upgrade().ok_or_else(|| errno!(EIO))?;
            // Reject mismatched device IDs, dead directory entries, or locked terminals before
            // opening the replica side.
            if terminal.device() != id
                || node.entry.is_dead()
                || terminal.read().line_discipline.locked
            {
                return error!(EIO);
            }
            let file = TtyFile::new(terminal.clone()).map_err(|_| errno!(EIO))?;
            if !flags.contains(OpenFlags::NOCTTY) {
                // Opening a replica sets the process' controlling TTY when possible. An error indicates it cannot
                // be set, and is ignored silently.
                let _ = current_task.thread_group().set_controlling_terminal(
                    current_task,
                    &terminal,
                    TerminalSide::Replica,
                    false, /* steal */
                    flags.can_read(),
                );
            }
            Ok(Box::new(file))
        }
    }
}

/// Replica directory entry and its backing `devpts` filesystem handle.
///
/// `entry` is declared before `fs` so that its `DirEntry` drops while `fs` is still alive, even if
/// the `devpts` mount has already been unmounted (`DevPtmxFile::close` runs before `Drop`).
struct DevPtmxReplica {
    entry: DirEntryHandle,
    fs: FileSystemHandle,
}

struct DevPtmxFile {
    terminal: Arc<Terminal>,

    /// Replica entry in the `devpts` instance, used to implement `TIOCGPTPEER` when opened via
    /// `/dev/ptmx` or `/dev/pts/ptmx`. `None` if opened via `/dev/tty` redirecting to the main
    /// terminal, where `TIOCGPTPEER` is unsupported.
    ///
    /// Stored without an `ActiveMount` so that opening a sibling `/dev/ptmx` device node does not
    /// pin the `/dev/pts` mount against unmounting, matching Linux.
    replica: Option<DevPtmxReplica>,
}

impl DevPtmxFile {
    pub fn new(terminal: Arc<Terminal>, replica: Option<DevPtmxReplica>) -> Result<Self, Errno> {
        terminal.try_main_open()?;
        Ok(Self { terminal, replica })
    }
}

impl FileOps for DevPtmxFile {
    fileops_impl_nonseekable!();
    fileops_impl_noop_sync!();

    fn close(self: Box<Self>, _file: &FileObjectState, _current_task: &CurrentTask) {
        self.terminal.main_close();
    }

    fn read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        debug_assert!(offset == 0);
        file.blocking_op(current_task, FdEvents::POLLIN | FdEvents::POLLHUP, None, || {
            self.terminal.main_read(data)
        })
    }

    fn write(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        debug_assert!(offset == 0);
        file.blocking_op(current_task, FdEvents::POLLOUT | FdEvents::POLLHUP, None, || {
            self.terminal.main_write(data)
        })
    }

    fn supports_epoll(&self) -> bool {
        true
    }

    fn wait_async(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> Option<WaitCanceler> {
        Some(self.terminal.main_wait_async(waiter, events, handler))
    }

    fn query_events(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        Ok(self.terminal.main_query_events())
    }

    fn ioctl(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        let user_addr = UserAddress::from(arg);
        match request {
            TIOCGPTN => {
                // Get the terminal id.
                let value: u32 = self.terminal.id;
                current_task.write_object(UserRef::<u32>::new(user_addr), &value)?;
                Ok(SUCCESS)
            }
            TIOCGPTLCK => {
                // Get the lock status.
                let value = i32::from(self.terminal.read().line_discipline.locked);
                current_task.write_object(UserRef::<i32>::new(user_addr), &value)?;
                Ok(SUCCESS)
            }
            TIOCSPTLCK => {
                // Lock/Unlock the terminal.
                let value = current_task.read_object(UserRef::<i32>::new(user_addr))?;
                self.terminal.write().line_discipline.locked = value != 0;
                Ok(SUCCESS)
            }
            TIOCGPTPEER => {
                let Some(replica) = &self.replica else {
                    return error!(ENOTTY);
                };

                // Reuse the parent `devpts` mount when the opened node sits directly under a
                // matching `devpts` root (including after escaping a single-file bind mount);
                // otherwise resolve the sibling `pts` mount at ioctl time so opening a sibling
                // (or bind-mounted) `/dev/ptmx` node does not pin `/dev/pts` against unmounting.
                let parent = file.name.parent().ok_or_else(|| errno!(ENOENT))?;
                let devpts_mount = if Arc::ptr_eq(&parent.entry, replica.fs.root())
                    && (parent.mount.is_none() || parent.mount_if_root().is_ok())
                {
                    parent.mount
                } else {
                    let pts_node = lookup_sibling_devpts(&parent)?;
                    if !Arc::ptr_eq(&pts_node.entry, replica.fs.root()) {
                        return error!(ENODEV);
                    }
                    pts_node.mount
                };

                if devpts_mount.flags().contains(MountFlags::NODEV) {
                    return error!(EACCES);
                }

                let replica_node =
                    NamespaceNode { mount: devpts_mount, entry: Arc::clone(&replica.entry) };
                let flags = OpenFlags::from_bits_truncate(u32::from(arg));
                let replica_file = replica_node.open(current_task, flags)?;

                let fd_flags = if flags.contains(OpenFlags::CLOEXEC) {
                    FdFlags::CLOEXEC
                } else {
                    FdFlags::empty()
                };
                let fd = current_task.add_file(replica_file, fd_flags)?;
                Ok(fd.into())
            }
            _ => shared_ioctl(&self.terminal, true, file, current_task, request, arg),
        }
    }
}

pub struct TtyFile {
    terminal: Arc<Terminal>,
}

impl TtyFile {
    pub fn new(terminal: Arc<Terminal>) -> Result<Self, Errno> {
        terminal.try_replica_open()?;
        Ok(Self { terminal })
    }
}

impl FileOps for TtyFile {
    fileops_impl_nonseekable!();
    fileops_impl_noop_sync!();

    fn close(self: Box<Self>, _file: &FileObjectState, _current_task: &CurrentTask) {
        self.terminal.replica_close();
    }

    fn read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        debug_assert!(offset == 0);
        file.blocking_op(current_task, FdEvents::POLLIN | FdEvents::POLLHUP, None, || {
            self.terminal.replica_read(data)
        })
    }

    fn write(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        debug_assert!(offset == 0);
        file.blocking_op(current_task, FdEvents::POLLOUT | FdEvents::POLLHUP, None, || {
            self.terminal.replica_write(data)
        })
    }

    fn supports_epoll(&self) -> bool {
        true
    }

    fn wait_async(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> Option<WaitCanceler> {
        Some(self.terminal.replica_wait_async(waiter, events, handler))
    }

    fn query_events(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        Ok(self.terminal.replica_query_events())
    }

    fn ioctl(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        shared_ioctl(&self.terminal, false, file, current_task, request, arg)
    }
}

/// The ioctl behaviour common to main and replica terminal file descriptors.
fn shared_ioctl(
    terminal: &Terminal,
    is_main: bool,
    file: &FileObject,
    current_task: &CurrentTask,
    request: u32,
    arg: SyscallArg,
) -> Result<SyscallResult, Errno> {
    let user_addr = UserAddress::from(arg);
    match request {
        FIONREAD => {
            // Get the main terminal available bytes for reading.
            let value = terminal.read().get_available_read_size(is_main) as u32;
            current_task.write_object(UserRef::<u32>::new(user_addr), &value)?;
            Ok(SUCCESS)
        }
        TIOCSCTTY => {
            // Make the given terminal the controlling terminal of the calling process.
            let steal = bool::from(arg);
            current_task.thread_group().set_controlling_terminal(
                current_task,
                terminal,
                TerminalSide::from(is_main),
                steal,
                file.can_read(),
            )?;
            Ok(SUCCESS)
        }
        TIOCNOTTY => {
            // Release the controlling terminal.
            current_task.thread_group().release_controlling_terminal(
                current_task,
                terminal,
                TerminalSide::from(is_main),
            )?;
            Ok(SUCCESS)
        }
        TIOCGPGRP => {
            // Get the foreground process group.
            let pgid = current_task.thread_group().get_foreground_process_group(terminal)?;
            current_task.write_object(UserRef::<pid_t>::new(user_addr), &pgid)?;
            Ok(SUCCESS)
        }
        TIOCSPGRP => {
            // Set the foreground process group.
            let pgid = current_task.read_object(UserRef::<pid_t>::new(user_addr))?;
            if pgid < 0 {
                return error!(EINVAL);
            }
            let pgid = current_task.kernel().pids.get(pgid)?;
            current_task.thread_group().set_foreground_process_group(
                current_task,
                terminal,
                &pgid,
            )?;
            Ok(SUCCESS)
        }
        TIOCGWINSZ => {
            // Get the window size
            current_task.write_object(
                UserRef::<uapi::winsize>::new(user_addr),
                &terminal.read().line_discipline.window_size,
            )?;
            Ok(SUCCESS)
        }
        TIOCSWINSZ => {
            // If the window is already the required size, do nothing.
            let new_winsize = current_task.read_object(UserRef::<uapi::winsize>::new(user_addr))?;
            if terminal.read().line_discipline.window_size == new_winsize {
                return Ok(SUCCESS);
            }
            // Set the window size
            terminal.write().line_discipline.window_size = new_winsize;

            // Send a SIGWINCH signal to the foreground process group.
            terminal.send_signals(&[SIGWINCH]);
            Ok(SUCCESS)
        }
        TCGETA => {
            let termio = into_termio(terminal.read().termios());
            current_task.write_object(UserRef::<uapi::termio>::new(user_addr), &termio)?;
            Ok(SUCCESS)
        }
        TCGETS => {
            // N.B. TCGETS on the main terminal actually returns the configuration of the replica
            // end.
            let termios = termios_from_termios2(terminal.read().termios());
            current_task.write_object(UserRef::<uapi::termios>::new(user_addr), &termios)?;
            Ok(SUCCESS)
        }
        TCGETS2 => {
            current_task.write_object(
                UserRef::<uapi::termios2>::new(user_addr),
                terminal.read().termios(),
            )?;
            Ok(SUCCESS)
        }
        TCSETA => {
            let termio = current_task.read_object(UserRef::<uapi::termio>::new(user_addr))?;
            terminal.set_termios(into_termios2(termio));
            Ok(SUCCESS)
        }
        TCSETS => {
            // N.B. TCSETS on the main terminal actually affects the configuration of the replica
            // end.
            let termios = current_task.read_object(UserRef::<uapi::termios>::new(user_addr))?;
            terminal.set_termios(termios2_from_termios(&termios));
            Ok(SUCCESS)
        }
        TCSETS2 => {
            let termios2 = current_task.read_object(UserRef::<uapi::termios2>::new(user_addr))?;
            terminal.set_termios(termios2);
            Ok(SUCCESS)
        }
        TCSETAF => {
            // This should drain the output queue and discard the pending input first.
            let termio = current_task.read_object(UserRef::<uapi::termio>::new(user_addr))?;
            terminal.set_termios(into_termios2(termio));
            Ok(SUCCESS)
        }
        TCSETSF => {
            // This should drain the output queue and discard the pending input first.
            let termios = current_task.read_object(UserRef::<uapi::termios>::new(user_addr))?;
            terminal.set_termios(termios2_from_termios(&termios));
            Ok(SUCCESS)
        }
        TCSETSF2 => {
            // This should drain the output queue and discard the pending input first.
            let termios2 = current_task.read_object(UserRef::<uapi::termios2>::new(user_addr))?;
            terminal.set_termios(termios2);
            Ok(SUCCESS)
        }
        TCSETAW => {
            track_stub!(TODO("https://fxbug.dev/322873281"), "TCSETAW drain output queue first");
            let termio = current_task.read_object(UserRef::<uapi::termio>::new(user_addr))?;
            terminal.set_termios(into_termios2(termio));
            Ok(SUCCESS)
        }
        TCSETSW => {
            track_stub!(TODO("https://fxbug.dev/322873281"), "TCSETSW drain output queue first");
            let termios = current_task.read_object(UserRef::<uapi::termios>::new(user_addr))?;
            terminal.set_termios(termios2_from_termios(&termios));
            Ok(SUCCESS)
        }
        TCSETSW2 => {
            track_stub!(TODO("https://fxbug.dev/322873281"), "TCSETSW2 drain output queue first");
            let termios2 = current_task.read_object(UserRef::<uapi::termios2>::new(user_addr))?;
            terminal.set_termios(termios2);
            Ok(SUCCESS)
        }
        TIOCSETD => {
            track_stub!(
                TODO("https://fxbug.dev/322874060"),
                "devpts setting line discipline",
                is_main
            );
            error!(EINVAL)
        }
        TCSBRK => Ok(SUCCESS),
        TCXONC => {
            track_stub!(TODO("https://fxbug.dev/322892912"), "devpts ioctl TCXONC", is_main);
            error!(ENOSYS)
        }
        TCFLSH => {
            terminal.flush(is_main, u32::from(arg))?;
            Ok(SUCCESS)
        }
        TIOCEXCL => {
            track_stub!(TODO("https://fxbug.dev/322893449"), "devpts ioctl TIOCEXCL", is_main);
            error!(ENOSYS)
        }
        TIOCNXCL => {
            track_stub!(TODO("https://fxbug.dev/322893393"), "devpts ioctl TIOCNXCL", is_main);
            error!(ENOSYS)
        }
        TIOCOUTQ => {
            track_stub!(TODO("https://fxbug.dev/322893723"), "devpts ioctl TIOCOUTQ", is_main);
            error!(ENOSYS)
        }
        TIOCSTI => {
            track_stub!(TODO("https://fxbug.dev/322893780"), "devpts ioctl TIOCSTI", is_main);
            error!(ENOSYS)
        }
        TIOCMGET => {
            track_stub!(TODO("https://fxbug.dev/322893681"), "devpts ioctl TIOCMGET", is_main);
            error!(ENOSYS)
        }
        TIOCMBIS => {
            track_stub!(TODO("https://fxbug.dev/322893709"), "devpts ioctl TIOCMBIS", is_main);
            error!(ENOSYS)
        }
        TIOCMBIC => {
            track_stub!(TODO("https://fxbug.dev/322893610"), "devpts ioctl TIOCMBIC", is_main);
            error!(ENOSYS)
        }
        TIOCMSET => {
            track_stub!(TODO("https://fxbug.dev/322893211"), "devpts ioctl TIOCMSET", is_main);
            error!(ENOSYS)
        }
        TIOCGSOFTCAR => {
            track_stub!(TODO("https://fxbug.dev/322893365"), "devpts ioctl TIOCGSOFTCAR", is_main);
            error!(ENOSYS)
        }
        TIOCSSOFTCAR => {
            track_stub!(TODO("https://fxbug.dev/322894074"), "devpts ioctl TIOCSSOFTCAR", is_main);
            error!(ENOSYS)
        }
        TIOCLINUX => {
            track_stub!(TODO("https://fxbug.dev/322893147"), "devpts ioctl TIOCLINUX", is_main);
            error!(ENOSYS)
        }
        TIOCCONS => {
            track_stub!(TODO("https://fxbug.dev/322893267"), "devpts ioctl TIOCCONS", is_main);
            error!(ENOSYS)
        }
        TIOCGSERIAL => {
            track_stub!(TODO("https://fxbug.dev/322893503"), "devpts ioctl TIOCGSERIAL", is_main);
            error!(ENOSYS)
        }
        TIOCSSERIAL => {
            track_stub!(TODO("https://fxbug.dev/322893663"), "devpts ioctl TIOCSSERIAL", is_main);
            error!(ENOSYS)
        }
        TIOCPKT => {
            if !is_main {
                return error!(ENOTTY);
            }
            let value = current_task.read_object(UserRef::<i32>::new(user_addr))?;
            terminal.write().set_packet_mode(value != 0);
            Ok(SUCCESS)
        }
        TIOCGETD => {
            track_stub!(TODO("https://fxbug.dev/322893974"), "devpts ioctl TIOCGETD", is_main);
            error!(ENOSYS)
        }
        TCSBRKP => Ok(SUCCESS),
        TIOCSBRK => {
            track_stub!(TODO("https://fxbug.dev/322893936"), "devpts ioctl TIOCSBRK", is_main);
            error!(ENOSYS)
        }
        TIOCCBRK => {
            track_stub!(TODO("https://fxbug.dev/322893213"), "devpts ioctl TIOCCBRK", is_main);
            error!(ENOSYS)
        }
        TIOCGSID => {
            if !is_main
                && !current_task
                    .thread_group()
                    .controlling_terminal()
                    .as_ref()
                    .is_some_and(|ct| std::ptr::eq(terminal, Arc::as_ptr(&ct.terminal)))
            {
                return error!(ENOTTY);
            }
            let sid = terminal
                .read()
                .controlling_session()
                .map(|sid| sid.id)
                .ok_or_else(|| errno!(ENOTTY))?;
            current_task.write_object(UserRef::<pid_t>::new(user_addr), &sid)?;
            Ok(SUCCESS)
        }
        TIOCGRS485 => {
            track_stub!(TODO("https://fxbug.dev/322893728"), "devpts ioctl TIOCGRS485", is_main);
            error!(ENOSYS)
        }
        TIOCSRS485 => {
            track_stub!(TODO("https://fxbug.dev/322893783"), "devpts ioctl TIOCSRS485", is_main);
            error!(ENOSYS)
        }
        TCGETX => {
            track_stub!(TODO("https://fxbug.dev/322893327"), "devpts ioctl TCGETX", is_main);
            error!(ENOSYS)
        }
        TCSETX => {
            track_stub!(TODO("https://fxbug.dev/322893741"), "devpts ioctl TCSETX", is_main);
            error!(ENOSYS)
        }
        TCSETXF => {
            track_stub!(TODO("https://fxbug.dev/322893937"), "devpts ioctl TCSETXF", is_main);
            error!(ENOSYS)
        }
        TCSETXW => {
            track_stub!(TODO("https://fxbug.dev/322893899"), "devpts ioctl TCSETXW", is_main);
            error!(ENOSYS)
        }
        TIOCVHANGUP => {
            track_stub!(TODO("https://fxbug.dev/322893742"), "devpts ioctl TIOCVHANGUP", is_main);
            error!(ENOSYS)
        }
        FIOASYNC => {
            track_stub!(TODO("https://fxbug.dev/322893269"), "devpts ioctl FIOASYNC", is_main);
            error!(ENOSYS)
        }
        TIOCSERCONFIG => {
            track_stub!(TODO("https://fxbug.dev/322893881"), "devpts ioctl TIOCSERCONFIG", is_main);
            error!(ENOSYS)
        }
        TIOCSERGWILD => {
            track_stub!(TODO("https://fxbug.dev/322893686"), "devpts ioctl TIOCSERGWILD", is_main);
            error!(ENOSYS)
        }
        TIOCSERSWILD => {
            track_stub!(TODO("https://fxbug.dev/322893837"), "devpts ioctl TIOCSERSWILD", is_main);
            error!(ENOSYS)
        }
        TIOCGLCKTRMIOS => {
            track_stub!(
                TODO("https://fxbug.dev/322894114"),
                "devpts ioctl TIOCGLCKTRMIOS",
                is_main
            );
            error!(ENOSYS)
        }
        TIOCSLCKTRMIOS => {
            track_stub!(
                TODO("https://fxbug.dev/322893711"),
                "devpts ioctl TIOCSLCKTRMIOS",
                is_main
            );
            error!(ENOSYS)
        }
        TIOCSERGSTRUCT => {
            track_stub!(
                TODO("https://fxbug.dev/322893828"),
                "devpts ioctl TIOCSERGSTRUCT",
                is_main
            );
            error!(ENOSYS)
        }
        TIOCSERGETLSR => {
            track_stub!(TODO("https://fxbug.dev/322894083"), "devpts ioctl TIOCSERGETLSR", is_main);
            error!(ENOSYS)
        }
        TIOCSERGETMULTI => {
            track_stub!(
                TODO("https://fxbug.dev/322893962"),
                "devpts ioctl TIOCSERGETMULTI",
                is_main
            );
            error!(ENOSYS)
        }
        TIOCSERSETMULTI => {
            track_stub!(
                TODO("https://fxbug.dev/322893273"),
                "devpts ioctl TIOCSERSETMULTI",
                is_main
            );
            error!(ENOSYS)
        }
        TIOCMIWAIT => {
            track_stub!(TODO("https://fxbug.dev/322894005"), "devpts ioctl TIOCMIWAIT", is_main);
            error!(ENOSYS)
        }
        TIOCGICOUNT => {
            track_stub!(TODO("https://fxbug.dev/322893862"), "devpts ioctl TIOCGICOUNT", is_main);
            error!(ENOSYS)
        }
        FIOQSIZE => {
            track_stub!(TODO("https://fxbug.dev/322893770"), "devpts ioctl FIOQSIZE", is_main);
            error!(ENOSYS)
        }
        other => {
            track_stub!(TODO("https://fxbug.dev/322893712"), "devpts unknown ioctl", other);
            error!(ENOTTY)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tty_device_init;
    use fs_args::MountParams;
    use starnix_core::fs::devtmpfs::DevTmpFs;
    use starnix_core::fs::tmpfs::TmpFs;
    use starnix_core::task::dynamic_thread_spawner::SpawnRequestBuilder;
    use starnix_core::task::{DelayedReleaser, ExitStatus, KernelFeatures};
    use starnix_core::testing::*;
    use starnix_core::vfs::buffers::{VecInputBuffer, VecOutputBuffer};
    use starnix_core::vfs::{MountInfo, Namespace, NamespaceNode, OpenAccessCheck, WhatToMount};
    use starnix_types::ownership::Releasable;
    use starnix_uapi::auth::Credentials;
    use starnix_uapi::file_mode::FileMode;
    use starnix_uapi::mount_flags::MountpointFlags;
    use starnix_uapi::signals::{
        SIGCHLD, SIGCONT, SIGHUP, SIGINT, SIGQUIT, SIGTSTP, SIGTTOU, SigSet,
    };
    use starnix_uapi::unmount_flags::UnmountFlags;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    fn new_pts_fs(kernel: &Kernel) -> FileSystemHandle {
        let mut options = FileSystemOptions::default();
        options.params = MountParams::parse("ptmxmode=666".into()).expect("parse option");
        super::new_pts_fs(&kernel, options).expect("create new_pts_fs")
    }

    fn ioctl<T: zerocopy::IntoBytes + zerocopy::FromBytes + zerocopy::Immutable + Copy>(
        current_task: &CurrentTask,
        file: &FileHandle,
        command: u32,
        value: &T,
    ) -> Result<T, Errno> {
        let address =
            map_memory(current_task, UserAddress::default(), std::mem::size_of::<T>() as u64);
        let address_ref = UserRef::<T>::new(address);
        current_task.write_object(address_ref, value)?;
        file.ioctl(current_task, command, address.into())?;
        current_task.read_object(address_ref)
    }

    fn set_controlling_terminal(
        current_task: &CurrentTask,
        file: &FileHandle,
        steal: bool,
    ) -> Result<SyscallResult, Errno> {
        #[allow(clippy::bool_to_int_with_if)]
        file.ioctl(current_task, TIOCSCTTY, steal.into())
    }

    fn lookup_node(
        task: &CurrentTask,
        fs: &FileSystemHandle,
        name: &FsStr,
    ) -> Result<NamespaceNode, Errno> {
        let root = NamespaceNode::new_anonymous(fs.root().clone());
        root.lookup_child(task, &mut Default::default(), name)
    }

    fn open_file_with_flags(
        current_task: &CurrentTask,
        fs: &FileSystemHandle,
        name: &FsStr,
        flags: OpenFlags,
    ) -> Result<FileHandle, Errno> {
        let node = lookup_node(current_task, fs, name)?;
        node.open(current_task, flags)
    }

    fn open_file(
        current_task: &CurrentTask,
        fs: &FileSystemHandle,
        name: &FsStr,
    ) -> Result<FileHandle, Errno> {
        open_file_with_flags(current_task, fs, name, OpenFlags::RDWR | OpenFlags::NOCTTY)
    }

    fn open_ptmx_and_unlock(
        current_task: &CurrentTask,
        fs: &FileSystemHandle,
    ) -> Result<FileHandle, Errno> {
        let file = open_file_with_flags(current_task, fs, "ptmx".into(), OpenFlags::RDWR)?;

        // Unlock terminal
        ioctl::<i32>(current_task, &file, TIOCSPTLCK, &0)?;

        Ok(file)
    }

    #[fuchsia::test]
    async fn opening_ptmx_creates_pts() {
        spawn_kernel_and_run(async |task| {
            let kernel = task.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let fs = new_pts_fs(kernel);
            lookup_node(task, &fs, "0".into()).unwrap_err();
            let _ptmx = open_ptmx_and_unlock(task, &fs).expect("ptmx");
            lookup_node(task, &fs, "0".into()).expect("pty");
        })
        .await;
    }

    #[fuchsia::test]
    async fn closing_ptmx_closes_pts() {
        spawn_kernel_and_run(async |task| {
            let kernel = task.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let fs = new_pts_fs(kernel);
            lookup_node(task, &fs, "0".into()).unwrap_err();
            let ptmx = open_ptmx_and_unlock(task, &fs).expect("ptmx");
            let _pts = open_file(task, &fs, "0".into()).expect("open file");
            std::mem::drop(ptmx);
            task.trigger_delayed_releaser();
            lookup_node(task, &fs, "0".into()).unwrap_err();
        })
        .await;
    }

    #[fuchsia::test]
    async fn pts_are_reused() {
        spawn_kernel_and_run(async |task| {
            let kernel = task.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let fs = new_pts_fs(kernel);

            let _ptmx0 = open_ptmx_and_unlock(task, &fs).expect("ptmx");
            let mut _ptmx1 = open_ptmx_and_unlock(task, &fs).expect("ptmx");
            let _ptmx2 = open_ptmx_and_unlock(task, &fs).expect("ptmx");

            lookup_node(task, &fs, "0".into()).expect("component_lookup");
            lookup_node(task, &fs, "1".into()).expect("component_lookup");
            lookup_node(task, &fs, "2".into()).expect("component_lookup");

            std::mem::drop(_ptmx1);
            task.trigger_delayed_releaser();

            lookup_node(task, &fs, "1".into()).unwrap_err();

            _ptmx1 = open_ptmx_and_unlock(task, &fs).expect("ptmx");
            lookup_node(task, &fs, "1".into()).expect("component_lookup");
        })
        .await;
    }

    #[fuchsia::test]
    async fn opening_inexistant_replica_fails() {
        spawn_kernel_and_run(async |task| {
            let kernel = task.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            // Initialize pts devices
            new_pts_fs(kernel);
            let fs = TmpFs::new_fs(kernel);
            let mount = MountInfo::detached();
            let pts = fs
                .root()
                .create_entry(task, &mount, "custom_pts".into(), |dir, mount, name| {
                    dir.create_node(
                        task,
                        mount,
                        name,
                        mode!(IFCHR, 0o666),
                        DeviceId::new(DEVPTS_FIRST_MAJOR, 0),
                    )
                })
                .expect("custom_pts");
            let node = NamespaceNode::new_anonymous(pts.clone());
            assert!(node.open(task, OpenAccessCheck::skip(OpenFlags::RDONLY)).is_err());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_open_tty() {
        spawn_kernel_with_features_and_run(
            async |task| {
                let kernel = task.kernel();
                tty_device_init(kernel).expect("tty_device_init");
                let fs = new_pts_fs(kernel);
                let devfs = starnix_core::fs::devtmpfs::DevTmpFs::from_kernel(kernel);

                let ptmx = open_ptmx_and_unlock(task, &fs).expect("ptmx");
                set_controlling_terminal(task, &ptmx, false).expect("set_controlling_terminal");
                let tty =
                    open_file_with_flags(task, &devfs, "tty".into(), OpenFlags::RDWR).expect("tty");
                // Check that tty is the main terminal by calling the ioctl TIOCGPTN and checking it is
                // has the same result as on ptmx.
                assert_eq!(
                    ioctl::<i32>(task, &tty, TIOCGPTN, &0),
                    ioctl::<i32>(task, &ptmx, TIOCGPTN, &0)
                );

                // Detach the controlling terminal.
                ioctl::<i32>(task, &ptmx, TIOCNOTTY, &0).expect("detach terminal");
                let pts = open_file(task, &fs, "0".into()).expect("open file");
                set_controlling_terminal(task, &pts, false).expect("set_controlling_terminal");
                let tty =
                    open_file_with_flags(task, &devfs, "tty".into(), OpenFlags::RDWR).expect("tty");
                // TIOCGPTN is not implemented on replica terminals
                assert!(ioctl::<i32>(task, &tty, TIOCGPTN, &0).is_err());
            },
            KernelFeatures { devtmpfs: true, ..Default::default() },
        )
        .await;
    }

    #[fuchsia::test]
    async fn test_unknown_ioctl() {
        spawn_kernel_and_run(async |task| {
            let kernel = task.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let fs = new_pts_fs(kernel);

            let ptmx = open_ptmx_and_unlock(task, &fs).expect("ptmx");
            assert_eq!(ptmx.ioctl(task, 42, Default::default()), error!(ENOTTY));

            let pts_file = open_file(task, &fs, "0".into()).expect("open file");
            assert_eq!(pts_file.ioctl(task, 42, Default::default()), error!(ENOTTY));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_tiocgptn_ioctl() {
        spawn_kernel_and_run(async |task| {
            let kernel = task.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let fs = new_pts_fs(kernel);
            let ptmx0 = open_ptmx_and_unlock(task, &fs).expect("ptmx");
            let ptmx1 = open_ptmx_and_unlock(task, &fs).expect("ptmx");

            let pts0 = ioctl::<u32>(task, &ptmx0, TIOCGPTN, &0).expect("ioctl");
            assert_eq!(pts0, 0);

            let pts1 = ioctl::<u32>(task, &ptmx1, TIOCGPTN, &0).expect("ioctl");
            assert_eq!(pts1, 1);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_new_terminal_is_locked() {
        spawn_kernel_and_run(async |task| {
            let kernel = task.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let fs = new_pts_fs(kernel);
            let _ptmx_file = open_file(task, &fs, "ptmx".into()).expect("open file");

            let pts = lookup_node(task, &fs, "0".into()).expect("component_lookup");
            assert_eq!(pts.open(task, OpenFlags::RDONLY).map(|_| ()), error!(EIO));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_lock_ioctls() {
        spawn_kernel_and_run(async |task| {
            let kernel = task.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let fs = new_pts_fs(kernel);
            let ptmx = open_ptmx_and_unlock(task, &fs).expect("ptmx");
            let pts = lookup_node(task, &fs, "0".into()).expect("component_lookup");

            // Check that the lock is not set.
            assert_eq!(ioctl::<i32>(task, &ptmx, TIOCGPTLCK, &0), Ok(0));
            // /dev/pts/0 can be opened
            pts.open(task, OpenFlags::RDONLY).expect("open");

            // Lock the terminal
            ioctl::<i32>(task, &ptmx, TIOCSPTLCK, &42).expect("ioctl");
            // Check that the lock is set.
            assert_eq!(ioctl::<i32>(task, &ptmx, TIOCGPTLCK, &0), Ok(1));
            // /dev/pts/0 cannot be opened
            assert_eq!(pts.open(task, OpenFlags::RDONLY).map(|_| ()), error!(EIO));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_ptmx_stats() {
        spawn_kernel_and_run(async |task| {
            let kernel = task.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            task.set_creds(Credentials::with_ids(22, 22));
            let fs = new_pts_fs(kernel);
            let ptmx = open_ptmx_and_unlock(task, &fs).expect("ptmx");
            let ptmx_stat = ptmx.node().stat(task).expect("stat");
            assert_eq!(ptmx_stat.st_blksize as usize, BLOCK_SIZE);
            let pts = open_file(task, &fs, "0".into()).expect("open file");
            let pts_stats = pts.node().stat(task).expect("stat");
            assert_eq!(pts_stats.st_mode & FileMode::PERMISSIONS.bits(), 0o600);
            assert_eq!(pts_stats.st_uid, 22);
            // TODO(qsr): Check that gid is tty.
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_secondary_non_newinstance_mount_is_isolated() {
        spawn_kernel_and_run(async |task| {
            let kernel = task.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let fs1 = new_pts_fs(kernel);
            let fs2 = new_pts_fs(kernel);
            let mount = MountInfo::detached();

            let _ptmx = open_ptmx_and_unlock(task, &fs1).expect("ptmx");
            {
                let pts = lookup_node(task, &fs1, "0".into()).expect("lookup replica");
                pts.entry.node.chmod(task, &mount, FileMode::from_bits(0o640)).expect("chmod");
                pts.entry.node.chown(task, &mount, Some(1000), Some(2001)).expect("chown");
            }

            assert_eq!(lookup_node(task, &fs2, "0".into()).map(|_| ()), error!(ENOENT));

            let pts = lookup_node(task, &fs1, "0".into()).expect("re-lookup replica");
            let stats = pts.entry.node.stat(task).expect("stat");
            assert_eq!(stats.st_mode & FileMode::PERMISSIONS.bits(), 0o640);
            assert_eq!(stats.st_uid, 1000);
            assert_eq!(stats.st_gid, 2001);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_main_close_after_fs_dropped_does_not_panic() {
        spawn_kernel_with_features_and_run(
            async |task| {
                let kernel = task.kernel();
                tty_device_init(kernel).expect("tty_device_init");
                let fs = new_pts_fs(kernel);
                let weak_fs = Arc::downgrade(&fs);
                let root_entry = Arc::clone(fs.root());
                let devfs = DevTmpFs::from_kernel(kernel);

                let ptmx = open_ptmx_and_unlock(task, &fs).expect("ptmx");
                set_controlling_terminal(task, &ptmx, false).expect("set_controlling_terminal");
                let terminal = task
                    .thread_group()
                    .controlling_terminal()
                    .expect("controlling_terminal")
                    .terminal;
                let tty =
                    open_file_with_flags(task, &devfs, "tty".into(), OpenFlags::RDWR).expect("tty");

                // Flush `ptmx` first, then look up and retain an anonymous replica handle (which
                // does not pin `FileSystem`) before dropping `fs` so `"0"` is cached under
                // `dev_pts_root` when `tty` closes.
                std::mem::drop(ptmx);
                task.trigger_delayed_releaser();
                let replica = lookup_node(task, &fs, "0".into()).expect("lookup replica");

                std::mem::drop(fs);
                task.trigger_delayed_releaser();
                assert!(weak_fs.upgrade().is_none());
                assert!(root_entry.lookup_cached_child("0".into()).is_some());
                assert!(!terminal.read().is_main_closed());

                // Closing `tty` without a live `FileSystem` must still close the line discipline,
                // disassociate the controlling session, and skip removal without panicking.
                std::mem::drop(tty);
                task.trigger_delayed_releaser();
                assert!(terminal.read().is_main_closed());
                assert!(task.thread_group().controlling_terminal().is_none());

                std::mem::drop(replica);
                std::mem::drop(root_entry);
                task.trigger_delayed_releaser();
            },
            KernelFeatures { devtmpfs: true, ..Default::default() },
        )
        .await;
    }

    #[fuchsia::test]
    async fn test_bind_mount_on_replica_preserved_until_detach() {
        spawn_kernel_and_run(async |task| {
            let kernel = task.kernel();
            tty_device_init(kernel).expect("tty_device_init");

            let root_fs = TmpFs::new_fs(kernel);
            let backing_entry = root_fs
                .root()
                .create_entry(task, &MountInfo::detached(), "backing".into(), |dir, mount, name| {
                    dir.create_node(task, mount, name, mode!(IFREG, 0o644), DeviceId::NONE)
                })
                .expect("create backing file");
            root_fs.root().create_dir_for_testing(task, "pts".into()).expect("mkdir pts");

            let pts_fs = new_pts_fs(kernel);
            let ns = Namespace::new(root_fs);
            let backing_node = ns
                .root()
                .lookup_child(task, &mut Default::default(), "backing".into())
                .expect("lookup backing");
            ns.root()
                .lookup_child(task, &mut Default::default(), "pts".into())
                .expect("lookup pts mountpoint")
                .mount(WhatToMount::Fs(pts_fs.clone()), MountpointFlags::empty())
                .expect("mount devpts");
            let pts_root = ns
                .root()
                .lookup_child(task, &mut Default::default(), "pts".into())
                .expect("lookup mounted pts");

            let ptmx = open_ptmx_and_unlock(task, &pts_fs).expect("ptmx");
            let replica_node = pts_root
                .lookup_child(task, &mut Default::default(), "0".into())
                .expect("lookup replica");
            let replica_entry = Arc::clone(&replica_node.entry);
            replica_node
                .mount(WhatToMount::Bind(backing_node), MountpointFlags::empty())
                .expect("bind mount onto replica");
            assert!(replica_entry.has_mounts());
            {
                let mounted = pts_root
                    .lookup_child(task, &mut Default::default(), "0".into())
                    .expect("lookup bind-mounted replica");
                assert!(Arc::ptr_eq(&mounted.entry, &backing_entry));
            }
            std::mem::drop(replica_node);

            std::mem::drop(ptmx);
            task.trigger_delayed_releaser();

            // Closing the main PTY unlinks and marks the replica `IS_DEAD` while keeping the
            // single-file bind mount attached until the devpts mount is detached (matching Linux).
            assert!(replica_entry.is_dead());
            assert!(replica_entry.has_mounts());
            assert_eq!(
                pts_root.lookup_child(task, &mut Default::default(), "0".into()).map(|_| ()),
                error!(ENOENT)
            );
            {
                let reused_ptmx = open_ptmx_and_unlock(task, &pts_fs).expect("reused ptmx");
                let reused_replica = pts_root
                    .lookup_child(task, &mut Default::default(), "0".into())
                    .expect("lookup reused replica");
                assert!(!Arc::ptr_eq(&reused_replica.entry, &backing_entry));
                assert!(reused_replica.entry.node.info().mode.is_chr());
                std::mem::drop(reused_replica);
                std::mem::drop(reused_ptmx);
                task.trigger_delayed_releaser();
            }

            // Drop `pts_root` so non-lazy unmount fails solely due to the preserved bind mount.
            std::mem::drop(pts_root);
            assert_eq!(
                ns.root()
                    .lookup_child(task, &mut Default::default(), "pts".into())
                    .expect("lookup pts for non-lazy unmount")
                    .unmount(UnmountFlags::empty()),
                error!(EBUSY)
            );
            ns.root()
                .lookup_child(task, &mut Default::default(), "pts".into())
                .expect("lookup pts for detach")
                .unmount(UnmountFlags::DETACH)
                .expect("detach devpts mount");
            assert!(!replica_entry.has_mounts());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_dev_tty_main_close_live_fs() {
        spawn_kernel_with_features_and_run(
            async |task| {
                let kernel = task.kernel();
                tty_device_init(kernel).expect("tty_device_init");
                let fs = new_pts_fs(kernel);
                let devfs = DevTmpFs::from_kernel(kernel);

                let ptmx = open_ptmx_and_unlock(task, &fs).expect("ptmx");
                set_controlling_terminal(task, &ptmx, false).expect("set_controlling_terminal");
                let terminal = task
                    .thread_group()
                    .controlling_terminal()
                    .expect("controlling_terminal")
                    .terminal;

                // Closing a non-final `/dev/tty` handle while `ptmx` remains open must leave
                // replica `0` accessible and keep the controlling session associated.
                {
                    let extra_tty =
                        open_file_with_flags(task, &devfs, "tty".into(), OpenFlags::RDWR)
                            .expect("extra tty");
                    std::mem::drop(extra_tty);
                }
                task.trigger_delayed_releaser();
                assert!(!terminal.read().is_main_closed());
                assert!(lookup_node(task, &fs, "0".into()).is_ok());
                assert!(task.thread_group().controlling_terminal().is_some());

                let tty =
                    open_file_with_flags(task, &devfs, "tty".into(), OpenFlags::RDWR).expect("tty");

                // Closing `ptmx` while `/dev/tty` still holds a main reference must leave replica
                // `0` accessible and keep the controlling session associated.
                std::mem::drop(ptmx);
                task.trigger_delayed_releaser();
                assert!(lookup_node(task, &fs, "0".into()).is_ok());
                assert!(task.thread_group().controlling_terminal().is_some());

                // Closing `/dev/tty` drops the final main reference, evicting replica `0` and
                // disassociating the controlling session.
                std::mem::drop(tty);
                task.trigger_delayed_releaser();
                assert_eq!(lookup_node(task, &fs, "0".into()).map(|_| ()), error!(ENOENT));
                assert!(task.thread_group().controlling_terminal().is_none());
            },
            KernelFeatures { devtmpfs: true, ..Default::default() },
        )
        .await;
    }

    #[fuchsia::test]
    async fn test_main_close_wakes_waiters_after_disassociation() {
        spawn_kernel_with_features_and_run(
            async |task| {
                let kernel = task.kernel();
                tty_device_init(kernel).expect("tty_device_init");
                let fs = new_pts_fs(kernel);
                let devfs = DevTmpFs::from_kernel(kernel);

                let session_leader = task.clone_task_for_test(0, Some(SIGCHLD));
                session_leader.thread_group().setsid().expect("setsid");

                let ptmx = open_ptmx_and_unlock(task, &fs).expect("ptmx");
                set_controlling_terminal(&session_leader, &ptmx, false)
                    .expect("set_controlling_terminal");
                let terminal = session_leader
                    .thread_group()
                    .controlling_terminal()
                    .expect("controlling_terminal")
                    .terminal;
                let tty =
                    open_file_with_flags(&session_leader, &devfs, "tty".into(), OpenFlags::RDWR)
                        .expect("tty");
                let replica = open_file_with_flags(
                    task,
                    &fs,
                    "0".into(),
                    OpenFlags::RDWR | OpenFlags::NOCTTY,
                )
                .expect("replica");

                let waiter = Waiter::new();
                let _canceler =
                    replica.wait_async(task, &waiter, FdEvents::POLLHUP, EventHandler::None);
                assert_eq!(waiter.wait_until(task, zx::MonotonicInstant::ZERO), error!(ETIMEDOUT));

                // Closing a non-final main handle must not wake replica waiters.
                std::mem::drop(ptmx);
                task.trigger_delayed_releaser();
                assert!(!terminal.read().is_main_closed());
                assert!(session_leader.thread_group().controlling_terminal().is_some());
                assert!(
                    !replica.query_events(task).expect("query_events").contains(FdEvents::POLLHUP)
                );
                assert_eq!(waiter.wait_until(task, zx::MonotonicInstant::ZERO), error!(ETIMEDOUT));

                // Hold `session_leader`'s thread-group write lock on a helper thread so the final
                // `main_close()` pauses inside `controlling_session.disassociate()` after closing
                // the line discipline and evicting `"0"`. Waiters must not be woken until
                // disassociation finishes.
                let (locked_tx, locked_rx) = std::sync::mpsc::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                let leader_tg = Arc::clone(session_leader.thread_group());
                let lock_holder = std::thread::spawn(move || {
                    let _tg_guard = leader_tg.write();
                    locked_tx.send(()).expect("signal tg lock acquired");
                    let _ = release_rx.recv();
                });
                locked_rx.recv().expect("wait for tg lock");

                let (close_done, req) = SpawnRequestBuilder::new()
                    .with_sync_closure(move |worker_task| {
                        std::mem::drop(tty);
                        worker_task.trigger_delayed_releaser();
                    })
                    .build_with_sync_result();
                kernel.kthreads.spawner().spawn_from_request(req);

                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !(terminal.read().is_main_closed()
                    && fs.root().lookup_cached_child("0".into()).is_none())
                {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "timed out waiting for final main_close to reach disassociate"
                    );
                    std::thread::yield_now();
                }

                // `disassociate()` is still blocked on `leader_tg.write()`, so the waiter must not
                // have been woken yet.
                assert_eq!(
                    waiter.wait_until(
                        task,
                        zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(20))
                    ),
                    error!(ETIMEDOUT)
                );

                // Release `leader_tg.write()` so `disassociate()` and `notify_waiters()` finish.
                release_tx.send(()).expect("release tg lock");
                lock_holder.join().expect("join lock holder");
                close_done().expect("final main_close worker completed");

                // Final close must wake the replica waiter after disassociation completes.
                assert_eq!(waiter.wait_until(task, zx::MonotonicInstant::ZERO), Ok(()));
                assert!(session_leader.thread_group().controlling_terminal().is_none());
                assert!(terminal.read().controlling_session().is_none());
                assert!(
                    replica.query_events(task).expect("query_events").contains(FdEvents::POLLHUP)
                );
                std::mem::drop(session_leader);
            },
            KernelFeatures { devtmpfs: true, ..Default::default() },
        )
        .await;
    }

    #[fuchsia::test]
    async fn test_try_main_open_fails_after_main_close() {
        spawn_kernel_with_features_and_run(
            async |task| {
                let kernel = task.kernel();
                tty_device_init(kernel).expect("tty_device_init");
                let fs = new_pts_fs(kernel);
                let devfs = DevTmpFs::from_kernel(kernel);

                let ptmx = open_ptmx_and_unlock(task, &fs).expect("ptmx");
                set_controlling_terminal(task, &ptmx, false).expect("set_controlling_terminal");
                let mut controlling_terminal =
                    task.thread_group().controlling_terminal().expect("controlling_terminal");
                let terminal = Arc::clone(&controlling_terminal.terminal);

                // Close the final main handle, confirm `try_main_open` and `try_replica_open`
                // return ENXIO, then restore the stale controlling terminal on the thread group
                // (for both main and replica sides) to exercise opening `/dev/tty` through
                // `DevTmpFs` end-to-end.
                std::mem::drop(ptmx);
                task.trigger_delayed_releaser();
                assert!(terminal.read().is_main_closed());
                assert!(terminal.read().controlling_session().is_none());
                assert_eq!(terminal.try_main_open(), error!(ENXIO));
                assert_eq!(terminal.try_replica_open(), error!(ENXIO));

                task.thread_group().write().controlling_terminal =
                    Some(controlling_terminal.clone());
                assert_eq!(
                    open_file_with_flags(task, &devfs, "tty".into(), OpenFlags::RDWR).map(|_| ()),
                    error!(ENXIO)
                );

                controlling_terminal.side = TerminalSide::Replica;
                task.thread_group().write().controlling_terminal = Some(controlling_terminal);
                assert_eq!(
                    open_file_with_flags(task, &devfs, "tty".into(), OpenFlags::RDWR).map(|_| ()),
                    error!(ENXIO)
                );
                task.thread_group().write().controlling_terminal = None;
                assert!(terminal.read().is_main_closed());
                assert_eq!(lookup_node(task, &fs, "0".into()).map(|_| ()), error!(ENOENT));
            },
            KernelFeatures { devtmpfs: true, ..Default::default() },
        )
        .await;
    }

    #[fuchsia::test]
    async fn test_reopen_replica_and_set_ctty_after_main_close_return_eio() {
        spawn_kernel_and_run(async |task| {
            let kernel = task.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let fs = new_pts_fs(kernel);

            let ptmx = open_ptmx_and_unlock(task, &fs).expect("ptmx");
            let replica_node = lookup_node(task, &fs, "0".into()).expect("lookup replica");
            let replica_fd =
                replica_node.open(task, OpenFlags::RDWR | OpenFlags::NOCTTY).expect("open replica");

            // Close the main side while `replica_fd` keeps `Terminal` alive.
            std::mem::drop(ptmx);
            task.trigger_delayed_releaser();

            // Reopening the held `/dev/pts/0` node returns EIO (not ENXIO).
            assert_eq!(
                replica_node.open(task, OpenFlags::RDWR | OpenFlags::NOCTTY).map(|_| ()),
                error!(EIO)
            );
            // Attaching the closed terminal as a controlling terminal returns EIO for both
            // session leaders and non-leaders.
            assert_eq!(set_controlling_terminal(task, &replica_fd, false), error!(EIO));
            let non_leader = task.clone_task_for_test(0, None);
            assert_eq!(set_controlling_terminal(&non_leader, &replica_fd, false), error!(EIO));
            assert!(task.thread_group().controlling_terminal().is_none());
            assert!(non_leader.thread_group().controlling_terminal().is_none());
            std::mem::drop(non_leader);

            // Reopening after `replica_fd` drops (releasing `Terminal`) also returns EIO.
            std::mem::drop(replica_fd);
            task.trigger_delayed_releaser();
            assert_eq!(
                replica_node.open(task, OpenFlags::RDWR | OpenFlags::NOCTTY).map(|_| ()),
                error!(EIO)
            );

            // Reusing PTY index 0 for a new main handle must not let the stale `replica_node`
            // (e.g., from a bind mount or `O_PATH` handle) open the new PTY, while a fresh lookup
            // of `/dev/pts/0` succeeds.
            let ptmx2 = open_ptmx_and_unlock(task, &fs).expect("ptmx2");
            assert_eq!(ioctl::<u32>(task, &ptmx2, TIOCGPTN, &0), Ok(0));
            assert_eq!(
                replica_node.open(task, OpenFlags::RDWR | OpenFlags::NOCTTY).map(|_| ()),
                error!(EIO)
            );
            let _replica2 =
                open_file_with_flags(task, &fs, "0".into(), OpenFlags::RDWR | OpenFlags::NOCTTY)
                    .expect("open new replica");
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_attach_terminal_when_open() {
        spawn_kernel_and_run(async |task| {
            let kernel = task.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let fs = new_pts_fs(kernel);
            let _opened_main = open_ptmx_and_unlock(task, &fs).expect("ptmx");
            // Opening the main terminal should not set the terminal of the session.
            assert!(task.thread_group().controlling_terminal().is_none());
            // Opening the terminal should not set the terminal of the session with the NOCTTY flag.
            let _opened_replica2 =
                open_file_with_flags(task, &fs, "0".into(), OpenFlags::RDWR | OpenFlags::NOCTTY)
                    .expect("open file");
            assert!(task.thread_group().controlling_terminal().is_none());

            // Opening the replica terminal should set the terminal of the session.
            let _opened_replica2 =
                open_file_with_flags(task, &fs, "0".into(), OpenFlags::RDWR).expect("open file");
            assert!(task.thread_group().controlling_terminal().is_some());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_attach_terminal() {
        spawn_kernel_and_run(async |task1| {
            let kernel = task1.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let task2 = task1.clone_task_for_test(0, Some(SIGCHLD));
            task2.thread_group().setsid().expect("setsid");

            let fs = new_pts_fs(kernel);
            let opened_main = open_ptmx_and_unlock(task1, &fs).expect("ptmx");
            let opened_replica = open_file(&task2, &fs, "0".into()).expect("open file");

            assert_eq!(ioctl::<i32>(task1, &opened_main, TIOCGPGRP, &0), error!(ENOTTY));
            assert_eq!(ioctl::<i32>(&task2, &opened_replica, TIOCGPGRP, &0), error!(ENOTTY));

            set_controlling_terminal(task1, &opened_main, false).unwrap();
            assert_eq!(
                ioctl::<i32>(task1, &opened_main, TIOCGPGRP, &0),
                Ok(task1.thread_group().pgid().id)
            );
            assert_eq!(ioctl::<i32>(&task2, &opened_replica, TIOCGPGRP, &0), error!(ENOTTY));

            // Cannot steal terminal using the replica.
            assert_eq!(set_controlling_terminal(&task2, &opened_replica, false), error!(EPERM));
            assert_eq!(ioctl::<i32>(&task2, &opened_replica, TIOCGPGRP, &0), error!(ENOTTY));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_steal_terminal() {
        spawn_kernel_and_run(async |task1| {
            let kernel = task1.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            task1.set_creds(Credentials::with_ids(1, 1));

            let task2 = task1.clone_task_for_test(0, Some(SIGCHLD));

            let fs = new_pts_fs(kernel);
            let _opened_main = open_ptmx_and_unlock(task1, &fs).expect("ptmx");
            let wo_opened_replica =
                open_file_with_flags(task1, &fs, "0".into(), OpenFlags::WRONLY | OpenFlags::NOCTTY)
                    .expect("open file");
            assert!(!wo_opened_replica.can_read());

            // FD must be readable for setting the terminal.
            assert_eq!(set_controlling_terminal(task1, &wo_opened_replica, false), error!(EPERM));

            let opened_replica = open_file(&task2, &fs, "0".into()).expect("open file");
            // Task must be session leader for setting the terminal.
            assert_eq!(set_controlling_terminal(&task2, &opened_replica, false), error!(EPERM));

            // Associate terminal to task1.
            set_controlling_terminal(task1, &opened_replica, false)
                .expect("Associate terminal to task1");

            // Redundant association of the same terminal should succeed (no-op)
            set_controlling_terminal(task1, &opened_replica, false)
                .expect("Redundant association should succeed");

            task2.thread_group().setsid().expect("setsid");

            // One cannot associate a terminal that is already associated with another process.
            assert_eq!(set_controlling_terminal(&task2, &opened_replica, false), error!(EPERM));

            // One cannot steal a terminal without the CAP_SYS_ADMIN capacility
            assert_eq!(set_controlling_terminal(&task2, &opened_replica, true), error!(EPERM));

            // One can steal a terminal with the CAP_SYS_ADMIN capacility
            task2.set_creds(Credentials::with_ids(0, 0));
            // But not without specifying that one wants to steal it.
            assert_eq!(set_controlling_terminal(&task2, &opened_replica, false), error!(EPERM));
            set_controlling_terminal(&task2, &opened_replica, true)
                .expect("Associate terminal to task2");

            assert!(task1.thread_group().controlling_terminal().is_none());

            // If task2 already owns a controlling terminal, attempting to steal a second
            // terminal from task1 must fail with EPERM without disassociating task1's terminal.
            let _opened_main2 = open_ptmx_and_unlock(task1, &fs).expect("ptmx 1");
            let opened_replica2 = open_file(task1, &fs, "1".into()).expect("open file 1");
            set_controlling_terminal(task1, &opened_replica2, false)
                .expect("Associate second terminal to task1");
            assert!(task1.thread_group().controlling_terminal().is_some());
            assert_eq!(set_controlling_terminal(&task2, &opened_replica2, true), error!(EPERM));
            assert!(task1.thread_group().controlling_terminal().is_some());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_tiocgsid() {
        spawn_kernel_and_run(async |task1| {
            let kernel = task1.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let mut task2 = task1.clone_task_for_test(0, Some(SIGCHLD));
            task2.set_mm_for_test(task1.mm().unwrap().clone());
            task2.thread_group().setsid().expect("setsid");

            let fs = new_pts_fs(kernel);
            let opened_main = open_ptmx_and_unlock(task1, &fs).expect("ptmx");
            let opened_replica = open_file(&task2, &fs, "0".into()).expect("open file");

            // Unattached terminal returns ENOTTY on both main and replica.
            assert_eq!(ioctl::<pid_t>(task1, &opened_main, TIOCGSID, &0), error!(ENOTTY));
            assert_eq!(ioctl::<pid_t>(&task2, &opened_replica, TIOCGSID, &0), error!(ENOTTY));

            // Attach controlling session to task2.
            set_controlling_terminal(&task2, &opened_replica, false)
                .expect("set controlling terminal");
            let expected_sid = task2.thread_group().read().session.id;

            // Calling TIOCGSID on both main and replica from the controlling session returns SID.
            assert_eq!(ioctl::<pid_t>(&task2, &opened_main, TIOCGSID, &0), Ok(expected_sid));
            assert_eq!(ioctl::<pid_t>(&task2, &opened_replica, TIOCGSID, &0), Ok(expected_sid));

            // From a task in a different session, TIOCGSID on the replica returns ENOTTY,
            // whereas TIOCGSID on the main terminal succeeds and returns the controlling SID.
            assert_eq!(ioctl::<pid_t>(task1, &opened_replica, TIOCGSID, &0), error!(ENOTTY));
            assert_eq!(ioctl::<pid_t>(task1, &opened_main, TIOCGSID, &0), Ok(expected_sid));

            // After detaching (TIOCNOTTY), TIOCGSID returns ENOTTY.
            ioctl::<i32>(&task2, &opened_replica, TIOCNOTTY, &0).expect("detach terminal");
            assert_eq!(ioctl::<pid_t>(&task2, &opened_main, TIOCGSID, &0), error!(ENOTTY));
            assert_eq!(ioctl::<pid_t>(&task2, &opened_replica, TIOCGSID, &0), error!(ENOTTY));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_set_foreground_process() {
        spawn_kernel_and_run(async |init| {
            let kernel = init.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let mut task1 = init.clone_task_for_test(0, Some(SIGCHLD));
            // Share the init task's address space so ioctl usercopy operations can
            // access memory while running on this test thread.
            task1.set_mm_for_test(init.mm().unwrap().clone());
            task1.thread_group().setsid().expect("setsid");
            let pre_existing_task = task1.clone_task_for_test(0, Some(SIGCHLD));

            let fs = new_pts_fs(kernel);
            let _opened_main = open_ptmx_and_unlock(init, &fs).expect("ptmx");
            let opened_replica = open_file(&pre_existing_task, &fs, "0".into()).expect("open file");

            // Cannot change the foreground process group if the terminal is not the controlling
            // terminal.
            assert_eq!(
                ioctl::<i32>(&task1, &opened_replica, TIOCSPGRP, &task1.pid.id),
                error!(ENOTTY)
            );

            // Attach terminal to task1; pre-existing session members do not retroactively gain
            // the controlling terminal, whereas newly cloned children inherit it.
            set_controlling_terminal(&task1, &opened_replica, false).unwrap();
            assert!(pre_existing_task.thread_group().controlling_terminal().is_none());

            let mut task2 = task1.clone_task_for_test(0, Some(SIGCHLD));
            task2.set_mm_for_test(init.mm().unwrap().clone());
            task2.thread_group().setpgid(&task2, &task2, &task2.pid).expect("setpgid");
            let task2_pgid = task2.thread_group().pgid();
            assert_ne!(task2_pgid, task1.thread_group().pgid());

            // The foreground process group should be the one of task1
            assert_eq!(
                ioctl::<i32>(&task1, &opened_replica, TIOCGPGRP, &0),
                Ok(task1.thread_group().pgid().id)
            );

            // Cannot change the foreground process group to a negative pid.
            assert_eq!(ioctl::<i32>(&task2, &opened_replica, TIOCSPGRP, &-1), error!(EINVAL));

            // Cannot change the foreground process group to a invalid process group.
            assert_eq!(ioctl::<i32>(&task2, &opened_replica, TIOCSPGRP, &255), error!(ESRCH));

            // Cannot change the foreground process group to a process group in another session.
            let init_pgid = init.thread_group().pgid();
            assert_eq!(
                ioctl::<i32>(&task2, &opened_replica, TIOCSPGRP, &init_pgid.id),
                error!(EPERM)
            );

            // Changing the foreground process while being in background generates SIGTTOU and fails.
            assert_eq!(
                ioctl::<i32>(&task2, &opened_replica, TIOCSPGRP, &task2_pgid.id),
                error!(EINTR)
            );
            assert!(task2.read().has_signal_pending(SIGTTOU));

            // Set the foreground process to task2 process group
            ioctl::<i32>(&task1, &opened_replica, TIOCSPGRP, &task2_pgid.id).unwrap();

            // Check that the foreground process has been changed.
            let terminal =
                Arc::clone(&task1.thread_group().controlling_terminal().as_ref().unwrap().terminal);
            assert_eq!(
                terminal.read().controlling_session.as_ref().unwrap().foreground_process_group(),
                &task2_pgid
            );
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_detach_session() {
        spawn_kernel_and_run(async |task1| {
            let kernel = task1.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let mut task2 = task1.clone_task_for_test(0, Some(SIGCHLD));
            task2.thread_group().setsid().expect("setsid");

            let fs = new_pts_fs(kernel);
            let _opened_main = open_ptmx_and_unlock(task1, &fs).expect("ptmx");
            let opened_replica = open_file(task1, &fs, "0".into()).expect("open file");

            // Cannot detach the controlling terminal when none is attached terminal
            assert_eq!(ioctl::<i32>(task1, &opened_replica, TIOCNOTTY, &0), error!(ENOTTY));

            set_controlling_terminal(&task2, &opened_replica, false)
                .expect("set controlling terminal");

            // Cannot detach the controlling terminal when not in the controlling session.
            assert_eq!(ioctl::<i32>(task1, &opened_replica, TIOCNOTTY, &0), error!(ENOTTY));

            // A non-session-leader child in the same session can detach its own controlling
            // terminal via TIOCNOTTY without detaching the session leader.
            let mut task3 = task2.clone_task_for_test(0, Some(SIGCHLD));
            task3.set_mm_for_test(task1.mm().unwrap().clone());
            task2.set_mm_for_test(task1.mm().unwrap().clone());
            assert!(task3.thread_group().controlling_terminal().is_some());
            assert_eq!(ioctl::<i32>(&task3, &opened_replica, TIOCGPGRP, &0), Ok(task2.pid.id));

            ioctl::<i32>(&task3, &opened_replica, TIOCNOTTY, &0)
                .expect("non-leader detach terminal");
            assert!(task3.thread_group().controlling_terminal().is_none());
            assert!(task2.thread_group().controlling_terminal().is_some());
            assert_eq!(ioctl::<i32>(&task3, &opened_replica, TIOCGPGRP, &0), error!(ENOTTY));
            assert_eq!(
                ioctl::<i32>(&task3, &opened_replica, TIOCSPGRP, &task2.pid.id),
                error!(ENOTTY)
            );
            assert_eq!(ioctl::<i32>(&task2, &opened_replica, TIOCGPGRP, &0), Ok(task2.pid.id));

            // Detach the terminal from the session leader.
            ioctl::<i32>(&task2, &opened_replica, TIOCNOTTY, &0).expect("detach terminal");
            assert!(task2.thread_group().controlling_terminal().is_none());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_send_data_back_and_forth() {
        spawn_kernel_and_run(async |task| {
            let kernel = task.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let fs = new_pts_fs(kernel);
            let ptmx = open_ptmx_and_unlock(task, &fs).expect("ptmx");
            let pts = open_file(task, &fs, "0".into()).expect("open file");

            let has_data_ready_to_read = |fd: &FileHandle| {
                fd.query_events(task).expect("query_events").contains(FdEvents::POLLIN)
            };

            let write_and_assert = |fd: &FileHandle, data: &[u8]| {
                assert_eq!(
                    fd.write(task, &mut VecInputBuffer::new(data)).expect("write"),
                    data.len()
                );
            };

            let read_and_check = |fd: &FileHandle, data: &[u8]| {
                assert!(has_data_ready_to_read(fd));
                let mut buffer = VecOutputBuffer::new(data.len() + 1);
                assert_eq!(fd.read(task, &mut buffer).expect("read"), data.len());
                assert_eq!(data, buffer.data());
            };

            let hello_buffer = b"hello\n";
            let hello_transformed_buffer = b"hello\r\n";

            // Main to replica
            write_and_assert(&ptmx, hello_buffer);
            read_and_check(&pts, hello_buffer);

            // Data has been echoed
            read_and_check(&ptmx, hello_transformed_buffer);

            // Replica to main
            write_and_assert(&pts, hello_buffer);
            read_and_check(&ptmx, hello_transformed_buffer);

            // Data has not been echoed
            assert!(!has_data_ready_to_read(&pts));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_foreground_pgrp_persistence_and_signal_noop_on_exit() {
        spawn_kernel_and_run(async |init| {
            let kernel = init.kernel();
            tty_device_init(kernel).expect("tty_device_init");

            let mut task1 = init.clone_task_for_test(0, Some(SIGCHLD));
            task1.set_mm_for_test(init.mm().unwrap().clone());
            task1.thread_group().setsid().expect("setsid");
            let task1_pgid = task1.thread_group().pgid();

            let fs = new_pts_fs(kernel);
            let _opened_main = open_ptmx_and_unlock(init, &fs).expect("ptmx");
            let opened_replica = open_file(&task1, &fs, "0".into()).expect("open replica");
            set_controlling_terminal(&task1, &opened_replica, false)
                .expect("set controlling terminal");

            let terminal =
                Arc::clone(&task1.thread_group().controlling_terminal().as_ref().unwrap().terminal);

            // Spawn two tasks in a new foreground process group.
            let mut task2 = task1.clone_task_for_test(0, Some(SIGCHLD));
            task2.set_mm_for_test(init.mm().unwrap().clone());
            task2.thread_group().setpgid(&task2, &task2, &task2.pid).expect("setpgid task2");
            let task2_pgid = task2.thread_group().pgid();
            let task2_pgid_id = task2_pgid.id;

            let mut task3 = task1.clone_task_for_test(0, Some(SIGCHLD));
            task3.set_mm_for_test(init.mm().unwrap().clone());
            task1.thread_group().setpgid(&task1, &task3, &task2_pgid).expect("setpgid task3");

            // Set task2's process group as the foreground process group.
            ioctl::<i32>(&task1, &opened_replica, TIOCSPGRP, &task2_pgid_id)
                .expect("set foreground process group");
            assert_eq!(ioctl::<i32>(&task1, &opened_replica, TIOCGPGRP, &0), Ok(task2_pgid_id));

            // Mask SIGWINCH on all three tasks so default-ignore disposition does not discard it.
            task1.write().set_signal_mask(SigSet::from(SIGWINCH));
            task2.write().set_signal_mask(SigSet::from(SIGWINCH));
            task3.write().set_signal_mask(SigSet::from(SIGWINCH));

            // Deliver SIGWINCH to the foreground group while both tasks are alive.
            terminal.send_signals(&[SIGWINCH]);
            assert!(task2.thread_group().has_signal_queued(SIGWINCH));
            assert!(task3.thread_group().has_signal_queued(SIGWINCH));
            assert!(!task1.thread_group().has_signal_queued(SIGWINCH));

            // Terminate the process group leader (task2) while task3 remains alive in the group.
            task2.thread_group().kill(ExitStatus::Exit(0), None);
            std::mem::drop(task2);

            // Foreground PGID remains task2_pgid_id, and signals reach the surviving member task3.
            assert_eq!(ioctl::<i32>(&task1, &opened_replica, TIOCGPGRP, &0), Ok(task2_pgid_id));
            terminal.send_signals(&[SIGINT]);
            assert!(task3.thread_group().has_signal_queued(SIGINT));
            assert!(!task1.thread_group().has_signal_queued(SIGINT));

            // Terminate the final member (task3) and reap both zombies so the foreground process
            // group is completely reclaimed from PidTable.
            task3.thread_group().kill(ExitStatus::Exit(0), None);
            std::mem::drop(task3);
            {
                let mut pids = kernel.pids.lock();
                for zombie in task1.thread_group().write().zombie_children.drain(..) {
                    zombie.release(&mut pids);
                }
            }
            assert_eq!(kernel.pids.get(task2_pgid_id), error!(ESRCH));

            // Verify tcgetpgrp (TIOCGPGRP) still returns the exited group's PGID.
            assert_eq!(ioctl::<i32>(&task1, &opened_replica, TIOCGPGRP, &0), Ok(task2_pgid_id));

            // Verify signal dispatch to the exited foreground process group is a safe no-op.
            terminal.send_signals(&[SIGINT, SIGQUIT, SIGTSTP, SIGWINCH, SIGHUP]);
            assert!(!task1.thread_group().has_signal_queued(SIGINT));
            assert!(!task1.thread_group().has_signal_queued(SIGQUIT));
            assert!(!task1.thread_group().has_signal_queued(SIGTSTP));
            assert!(!task1.thread_group().has_signal_queued(SIGWINCH));
            assert!(!task1.thread_group().has_signal_queued(SIGHUP));

            // Mask SIGTTOU on task1 and reclaim the foreground process group.
            task1.write().set_signal_mask(SigSet::from(SIGTTOU) | SigSet::from(SIGWINCH));
            ioctl::<i32>(&task1, &opened_replica, TIOCSPGRP, &task1_pgid.id)
                .expect("reclaim foreground process group");
            assert_eq!(ioctl::<i32>(&task1, &opened_replica, TIOCGPGRP, &0), Ok(task1_pgid.id));

            // Move foreground to another short-lived process group, exit it, and disassociate.
            let mut task4 = task1.clone_task_for_test(0, Some(SIGCHLD));
            task4.set_mm_for_test(init.mm().unwrap().clone());
            task4.thread_group().setpgid(&task4, &task4, &task4.pid).expect("setpgid task4");
            let task4_pgid_id = task4.pid.id;
            ioctl::<i32>(&task1, &opened_replica, TIOCSPGRP, &task4_pgid_id)
                .expect("set foreground to task4");
            task4.thread_group().kill(ExitStatus::Exit(0), None);
            std::mem::drop(task4);

            terminal.disassociate_controlling_session_if(None, None);
            assert!(task1.thread_group().controlling_terminal().is_none());
            assert!(!task1.thread_group().has_signal_queued(SIGHUP));
            assert!(!task1.thread_group().has_signal_queued(SIGCONT));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_concurrent_terminal_job_control_stress() {
        spawn_kernel_and_run(async |init| {
            let kernel = init.kernel();
            tty_device_init(kernel).expect("tty_device_init");

            let mut task1 = init.clone_task_for_test(0, Some(SIGCHLD));
            task1.set_mm_for_test(init.mm().unwrap().clone());
            task1.thread_group().setsid().expect("setsid task1");
            task1.write().set_signal_mask(SigSet::from(SIGTTOU));
            let task1_pgid = task1.thread_group().pgid();

            let mut child_a = task1.clone_task_for_test(0, Some(SIGCHLD));
            child_a.set_mm_for_test(init.mm().unwrap().clone());
            child_a
                .thread_group()
                .setpgid(&child_a, &child_a, &child_a.pid)
                .expect("setpgid child_a");
            let child_a_pgid = child_a.pid.clone();

            let mut child_b = task1.clone_task_for_test(0, Some(SIGCHLD));
            child_b.set_mm_for_test(init.mm().unwrap().clone());
            child_b
                .thread_group()
                .setpgid(&child_b, &child_b, &child_b.pid)
                .expect("setpgid child_b");
            let child_b_pgid = child_b.pid.clone();

            let mut child_m = task1.clone_task_for_test(0, Some(SIGCHLD));
            child_m.set_mm_for_test(init.mm().unwrap().clone());

            let fs = new_pts_fs(kernel);
            let _opened_main = open_ptmx_and_unlock(init, &fs).expect("ptmx 0");
            let opened_replica = open_file(&task1, &fs, "0".into()).expect("open replica 0");
            set_controlling_terminal(&task1, &opened_replica, false)
                .expect("set controlling terminal 0");
            let terminal =
                Arc::clone(&task1.thread_group().controlling_terminal().as_ref().unwrap().terminal);

            // Create a second session leader and terminal to stress concurrent disassociation.
            let mut task_s2 = init.clone_task_for_test(0, Some(SIGCHLD));
            task_s2.set_mm_for_test(init.mm().unwrap().clone());
            task_s2.thread_group().setsid().expect("setsid task_s2");
            task_s2.write().set_signal_mask(SigSet::from(SIGTTOU));
            let task_s2_pgid = task_s2.pid.clone();

            let _opened_main2 = open_ptmx_and_unlock(init, &fs).expect("ptmx 1");
            let opened_replica2 = open_file(&task_s2, &fs, "1".into()).expect("open replica 1");
            set_controlling_terminal(&task_s2, &opened_replica2, false)
                .expect("set controlling terminal 1");
            let terminal2 = Arc::clone(
                &task_s2.thread_group().controlling_terminal().as_ref().unwrap().terminal,
            );

            let running = Arc::new(AtomicBool::new(true));

            // Thread 1: Concurrently dispatch signals to the foreground process groups.
            let sig_term1 = Arc::clone(&terminal);
            let sig_term2 = Arc::clone(&terminal2);
            let sig_running = Arc::clone(&running);
            let signal_thread = std::thread::spawn(move || {
                while sig_running.load(Ordering::Relaxed) {
                    sig_term1.send_signals(&[SIGWINCH, SIGCONT]);
                    sig_term2.send_signals(&[SIGWINCH, SIGCONT]);
                }
            });

            // Thread 2: Concurrently read the foreground process group and verify PGID validity.
            let get_tg1 = Arc::clone(task1.thread_group());
            let get_term1 = Arc::clone(&terminal);
            let get_running = Arc::clone(&running);
            let valid_pgids = [task1_pgid.id, child_a_pgid.id, child_b_pgid.id];
            let getter_thread = std::thread::spawn(move || {
                while get_running.load(Ordering::Relaxed) {
                    if let Ok(pgid) = get_tg1.get_foreground_process_group(&get_term1) {
                        assert!(valid_pgids.contains(&pgid));
                    }
                }
            });

            // Thread 3: Concurrently invoke setsid on group leaders (acquiring PidTableLock).
            let setsid_tg1 = Arc::clone(task1.thread_group());
            let setsid_tga = Arc::clone(child_a.thread_group());
            let setsid_running = Arc::clone(&running);
            let setsid_thread = std::thread::spawn(move || {
                while setsid_running.load(Ordering::Relaxed) {
                    assert_eq!(setsid_tg1.setsid(), error!(EPERM));
                    assert_eq!(setsid_tga.setsid(), error!(EPERM));
                }
            });

            // Thread 4: Concurrently disassociate the controlling session on terminal2.
            let disassoc_term2 = Arc::clone(&terminal2);
            let disassoc_running = Arc::clone(&running);
            let disassoc_thread = std::thread::spawn(move || {
                while disassoc_running.load(Ordering::Relaxed) {
                    disassoc_term2.disassociate_controlling_session_if(None, None);
                }
            });

            // Main thread: Interleave TIOCSPGRP, setpgid task migration, and terminal attach/detach.
            for _ in 0..75 {
                let _ = ioctl::<i32>(&task1, &opened_replica, TIOCSPGRP, &child_a_pgid.id);
                task1
                    .thread_group()
                    .setpgid(&task1, &child_m, &child_a_pgid)
                    .expect("migrate child_m to child_a");

                let _ = ioctl::<i32>(&task1, &opened_replica, TIOCSPGRP, &child_b_pgid.id);
                task1
                    .thread_group()
                    .setpgid(&task1, &child_m, &child_b_pgid)
                    .expect("migrate child_m to child_b");

                let _ = ioctl::<i32>(&task1, &opened_replica, TIOCSPGRP, &task1_pgid.id);

                let _ = set_controlling_terminal(&task_s2, &opened_replica2, false);
                let _ = task_s2.thread_group().set_foreground_process_group(
                    &task_s2,
                    &terminal2,
                    &task_s2_pgid,
                );
                let _ = ioctl::<i32>(&task_s2, &opened_replica2, TIOCNOTTY, &0);
            }

            // Disassociate primary terminal while background threads are still active.
            terminal.disassociate_controlling_session_if(None, None);

            running.store(false, Ordering::Relaxed);
            signal_thread.join().expect("signal_thread join");
            getter_thread.join().expect("getter_thread join");
            setsid_thread.join().expect("setsid_thread join");
            disassoc_thread.join().expect("disassoc_thread join");

            assert!(task1.thread_group().controlling_terminal().is_none());
            assert!(task_s2.thread_group().controlling_terminal().is_none());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_tiocnotty_non_leader_only_detaches_caller() {
        spawn_kernel_and_run(async |init| {
            let kernel = init.kernel();
            tty_device_init(kernel).expect("tty_device_init");

            let mut leader = init.clone_task_for_test(0, Some(SIGCHLD));
            leader.set_mm_for_test(init.mm().unwrap().clone());
            leader.thread_group().setsid().expect("setsid");

            let fs = new_pts_fs(kernel);
            let _opened_main = open_ptmx_and_unlock(init, &fs).expect("ptmx");
            let opened_replica = open_file(&leader, &fs, "0".into()).expect("open replica");
            set_controlling_terminal(&leader, &opened_replica, false)
                .expect("set controlling terminal");

            // Spawn a non-leader process in the same session.
            let mut child = leader.clone_task_for_test(0, Some(SIGCHLD));
            child.set_mm_for_test(init.mm().unwrap().clone());
            assert!(leader.thread_group().controlling_terminal().is_some());
            assert!(child.thread_group().controlling_terminal().is_some());

            let terminal = Arc::clone(
                &leader.thread_group().controlling_terminal().as_ref().unwrap().terminal,
            );

            // Non-leader calling TIOCNOTTY only detaches its own controlling terminal without
            // disassociating the session or signaling the foreground process group.
            ioctl::<i32>(&child, &opened_replica, TIOCNOTTY, &0)
                .expect("non-leader TIOCNOTTY should succeed");
            assert!(child.thread_group().controlling_terminal().is_none());
            assert!(leader.thread_group().controlling_terminal().is_some());
            assert_eq!(terminal.read().controlling_session(), Some(&leader.pid));
            assert!(!leader.thread_group().has_signal_queued(SIGHUP));
            assert!(!child.thread_group().has_signal_queued(SIGHUP));

            // A second TIOCNOTTY from the already-detached non-leader fails with ENOTTY.
            assert_eq!(ioctl::<i32>(&child, &opened_replica, TIOCNOTTY, &0), error!(ENOTTY));

            // Session leader calling TIOCNOTTY disassociates the entire session.
            ioctl::<i32>(&leader, &opened_replica, TIOCNOTTY, &0)
                .expect("leader TIOCNOTTY should succeed");
            assert!(leader.thread_group().controlling_terminal().is_none());
            assert!(terminal.read().controlling_session().is_none());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_exit_with_controlling_terminal_holding_last_pts_fs() {
        spawn_kernel_and_run(async |init| {
            let kernel = init.kernel();
            tty_device_init(kernel).expect("tty_device_init");

            for exit_as_leader in [true, false] {
                let fs = new_pts_fs(kernel);
                let weak_fs = Arc::downgrade(&fs);
                // Allocate a terminal without opening the main side so it can be attached as a
                // controlling terminal (not yet closed) while `controlling_terminal` holds the
                // last reference to `dev_pts_root` after `fs` drops.
                let terminal = fs
                    .downcast_ops::<DevPtsFs>()
                    .expect("DevPtsFs")
                    .state
                    .get_next_terminal(fs.root().clone(), FsCred::root())
                    .expect("get_next_terminal");
                let expected_device = terminal.device();
                std::mem::drop(fs);
                init.trigger_delayed_releaser();
                assert!(weak_fs.upgrade().is_none());

                let kernel = Arc::clone(kernel);
                std::thread::spawn(move || {
                    let leader = create_task(&kernel, "leader");
                    leader
                        .thread_group()
                        .set_controlling_terminal(
                            &leader,
                            &terminal,
                            TerminalSide::Replica,
                            false,
                            true,
                        )
                        .expect("set_controlling_terminal");
                    std::mem::drop(terminal);
                    leader.trigger_delayed_releaser();

                    if exit_as_leader {
                        let leader_tg = Arc::clone(leader.thread_group());
                        std::mem::drop(leader);
                        assert!(leader_tg.controlling_terminal().is_none());
                        assert_eq!(leader_tg.read().controlling_terminal_device(), None);
                        std::mem::drop(leader_tg);
                    } else {
                        let child = leader.clone_task_for_test(0, None);
                        let child_tg = Arc::clone(child.thread_group());
                        std::mem::drop(child);
                        assert!(child_tg.controlling_terminal().is_none());
                        assert_eq!(
                            child_tg.read().controlling_terminal_device(),
                            Some(expected_device),
                        );
                        std::mem::drop(child_tg);
                        std::mem::drop(leader);
                    }
                    DelayedReleaser::finalize();
                })
                .join()
                .expect("task exit and DelayedReleaser::finalize should not panic");
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_devpts_root_open_releases_terminals_lock_before_terminal_drop() {
        const DETERMINISTIC_ITERATIONS: usize = 4;
        const EXTRA_TERMINAL_COUNT: usize = 8;
        const LOCK_RELEASE_TIMEOUT: Duration = Duration::from_secs(5);

        spawn_kernel_and_run(async |init| {
            let kernel = init.kernel();
            tty_device_init(kernel).expect("tty_device_init");

            let state = Arc::new(TtyState::default());
            let mut options = FileSystemOptions::default();
            options.params = MountParams::parse("ptmxmode=666".into()).expect("parse option");
            let fs = new_pts_fs_with_state(kernel, options, Arc::clone(&state))
                .expect("create new_pts_fs_with_state");

            for _ in 0..DETERMINISTIC_ITERATIONS {
                let mut terminals = Vec::with_capacity(EXTRA_TERMINAL_COUNT + 1);
                for expected_id in 0..=(EXTRA_TERMINAL_COUNT as u32) {
                    let ptmx = open_file_with_flags(init, &fs, "ptmx".into(), OpenFlags::RDWR)
                        .expect("open ptmx");
                    let terminal = state
                        .terminals
                        .read()
                        .get(&expected_id)
                        .and_then(Weak::upgrade)
                        .expect("terminal registered in TtyState");
                    std::mem::drop(ptmx);
                    init.trigger_delayed_releaser();
                    assert_eq!(Arc::strong_count(&terminal), 1);
                    terminals.push(terminal);
                }

                let blocked_terminal = terminals.remove(0);
                let mut extra_terminals = terminals;

                let blocker_locked = Arc::new(AtomicBool::new(false));
                let release_blocker = Arc::new(AtomicBool::new(false));
                let blocker_terminal = Arc::clone(&blocked_terminal);
                let blocker_locked_clone = Arc::clone(&blocker_locked);
                let release_blocker_clone = Arc::clone(&release_blocker);
                let blocker_thread = std::thread::spawn(move || {
                    let guard = blocker_terminal.write();
                    blocker_locked_clone.store(true, Ordering::Release);
                    while !release_blocker_clone.load(Ordering::Acquire) {
                        std::thread::yield_now();
                    }
                    std::mem::drop(guard);
                });

                while !blocker_locked.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }

                let reader_kernel = Arc::clone(kernel);
                let reader_fs = Arc::clone(&fs);
                let reader_thread = std::thread::spawn(move || {
                    let reader_task = create_task(&reader_kernel, "devpts-root-reader");
                    let root = NamespaceNode::new_anonymous(reader_fs.root().clone());
                    let dir = root
                        .open(&reader_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                        .expect("open devpts root");
                    std::mem::drop(dir);
                    reader_task.trigger_delayed_releaser();
                    std::mem::drop(reader_task);
                    DelayedReleaser::finalize();
                });

                // Wait until `create_file_ops` has upgraded `blocked_terminal` (strong count:
                // main + blocker + reader) and blocked on `blocked_terminal.read()`.
                let upgrade_deadline = Instant::now() + LOCK_RELEASE_TIMEOUT;
                while Arc::strong_count(&blocked_terminal) < 3
                    && !reader_thread.is_finished()
                    && Instant::now() < upgrade_deadline
                {
                    std::thread::yield_now();
                }
                let reader_upgraded_terminal = Arc::strong_count(&blocked_terminal) >= 3;

                let mut released_terminals_lock = false;
                if reader_upgraded_terminal {
                    let deadline = Instant::now() + LOCK_RELEASE_TIMEOUT;
                    while Instant::now() < deadline {
                        if state.terminals.try_write().is_some() {
                            released_terminals_lock = true;
                            break;
                        }
                        std::thread::yield_now();
                    }
                }

                // Drop any extra terminals currently held by `create_file_ops` so the reader
                // thread drops their last `Arc<Terminal>` after unblocking.
                extra_terminals.retain(|terminal| Arc::strong_count(terminal) < 2);

                release_blocker.store(true, Ordering::Release);
                blocker_thread.join().expect("blocker_thread join");
                std::mem::drop(blocked_terminal);
                std::mem::drop(extra_terminals);
                reader_thread.join().expect("reader_thread join");

                assert!(
                    reader_upgraded_terminal,
                    "reader_thread did not upgrade blocked_terminal before timeout"
                );
                assert!(
                    released_terminals_lock,
                    "DevPtsRootDir::create_file_ops held TtyState::terminals read lock across Terminal::read"
                );
                assert!(state.terminals.read().is_empty());
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_concurrent_devpts_root_open_and_ptmx_close() {
        const PTMX_THREADS: usize = 2;
        const READER_THREADS: usize = 2;
        const PTMX_BATCH_SIZE: usize = 8;
        const PTMX_ITERATIONS_PER_THREAD: usize = 100;

        spawn_kernel_and_run(async |init| {
            let kernel = init.kernel();
            tty_device_init(kernel).expect("tty_device_init");

            let state = Arc::new(TtyState::default());
            let mut options = FileSystemOptions::default();
            options.params = MountParams::parse("ptmxmode=666".into()).expect("parse option");
            let fs = new_pts_fs_with_state(kernel, options, Arc::clone(&state))
                .expect("create new_pts_fs_with_state");

            let running = Arc::new(AtomicBool::new(true));
            let root_opens = Arc::new(AtomicUsize::new(0));

            let mut reader_threads = Vec::with_capacity(READER_THREADS);
            for _ in 0..READER_THREADS {
                let reader_kernel = Arc::clone(kernel);
                let reader_fs = Arc::clone(&fs);
                let reader_running = Arc::clone(&running);
                let reader_opens = Arc::clone(&root_opens);
                reader_threads.push(std::thread::spawn(move || {
                    let task = create_task(&reader_kernel, "devpts-root-opener");
                    let root = NamespaceNode::new_anonymous(reader_fs.root().clone());
                    loop {
                        let dir = root
                            .open(&task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                            .expect("open devpts root");
                        std::mem::drop(dir);
                        task.trigger_delayed_releaser();
                        reader_opens.fetch_add(1, Ordering::Release);
                        if !reader_running.load(Ordering::Acquire) {
                            break;
                        }
                    }
                    std::mem::drop(task);
                    DelayedReleaser::finalize();
                }));
            }

            let mut ptmx_threads = Vec::with_capacity(PTMX_THREADS);
            for _ in 0..PTMX_THREADS {
                let ptmx_kernel = Arc::clone(kernel);
                let ptmx_fs = Arc::clone(&fs);
                ptmx_threads.push(std::thread::spawn(move || {
                    let task = create_task(&ptmx_kernel, "devpts-ptmx-churn");
                    for _ in 0..PTMX_ITERATIONS_PER_THREAD {
                        let mut handles = Vec::with_capacity(PTMX_BATCH_SIZE);
                        for _ in 0..PTMX_BATCH_SIZE {
                            handles.push(
                                open_file_with_flags(
                                    &task,
                                    &ptmx_fs,
                                    "ptmx".into(),
                                    OpenFlags::RDWR,
                                )
                                .expect("open ptmx"),
                            );
                        }
                        std::mem::drop(handles);
                        task.trigger_delayed_releaser();
                    }
                    std::mem::drop(task);
                    DelayedReleaser::finalize();
                }));
            }

            for handle in ptmx_threads {
                handle.join().expect("ptmx thread join");
            }
            running.store(false, Ordering::Release);
            for handle in reader_threads {
                handle.join().expect("reader thread join");
            }

            assert!(root_opens.load(Ordering::Acquire) > 0);
            assert!(state.terminals.read().is_empty());

            // Verify devpts remains usable after concurrent churn.
            let ptmx = open_ptmx_and_unlock(init, &fs).expect("post-race open ptmx");
            let root = NamespaceNode::new_anonymous(fs.root().clone());
            let dir = root
                .open(init, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("post-race open devpts root");
            std::mem::drop(dir);
            std::mem::drop(ptmx);
            init.trigger_delayed_releaser();
            assert!(state.terminals.read().is_empty());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_non_canonical_pts_lookup_returns_enoent() {
        const NON_CANONICAL_NAMES: &[&str] = &["00", "000", "+0", "-0", " 0", "0 ", "01", "+1"];

        spawn_kernel_and_run(async |task| {
            let kernel = task.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let fs = new_pts_fs(kernel);

            let ptmx0 = open_ptmx_and_unlock(task, &fs).expect("open ptmx 0");
            let _ptmx1 = open_ptmx_and_unlock(task, &fs).expect("open ptmx 1");
            assert_eq!(ioctl::<u32>(task, &ptmx0, TIOCGPTN, &0), Ok(0));

            lookup_node(task, &fs, "0".into()).expect("canonical 0 lookup");
            lookup_node(task, &fs, "1".into()).expect("canonical 1 lookup");
            for &name in NON_CANONICAL_NAMES {
                assert_eq!(
                    lookup_node(task, &fs, name.into()).map(|_| ()),
                    error!(ENOENT),
                    "expected ENOENT for non-canonical name {name:?}"
                );
            }

            // Close PTY 0 and verify both canonical and non-canonical lookups fail with ENOENT.
            std::mem::drop(ptmx0);
            task.trigger_delayed_releaser();
            assert_eq!(lookup_node(task, &fs, "0".into()).map(|_| ()), error!(ENOENT));
            for &name in NON_CANONICAL_NAMES {
                assert_eq!(
                    lookup_node(task, &fs, name.into()).map(|_| ()),
                    error!(ENOENT),
                    "expected ENOENT after close for non-canonical name {name:?}"
                );
            }

            // Reuse PTY 0 and verify canonical lookup succeeds while non-canonical names fail.
            let ptmx0_reused = open_ptmx_and_unlock(task, &fs).expect("reopen ptmx 0");
            assert_eq!(ioctl::<u32>(task, &ptmx0_reused, TIOCGPTN, &0), Ok(0));
            lookup_node(task, &fs, "0".into()).expect("reused canonical 0 lookup");
            lookup_node(task, &fs, "1".into()).expect("canonical 1 lookup");
            for &name in NON_CANONICAL_NAMES {
                assert_eq!(
                    lookup_node(task, &fs, name.into()).map(|_| ()),
                    error!(ENOENT),
                    "expected ENOENT after reuse for non-canonical name {name:?}"
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_open_replica_rejects_mismatched_terminal_binding_even_if_not_dead() {
        spawn_kernel_and_run(async |task| {
            let kernel = task.kernel();
            tty_device_init(kernel).expect("tty_device_init");
            let fs = new_pts_fs(kernel);
            let devpts_fs = fs.downcast_ops::<DevPtsFs>().expect("DevPtsFs");

            // Open and unlock terminal A (pts_id = 0), then bind an unrooted (non-dead) DirEntry
            // directly to terminal A so `is_dead()` remains false after terminal A closes.
            let ptmx_a = open_ptmx_and_unlock(task, &fs).expect("open ptmx A");
            assert_eq!(ioctl::<u32>(task, &ptmx_a, TIOCGPTN, &0), Ok(0));
            let terminal_a = devpts_fs
                .state
                .terminals
                .read()
                .get(&0)
                .and_then(Weak::upgrade)
                .expect("terminal A registered");

            let mut stale_info = FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root());
            stale_info.rdev = get_device_type_for_pts(0);
            stale_info.blksize = BLOCK_SIZE;
            let stale_fs_node = fs.create_node(
                FIRST_PTS_NODE_ID,
                DevPtsReplicaNode { terminal: Arc::downgrade(&terminal_a) },
                stale_info,
            );
            let stale_node = NamespaceNode::new_anonymous(DirEntry::new_unrooted(stale_fs_node));
            assert!(!stale_node.entry.is_dead());

            // While terminal A is live and unlocked, opening via `stale_node` with its matching
            // device ID succeeds, whereas opening with a mismatched device ID returns EIO even if
            // that other PTY index is also live and unlocked.
            let ptmx_other = open_ptmx_and_unlock(task, &fs).expect("open ptmx 1");
            assert_eq!(ioctl::<u32>(task, &ptmx_other, TIOCGPTN, &0), Ok(1));
            assert_eq!(
                open_dev_pts_device(task, get_device_type_for_pts(1), &stale_node, OpenFlags::RDWR)
                    .map(|_| ()),
                error!(EIO)
            );
            let live_replica = stale_node
                .open(task, OpenFlags::RDWR | OpenFlags::NOCTTY)
                .expect("open matching terminal A");
            std::mem::drop(live_replica);
            task.trigger_delayed_releaser();

            // Closing the main side while `terminal_a` is still alive rejects reopening via the
            // non-dead `stale_node` with EIO.
            std::mem::drop(ptmx_a);
            task.trigger_delayed_releaser();
            assert!(!stale_node.entry.is_dead());
            assert_eq!(
                open_dev_pts_device(task, get_device_type_for_pts(0), &stale_node, OpenFlags::RDWR)
                    .map(|_| ()),
                error!(EIO)
            );

            // Drop terminal A so pts_id = 0 is released, then allocate and unlock terminal B
            // reusing pts_id = 0.
            std::mem::drop(terminal_a);
            task.trigger_delayed_releaser();

            let ptmx_b = open_ptmx_and_unlock(task, &fs).expect("open ptmx B");
            assert_eq!(ioctl::<u32>(task, &ptmx_b, TIOCGPTN, &0), Ok(0));
            assert!(!stale_node.entry.is_dead());

            // Defense-in-depth: `open_dev_pts_device` upgrades `replica.terminal` directly and
            // rejects the dropped terminal with EIO even though `stale_node.entry.is_dead()` is
            // false and pts_id = 0 has been reused.
            assert_eq!(
                open_dev_pts_device(task, get_device_type_for_pts(0), &stale_node, OpenFlags::RDWR)
                    .map(|_| ()),
                error!(EIO)
            );
            assert_eq!(
                stale_node.open(task, OpenFlags::RDWR | OpenFlags::NOCTTY).map(|_| ()),
                error!(EIO)
            );

            // A devpts node without `DevPtsReplicaNode` ops is also rejected with EIO.
            let mut wrong_ops_info = FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root());
            wrong_ops_info.rdev = get_device_type_for_pts(0);
            wrong_ops_info.blksize = BLOCK_SIZE;
            let wrong_ops_node = NamespaceNode::new_anonymous(DirEntry::new_unrooted(
                fs.create_node(FIRST_PTS_NODE_ID, SpecialNode, wrong_ops_info),
            ));
            assert_eq!(
                open_dev_pts_device(
                    task,
                    get_device_type_for_pts(0),
                    &wrong_ops_node,
                    OpenFlags::RDWR
                )
                .map(|_| ()),
                error!(EIO)
            );

            // Opening the canonical replica for terminal B still succeeds.
            let _replica_b =
                open_file_with_flags(task, &fs, "0".into(), OpenFlags::RDWR | OpenFlags::NOCTTY)
                    .expect("open canonical replica B");
        })
        .await;
    }
}
