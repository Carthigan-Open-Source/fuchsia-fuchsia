// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use starnix_core::security;
use starnix_core::task::{CurrentTask, EventHandler, Syslog, SyslogAccess, WaitCanceler, Waiter};
use starnix_core::vfs::{
    AppendLockWriteGuard, CheckAccessReason, FileObject, FileOps, FileSystemHandle, FsNode,
    FsNodeHandle, FsNodeInfo, FsNodeOps, InputBuffer, OutputBuffer, fileops_impl_noop_sync,
    fileops_impl_seekless, fs_node_impl_not_dir,
};
use starnix_sync::DynamicLockDepRwLock;
use starnix_uapi::auth::FsCred;
use starnix_uapi::errors::Errno;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::syslog::SyslogAction;
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{error, mode};

pub fn kmsg_file(fs: &FileSystemHandle) -> FsNodeHandle {
    fs.create_node_and_allocate_node_id(
        KmsgNode,
        FsNodeInfo::new(mode!(IFREG, 0o400), FsCred::root()),
    )
}

struct KmsgNode;

impl FsNodeOps for KmsgNode {
    fs_node_impl_not_dir!();

    fn check_access(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        permission_flags: security::PermissionFlags,
        info: &DynamicLockDepRwLock<FsNodeInfo>,
        reason: CheckAccessReason,
        audit_context: security::Auditable<'_>,
    ) -> Result<(), Errno> {
        node.default_check_access_impl(
            current_task,
            permission_flags,
            reason,
            info.read(),
            audit_context,
        )?;
        Syslog::validate_access(current_task, SyslogAccess::ProcKmsg(SyslogAction::Open))
    }

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        Ok(Box::new(KmsgFile))
    }

    fn truncate(
        &self,
        _guard: &AppendLockWriteGuard<'_>,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _file: Option<&FileObject>,
        _length: u64,
    ) -> Result<(), Errno> {
        // O_TRUNC succeeds on /proc/kmsg but does nothing.
        Ok(())
    }
}

struct KmsgFile;

impl FileOps for KmsgFile {
    fileops_impl_seekless!();
    fileops_impl_noop_sync!();

    fn supports_epoll(&self) -> bool {
        true
    }

    fn wait_async(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> Option<WaitCanceler> {
        let Ok(syslog) = current_task
            .kernel()
            .syslog
            .access(current_task, SyslogAccess::ProcKmsg(SyslogAction::SizeUnread))
        else {
            // Return a no-op canceler instead of `None` so `epoll` surfaces `query_events`'s error
            // (e.g. `EACCES`/`ENOENT`) instead of reporting `EPERM`.
            return Some(WaitCanceler::new_noop());
        };
        Some(syslog.wait(waiter, events, handler))
    }

    fn query_events(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        let syslog = current_task
            .kernel()
            .syslog
            .access(current_task, SyslogAccess::ProcKmsg(SyslogAction::SizeUnread))?;
        Ok(syslog.peek_events())
    }

    fn read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        let syslog = current_task
            .kernel()
            .syslog
            .access(current_task, SyslogAccess::ProcKmsg(SyslogAction::Read))?;
        // Check `NONBLOCK` directly and wait via `syslog.blocking_read` (`LogSubscription::blocking_op`)
        // rather than `file.blocking_op`, because `wait_async` masks `POLLHUP` from `poll`/`epoll`
        // while blocking reads must still wake on `POLLHUP` when the Archivist stream closes.
        let bytes_written = if file.flags().contains(OpenFlags::NONBLOCK) {
            syslog.read(data)?
        } else {
            syslog.blocking_read(current_task, data)?
        };
        Ok(bytes_written as usize)
    }

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        error!(EIO)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starnix_core::task::{EventHandler, Waiter};
    use starnix_core::testing::{anon_test_file, spawn_kernel_and_run};
    use starnix_core::vfs::EpollFileObject;
    use starnix_core::vfs::buffers::VecOutputBuffer;
    use starnix_uapi::error;
    use starnix_uapi::vfs::EpollEvent;

    #[::fuchsia::test]
    async fn test_proc_kmsg_supports_epoll_without_syslog() {
        spawn_kernel_and_run(async |current_task| {
            let file = anon_test_file(&current_task, Box::new(KmsgFile), OpenFlags::RDONLY);
            assert!(file.supports_epoll());

            let waiter = Waiter::new();
            let canceler =
                file.wait_async(&current_task, &waiter, FdEvents::POLLIN, EventHandler::None);
            assert!(canceler.is_some());
            if let Some(canceler) = canceler {
                canceler.cancel();
            }

            let epoll_handle = EpollFileObject::new_file(&current_task);
            let epoll = epoll_handle.downcast_file::<EpollFileObject>().expect("EpollFileObject");
            assert_eq!(
                epoll.add(
                    &current_task,
                    &file,
                    &epoll_handle,
                    EpollEvent::new(FdEvents::POLLIN, 1),
                ),
                error!(ENOENT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_proc_kmsg_closed_stream_does_not_report_pollhup() {
        spawn_kernel_and_run(async |current_task| {
            // `starnix_procfs_tests.cml` does not route `fuchsia.diagnostics.ArchiveAccessor`, so
            // `Syslog::init`'s background subscription closes immediately after opening.
            current_task.kernel().syslog.init(current_task.kernel()).expect("Syslog::init");
            let file = anon_test_file(&current_task, Box::new(KmsgFile), OpenFlags::RDONLY);

            // Best-effort pre-close registration (without stream synchronization, `Syslog::init`'s
            // background listener may already have closed the unrouted channel before `epoll`
            // registration runs) so we verify `epoll_wait` does not spin on `POLLHUP` after EOF.
            let epoll_handle = EpollFileObject::new_file(&current_task);
            let epoll = epoll_handle.downcast_file::<EpollFileObject>().expect("EpollFileObject");
            epoll
                .add(
                    &current_task,
                    &file,
                    &epoll_handle,
                    EpollEvent::new(FdEvents::POLLIN | FdEvents::POLLHUP, 1),
                )
                .expect("epoll add /proc/kmsg");

            // Blocking `read` observes EOF once the unrouted Archivist channel closes.
            let mut out = VecOutputBuffer::new(256);
            assert_eq!(file.read(&current_task, &mut out), Ok(0));

            // `poll`/`epoll` must not observe `POLLHUP` on `/proc/kmsg`.
            assert_eq!(file.query_events(&current_task), Ok(FdEvents::empty()));
            assert!(
                epoll
                    .wait(&current_task, 1, zx::MonotonicInstant::ZERO)
                    .expect("epoll after close")
                    .is_empty()
            );

            // Non-blocking `/proc/kmsg` reads also return EOF immediately on a closed stream.
            let nonblock = anon_test_file(
                &current_task,
                Box::new(KmsgFile),
                OpenFlags::RDONLY | OpenFlags::NONBLOCK,
            );
            assert_eq!(nonblock.read(&current_task, &mut VecOutputBuffer::new(256)), Ok(0));
        })
        .await;
    }
}
