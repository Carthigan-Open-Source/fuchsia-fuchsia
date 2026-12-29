// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::ProtectionFlags;
use crate::security;
use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
use crate::task::{CurrentTask, Kernel};
use crate::vfs::buffers::{VecInputBuffer, VecOutputBuffer};
use crate::vfs::{
    CreationStatus, DirectoryEntryType, DirectoryMode, DirentSink, FileHandle, FileObject, FsNode,
    FsNodeAttributesUpdate, FsStr, FsString, LookupContext, NamespaceNode, OpenAccessCheck,
    RenameFlags, SeekTarget, SymlinkMode, SymlinkTarget, UnlinkKind,
};
use fidl::endpoints::{ClientEnd, ServerEnd};
use fidl_fuchsia_io as fio;
use fuchsia_runtime::UtcInstant;
use futures::StreamExt;
use futures::future::BoxFuture;
use itertools::Either;
use starnix_logging::{log_error, track_stub};
use starnix_sync::{FileServerStatsLock, LockDepMutex};
use starnix_types::convert::IntoFidl as _;
use starnix_uapi::auth::Credentials;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::{ELOOP, ENOENT, ENOSPC, Errno};
use starnix_uapi::file_mode::FileMode;
use starnix_uapi::inotify_mask::InotifyMask;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::vfs::ResolveFlags;
use starnix_uapi::{errno, error, from_status_like_fdio, ino_t, off_t};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use vfs::directory::mutable::connection::MutableConnection;
use vfs::directory::{self};
use vfs::{
    ObjectRequestRef, ProtocolsExt, ToObjectRequest, attributes, execution_scope, file, path,
    symlink,
};

#[derive(Default)]
struct FileServerStats {
    /// The number of objects currently being served.  This will not count multiple connections to
    /// the same object, or, for a directory, connections to any of its children.
    serving: AtomicU64,

    /// The total number of reads performed for files served.
    reads: AtomicU64,

    /// The total number of bytes read for files served.
    read_bytes: AtomicU64,

    /// The total number of writes performed for files served.
    writes: AtomicU64,

    /// The total number of writes written for files served.
    write_bytes: AtomicU64,
}

struct FileServerRegistry {
    stats: LockDepMutex<HashMap<&'static str, Arc<FileServerStats>>, FileServerStatsLock>,
}

impl FileServerRegistry {
    fn get(kernel: &Kernel) -> Arc<Self> {
        let mut is_new = false;
        let registry = kernel.expando.get_or_init(|| {
            is_new = true;
            Self { stats: Default::default() }
        });
        if is_new {
            let registry_weak = Arc::downgrade(&registry);
            kernel.inspect_node.record_lazy_child("file_server", move || {
                let inspector = fuchsia_inspect::Inspector::default();
                if let Some(registry) = registry_weak.upgrade() {
                    let root = inspector.root();
                    for (tag, stats) in registry.stats.lock().iter() {
                        let node = root.create_child(*tag);
                        node.record_uint("serving", stats.serving.load(Ordering::Relaxed));
                        node.record_uint("reads", stats.reads.load(Ordering::Relaxed));
                        node.record_uint("read_bytes", stats.read_bytes.load(Ordering::Relaxed));
                        node.record_uint("writes", stats.writes.load(Ordering::Relaxed));
                        node.record_uint("write_bytes", stats.write_bytes.load(Ordering::Relaxed));
                        root.record(node);
                    }
                }
                Box::pin(async { Ok(inspector) })
            });
        }
        registry
    }

    fn get_stats(&self, tag: &'static str) -> Arc<FileServerStats> {
        self.stats.lock().entry(tag).or_insert_with(|| Arc::default()).clone()
    }
}

/// Returns a handle implementing a `fuchsia.io.Node` delegating to the given `file` with
/// connection rights derived from `file.flags()`.
///
/// Directory `FileObject`s served via this function never receive write rights: readable
/// directories (`O_RDONLY`, `O_RDWR`) receive read-only (`R_STAR_DIR`) rights, while non-readable
/// directories (`O_PATH`, `O_WRONLY`, `O_ACCMODE`) receive neither read nor write rights. Callers
/// that intentionally expose a writable directory (such as a container's `fs_root`) should use
/// [`serve_file_at_with_flags`].
pub fn serve_file_tagged(
    current_task: &CurrentTask,
    file: &FileObject,
    credentials: Arc<Credentials>,
    tag: &'static str,
) -> Result<(ClientEnd<fio::NodeMarker>, execution_scope::ExecutionScope), Errno> {
    let (client_end, server_end) = fidl::endpoints::create_endpoints::<fio::NodeMarker>();
    // The TRUNC flag needs to be stripped as otherwise the VFS library will try and truncate
    // the file when it creates the connection. For directories, strip RIGHT_WRITABLE and APPEND
    // because Linux/Starnix permit `O_APPEND` on directory FDs whereas fuchsia.io rejects
    // `APPEND` on directory connections with `INVALID_ARGS`, and internal directory `FileObject`s
    // carrying write flags (such as `O_RDWR` or `O_WRONLY`) must not export writable directory
    // rights or promote non-readable handles to `RIGHT_READABLE`.
    let file_flags = file.flags();
    let (fidl_flags, reopen_flags) = if file.node().is_dir() {
        let mut fidl_flags: fio::OpenFlags = (file_flags & !OpenFlags::TRUNC).into_fidl();
        fidl_flags &= !(fio::OpenFlags::RIGHT_WRITABLE | fio::OpenFlags::APPEND);
        let reopen_flags = if file_flags.can_read() {
            OpenFlags::RDONLY | OpenFlags::DIRECTORY | (file_flags & OpenFlags::NOATIME)
        } else {
            OpenFlags::PATH | OpenFlags::DIRECTORY
        };
        (fidl_flags, reopen_flags)
    } else if file_flags.contains(OpenFlags::PATH) {
        // OpenFlags::into_fidl drops OpenFlags::PATH, so map non-directory O_PATH handles
        // explicitly to NODE_REFERENCE to restrict them to fuchsia.io/Node without granting file
        // rights.
        (fio::OpenFlags::NODE_REFERENCE, OpenFlags::PATH)
    } else {
        ((file_flags & !OpenFlags::TRUNC).into_fidl(), file_flags)
    };
    let scope = serve_file_at_internal(
        server_end,
        current_task,
        file,
        credentials,
        fidl_flags,
        reopen_flags,
        tag,
    )?;
    Ok((client_end, scope))
}

/// Returns a handle implementing a `fuchsia.io.Node` delegating to the given `file` with
/// connection rights derived from `file.flags()`.
///
/// Directory `FileObject`s served via this function never receive write rights: readable
/// directories (`O_RDONLY`, `O_RDWR`) receive read-only (`R_STAR_DIR`) rights, while non-readable
/// directories (`O_PATH`, `O_WRONLY`, `O_ACCMODE`) receive neither read nor write rights. Callers
/// that intentionally expose a writable directory (such as a container's `fs_root`) should use
/// [`serve_file_at_with_flags`].
pub fn serve_file(
    current_task: &CurrentTask,
    file: &FileObject,
    credentials: Arc<Credentials>,
) -> Result<(ClientEnd<fio::NodeMarker>, execution_scope::ExecutionScope), Errno> {
    serve_file_tagged(current_task, file, credentials, "default")
}

/// Rejects flags that are invalid with `PROTOCOL_NODE`, including unknown bits (which `vfs`'s
/// `ToNodeOptions::to_node_options` drops under `bitflags` 2.x's truncating `!` operator).
fn validate_node_flags(flags: fio::Flags) -> Result<(), zx::Status> {
    const ALLOWED_NODE_FLAGS: fio::Flags = fio::Flags::FLAG_SEND_REPRESENTATION
        .union(fio::MASK_KNOWN_PERMISSIONS)
        .union(fio::MASK_KNOWN_PROTOCOLS);
    if flags.is_node() && !ALLOWED_NODE_FLAGS.contains(flags) {
        return Err(zx::Status::INVALID_ARGS);
    }
    Ok(())
}

/// Validates directory/node open flags and returns the Linux `OpenFlags` needed to open or reopen
/// a directory (`O_RDONLY | O_DIRECTORY` when `PERM_ENUMERATE` is requested, or
/// `O_PATH | O_DIRECTORY` otherwise).
fn try_directory_open_flags(flags: fio::Flags) -> Result<OpenFlags, zx::Status> {
    let needs_enumerate = if flags.is_node() {
        validate_open_options(flags, NodeKind::Directory)?;
        false
    } else {
        let opts = flags.to_directory_options()?;
        fio::Flags::from(&opts).contains(fio::Flags::PERM_ENUMERATE)
    };
    if needs_enumerate {
        Ok(OpenFlags::RDONLY | OpenFlags::DIRECTORY)
    } else {
        Ok(OpenFlags::PATH | OpenFlags::DIRECTORY)
    }
}

/// Validates file/node open flags (including rejecting unsupported `EXECUTE` rights on non-node
/// opens) and returns the Linux `OpenFlags` needed to open a regular file.
fn try_file_open_flags(flags: fio::Flags) -> Result<OpenFlags, zx::Status> {
    validate_open_options(flags, NodeKind::File)?;
    if flags.is_node() {
        return Ok(OpenFlags::PATH);
    }

    let rights = flags.rights().unwrap_or_default();
    if rights.contains(fio::Operations::EXECUTE) {
        return Err(zx::Status::ACCESS_DENIED);
    }

    // Regular-file `UPDATE_ATTRIBUTES` opens require write access so `StarnixNodeConnection`
    // only exposes `UPDATE_ATTRIBUTES` on writable file handles (`file::File::open_file`).
    // Mapping `UPDATE_ATTRIBUTES` to `O_WRONLY`/`O_RDWR` on regular files intentionally requires
    // DAC write permission rather than POSIX owner/`CAP_FOWNER` checks (e.g., an unprivileged
    // owner who `chmod`s their regular file to `0o444` cannot reopen it with
    // `PERM_UPDATE_ATTRIBUTES | PROTOCOL_FILE` to `chmod` it back, unlike directories).
    let wants_write =
        rights.intersects(fio::Operations::WRITE_BYTES | fio::Operations::UPDATE_ATTRIBUTES);
    let mut open_flags = if wants_write {
        if rights.contains(fio::Operations::READ_BYTES) {
            OpenFlags::RDWR
        } else {
            OpenFlags::WRONLY
        }
    } else {
        OpenFlags::RDONLY
    };

    match flags.creation_mode() {
        vfs::CreationMode::Always => open_flags |= OpenFlags::CREAT | OpenFlags::EXCL,
        vfs::CreationMode::AllowExisting => open_flags |= OpenFlags::CREAT,
        vfs::CreationMode::UnnamedTemporary => open_flags |= OpenFlags::TMPFILE,
        vfs::CreationMode::UnlinkableUnnamedTemporary => {
            open_flags |= OpenFlags::TMPFILE | OpenFlags::EXCL
        }
        vfs::CreationMode::Never => {}
    };

    // Intentionally omit `OpenFlags::TRUNC`: `RawIoConnection::create` truncates the opened file
    // via `object_request.truncate` after validating connection rights, avoiding premature or
    // duplicate truncation.

    if flags.is_append() {
        open_flags |= OpenFlags::APPEND;
    }

    Ok(open_flags)
}

fn serve_file_at_internal(
    server_end: ServerEnd<fio::NodeMarker>,
    current_task: &CurrentTask,
    file: &FileObject,
    credentials: Arc<Credentials>,
    fidl_flags: impl ProtocolsExt + ToObjectRequest + Copy + Send + 'static,
    reopen_flags: OpenFlags,
    tag: &'static str,
) -> Result<execution_scope::ExecutionScope, Errno> {
    let kernel = current_task.kernel();
    let stats = FileServerRegistry::get(&kernel).get_stats(tag);
    let starnix_file = StarnixNodeConnection::new(
        &kernel,
        file.to_file_handle(),
        reopen_flags,
        credentials,
        stats.clone(),
    );
    let scope = execution_scope::ExecutionScope::build().executor(kernel.kthreads.ehandle()).new();
    stats.serving.fetch_add(1, Ordering::Relaxed);
    let connection_scope = scope.clone();
    scope.spawn(fidl_flags.to_object_request(server_end).handle_async(
        async move |object_request| {
            starnix_file.create_connection(connection_scope, fidl_flags, object_request).await
        },
    ));
    kernel.kthreads.spawn_future(
        {
            let scope = scope.clone();
            move || async move {
                scope.wait().await;
                stats.serving.fetch_sub(1, Ordering::Relaxed);
            }
        },
        "serve_file_at",
    );
    Ok(scope)
}

/// Serves `file` at `server_end` using explicit `fuchsia.io` flags rather than deriving them from
/// `file.flags()`.
///
/// This is intended for serving a root directory (such as a container's `fs_root`) where the
/// underlying Linux `FileObject` must be opened `O_RDONLY`, while the Fuchsia `Directory` handle
/// must grant writable rights so clients can open writable descendants.
///
/// Returns `ENOTDIR` if `file` is not a directory, `EBADF` if `fidl_flags` requests
/// `PERM_ENUMERATE` on a non-readable directory `FileObject`, or an error mapped from `zx::Status`
/// if `fidl_flags` are not valid for opening a directory or node (for example `EISDIR` for
/// `PROTOCOL_FILE` or `EINVAL` for `FILE_TRUNCATE`, `FILE_APPEND`, or creation flags).
pub fn serve_file_at_with_flags(
    server_end: ServerEnd<fio::NodeMarker>,
    current_task: &CurrentTask,
    file: &FileObject,
    credentials: Arc<Credentials>,
    fidl_flags: fio::Flags,
) -> Result<execution_scope::ExecutionScope, Errno> {
    if !file.node().is_dir() {
        return error!(ENOTDIR);
    }
    if fidl_flags.creation_mode() != vfs::common::CreationMode::Never {
        return error!(EINVAL);
    }
    let mut reopen_flags =
        try_directory_open_flags(fidl_flags).map_err(|status| from_status_like_fdio!(status))?;
    if !reopen_flags.contains(OpenFlags::PATH) {
        if !file.flags().can_read() {
            return error!(EBADF);
        }
        reopen_flags |= file.flags() & OpenFlags::NOATIME;
    }
    serve_file_at_internal(
        server_end,
        current_task,
        file,
        credentials,
        fidl_flags,
        reopen_flags,
        "default",
    )
}

#[async_trait::async_trait(?Send)]
trait Work: Send + 'static {
    async fn run(self: Box<Self>, current_task: &CurrentTask, file: &FileHandle);
}

struct EitherSender<R>(
    Either<futures::channel::oneshot::Sender<R>, fuchsia_sync::oneshot::Sender<R>>,
);

struct EitherClaimedSender<R>(
    Either<futures::channel::oneshot::Sender<R>, fuchsia_sync::oneshot::ClaimedSender<R>>,
);

impl<R> From<futures::channel::oneshot::Sender<R>> for EitherSender<R> {
    fn from(v: futures::channel::oneshot::Sender<R>) -> Self {
        Self(Either::Left(v))
    }
}

impl<R> From<fuchsia_sync::oneshot::Sender<R>> for EitherSender<R> {
    fn from(v: fuchsia_sync::oneshot::Sender<R>) -> Self {
        Self(Either::Right(v))
    }
}

impl<R> EitherSender<R> {
    fn claim(self) -> EitherClaimedSender<R> {
        match self.0 {
            Either::Left(s) => EitherClaimedSender(Either::Left(s)),
            Either::Right(s) => EitherClaimedSender(Either::Right(s.claim())),
        }
    }
}

impl<R> EitherClaimedSender<R> {
    fn send(self, r: R) {
        match self.0 {
            Either::Left(s) => {
                let _ = s.send(r);
            }
            Either::Right(s) => {
                let _ = s.send(r);
            }
        }
    }
}

struct WorkWrapper<R, F>
where
    R: Send + 'static,
    F: AsyncFnOnce(&CurrentTask, &FileHandle) -> R + Send + 'static,
{
    f: F,
    sender: EitherSender<R>,
}

#[async_trait::async_trait(?Send)]
impl<R, F> Work for WorkWrapper<R, F>
where
    R: Send + 'static,
    F: AsyncFnOnce(&CurrentTask, &FileHandle) -> R + Send + 'static,
{
    async fn run(self: Box<Self>, current_task: &CurrentTask, file: &FileHandle) {
        let sender = self.sender.claim();
        let f: F = self.f;
        let r = f(current_task, file).await;
        sender.send(r);
    }
}

async fn handle_file(
    current_task: &CurrentTask,
    credentials: Arc<Credentials>,
    file: FileHandle,
    reopen_flags: Option<OpenFlags>,
    mut receiver: futures::channel::mpsc::UnboundedReceiver<Box<dyn Work>>,
) {
    // Run with the correct credentials
    current_task
        .override_creds_async(credentials.clone(), async || {
            let file = if let Some(reopen_flags) = reopen_flags {
                // Reopen file object to not share state with the given FileObject.
                match file.name.open(current_task, OpenAccessCheck::skip(reopen_flags)) {
                    Ok(file) => file,
                    Err(e) => {
                        log_error!("Unable to reopen file: {e:?}");
                        return;
                    }
                }
            } else {
                file
            };
            while let Some(w) = receiver.next().await {
                current_task.reset_signal_state_if_flagged();
                w.run(current_task, &file).await;
                current_task.reset_signal_state_if_flagged();
            }
        })
        .await;
}

fn node_kind(node: &FsNode) -> NodeKind {
    if node.is_dir() {
        NodeKind::Directory
    } else if node.is_lnk() {
        NodeKind::Symlink
    } else {
        NodeKind::File
    }
}

fn validate_open_options(
    flags: impl ProtocolsExt + Into<fio::Flags> + Copy,
    kind: NodeKind,
) -> Result<(), zx::Status> {
    if flags.is_node() {
        validate_node_flags(flags.into())?;
        flags.to_node_options(kind.dirent_type())?;
    } else {
        match kind {
            NodeKind::Directory => {
                flags.to_directory_options()?;
            }
            NodeKind::Symlink => {
                flags.to_symlink_options()?;
            }
            NodeKind::File => {
                flags.to_file_options()?;
            }
        }
    }
    Ok(())
}

fn open_resolved_child(
    current_task: &CurrentTask,
    child: NamespaceNode,
    flags: fio::Flags,
    directory_mode: DirectoryMode,
    creation_status: CreationStatus,
) -> Result<FileHandle, zx::Status> {
    let kind = node_kind(&child.entry.node);
    if directory_mode == DirectoryMode::MustBeDirectory && kind != NodeKind::Directory {
        return Err(zx::Status::NOT_DIR);
    }
    let open_flags = match kind {
        NodeKind::Directory => try_directory_open_flags(flags)?,
        NodeKind::File => try_file_open_flags(flags)?,
        NodeKind::Symlink => {
            validate_open_options(flags, NodeKind::Symlink)?;
            OpenFlags::PATH
        }
    };
    Ok(current_task.open_resolved_namespace_node(
        child,
        open_flags,
        FileMode::ALLOW_ALL,
        directory_mode,
        creation_status,
    )?)
}

fn open_child_for_directory(
    current_task: &CurrentTask,
    file: &FileHandle,
    path: path::Path,
    flags: fio::Flags,
) -> Result<FileHandle, zx::Status> {
    let directory_mode =
        if path.is_dir() { DirectoryMode::MustBeDirectory } else { DirectoryMode::AllowAny };

    if flags.create_unnamed_temporary_in_directory_path() {
        let target = if path.is_empty() {
            file.name.clone()
        } else {
            let (node, name) = lookup_parent(current_task, file, path)?;
            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            node.lookup_child(current_task, &mut context, name.as_ref())?
        };
        return Ok(current_task.open_resolved_namespace_node(
            target,
            try_file_open_flags(flags)?,
            FileMode::ALLOW_ALL,
            DirectoryMode::AllowAny,
            CreationStatus::Existed,
        )?);
    }

    let (node, name) = lookup_parent(current_task, file, path)?;
    let creation_mode = flags.creation_mode();
    // Trailing-slash file opens cannot create a file, so resolve existing entries only and map
    // missing targets to `NOT_FILE`.
    if creation_mode == vfs::CreationMode::Never
        || (!flags.create_directory() && directory_mode == DirectoryMode::MustBeDirectory)
    {
        let mut context = LookupContext::new(SymlinkMode::NoFollow);
        let child = node.lookup_child(current_task, &mut context, name.as_ref()).map_err(|e| {
            if e == ENOENT && creation_mode != vfs::CreationMode::Never {
                zx::Status::NOT_FILE
            } else {
                e.into()
            }
        })?;
        if creation_mode == vfs::CreationMode::Always {
            return Err(zx::Status::ALREADY_EXISTS);
        }
        return open_resolved_child(
            current_task,
            child,
            flags,
            directory_mode,
            CreationStatus::Existed,
        );
    }

    let node_mode = if flags.create_directory() { FileMode::IFDIR } else { FileMode::IFREG }
        | FileMode::ALLOW_ALL;
    let (child, creation_status) =
        node.open_create_node(current_task, name.as_ref(), node_mode, DeviceId::NONE)?;
    let child = if matches!(creation_status, CreationStatus::Existed) {
        if creation_mode == vfs::CreationMode::Always {
            return Err(zx::Status::ALREADY_EXISTS);
        }
        // Enter any mount stacked on an existing entry without following a trailing symlink.
        let mut context = LookupContext::new(SymlinkMode::NoFollow);
        node.resolve_child(current_task, &mut context, child)?
    } else {
        child
    };
    open_resolved_child(current_task, child, flags, directory_mode, creation_status)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeKind {
    Directory,
    File,
    Symlink,
}

impl NodeKind {
    fn dirent_type(self) -> fio::DirentType {
        match self {
            NodeKind::Directory => fio::DirentType::Directory,
            NodeKind::File => fio::DirentType::File,
            NodeKind::Symlink => fio::DirentType::Symlink,
        }
    }
}
/// A representation of `file` for the rust vfs.
///
/// This struct implements the following traits from the rust vfs library:
/// - directory::entry_container::Directory
/// - directory::entry_container::MutableDirectory
/// - file::File
/// - file::RawFileIoConnection
/// - symlink::Symlink
///
/// Each method is delegated back to the starnix vfs, using `task` as the current task. Blocking
/// methods are run from the kernel dynamic thread spawner so that the async dispatched do not
/// block on these.
/// All vfs operations should be done using `credentials`.
#[derive(Clone)]
struct StarnixNodeConnection {
    kind: NodeKind,
    can_read: bool,
    can_write: bool,
    credentials: Arc<Credentials>,
    work_sender: futures::channel::mpsc::UnboundedSender<Box<dyn Work>>,
    stats: Arc<FileServerStats>,
}

fn lookup_parent(
    current_task: &CurrentTask,
    file: &FileObject,
    path: path::Path,
) -> Result<(NamespaceNode, FsString), Errno> {
    let mut context = LookupContext::default();
    context.resolve_flags = ResolveFlags::NO_SYMLINKS;
    let (node, name) = current_task
        .lookup_parent(&mut context, &file.name, path.as_ref().into())
        .map_err(|e| {
        // `fuchsia.io` treats symlinks as non-directory leaf nodes during path traversal.
        if e == ELOOP { errno!(ENOTDIR) } else { e }
    })?;
    Ok((node, name.to_owned()))
}

impl StarnixNodeConnection {
    /// Creates a connection that reopens `file` inside its handler task with `reopen_flags` so it
    /// does not share state with a caller-owned `FileObject`.
    fn new(
        kernel: &Kernel,
        file: FileHandle,
        reopen_flags: OpenFlags,
        credentials: Arc<Credentials>,
        stats: Arc<FileServerStats>,
    ) -> Arc<Self> {
        Self::new_inner(kernel, file, Some(reopen_flags), credentials, stats)
    }

    /// Creates a connection that adopts a freshly opened `file` directly without reopening it.
    fn from_opened_file(
        kernel: &Kernel,
        file: FileHandle,
        credentials: Arc<Credentials>,
        stats: Arc<FileServerStats>,
    ) -> Arc<Self> {
        Self::new_inner(kernel, file, None, credentials, stats)
    }

    fn new_inner(
        kernel: &Kernel,
        file: FileHandle,
        reopen_flags: Option<OpenFlags>,
        credentials: Arc<Credentials>,
        stats: Arc<FileServerStats>,
    ) -> Arc<Self> {
        let (work_sender, receiver) = futures::channel::mpsc::unbounded();
        let kind = node_kind(file.node());
        let file_flags = reopen_flags.unwrap_or_else(|| file.flags());
        let can_read = file_flags.can_read();
        let can_write = file_flags.can_write();
        let closure = {
            let credentials = credentials.clone();
            async move |current_task: &CurrentTask| {
                handle_file(current_task, credentials, file, reopen_flags, receiver).await;
            }
        };
        let req = SpawnRequestBuilder::new().with_async_closure(closure).build();
        kernel.kthreads.spawner().spawn_from_request(req);
        Arc::new(Self { kind, can_read, can_write, credentials, work_sender, stats })
    }

    async fn create_connection(
        self: Arc<Self>,
        scope: execution_scope::ExecutionScope,
        flags: impl ProtocolsExt,
        object_request: ObjectRequestRef<'_>,
    ) -> Result<(), zx::Status> {
        match self.kind {
            NodeKind::Directory => {
                object_request
                    .create_connection::<MutableConnection<_>, _>(scope, self, flags)
                    .await
            }
            NodeKind::Symlink => {
                object_request
                    .create_connection::<symlink::Connection<_>, _>(scope, self, flags)
                    .await
            }
            NodeKind::File => {
                object_request
                    .create_connection::<file::RawIoConnection<_>, _>(scope, self, flags)
                    .await
            }
        }
    }

    fn spawn_task<R, E, F>(&self, f: F) -> Result<R, Errno>
    where
        R: Send + 'static,
        E: Send + 'static,
        F: AsyncFnOnce(&CurrentTask, &FileHandle) -> Result<R, E> + Send + 'static,
        Errno: From<E>,
    {
        let mut channel = std::pin::pin!(fuchsia_sync::oneshot::Oneshot::new());
        let (sender, receiver) = channel.as_mut().split();
        self.work_sender
            .unbounded_send(Box::new(WorkWrapper { f, sender: sender.into() }))
            .map_err(|_| errno!(EIO))?;
        Ok(receiver.recv().map_err(|_| errno!(EIO))??)
    }

    fn enqueue_task<R, E, F>(
        &self,
        f: F,
    ) -> Result<futures::channel::oneshot::Receiver<Result<R, E>>, Errno>
    where
        R: Send + 'static,
        E: Send + 'static,
        F: AsyncFnOnce(&CurrentTask, &FileHandle) -> Result<R, E> + Send + 'static,
    {
        let (sender, receiver) = futures::channel::oneshot::channel();
        self.work_sender
            .unbounded_send(Box::new(WorkWrapper { f, sender: sender.into() }))
            .map_err(|_| errno!(EIO))?;
        Ok(receiver)
    }

    async fn spawn_task_async<R, E, F>(&self, f: F) -> Result<R, Errno>
    where
        R: Send + 'static,
        E: Send + 'static,
        F: AsyncFnOnce(&CurrentTask, &FileHandle) -> Result<R, E> + Send + 'static,
        Errno: From<E>,
    {
        let receiver = self.enqueue_task(f)?;
        Ok(receiver.await.map_err(|_| errno!(EIO))??)
    }

    fn lookup_parent(&self, path: path::Path) -> Result<(NamespaceNode, FsString), Errno> {
        self.spawn_task(async move |current_task, file| lookup_parent(current_task, file, path))
    }

    /// Enqueues reopening the current directory `StarnixNodeConnection` with the given `OpenFlags`
    /// onto `self.work_sender`. The new directory handle will not share state with the existing
    /// connection.
    fn start_reopen(
        &self,
        open_flags: OpenFlags,
    ) -> Result<futures::channel::oneshot::Receiver<Result<Arc<Self>, zx::Status>>, Errno> {
        debug_assert_eq!(self.kind, NodeKind::Directory);
        let credentials = self.credentials.clone();
        let stats = self.stats.clone();
        self.enqueue_task(async move |current_task, file| {
            let open_flags = if !open_flags.contains(OpenFlags::PATH) {
                open_flags | (file.flags() & OpenFlags::NOATIME)
            } else {
                open_flags
            };
            let file = current_task.open_resolved_namespace_node(
                file.name.clone(),
                open_flags,
                FileMode::default(),
                DirectoryMode::MustBeDirectory,
                CreationStatus::Existed,
            )?;
            Ok(StarnixNodeConnection::from_opened_file(
                &current_task.kernel(),
                file,
                credentials,
                stats,
            ))
        })
    }

    /// Implementation of `vfs::directory::entry_container::Directory::read_dirents`.
    async fn directory_read_dirents(
        &self,
        pos: &directory::traversal_position::TraversalPosition,
        sink: Box<dyn directory::dirents_sink::Sink>,
    ) -> Result<
        (
            directory::traversal_position::TraversalPosition,
            Box<dyn directory::dirents_sink::Sealed>,
        ),
        Errno,
    > {
        let pos = pos.clone();
        self.spawn_task_async(async move |current_task, file| {
            struct DirentSinkAdapter<'a> {
                sink: Option<directory::dirents_sink::AppendResult>,
                offset: &'a mut off_t,
            }
            impl<'a> DirentSinkAdapter<'a> {
                fn is_sealed(&self) -> bool {
                    matches!(self.sink, Some(directory::dirents_sink::AppendResult::Sealed(_)))
                }

                fn append(
                    &mut self,
                    entry: &directory::entry::EntryInfo,
                    name: &str,
                ) -> Result<(), Errno> {
                    // We must take `self.sink` here because the Fuchsia VFS `Sink::append` method
                    // (called on the inner sink below) consumes the sink by value.
                    let sink = self.sink.take();
                    match sink {
                        s @ Some(directory::dirents_sink::AppendResult::Sealed(_)) => {
                            self.sink = s;
                            error!(ENOSPC)
                        }
                        Some(directory::dirents_sink::AppendResult::Ok(sink)) => {
                            self.sink = Some(sink.append(entry, name));
                            if self.is_sealed() {
                                // The sink is sealed and the entry did not fit.
                                //
                                // This function is called by `readdir` to iterate through directory
                                // entries and stops when all entries have been read or if this
                                // returns an error. By returning `ENOSPC` here, the `readdir`
                                // loop will halt before it advances to the next entry. This ensures
                                // that the entry that failed to fit is not skipped, and will be
                                // the first one processed when the client resumes reading.
                                error!(ENOSPC)
                            } else {
                                Ok(())
                            }
                        }
                        None => error!(ENOTSUP),
                    }
                }
            }
            impl<'a> DirentSink for DirentSinkAdapter<'a> {
                fn add(
                    &mut self,
                    inode_num: ino_t,
                    offset: off_t,
                    entry_type: DirectoryEntryType,
                    name: &FsStr,
                ) -> Result<(), Errno> {
                    // Ignore ..
                    if name != ".." {
                        // Ignore entries with unknown types.
                        if let Some(dirent_type) =
                            fio::DirentType::from_primitive(entry_type.bits())
                        {
                            let entry_info =
                                directory::entry::EntryInfo::new(inode_num, dirent_type);
                            self.append(&entry_info, &String::from_utf8_lossy(name))?
                        }
                    }
                    *self.offset = offset;
                    Ok(())
                }
                fn offset(&self) -> off_t {
                    *self.offset
                }
            }
            let offset = match pos {
                directory::traversal_position::TraversalPosition::Start => 0,
                directory::traversal_position::TraversalPosition::Index(v) => v as i64,
                directory::traversal_position::TraversalPosition::End => {
                    return Ok((
                        directory::traversal_position::TraversalPosition::End,
                        sink.seal(),
                    ));
                }
                _ => return error!(EINVAL),
            };
            if file.offset.read() != offset {
                file.seek(current_task, SeekTarget::Set(offset))?;
            }
            let mut file_offset = file.offset.copy();
            let sink_result = {
                let mut dirent_sink = DirentSinkAdapter {
                    sink: Some(directory::dirents_sink::AppendResult::Ok(sink)),
                    offset: &mut *file_offset,
                };
                match file.readdir(current_task, &mut dirent_sink) {
                    Ok(()) => {}
                    Err(err) if err == ENOSPC => {
                        // We caught ENOSPC. We must distinguish between:
                        // 1. ENOSPC sent when sink is sealed: This is expected when the buffer
                        //    fills up. We ignore the error and return the partial results.
                        // 2. A genuine filesystem error (sink is NOT sealed): This is a real
                        //    failure, so we must propagate it.
                        if !dirent_sink.is_sealed() {
                            return Err(err);
                        }
                    }
                    Err(err) => return Err(err),
                }
                dirent_sink.sink
            };
            let ret = match sink_result {
                Some(directory::dirents_sink::AppendResult::Sealed(seal)) => Ok((
                    directory::traversal_position::TraversalPosition::Index(*file_offset as u64),
                    seal,
                )),
                Some(directory::dirents_sink::AppendResult::Ok(sink)) => {
                    Ok((directory::traversal_position::TraversalPosition::End, sink.seal()))
                }
                None => error!(ENOTSUP),
            };
            file_offset.update();
            ret
        })
        .await
    }

    /// Validates `flags` and synchronously enqueues the Starnix open/reopen work onto
    /// `self.work_sender`, returning a receiver for the opened `StarnixNodeConnection`.
    fn start_directory_entry_open(
        &self,
        flags: fio::Flags,
        path: path::Path,
    ) -> Result<futures::channel::oneshot::Receiver<Result<Arc<Self>, zx::Status>>, zx::Status>
    {
        debug_assert_eq!(self.kind, NodeKind::Directory);

        let creation_mode = flags.creation_mode();
        match creation_mode {
            vfs::CreationMode::UnnamedTemporary | vfs::CreationMode::UnlinkableUnnamedTemporary => {
                if !flags.intersects(fio::Flags::PROTOCOL_FILE) {
                    return Err(zx::Status::NOT_SUPPORTED);
                }
                if !flags.rights().unwrap_or_default().contains(fio::Operations::WRITE_BYTES) {
                    return Err(zx::Status::INVALID_ARGS);
                }
                try_file_open_flags(flags)?;
            }
            vfs::CreationMode::Never => {
                if path.is_empty() {
                    // Reject invalid directory flags synchronously before enqueueing the reopen.
                    return Ok(self.start_reopen(try_directory_open_flags(flags)?)?);
                }
                if try_file_open_flags(flags) == Err(zx::Status::INVALID_ARGS) {
                    return Err(zx::Status::INVALID_ARGS);
                }
            }
            vfs::CreationMode::Always | vfs::CreationMode::AllowExisting => {
                // Match `BaseConnection::handle_open`: creating an object requires specifying
                // exactly one protocol, and only directory or file objects can be created.
                let protocol = flags & fio::MASK_KNOWN_PROTOCOLS;
                let is_dir = match protocol {
                    fio::Flags::PROTOCOL_DIRECTORY => true,
                    fio::Flags::PROTOCOL_FILE => false,
                    _ if protocol.bits().count_ones() != 1 => {
                        return Err(zx::Status::INVALID_ARGS);
                    }
                    _ => return Err(zx::Status::NOT_SUPPORTED),
                };
                if path.is_empty() {
                    if creation_mode == vfs::CreationMode::Always {
                        return Err(zx::Status::ALREADY_EXISTS);
                    }
                    // Reject invalid directory flags synchronously before enqueueing the reopen.
                    return Ok(self.start_reopen(try_directory_open_flags(flags)?)?);
                }
                if is_dir {
                    try_directory_open_flags(flags)?;
                } else {
                    try_file_open_flags(flags)?;
                }
            }
        }

        // Enqueue opening a path under the current directory synchronously onto `self.work_sender`.
        let credentials = self.credentials.clone();
        let stats = self.stats.clone();
        Ok(self.enqueue_task(async move |current_task, file| {
            let opened = open_child_for_directory(current_task, file, path, flags)?;
            Ok(StarnixNodeConnection::from_opened_file(
                &current_task.kernel(),
                opened,
                credentials,
                stats,
            ))
        })?)
    }

    async fn finish_directory_entry_open(
        receiver: futures::channel::oneshot::Receiver<Result<Arc<Self>, zx::Status>>,
        scope: execution_scope::ExecutionScope,
        flags: fio::Flags,
        object_request: ObjectRequestRef<'_>,
    ) -> Result<(), zx::Status> {
        let starnix_file = receiver.await.map_err(|_| zx::Status::IO)??;
        starnix_file.create_connection(scope, flags, object_request).await
    }

    async fn get_attributes(
        &self,
        requested_attributes: fio::NodeAttributesQuery,
    ) -> Result<fio::NodeAttributes2, Errno> {
        self.spawn_task_async(async move |current_task, file| {
            security::check_fs_node_getattr_access(current_task, file.node())?;
            let info = file.node().fetch_and_refresh_info(current_task)?;

            // This cast is necessary depending on the architecture.
            #[allow(clippy::unnecessary_cast)]
            let link_count = info.link_count as u64;

            let (protocols, abilities) = if info.mode.is_dir() {
                (
                    fio::NodeProtocolKinds::DIRECTORY,
                    fio::Operations::GET_ATTRIBUTES
                        | fio::Operations::UPDATE_ATTRIBUTES
                        | fio::Operations::ENUMERATE
                        | fio::Operations::TRAVERSE
                        | fio::Operations::MODIFY_DIRECTORY,
                )
            } else if info.mode.is_lnk() {
                (fio::NodeProtocolKinds::SYMLINK, fio::Operations::GET_ATTRIBUTES)
            } else {
                (
                    fio::NodeProtocolKinds::FILE,
                    fio::Operations::GET_ATTRIBUTES
                        | fio::Operations::UPDATE_ATTRIBUTES
                        | fio::Operations::READ_BYTES
                        | fio::Operations::WRITE_BYTES,
                )
            };

            Ok(attributes!(
                requested_attributes,
                Mutable {
                    modification_time: u64::try_from(info.time_modify.into_nanos()).unwrap_or(0),
                    access_time: u64::try_from(info.time_access.into_nanos()).unwrap_or(0),
                    mode: info.mode.bits(),
                    uid: info.uid,
                    gid: info.gid,
                    rdev: info.rdev.bits(),
                },
                Immutable {
                    protocols: protocols,
                    abilities: abilities,
                    content_size: info.size as u64,
                    storage_size: info.storage_size() as u64,
                    link_count: link_count,
                    id: file.node().ino,
                    change_time: u64::try_from(info.time_status_change.into_nanos()).unwrap_or(0),
                }
            ))
        })
        .await
    }

    async fn update_attributes(
        &self,
        mut attributes: fio::MutableNodeAttributes,
    ) -> Result<(), Errno> {
        self.spawn_task_async(async move |current_task, file| {
            let modification_time = attributes.modification_time.take();
            let access_time = attributes.access_time.take();
            let mode = attributes.mode.take();
            let uid = attributes.uid.take();
            let gid = attributes.gid.take();

            if attributes != fio::MutableNodeAttributes::default() {
                return error!(ENOTSUP);
            }

            let parse_timestamp = |time: Option<u64>| -> Result<Option<UtcInstant>, Errno> {
                time.map(|t| i64::try_from(t).map(UtcInstant::from_nanos))
                    .transpose()
                    .map_err(|_| errno!(EINVAL))
            };
            let atime = parse_timestamp(access_time)?;
            let mtime = parse_timestamp(modification_time)?;

            let validated_mode = if let Some(raw_mode) = mode {
                let requested_mode = FileMode::from_bits(raw_mode);
                if (requested_mode & !(FileMode::IFMT | FileMode::PERMISSIONS)) != FileMode::EMPTY {
                    return error!(EINVAL);
                }
                let requested_fmt = requested_mode.fmt();
                if requested_fmt != FileMode::EMPTY && requested_fmt != file.node().file_type() {
                    return error!(EINVAL);
                }
                Some(requested_mode & FileMode::PERMISSIONS)
            } else {
                None
            };

            file.node().set_attributes(
                current_task,
                &file.name.mount,
                FsNodeAttributesUpdate {
                    owner: uid,
                    group: gid,
                    mode: validated_mode,
                    atime,
                    mtime,
                },
            )?;

            let both_times = access_time.is_some() && modification_time.is_some();
            if uid.is_some() || gid.is_some() || validated_mode.is_some() || both_times {
                file.name.entry.notify_ignoring_excl_unlink(InotifyMask::ATTRIB);
            }
            if !both_times {
                if access_time.is_some() {
                    file.name.entry.notify_ignoring_excl_unlink(InotifyMask::ACCESS);
                } else if modification_time.is_some() {
                    file.name.entry.notify_ignoring_excl_unlink(InotifyMask::MODIFY);
                }
            }

            Ok(())
        })
        .await
    }
}

impl vfs::node::Node for StarnixNodeConnection {
    async fn get_attributes(
        &self,
        requested_attributes: fio::NodeAttributesQuery,
    ) -> Result<fio::NodeAttributes2, zx::Status> {
        Ok(StarnixNodeConnection::get_attributes(self, requested_attributes).await?)
    }
}

impl directory::entry::GetEntryInfo for StarnixNodeConnection {
    fn entry_info(&self) -> directory::entry::EntryInfo {
        directory::entry::EntryInfo::new(0, self.kind.dirent_type())
    }
}

impl symlink::Symlink for StarnixNodeConnection {
    async fn read_target(&self) -> Result<Vec<u8>, zx::Status> {
        Ok(self
            .spawn_task_async(async move |current_task, file| {
                let target = match file.name.readlink(current_task)? {
                    SymlinkTarget::Path(path) => path,
                    SymlinkTarget::Node(node) => node.path(&current_task.fs()),
                };
                // Return `BAD_PATH` cleanly rather than failing FIDL encoding on oversized targets.
                if target.len() > fio::MAX_PATH_LENGTH as usize {
                    return error!(ENAMETOOLONG);
                }
                Ok(target.into())
            })
            .await?)
    }
}

impl directory::entry_container::Directory for StarnixNodeConnection {
    fn open(
        self: Arc<Self>,
        scope: execution_scope::ExecutionScope,
        path: path::Path,
        flags: fio::Flags,
        object_request: ObjectRequestRef<'_>,
    ) -> Result<(), zx::Status> {
        // Enqueue the Starnix open/reopen work synchronously onto `self.work_sender` before
        // spawning the async continuation so pipelined mutations on this handle (for example after
        // `Clone`, which calls synchronous `Directory::open`) cannot overtake the open.
        let receiver = self.start_directory_entry_open(flags, path)?;
        scope.clone().spawn(object_request.take().handle_async(async move |object_request| {
            Self::finish_directory_entry_open(receiver, scope, flags, object_request).await
        }));
        Ok(())
    }

    async fn open_async(
        self: Arc<Self>,
        scope: execution_scope::ExecutionScope,
        path: path::Path,
        flags: fio::Flags,
        object_request: ObjectRequestRef<'_>,
    ) -> Result<(), zx::Status> {
        let receiver = self.start_directory_entry_open(flags, path)?;
        Self::finish_directory_entry_open(receiver, scope, flags, object_request).await
    }

    async fn read_dirents(
        &self,
        pos: &directory::traversal_position::TraversalPosition,
        sink: Box<dyn directory::dirents_sink::Sink>,
    ) -> Result<
        (
            directory::traversal_position::TraversalPosition,
            Box<dyn directory::dirents_sink::Sealed>,
        ),
        zx::Status,
    > {
        StarnixNodeConnection::directory_read_dirents(self, pos, sink).await.map_err(Errno::into)
    }
    fn register_watcher(
        self: Arc<Self>,
        _scope: execution_scope::ExecutionScope,
        _mask: fio::WatchMask,
        _watcher: directory::entry_container::DirectoryWatcher,
    ) -> Result<(), zx::Status> {
        track_stub!(TODO("https://fxbug.dev/322875605"), "register directory watcher");
        Ok(())
    }
    fn unregister_watcher(self: Arc<Self>, _key: usize) {}
}

impl directory::entry_container::MutableDirectory for StarnixNodeConnection {
    async fn update_attributes(
        &self,
        attributes: fio::MutableNodeAttributes,
    ) -> Result<(), zx::Status> {
        Ok(StarnixNodeConnection::update_attributes(self, attributes).await?)
    }
    async fn unlink(
        self: Arc<Self>,
        name: &str,
        must_be_directory: bool,
    ) -> Result<(), zx::Status> {
        let name = FsString::from(name.to_owned());
        self.spawn_task_async(async move |current_task, file| {
            let kind =
                if must_be_directory { UnlinkKind::Directory } else { UnlinkKind::NonDirectory };
            file.name.entry.unlink(
                current_task,
                &file.name.mount,
                name.as_ref(),
                kind,
                DirectoryMode::AllowAny,
            )
        })
        .await?;
        Ok(())
    }
    async fn sync(&self) -> Result<(), zx::Status> {
        Ok(self
            .spawn_task_async(async move |current_task, file| {
                // Connections without `PERM_ENUMERATE` are backed by an `O_PATH` `FileObject`
                // whose `FileOps::sync` is a no-op, while `fuchsia.io/Node.Sync` requires no
                // rights, so sync the node directly. Otherwise forward through `FileOps::sync`
                // so per-open-file directory sync (e.g. remote directories, FUSE fsyncdir) runs.
                if file.flags().contains(OpenFlags::PATH) {
                    file.node().ops().sync(file.node(), current_task)
                } else {
                    file.sync(current_task)
                }
            })
            .await?)
    }
    fn rename(
        self: Arc<Self>,
        src_dir: Arc<dyn directory::entry_container::MutableDirectory>,
        src_name: path::Path,
        dst_name: path::Path,
    ) -> BoxFuture<'static, Result<(), zx::Status>> {
        let this = self.clone();
        Box::pin(async move {
            Ok(self
                .spawn_task_async(async move |current_task, file| {
                    let src_dir = src_dir
                        .into_any()
                        .downcast::<StarnixNodeConnection>()
                        .map_err(|_| errno!(EXDEV))?;
                    let (dst_node, dst_name) = lookup_parent(current_task, &file, dst_name)?;
                    let (src_node, src_name) = if Arc::ptr_eq(&src_dir, &this) {
                        lookup_parent(current_task, &file, src_name)?
                    } else {
                        src_dir.lookup_parent(src_name)?
                    };
                    NamespaceNode::rename(
                        current_task,
                        &src_node,
                        src_name.as_ref(),
                        &dst_node,
                        dst_name.as_ref(),
                        RenameFlags::empty(),
                    )
                })
                .await?)
        })
    }
}

impl file::File for StarnixNodeConnection {
    fn readable(&self) -> bool {
        self.can_read
    }
    fn writable(&self) -> bool {
        self.can_write
    }
    async fn open_file(&self, options: &file::FileOptions) -> Result<(), zx::Status> {
        if options.rights.contains(fio::Operations::UPDATE_ATTRIBUTES) && !self.can_write {
            return Err(zx::Status::ACCESS_DENIED);
        }
        Ok(())
    }
    async fn truncate(&self, length: u64) -> Result<(), zx::Status> {
        Ok(self
            .spawn_task_async(async move |current_task, file| {
                // `ftruncate` checks fewer permissions than `file.name.truncate`, which is what we
                // want.
                file.ftruncate(current_task, length)
            })
            .await?)
    }
    async fn get_backing_memory(&self, flags: fio::VmoFlags) -> Result<zx::Vmo, zx::Status> {
        Ok(self
            .spawn_task_async(async move |current_task, file| {
                (|| {
                    let mut prot_flags = ProtectionFlags::empty();
                    if flags.contains(fio::VmoFlags::READ) {
                        prot_flags |= ProtectionFlags::READ;
                    }
                    if flags.contains(fio::VmoFlags::WRITE)
                        && !flags.contains(fio::VmoFlags::PRIVATE_CLONE)
                    {
                        prot_flags |= ProtectionFlags::WRITE;
                    }
                    if flags.contains(fio::VmoFlags::EXECUTE) {
                        prot_flags |= ProtectionFlags::EXEC;
                    }
                    let memory = file.get_memory(current_task, None, prot_flags)?;
                    let vmo = memory.as_vmo().ok_or(zx::Status::NOT_SUPPORTED)?;
                    if flags.contains(fio::VmoFlags::PRIVATE_CLONE) {
                        let size = vmo.get_size()?;
                        let mut child_options = zx::VmoChildOptions::SNAPSHOT_AT_LEAST_ON_WRITE;
                        if !flags.contains(fio::VmoFlags::WRITE) {
                            child_options |= zx::VmoChildOptions::NO_WRITE;
                        }
                        let child = vmo.create_child(child_options, 0, size)?;
                        if !flags.contains(fio::VmoFlags::READ) {
                            let rights = child.basic_info()?.rights - zx::Rights::READ;
                            child.replace_handle(rights)
                        } else {
                            Ok(child)
                        }
                    } else {
                        let mut rights = memory.get_rights();
                        if !flags.contains(fio::VmoFlags::READ) {
                            rights.remove(zx::Rights::READ);
                        }
                        if !flags.contains(fio::VmoFlags::WRITE) {
                            rights.remove(zx::Rights::WRITE | zx::Rights::RESIZE);
                        }
                        vmo.duplicate_handle(rights)
                    }
                })()
                .map_err(|e| from_status_like_fdio!(e))
            })
            .await?)
    }

    async fn get_size(&self) -> Result<u64, zx::Status> {
        Ok(self
            .spawn_task_async(async move |current_task, file| {
                Ok(file.node().get_size(current_task)? as u64)
            })
            .await?)
    }
    async fn update_attributes(
        &self,
        attributes: fio::MutableNodeAttributes,
    ) -> Result<(), zx::Status> {
        Ok(StarnixNodeConnection::update_attributes(self, attributes).await?)
    }
    async fn sync(&self, _mode: file::SyncMode) -> Result<(), zx::Status> {
        Ok(())
    }
}

impl file::RawFileIoConnection for StarnixNodeConnection {
    async fn read(&self, count: u64) -> Result<Vec<u8>, zx::Status> {
        self.stats.reads.fetch_add(1, Ordering::Relaxed);
        let data: Vec<u8> = self
            .spawn_task_async(async move |current_task, file| {
                let mut data = VecOutputBuffer::new(count as usize);
                file.read(current_task, &mut data)?;
                Ok(data.into())
            })
            .await?;
        self.stats.read_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok(data)
    }

    async fn read_at(&self, offset: u64, count: u64) -> Result<Vec<u8>, zx::Status> {
        self.stats.reads.fetch_add(1, Ordering::Relaxed);
        let data: Vec<u8> = self
            .spawn_task_async(async move |current_task, file| {
                let mut data = VecOutputBuffer::new(count as usize);
                file.read_at(current_task, offset as usize, &mut data)?;
                Ok(data.into())
            })
            .await?;
        self.stats.read_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok(data)
    }

    async fn write(&self, content: &[u8]) -> Result<u64, zx::Status> {
        self.stats.writes.fetch_add(1, Ordering::Relaxed);
        let mut data = VecInputBuffer::new(content);
        let written = self
            .spawn_task_async(async move |current_task, file| {
                let written = file.write(current_task, &mut data)?;
                Ok(written as u64)
            })
            .await?;
        self.stats.write_bytes.fetch_add(written, Ordering::Relaxed);
        Ok(written)
    }

    async fn write_at(&self, offset: u64, content: &[u8]) -> Result<u64, zx::Status> {
        self.stats.writes.fetch_add(1, Ordering::Relaxed);
        let mut data = VecInputBuffer::new(content);
        let written = self
            .spawn_task_async(async move |current_task, file| {
                let written = file.write_at(current_task, offset as usize, &mut data)?;
                Ok(written as u64)
            })
            .await?;
        self.stats.write_bytes.fetch_add(written as u64, Ordering::Relaxed);
        Ok(written)
    }

    async fn seek(&self, offset: i64, origin: fio::SeekOrigin) -> Result<u64, zx::Status> {
        let target = match origin {
            fio::SeekOrigin::Start => SeekTarget::Set(offset),
            fio::SeekOrigin::Current => SeekTarget::Cur(offset),
            fio::SeekOrigin::End => SeekTarget::End(offset),
        };
        Ok(self
            .spawn_task_async(async move |current_task, file| {
                let seek_result = file.seek(current_task, target)?;
                Ok(seek_result as u64)
            })
            .await?)
    }

    fn set_flags(&self, flags: fio::Flags) -> Result<(), zx::Status> {
        // Called on the connection via `fcntl(FSETFL, ...)`. fuchsia.io only supports `O_APPEND`
        // right now, and does not have equivalents for the following flags:
        //  - `O_ASYNC`
        //  - `O_DIRECT`
        //  - `O_NOATIME` (only allowed if caller's EUID is same as the file's UID)
        //  - `O_NONBLOCK`
        const SETTABLE_FLAGS_MASK: OpenFlags = OpenFlags::APPEND;
        let flags = if flags.contains(fio::Flags::FILE_APPEND) {
            OpenFlags::APPEND
        } else {
            OpenFlags::empty()
        };
        Ok(self.spawn_task(async move |_, file| {
            file.update_file_flags(flags, SETTABLE_FLAGS_MASK);
            Ok(())
        })?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::tmpfs::TmpFs;
    use crate::signals::{SignalInfo, send_standard_signal};
    use crate::task::{Task, TaskFlags, TaskStateCode};
    use crate::testing::*;
    use crate::vfs::buffers::{InputBuffer, OutputBuffer};
    use crate::vfs::fs_node::DEFAULT_BYTES_PER_BLOCK;
    use crate::vfs::inotify_hook::{InotifyWatchers, NotifyHook};
    use crate::vfs::pipe::new_pipe;
    use crate::vfs::{
        AppendLockWriteGuard, CallbackSymlinkNode, CheckAccessReason, DirEntry, FileOps, FsNode,
        FsNodeAttrFlags, FsNodeHandle, FsNodeInfo, FsNodeOps, FsString, MemoryDirectoryFile,
        MemoryRegularNode, MountInfo, Namespace, StatxFlags, WdNumber, WhatToMount, XattrOp,
        fs_node_impl_dir_readonly, fs_node_impl_dir_readonly_ops, fs_node_impl_not_dir, new_memfd,
    };
    use crate::{
        fileops_impl_dataless, fileops_impl_directory, fileops_impl_nonseekable,
        fileops_impl_noop_sync, fileops_impl_seekable, fileops_impl_unbounded_seek,
    };
    use fidl::endpoints::{DiscoverableProtocolMarker as _, Proxy as _};
    use starnix_sync::{
        DynamicLockDepRwLock, InterruptibleEvent, LockDepReadGuard, WriteProofToken,
    };
    use starnix_uapi::arc_key::WeakKey;
    use starnix_uapi::auth::{
        CAP_CHOWN, CAP_FOWNER, CAP_FSETID, CAP_NET_RAW, Capabilities, Credentials, FsCred,
    };
    use starnix_uapi::mount_flags::MountpointFlags;
    use starnix_uapi::seal_flags::SealFlags;
    use starnix_uapi::signals::{SIGPIPE, SigSet};
    use starnix_uapi::{
        VFS_CAP_FLAGS_EFFECTIVE, VFS_CAP_REVISION_2, XATTR_NAME_CAPS, uapi, vfs_cap_data,
        vfs_cap_data__bindgen_ty_1,
    };
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize};
    use std::sync::mpsc::sync_channel;
    use syncio::{Zxio, ZxioOpenOptions, zxio_node_attr_has_t};
    use zerocopy::IntoBytes;

    fn assert_directory_content(zxio: &Zxio, content: &[&[u8]]) {
        let expected = content.iter().map(|&x| FsString::from(x)).collect::<HashSet<_>>();
        let mut iterator = zxio.create_dirent_iterator().expect("iterator");
        iterator.rewind().expect("iterator");
        let found =
            iterator.map(|x| x.as_ref().expect("dirent").name.clone()).collect::<HashSet<_>>();
        assert_eq!(found, expected);
    }

    fn serve_writable_dir(
        current_task: &CurrentTask,
        file: &FileObject,
        credentials: Arc<Credentials>,
    ) -> (ClientEnd<fio::NodeMarker>, execution_scope::ExecutionScope) {
        let (client_end, server_end) = fidl::endpoints::create_endpoints::<fio::NodeMarker>();
        let scope = serve_file_at_with_flags(
            server_end,
            current_task,
            file,
            credentials,
            fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE | fio::PERM_WRITABLE,
        )
        .expect("serve_file_at_with_flags");
        (client_end, scope)
    }

    #[::fuchsia::test]
    async fn access_file_system() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);

            let file = &fs.root().open_anonymous(current_task, OpenFlags::RDONLY).expect("open");
            let (root_handle, scope) = serve_writable_dir(current_task, file, Credentials::root());

            // Capture information from the filesystem in the main thread. The filesystem must not be
            // transferred to the other thread.
            let root_ino = fs.root().node.ino;
            let foo_id = std::thread::spawn(move || {
                let root_zxio = Zxio::create(root_handle.into_channel().into()).expect("create");

                assert_directory_content(&root_zxio, &[b"."]);
                // Check that one can reiterate from the start.
                assert_directory_content(&root_zxio, &[b"."]);

                let attrs = root_zxio
                    .attr_get(zxio_node_attr_has_t { id: true, ..Default::default() })
                    .expect("attr_get");
                assert_eq!(attrs.id, root_ino);

                let mut attrs = syncio::zxio_node_attributes_t::default();
                attrs.has.access_time = true;
                attrs.has.modification_time = true;
                attrs.access_time = 21;
                attrs.modification_time = 42;
                root_zxio.attr_set(&attrs).expect("attr_set");
                let attrs = root_zxio
                    .attr_get(zxio_node_attr_has_t {
                        creation_time: true,
                        access_time: true,
                        modification_time: true,
                        change_time: true,
                        ..Default::default()
                    })
                    .expect("attr_get");
                assert!(!attrs.has.creation_time);
                assert!(attrs.has.access_time);
                assert!(attrs.has.modification_time);
                assert!(attrs.has.change_time);
                assert_eq!(attrs.access_time, 21);
                assert_eq!(attrs.modification_time, 42);

                assert_eq!(
                    root_zxio
                        .open("foo", fio::PERM_READABLE | fio::PERM_WRITABLE, Default::default())
                        .expect_err("open"),
                    zx::Status::NOT_FOUND
                );
                let foo_zxio = root_zxio
                    .open(
                        "foo",
                        fio::PERM_READABLE
                            | fio::PERM_WRITABLE
                            | fio::Flags::FLAG_MAYBE_CREATE
                            | fio::Flags::PROTOCOL_FILE,
                        Default::default(),
                    )
                    .expect("zxio_open");
                assert_directory_content(&root_zxio, &[b".", b"foo"]);

                assert_eq!(foo_zxio.write(b"hello").expect("write"), 5);
                assert_eq!(foo_zxio.write_at(2, b"ch").expect("write_at"), 2);
                let mut buffer = [0; 7];
                assert_eq!(foo_zxio.read_at(2, &mut buffer).expect("read_at"), 3);
                assert_eq!(&buffer[..3], b"cho");
                assert_eq!(foo_zxio.seek(syncio::SeekOrigin::Start, 0).expect("seek"), 0);
                assert_eq!(foo_zxio.read(&mut buffer).expect("read"), 5);
                assert_eq!(&buffer[..5], b"hecho");

                let attrs = foo_zxio
                    .attr_get(zxio_node_attr_has_t { id: true, ..Default::default() })
                    .expect("attr_get");
                let foo_id = attrs.id;
                assert_ne!(foo_id, root_ino);

                let mut attrs = syncio::zxio_node_attributes_t::default();
                attrs.has.access_time = true;
                attrs.has.modification_time = true;
                attrs.access_time = 21;
                attrs.modification_time = 42;
                foo_zxio.attr_set(&attrs).expect("attr_set");
                let attrs = foo_zxio
                    .attr_get(zxio_node_attr_has_t {
                        creation_time: true,
                        access_time: true,
                        modification_time: true,
                        change_time: true,
                        ..Default::default()
                    })
                    .expect("attr_get");
                assert!(!attrs.has.creation_time);
                assert!(attrs.has.access_time);
                assert!(attrs.has.modification_time);
                assert!(attrs.has.change_time);
                assert_eq!(attrs.access_time, 21);
                assert_eq!(attrs.modification_time, 42);

                assert_eq!(
                    root_zxio
                        .open(
                            "bar/baz",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::FLAG_MAYBE_CREATE
                                | fio::PERM_READABLE
                                | fio::PERM_WRITABLE,
                            Default::default(),
                        )
                        .expect_err("open"),
                    zx::Status::NOT_FOUND
                );

                let bar_zxio = root_zxio
                    .open(
                        "bar",
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::FLAG_MAYBE_CREATE
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE,
                        Default::default(),
                    )
                    .expect("open");
                let baz_zxio = root_zxio
                    .open(
                        "bar/baz",
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::FLAG_MAYBE_CREATE
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE,
                        Default::default(),
                    )
                    .expect("open");
                assert_directory_content(&root_zxio, &[b".", b"foo", b"bar"]);
                assert_directory_content(&bar_zxio, &[b".", b"baz"]);

                bar_zxio.rename("baz", &root_zxio, "quz").expect("rename");
                assert_directory_content(&bar_zxio, &[b"."]);
                assert_directory_content(&root_zxio, &[b".", b"foo", b"bar", b"quz"]);
                assert_directory_content(&baz_zxio, &[b"."]);
                foo_id
            })
            .join()
            .expect("join");
            let foo_entry = fs
                .root()
                .component_lookup(current_task, &MountInfo::detached(), "foo".into())
                .expect("lookup foo");
            assert_eq!(foo_id, foo_entry.node.ino);
            std::mem::drop(foo_entry);
            scope.shutdown();
            scope.wait().await;
            // This ensures fs cannot be captures in the thread.
            std::mem::drop(fs);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn serve_file_strips_trunc() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let file_node = root
                .create_node(
                    current_task,
                    b"test".into(),
                    FileMode::IFREG | FileMode::ALLOW_ALL,
                    DeviceId::NONE,
                )
                .expect("create_node");

            let file =
                file_node.open(current_task, OpenAccessCheck::skip(OpenFlags::RDWR)).expect("open");
            file.write(current_task, &mut VecInputBuffer::new(b"hello")).expect("write");

            // Reopen with O_TRUNC.
            let file_to_serve = current_task
                .open_namespace_node_at(
                    root,
                    b"test".into(),
                    OpenAccessCheck::skip(OpenFlags::RDWR | OpenFlags::TRUNC),
                    FileMode::default(),
                    ResolveFlags::default(),
                )
                .expect("open O_TRUNC");

            // Ensure it IS truncated by the open.
            assert_eq!(file_to_serve.node().fetch_and_refresh_info(current_task).unwrap().size, 0);

            // Write something so we can check if it gets truncated again.
            file_to_serve
                .write(current_task, &mut VecInputBuffer::new(b"world"))
                .expect("write world");
            assert_eq!(file_to_serve.node().info().size, 5);

            let (client_end, scope) =
                serve_file(current_task, &file_to_serve, Credentials::root()).expect("serve");

            fuchsia_async::unblock(|| {
                let zxio = Zxio::create(client_end.into_channel().into()).expect("create");
                let mut attr = syncio::zxio_node_attributes_t::default();
                attr.has.content_size = true;
                let attr = zxio.attr_get(attr.has).expect("attr_get");
                // If O_TRUNC was not stripped, the size would be 0 here.
                assert_eq!(attr.content_size, 5);
            })
            .await;

            scope.shutdown();
            scope.wait().await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn truncate_checks_fd_permissions() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let file_node = root
                .create_node(
                    current_task,
                    "test".into(),
                    FileMode::IFREG | FileMode::IRWXU,
                    DeviceId::NONE,
                )
                .expect("create_node");

            let file =
                file_node.open(current_task, OpenAccessCheck::skip(OpenFlags::RDWR)).expect("open");
            file.write(current_task, &mut VecInputBuffer::new(b"hello")).expect("write");

            // Serve the file as different user.
            let (client_end, scope) = serve_file(
                current_task,
                &file,
                Arc::new(Credentials {
                    fsuid: 2000,
                    cap_effective: Capabilities::empty(),
                    ..Credentials::clone(&current_task.current_creds())
                }),
            )
            .expect("serve");

            fuchsia_async::unblock(move || {
                let zxio = Zxio::create(client_end.into_channel().into()).expect("create");
                // truncate should succeed because the FD is open for writing, even though the file
                // is being served with a different user.
                zxio.truncate(2).expect("truncate");

                let mut attr = syncio::zxio_node_attributes_t::default();
                attr.has.content_size = true;
                let attr = zxio.attr_get(attr.has).expect("attr_get");
                assert_eq!(attr.content_size, 2);
            })
            .await;

            scope.shutdown();
            scope.wait().await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn open() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);

            let file = &fs
                .root()
                .open_anonymous(current_task, OpenFlags::RDONLY)
                .expect("open_anonymous failed");
            let (root_handle, scope) = serve_writable_dir(current_task, file, Credentials::root());

            std::thread::spawn(move || {
                let root_zxio =
                    Zxio::create(root_handle.into_channel().into()).expect("zxio create failed");

                assert_directory_content(&root_zxio, &[b"."]);
                assert_eq!(
                    root_zxio
                        .open(
                            "foo",
                            fio::PERM_READABLE | fio::PERM_WRITABLE,
                            ZxioOpenOptions::default()
                        )
                        .expect_err("open3 passed unexpectedly"),
                    zx::Status::NOT_FOUND
                );
                root_zxio
                    .open(
                        "foo",
                        fio::Flags::PROTOCOL_FILE
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE
                            | fio::Flags::FLAG_MUST_CREATE,
                        ZxioOpenOptions::default(),
                    )
                    .expect("open3 failed");
                assert_directory_content(&root_zxio, &[b".", b"foo"]);

                assert_eq!(
                    root_zxio
                        .open(
                            "bar/baz",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::PERM_READABLE
                                | fio::PERM_WRITABLE
                                | fio::Flags::FLAG_MUST_CREATE,
                            ZxioOpenOptions::default()
                        )
                        .expect_err("open3 passed unexpectedly"),
                    zx::Status::NOT_FOUND
                );
                let bar_zxio = root_zxio
                    .open(
                        "bar",
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE
                            | fio::Flags::FLAG_MUST_CREATE,
                        ZxioOpenOptions::default(),
                    )
                    .expect("open3 failed");
                root_zxio
                    .open(
                        "bar/baz",
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE
                            | fio::Flags::FLAG_MUST_CREATE,
                        ZxioOpenOptions::default(),
                    )
                    .expect("open3 failed");
                assert_directory_content(&root_zxio, &[b".", b"foo", b"bar"]);
                assert_directory_content(&bar_zxio, &[b".", b"baz"]);
            })
            .join()
            .expect("join");
            scope.shutdown();
            scope.wait().await;

            // This ensures fs cannot be captured in the thread.
            std::mem::drop(fs);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn use_credentials() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);

            let file = &fs
                .root()
                .open_anonymous(current_task, OpenFlags::RDONLY)
                .expect("open_anonymous failed");
            // Create a file as root.
            let ns = Namespace::new(fs);
            ns.root()
                .create_node(
                    current_task,
                    "test".into(),
                    FileMode::from_bits(0o600) | FileMode::IFREG,
                    DeviceId::NONE,
                )
                .expect("create_node failed");

            let mut creds = Credentials::with_ids(0, 0);
            creds.fsuid = 1;
            creds.cap_effective = Capabilities::empty();

            let (root_handle, scope) = serve_writable_dir(current_task, file, creds.into());

            std::thread::spawn(move || {
                let root_zxio =
                    Zxio::create(root_handle.into_channel().into()).expect("zxio create failed");

                assert_directory_content(&root_zxio, &[b".", b"test"]);
                assert_eq!(
                    root_zxio
                        .open(
                            "test",
                            fio::PERM_READABLE | fio::PERM_WRITABLE,
                            ZxioOpenOptions::default()
                        )
                        .expect_err("open3 passed unexpectedly"),
                    zx::Status::ACCESS_DENIED
                );
            })
            .join()
            .expect("join");
            scope.shutdown();
            scope.wait().await;

            // This ensures fs cannot be captured in the thread.
            std::mem::drop(ns);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn large_directory_listing() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);

            let file = &fs
                .root()
                .open_anonymous(current_task, OpenFlags::RDONLY)
                .expect("open_anonymous failed");

            let ns = Namespace::new(fs);
            let mut expected_files = vec![b".".to_vec()];
            // Create 500 files. Through trial and error, this number was found to exceed the sink's
            // buffer capacity.
            for i in 0..500 {
                let name = format!("file_{:03}", i);
                ns.root()
                    .create_node(
                        current_task,
                        name.as_str().into(),
                        FileMode::from_bits(0o600) | FileMode::IFREG,
                        DeviceId::NONE,
                    )
                    .expect("create_node failed");
                expected_files.push(name.into_bytes());
            }

            let (root_handle, scope) =
                serve_file(current_task, file, Credentials::root()).expect("serve_file failed");

            std::thread::spawn(move || {
                let root_zxio =
                    Zxio::create(root_handle.into_channel().into()).expect("zxio create failed");

                let expected = expected_files
                    .iter()
                    .map(|x| FsString::from(x.clone()))
                    .collect::<HashSet<_>>();
                let mut iterator =
                    root_zxio.create_dirent_iterator().expect("create_dirent_iterator failed");
                iterator.rewind().expect("rewind failed");

                let mut found = HashSet::new();
                for res in iterator {
                    match res {
                        Ok(dirent) => {
                            found.insert(dirent.name.clone());
                        }
                        Err(status) => {
                            panic!("Iterator returned error: {:?}", status);
                        }
                    }
                }
                assert_eq!(found, expected);
            })
            .join()
            .expect("thread join failed");
            scope.shutdown();
            scope.wait().await;

            // This ensures fs cannot be captured in the thread.
            std::mem::drop(ns);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn readdir_propagates_genuine_nospc_error() {
        spawn_kernel_and_run(async |current_task| {
            use crate::vfs::{
                DirEntry, FileOps, FsNode, FsNodeHandle, FsNodeInfo, FsNodeOps,
                fs_node_impl_dir_readonly,
            };
            use crate::{
                fileops_impl_directory, fileops_impl_noop_sync, fileops_impl_unbounded_seek,
            };

            struct FaultyDirectory;
            impl FileOps for FaultyDirectory {
                fileops_impl_directory!();
                fileops_impl_noop_sync!();
                fileops_impl_unbounded_seek!();

                fn readdir(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                    _sink: &mut dyn DirentSink,
                ) -> Result<(), Errno> {
                    error!(ENOSPC)
                }
            }

            struct FaultyDirectoryNode;
            impl FsNodeOps for FaultyDirectoryNode {
                fs_node_impl_dir_readonly!();

                fn create_file_ops(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    Ok(Box::new(FaultyDirectory))
                }

                fn lookup(
                    &self,
                    _entry: &DirEntry,
                    _current_task: &CurrentTask,
                    _name: &FsStr,
                ) -> Result<FsNodeHandle, Errno> {
                    error!(ENOENT)
                }
            }

            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);

            let ino = fs.allocate_ino();
            let info = FsNodeInfo::new(
                FileMode::from_bits(0o777) | FileMode::IFDIR,
                current_task.current_fscred(),
            );
            let node = fs.create_node(ino, FaultyDirectoryNode, info);
            let dir_entry = DirEntry::new(node, None, "faulty_dir".into());
            let name = NamespaceNode::new_anonymous(dir_entry);
            let file = FileObject::new(
                current_task,
                Box::new(FaultyDirectory),
                name,
                OpenFlags::DIRECTORY | OpenFlags::RDONLY,
            )
            .expect("FileObject::new failed");

            let (root_handle, scope) =
                serve_file(current_task, &file, Credentials::root()).expect("serve_file failed");

            std::thread::spawn(move || {
                let root_zxio =
                    Zxio::create(root_handle.into_channel().into()).expect("zxio create failed");

                let mut iterator =
                    root_zxio.create_dirent_iterator().expect("create_dirent_iterator failed");
                iterator.rewind().expect("rewind failed");

                let mut got_error = false;
                for res in iterator {
                    if let Err(status) = res {
                        assert_eq!(status, zx::Status::NO_SPACE);
                        got_error = true;
                        break;
                    }
                }
                assert!(got_error, "Expected iterator to fail with NO_SPACE");
            })
            .join()
            .expect("thread join failed");
            scope.shutdown();
            scope.wait().await;
        })
        .await;
    }

    struct DummyFileOps;
    impl FileOps for DummyFileOps {
        fileops_impl_dataless!();
        fileops_impl_nonseekable!();
        fileops_impl_noop_sync!();
    }

    async fn with_served_proxy<P, F>(
        client: ClientEnd<fio::NodeMarker>,
        scope: execution_scope::ExecutionScope,
        f: F,
    ) where
        P: fidl::endpoints::ProtocolMarker,
        F: AsyncFnOnce(&P::Proxy),
    {
        let proxy = ClientEnd::<P>::new(client.into_channel()).into_proxy();
        f(&proxy).await;
        drop(proxy);
        scope.shutdown();
        scope.wait().await;
    }

    async fn with_proxy<P, F>(
        current_task: &CurrentTask,
        file: &FileObject,
        credentials: Arc<Credentials>,
        f: F,
    ) where
        P: fidl::endpoints::ProtocolMarker,
        F: AsyncFnOnce(&P::Proxy),
    {
        let (client, scope) = serve_file(current_task, file, credentials).expect("serve file");
        with_served_proxy::<P, _>(client, scope, f).await;
    }

    async fn with_writable_dir_proxy<F>(
        current_task: &CurrentTask,
        file: &FileObject,
        credentials: Arc<Credentials>,
        f: F,
    ) where
        F: AsyncFnOnce(&fio::DirectoryProxy),
    {
        let (client, scope) = serve_writable_dir(current_task, file, credentials);
        with_served_proxy::<fio::DirectoryMarker, _>(client, scope, f).await;
    }

    async fn with_dir_proxy_with_flags<F>(
        current_task: &CurrentTask,
        file: &FileObject,
        credentials: Arc<Credentials>,
        flags: fio::Flags,
        f: F,
    ) where
        F: AsyncFnOnce(&fio::DirectoryProxy),
    {
        let (client, server) = fidl::endpoints::create_endpoints::<fio::NodeMarker>();
        let scope = serve_file_at_with_flags(server, current_task, file, credentials, flags)
            .expect("serve dir with flags");
        with_served_proxy::<fio::DirectoryMarker, _>(client, scope, f).await;
    }

    fn read_node_bytes(current_task: &CurrentTask, node: &NamespaceNode) -> Vec<u8> {
        let f = node.open(current_task, OpenFlags::RDONLY).expect("open read");
        let mut buf = VecOutputBuffer::new(64);
        f.read(current_task, &mut buf).expect("read");
        Vec::from(buf)
    }

    fn open_child<P: fidl::endpoints::ProtocolMarker>(
        dir_proxy: &fio::DirectoryProxy,
        path: &str,
        flags: fio::Flags,
    ) -> P::Proxy {
        let (proxy, server) = fidl::endpoints::create_proxy::<P>();
        dir_proxy
            .open(path, flags, &fio::Options::default(), server.into_channel())
            .expect("open fidl");
        proxy
    }

    fn direct_open<P: fidl::endpoints::ProtocolMarker>(
        dir: &Arc<StarnixNodeConnection>,
        scope: &execution_scope::ExecutionScope,
        path: path::Path,
        flags: fio::Flags,
    ) -> (P::Proxy, Result<(), zx::Status>) {
        let (proxy, server) = fidl::endpoints::create_proxy::<P>();
        let mut open_result = Ok(());
        flags.to_object_request(server.into_channel()).handle(|object_request| {
            open_result = directory::entry_container::Directory::open(
                dir.clone(),
                scope.clone(),
                path,
                flags,
                object_request,
            );
            open_result
        });
        (proxy, open_result)
    }

    async fn assert_file_proxy_rw(file_proxy: &fio::FileProxy, data: &[u8]) {
        let written = file_proxy
            .write(data)
            .await
            .expect("file write fidl")
            .map_err(zx::Status::err_from_raw)
            .expect("file write");
        assert_eq!(written, data.len() as u64);
        file_proxy
            .seek(fio::SeekOrigin::Start, 0)
            .await
            .expect("file seek fidl")
            .map_err(zx::Status::err_from_raw)
            .expect("file seek");
        let read_back = file_proxy
            .read(data.len() as u64 + 16)
            .await
            .expect("file read fidl")
            .map_err(zx::Status::err_from_raw)
            .expect("file read");
        assert_eq!(read_back, data);
    }

    async fn assert_tmpfile_rw(
        dir_proxy: &fio::DirectoryProxy,
        path: &str,
        flags: fio::Flags,
        data: &[u8],
    ) {
        let tmp_proxy = open_child::<fio::FileMarker>(dir_proxy, path, flags);
        assert_file_proxy_rw(&tmp_proxy, data).await;
    }

    async fn update_file_attrs(
        proxy: &fio::FileProxy,
        attrs: &fio::MutableNodeAttributes,
    ) -> Result<(), zx::Status> {
        proxy.update_attributes(attrs).await.expect("fidl call").map_err(zx::Status::err_from_raw)
    }

    async fn update_dir_attrs(
        proxy: &fio::DirectoryProxy,
        attrs: &fio::MutableNodeAttributes,
    ) -> Result<(), zx::Status> {
        proxy.update_attributes(attrs).await.expect("fidl call").map_err(zx::Status::err_from_raw)
    }

    #[track_caller]
    fn assert_empty_dir(
        dir_proxy: &fio::DirectoryProxy,
        expected_mode: Option<FileMode>,
    ) -> impl std::future::Future<Output = ()> + '_ {
        let caller = std::panic::Location::caller();
        async move {
            let mode = get_dir_mode(dir_proxy).await;
            if let Some(expected_mode) = expected_mode {
                assert_eq!(mode, expected_mode.bits(), "expected dir mode at {caller}");
            } else {
                assert_eq!(
                    FileMode::from_bits(mode) & FileMode::IFMT,
                    FileMode::IFDIR,
                    "expected IFDIR mode at {caller}"
                );
            }
            assert!(
                fuchsia_fs::directory::readdir(dir_proxy)
                    .await
                    .unwrap_or_else(|e| panic!("readdir failed at {caller}: {e:?}"))
                    .is_empty(),
                "expected empty directory at {caller}"
            );
        }
    }

    #[track_caller]
    fn assert_readdir_denied(
        dir_proxy: &fio::DirectoryProxy,
    ) -> impl std::future::Future<Output = ()> + '_ {
        let caller = std::panic::Location::caller();
        async move {
            assert!(
                matches!(
                    fuchsia_fs::directory::readdir(dir_proxy).await,
                    Err(fuchsia_fs::directory::EnumerateError::Rewind(zx::Status::ACCESS_DENIED))
                ),
                "directory opened without PERM_ENUMERATE should deny readdir at {caller}"
            );
        }
    }

    #[track_caller]
    fn assert_child_enoent(current_task: &CurrentTask, parent: &NamespaceNode, name: &str) {
        assert_eq!(
            parent
                .lookup_child(
                    current_task,
                    &mut LookupContext::new(SymlinkMode::NoFollow),
                    name.into(),
                )
                .err(),
            Some(errno!(ENOENT)),
            "{name} must not exist"
        );
    }

    async fn assert_file_read_at_location(
        file_proxy: &fio::FileProxy,
        expected: &[u8],
        caller: &std::panic::Location<'_>,
    ) {
        assert_eq!(
            file_proxy
                .read_at(expected.len() as u64 + 1, 0)
                .await
                .unwrap_or_else(|e| panic!("read_at fidl failed at {caller}: {e:?}"))
                .map_err(zx::Status::err_from_raw),
            Ok(expected.to_vec()),
            "unexpected file contents at {caller}"
        );
    }

    #[track_caller]
    fn assert_file_read_at<'a>(
        file_proxy: &'a fio::FileProxy,
        expected: &'a [u8],
    ) -> impl std::future::Future<Output = ()> + 'a {
        let caller = std::panic::Location::caller();
        assert_file_read_at_location(file_proxy, expected, caller)
    }

    #[track_caller]
    fn assert_child_file_read<'a>(
        dir_proxy: &'a fio::DirectoryProxy,
        path: &'a str,
        expected: &'a [u8],
    ) -> impl std::future::Future<Output = ()> + 'a {
        let caller = std::panic::Location::caller();
        async move {
            let verify_proxy = open_child::<fio::FileMarker>(
                dir_proxy,
                path,
                fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE,
            );
            assert_file_read_at_location(&verify_proxy, expected, caller).await;
        }
    }

    fn unprivileged_creds(uid: u32, gid: u32, groups: Vec<u32>, caps: Capabilities) -> Credentials {
        Credentials {
            groups,
            cap_effective: caps,
            cap_permitted: caps,
            cap_bounding: caps,
            ..Credentials::with_ids(uid, gid)
        }
    }

    fn set_security_capability(current_task: &CurrentTask, node: &NamespaceNode) {
        let (permitted_low, permitted_high) = CAP_NET_RAW.as_abi_v3();
        let cap_data = vfs_cap_data {
            magic_etc: (VFS_CAP_REVISION_2 | VFS_CAP_FLAGS_EFFECTIVE).to_le(),
            data: [
                vfs_cap_data__bindgen_ty_1 { permitted: permitted_low.to_le(), inheritable: 0 },
                vfs_cap_data__bindgen_ty_1 { permitted: permitted_high.to_le(), inheritable: 0 },
            ],
        };
        let cap_xattr = XATTR_NAME_CAPS.to_bytes().into();
        node.entry
            .node
            .set_xattr(current_task, &node.mount, cap_xattr, cap_data.as_bytes(), XattrOp::Create)
            .expect("set_xattr security.capability");
    }

    fn has_security_capability(current_task: &CurrentTask, node: &NamespaceNode) -> bool {
        let cap_xattr = XATTR_NAME_CAPS.to_bytes().into();
        node.entry
            .node
            .ops()
            .get_xattr(
                &node.entry.node,
                current_task,
                cap_xattr,
                std::mem::size_of::<vfs_cap_data>(),
            )
            .is_ok()
    }

    struct RecordingNotifyHook {
        sender: futures::channel::mpsc::UnboundedSender<InotifyMask>,
        mask: InotifyMask,
    }

    impl NotifyHook for RecordingNotifyHook {
        fn notify(
            &self,
            _watchers: &InotifyWatchers,
            event_mask: InotifyMask,
            _cookie: u32,
            _name: &FsStr,
            _mode: FileMode,
            _is_dead: bool,
        ) {
            if event_mask.intersects(self.mask) {
                let _ = self.sender.unbounded_send(event_mask);
            }
        }

        fn get_next_cookie(&self) -> u32 {
            1
        }
    }

    fn register_notify_hook_with_mask(
        kernel: &Kernel,
        mask: InotifyMask,
    ) -> futures::channel::mpsc::UnboundedReceiver<InotifyMask> {
        let (sender, receiver) = futures::channel::mpsc::unbounded();
        let hook: Arc<dyn NotifyHook> = Arc::new(RecordingNotifyHook { sender, mask });
        kernel.expando.get_or_init(move || hook);
        receiver
    }

    fn register_notify_hook(
        kernel: &Kernel,
    ) -> futures::channel::mpsc::UnboundedReceiver<InotifyMask> {
        register_notify_hook_with_mask(
            kernel,
            InotifyMask::ATTRIB | InotifyMask::ACCESS | InotifyMask::MODIFY,
        )
    }

    // Custom directory whose `check_access` always succeeds and that counts `create_file_ops`
    // invocations so reopen/child-open tests can verify `O_PATH` skipping and `security::file_open`
    // enforcement directly.
    struct AllowAccessDirOps {
        create_file_ops_calls: Arc<AtomicUsize>,
        children: Vec<(&'static str, FsNodeHandle)>,
    }

    impl FsNodeOps for AllowAccessDirOps {
        fs_node_impl_dir_readonly_ops!();

        fn check_access(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _access: security::PermissionFlags,
            _info: &DynamicLockDepRwLock<FsNodeInfo>,
            _reason: CheckAccessReason,
            _audit_context: security::Auditable<'_>,
        ) -> Result<(), Errno> {
            Ok(())
        }

        fn create_file_ops(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            self.create_file_ops_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(MemoryDirectoryFile::new()))
        }

        fn lookup(
            &self,
            _entry: &DirEntry,
            _current_task: &CurrentTask,
            name: &FsStr,
        ) -> Result<FsNodeHandle, Errno> {
            for (child_name, child_node) in &self.children {
                if name == *child_name {
                    return Ok(child_node.clone());
                }
            }
            error!(ENOENT)
        }
    }

    #[::fuchsia::test]
    async fn update_attributes_enforces_readonly_mount() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let rw_ns = Namespace::new(fs.clone());
            // Use a FIFO special file so it can be opened writable on a read-only mount (non-
            // special nodes reject writable opens with `EROFS` before `update_attributes`), while
            // `FsNode::set_attributes` still enforces the read-only mount guard.
            let created = rw_ns
                .root()
                .create_node(
                    current_task,
                    "fifo".into(),
                    FileMode::IFIFO | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create fifo");
            let orig_mode = created.entry.node.info().mode;
            let orig_mtime = created.entry.node.info().time_modify;

            let ro_ns = Namespace::new_with_flags(fs, MountpointFlags::RDONLY);
            let ro_root = ro_ns.root();
            let orig_dir_mode = ro_root.entry.node.info().mode;
            let orig_dir_mtime = ro_root.entry.node.info().time_modify;
            let ro_fifo_node = ro_root
                .lookup_child(current_task, &mut LookupContext::default(), "fifo".into())
                .expect("lookup fifo");

            let ro_dir_handle = ro_root
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open ro dir");
            let ro_fifo_handle = ro_fifo_node
                .open(current_task, OpenAccessCheck::skip(OpenFlags::RDWR | OpenFlags::NONBLOCK))
                .expect("open ro fifo");

            with_writable_dir_proxy(
                current_task,
                &ro_dir_handle,
                Credentials::root(),
                async |dir_proxy| {
                    with_proxy::<fio::FileMarker, _>(
                        current_task,
                        &ro_fifo_handle,
                        Credentials::root(),
                        async |file_proxy| {
                            for attrs in [
                                fio::MutableNodeAttributes {
                                    mode: Some(0o777),
                                    ..Default::default()
                                },
                                fio::MutableNodeAttributes {
                                    uid: Some(1234),
                                    ..Default::default()
                                },
                                fio::MutableNodeAttributes {
                                    gid: Some(1234),
                                    ..Default::default()
                                },
                                fio::MutableNodeAttributes {
                                    modification_time: Some(42),
                                    ..Default::default()
                                },
                                fio::MutableNodeAttributes {
                                    access_time: Some(21),
                                    ..Default::default()
                                },
                            ] {
                                assert_eq!(
                                    update_dir_attrs(dir_proxy, &attrs).await,
                                    Err(zx::Status::ACCESS_DENIED),
                                    "dir update {attrs:?} should fail on MS_RDONLY"
                                );
                                assert_eq!(
                                    update_file_attrs(file_proxy, &attrs).await,
                                    Err(zx::Status::ACCESS_DENIED),
                                    "file update {attrs:?} should fail on MS_RDONLY"
                                );
                            }
                        },
                    )
                    .await;
                },
            )
            .await;

            {
                let dir_info = ro_root.entry.node.info();
                assert_eq!(dir_info.mode, orig_dir_mode);
                assert_eq!(dir_info.uid, 0);
                assert_eq!(dir_info.gid, 0);
                assert_eq!(dir_info.time_modify, orig_dir_mtime);
            }

            {
                let info = ro_fifo_node.entry.node.info();
                assert_eq!(info.mode, orig_mode);
                assert_eq!(info.uid, 0);
                assert_eq!(info.gid, 0);
                assert_eq!(info.time_modify, orig_mtime);
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn update_attributes_enforces_dac_and_capabilities() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let node = root
                .create_node(
                    current_task,
                    "target".into(),
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create target");
            node.entry
                .node
                .chown(current_task, &node.mount, Some(1000), Some(1000))
                .expect("chown");
            let file =
                node.open(current_task, OpenAccessCheck::skip(OpenFlags::RDWR)).expect("open");

            // 1. Non-owner without capabilities cannot chmod, chown, or set timestamps.
            let non_owner_creds =
                Arc::new(unprivileged_creds(2000, 2000, vec![], Capabilities::empty()));
            with_proxy::<fio::FileMarker, _>(current_task, &file, non_owner_creds, async |proxy| {
                for attrs in [
                    fio::MutableNodeAttributes { mode: Some(0o777), ..Default::default() },
                    fio::MutableNodeAttributes { uid: Some(2000), ..Default::default() },
                    fio::MutableNodeAttributes { gid: Some(2000), ..Default::default() },
                    fio::MutableNodeAttributes {
                        modification_time: Some(100),
                        ..Default::default()
                    },
                    fio::MutableNodeAttributes { access_time: Some(200), ..Default::default() },
                ] {
                    assert_eq!(
                        update_file_attrs(proxy, &attrs).await,
                        Err(zx::Status::ACCESS_DENIED),
                        "non-owner should be denied {attrs:?}"
                    );
                }
            })
            .await;
            assert_eq!(node.entry.node.info().mode, FileMode::IFREG | FileMode::from_bits(0o644));
            assert_eq!(node.entry.node.info().uid, 1000);
            assert_eq!(node.entry.node.info().gid, 1000);

            // 2. Non-owner with CAP_FOWNER can chmod and update timestamps, but cannot chown uid.
            let fowner_creds = Arc::new(unprivileged_creds(2000, 2000, vec![], CAP_FOWNER));
            with_proxy::<fio::FileMarker, _>(current_task, &file, fowner_creds, async |proxy| {
                update_file_attrs(
                    proxy,
                    &fio::MutableNodeAttributes {
                        mode: Some(0o640),
                        access_time: Some(111),
                        modification_time: Some(222),
                        ..Default::default()
                    },
                )
                .await
                .expect("CAP_FOWNER chmod/utimes");
                assert_eq!(
                    node.entry.node.info().mode,
                    FileMode::IFREG | FileMode::from_bits(0o640)
                );
                assert_eq!(node.entry.node.info().time_access.into_nanos(), 111);
                assert_eq!(node.entry.node.info().time_modify.into_nanos(), 222);
                assert_eq!(
                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes { uid: Some(2000), ..Default::default() },
                    )
                    .await,
                    Err(zx::Status::ACCESS_DENIED)
                );
            })
            .await;
            assert_eq!(node.entry.node.info().uid, 1000);

            // 3. Owner without capabilities can chmod, update timestamps, and chgrp to a member
            //    group, but cannot change uid or chgrp to a non-member group.
            let owner_creds =
                Arc::new(unprivileged_creds(1000, 1000, vec![1500], Capabilities::empty()));
            with_proxy::<fio::FileMarker, _>(current_task, &file, owner_creds, async |proxy| {
                update_file_attrs(
                    proxy,
                    &fio::MutableNodeAttributes {
                        mode: Some(0o600),
                        gid: Some(1500),
                        modification_time: Some(333),
                        ..Default::default()
                    },
                )
                .await
                .expect("owner chmod/chgrp/utimes");
                assert_eq!(
                    node.entry.node.info().mode,
                    FileMode::IFREG | FileMode::from_bits(0o600)
                );
                assert_eq!(node.entry.node.info().gid, 1500);
                assert_eq!(node.entry.node.info().time_modify.into_nanos(), 333);

                assert_eq!(
                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes { gid: Some(3000), ..Default::default() },
                    )
                    .await,
                    Err(zx::Status::ACCESS_DENIED)
                );
                assert_eq!(
                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes { uid: Some(0), ..Default::default() },
                    )
                    .await,
                    Err(zx::Status::ACCESS_DENIED)
                );
            })
            .await;
            assert_eq!(node.entry.node.info().uid, 1000);
            assert_eq!(node.entry.node.info().gid, 1500);

            // 4. Owner with CAP_CHOWN (without CAP_FOWNER) requesting both uid=0 and SUID mode
            //    must fail atomically without mutating uid or mode.
            let chown_only_creds = Arc::new(unprivileged_creds(1000, 1000, vec![], CAP_CHOWN));
            with_proxy::<fio::FileMarker, _>(
                current_task,
                &file,
                chown_only_creds,
                async |proxy| {
                    assert_eq!(
                        update_file_attrs(
                            proxy,
                            &fio::MutableNodeAttributes {
                                uid: Some(0),
                                mode: Some(0o4755),
                                ..Default::default()
                            },
                        )
                        .await,
                        Err(zx::Status::ACCESS_DENIED)
                    );
                    assert_eq!(node.entry.node.info().uid, 1000);
                    assert_eq!(
                        node.entry.node.info().mode,
                        FileMode::IFREG | FileMode::from_bits(0o600)
                    );

                    // CAP_CHOWN alone can change uid/gid.
                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes {
                            uid: Some(2500),
                            gid: Some(2600),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("CAP_CHOWN uid/gid");
                },
            )
            .await;
            assert_eq!(node.entry.node.info().uid, 2500);
            assert_eq!(node.entry.node.info().gid, 2600);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn update_attributes_rejects_ifmt_tampering_and_preserves_ifmt() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let file_node = root
                .create_node(
                    current_task,
                    "regular".into(),
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create regular");
            let dir_file = root
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open dir");
            let reg_file = file_node
                .open(current_task, OpenAccessCheck::skip(OpenFlags::RDWR))
                .expect("open regular");

            with_writable_dir_proxy(
                current_task,
                &dir_file,
                Credentials::root(),
                async |dir_proxy| {
                    assert_eq!(
                        update_dir_attrs(
                            dir_proxy,
                            &fio::MutableNodeAttributes {
                                mode: Some((FileMode::IFREG | FileMode::ALLOW_ALL).bits()),
                                ..Default::default()
                            },
                        )
                        .await,
                        Err(zx::Status::INVALID_ARGS)
                    );

                    // Permission-only bits preserve IFDIR, and matching IFDIR bits are accepted.
                    update_dir_attrs(
                        dir_proxy,
                        &fio::MutableNodeAttributes { mode: Some(0o700), ..Default::default() },
                    )
                    .await
                    .expect("dir permission-only chmod");
                    assert_eq!(
                        root.entry.node.info().mode,
                        FileMode::IFDIR | FileMode::from_bits(0o700)
                    );

                    update_dir_attrs(
                        dir_proxy,
                        &fio::MutableNodeAttributes {
                            mode: Some((FileMode::IFDIR | FileMode::from_bits(0o755)).bits()),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("dir matching IFDIR chmod");
                    assert_eq!(
                        root.entry.node.info().mode,
                        FileMode::IFDIR | FileMode::from_bits(0o755)
                    );
                },
            )
            .await;

            with_proxy::<fio::FileMarker, _>(
                current_task,
                &reg_file,
                Credentials::root(),
                async |file_proxy| {
                    // Even root must not change a node's IFMT or set unknown high bits.
                    for invalid_mode in [
                        (FileMode::IFBLK | FileMode::ALLOW_ALL).bits(),
                        (FileMode::IFCHR | FileMode::ALLOW_ALL).bits(),
                        (FileMode::IFDIR | FileMode::ALLOW_ALL).bits(),
                        (FileMode::IFIFO | FileMode::ALLOW_ALL).bits(),
                        (FileMode::IFSOCK | FileMode::ALLOW_ALL).bits(),
                        0x8000_0644,
                    ] {
                        assert_eq!(
                            update_file_attrs(
                                file_proxy,
                                &fio::MutableNodeAttributes {
                                    mode: Some(invalid_mode),
                                    ..Default::default()
                                },
                            )
                            .await,
                            Err(zx::Status::INVALID_ARGS),
                            "expected INVALID_ARGS for mode {invalid_mode:#o}"
                        );
                    }
                    assert_eq!(
                        file_node.entry.node.info().mode,
                        FileMode::IFREG | FileMode::from_bits(0o644)
                    );

                    // Permission-only bits preserve IFMT.
                    update_file_attrs(
                        file_proxy,
                        &fio::MutableNodeAttributes { mode: Some(0o600), ..Default::default() },
                    )
                    .await
                    .expect("permission-only chmod");
                    assert_eq!(
                        file_node.entry.node.info().mode,
                        FileMode::IFREG | FileMode::from_bits(0o600)
                    );

                    // Matching IFMT bits also succeed.
                    update_file_attrs(
                        file_proxy,
                        &fio::MutableNodeAttributes {
                            mode: Some((FileMode::IFREG | FileMode::from_bits(0o640)).bits()),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("matching IFMT chmod");
                    assert_eq!(
                        file_node.entry.node.info().mode,
                        FileMode::IFREG | FileMode::from_bits(0o640)
                    );
                },
            )
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn update_attributes_clears_suid_sgid_and_enforces_no_exec_seal() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let node = root
                .create_node(
                    current_task,
                    "suid_bin".into(),
                    FileMode::IFREG | FileMode::from_bits(0o755),
                    DeviceId::NONE,
                )
                .expect("create suid_bin");
            node.entry
                .node
                .chmod(
                    current_task,
                    &node.mount,
                    FileMode::ISUID | FileMode::ISGID | FileMode::from_bits(0o755),
                )
                .expect("set suid/sgid");
            assert_eq!(
                node.entry.node.info().mode,
                FileMode::IFREG | FileMode::ISUID | FileMode::ISGID | FileMode::from_bits(0o755)
            );

            let file =
                node.open(current_task, OpenAccessCheck::skip(OpenFlags::RDWR)).expect("open");

            // Changing uid via UpdateAttributes (even as root) clears SUID and SGID bits.
            with_proxy::<fio::FileMarker, _>(
                current_task,
                &file,
                Credentials::root(),
                async |proxy| {
                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes {
                            uid: Some(1000),
                            gid: Some(2000),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("root chown");
                },
            )
            .await;
            assert_eq!(node.entry.node.info().uid, 1000);
            assert_eq!(node.entry.node.info().gid, 2000);
            assert_eq!(node.entry.node.info().mode, FileMode::IFREG | FileMode::from_bits(0o755));

            // Owner without CAP_FSETID and not in gid 2000 cannot retain S_ISGID on chmod.
            let owner_no_fsetid =
                Arc::new(unprivileged_creds(1000, 1000, vec![], Capabilities::empty()));
            with_proxy::<fio::FileMarker, _>(current_task, &file, owner_no_fsetid, async |proxy| {
                update_file_attrs(
                    proxy,
                    &fio::MutableNodeAttributes { mode: Some(0o2755), ..Default::default() },
                )
                .await
                .expect("owner chmod");
            })
            .await;
            assert_eq!(node.entry.node.info().mode, FileMode::IFREG | FileMode::from_bits(0o755));

            // Owner with CAP_CHOWN (without CAP_FSETID) updating both gid from a member group
            // (1000) to a non-member group (3000) and mode 0o2755 must strip S_ISGID against the
            // post-chown gid.
            node.entry
                .node
                .chown(current_task, &node.mount, None, Some(1000))
                .expect("chown gid to 1000");
            assert_eq!(node.entry.node.info().gid, 1000);
            let owner_chown_no_fsetid = Arc::new(unprivileged_creds(1000, 1000, vec![], CAP_CHOWN));
            with_proxy::<fio::FileMarker, _>(
                current_task,
                &file,
                owner_chown_no_fsetid,
                async |proxy| {
                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes {
                            gid: Some(3000),
                            mode: Some(0o2755),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("owner combined chown+chmod");
                },
            )
            .await;
            assert_eq!(node.entry.node.info().gid, 3000);
            assert_eq!(node.entry.node.info().mode, FileMode::IFREG | FileMode::from_bits(0o755));

            // Owner with CAP_FSETID retains S_ISGID on chmod.
            let owner_fsetid = Arc::new(unprivileged_creds(1000, 1000, vec![], CAP_FSETID));
            with_proxy::<fio::FileMarker, _>(current_task, &file, owner_fsetid, async |proxy| {
                update_file_attrs(
                    proxy,
                    &fio::MutableNodeAttributes { mode: Some(0o2755), ..Default::default() },
                )
                .await
                .expect("owner fsetid chmod");
            })
            .await;
            assert_eq!(
                node.entry.node.info().mode,
                FileMode::IFREG | FileMode::ISGID | FileMode::from_bits(0o755)
            );

            // SealFlags::NO_EXEC prevents adding execute bits via UpdateAttributes.
            let memfd =
                new_memfd(current_task, "noexec".into(), SealFlags::NO_EXEC, OpenFlags::RDWR)
                    .expect("new_memfd");
            memfd
                .node()
                .chmod(current_task, &memfd.name.mount, FileMode::from_bits(0o644))
                .expect("chmod 0o644");
            with_proxy::<fio::FileMarker, _>(
                current_task,
                &memfd,
                Credentials::root(),
                async |proxy| {
                    assert_eq!(
                        update_file_attrs(
                            proxy,
                            &fio::MutableNodeAttributes { mode: Some(0o755), ..Default::default() },
                        )
                        .await,
                        Err(zx::Status::ACCESS_DENIED)
                    );
                    assert_eq!(
                        memfd.node().info().mode,
                        FileMode::IFREG | FileMode::from_bits(0o644)
                    );

                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes { mode: Some(0o600), ..Default::default() },
                    )
                    .await
                    .expect("non-exec chmod on NO_EXEC memfd");
                },
            )
            .await;
            assert_eq!(memfd.node().info().mode, FileMode::IFREG | FileMode::from_bits(0o600));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn update_attributes_clears_security_capability_on_owner_change() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let node = root
                .create_node(
                    current_task,
                    "cap_bin".into(),
                    FileMode::IFREG | FileMode::from_bits(0o755),
                    DeviceId::NONE,
                )
                .expect("create cap_bin");
            let file =
                node.open(current_task, OpenAccessCheck::skip(OpenFlags::RDWR)).expect("open");
            with_proxy::<fio::FileMarker, _>(
                current_task,
                &file,
                Credentials::root(),
                async |proxy| {
                    // 1. uid/gid-only UpdateAttributes clears `security.capability`.
                    set_security_capability(current_task, &node);
                    assert!(!node.entry.node.has_no_privileges());
                    assert!(has_security_capability(current_task, &node));

                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes { uid: Some(1000), ..Default::default() },
                    )
                    .await
                    .expect("uid-only chown");
                    assert_eq!(node.entry.node.info().uid, 1000);
                    assert!(!has_security_capability(current_task, &node));
                    assert!(node.entry.node.has_no_privileges());

                    // 2. Combined uid/gid + mode UpdateAttributes clears `security.capability` while
                    //    applying the requested mode (including SUID).
                    set_security_capability(current_task, &node);
                    assert!(!node.entry.node.has_no_privileges());
                    assert!(has_security_capability(current_task, &node));

                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes {
                            gid: Some(2000),
                            mode: Some(0o4755),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("combined gid + suid mode");
                    assert_eq!(node.entry.node.info().gid, 2000);
                    assert_eq!(
                        node.entry.node.info().mode,
                        FileMode::IFREG | FileMode::ISUID | FileMode::from_bits(0o755)
                    );
                    assert!(!has_security_capability(current_task, &node));
                    assert!(!node.entry.node.has_no_privileges());

                    // 3. Combined uid/gid + non-setid mode clears `security.capability` and restores
                    //    the `has_no_privileges` fast path.
                    set_security_capability(current_task, &node);
                    assert!(has_security_capability(current_task, &node));

                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes {
                            gid: Some(1000),
                            mode: Some(0o755),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("combined gid + normal mode");
                    assert_eq!(node.entry.node.info().gid, 1000);
                    assert_eq!(
                        node.entry.node.info().mode,
                        FileMode::IFREG | FileMode::from_bits(0o755)
                    );
                    assert!(!has_security_capability(current_task, &node));
                    assert!(node.entry.node.has_no_privileges());
                },
            )
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn update_attributes_rejects_unsupported_and_invalid_fields() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let node = root
                .create_node(
                    current_task,
                    "file".into(),
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create file");
            let file =
                node.open(current_task, OpenAccessCheck::skip(OpenFlags::RDWR)).expect("open");
            with_proxy::<fio::FileMarker, _>(
                current_task,
                &file,
                Credentials::root(),
                async |proxy| {
                    let orig_ctime = node.entry.node.info().time_status_change;

                    // Unsupported attributes must return NOT_SUPPORTED and leave the node unchanged.
                    for unsupported in [
                        fio::MutableNodeAttributes {
                            rdev: Some(DeviceId::new(1, 3).bits()),
                            ..Default::default()
                        },
                        fio::MutableNodeAttributes { creation_time: Some(0), ..Default::default() },
                        fio::MutableNodeAttributes { casefold: Some(true), ..Default::default() },
                        fio::MutableNodeAttributes {
                            selinux_context: Some(fio::SelinuxContext::Data(b"u:r:t:s0".to_vec())),
                            ..Default::default()
                        },
                        fio::MutableNodeAttributes {
                            encryption_policy: Some(fio::FscryptPolicy {
                                key_identifier: Some([0u8; 16]),
                                flags: Some(fio::FscryptPolicyFlags::empty()),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    ] {
                        assert_eq!(
                            update_file_attrs(proxy, &unsupported).await,
                            Err(zx::Status::NOT_SUPPORTED),
                            "expected NOT_SUPPORTED for {unsupported:?}"
                        );
                    }
                    assert_eq!(node.entry.node.info().rdev, DeviceId::NONE);
                    assert_eq!(node.entry.node.info().time_status_change, orig_ctime);

                    // Mixing a supported field with an unsupported field must fail atomically with
                    // NOT_SUPPORTED without mutating the supported field.
                    assert_eq!(
                        update_file_attrs(
                            proxy,
                            &fio::MutableNodeAttributes {
                                mode: Some(0o600),
                                creation_time: Some(0),
                                ..Default::default()
                            },
                        )
                        .await,
                        Err(zx::Status::NOT_SUPPORTED)
                    );
                    assert_eq!(
                        node.entry.node.info().mode,
                        FileMode::IFREG | FileMode::from_bits(0o644)
                    );
                    assert_eq!(node.entry.node.info().time_status_change, orig_ctime);

                    // Out-of-range timestamps and INVALID_UID/INVALID_GID (`u32::MAX`) must return
                    // INVALID_ARGS without mutating node attributes.
                    for invalid in [
                        fio::MutableNodeAttributes {
                            modification_time: Some(u64::MAX),
                            ..Default::default()
                        },
                        fio::MutableNodeAttributes {
                            access_time: Some(u64::MAX),
                            ..Default::default()
                        },
                        fio::MutableNodeAttributes {
                            uid: Some(u32::MAX),
                            mode: Some(0o600),
                            ..Default::default()
                        },
                        fio::MutableNodeAttributes {
                            gid: Some(u32::MAX),
                            mode: Some(0o600),
                            ..Default::default()
                        },
                    ] {
                        assert_eq!(
                            update_file_attrs(proxy, &invalid).await,
                            Err(zx::Status::INVALID_ARGS),
                            "expected INVALID_ARGS for {invalid:?}"
                        );
                    }
                    {
                        let info = node.entry.node.info();
                        assert_eq!(info.uid, 0);
                        assert_eq!(info.gid, 0);
                        assert_eq!(info.mode, FileMode::IFREG | FileMode::from_bits(0o644));
                        assert_eq!(info.time_status_change, orig_ctime);
                    }

                    // Valid access_time and modification_time succeed and are readable via
                    // GetAttributes.
                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes {
                            access_time: Some(1234),
                            modification_time: Some(5678),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("valid timestamp update");
                    let (mutable, immutable) = proxy
                        .get_attributes(
                            fio::NodeAttributesQuery::ACCESS_TIME
                                | fio::NodeAttributesQuery::MODIFICATION_TIME
                                | fio::NodeAttributesQuery::CHANGE_TIME
                                | fio::NodeAttributesQuery::CREATION_TIME,
                        )
                        .await
                        .expect("get_attributes fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("get_attributes");
                    assert_eq!(mutable.access_time, Some(1234));
                    assert_eq!(mutable.modification_time, Some(5678));
                    assert_eq!(mutable.creation_time, None);
                    assert!(immutable.change_time.is_some());
                },
            )
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn update_attributes_enforces_selinux_setattr() {
        spawn_kernel_with_selinux_and_run(async |current_task, security_server| {
            let kernel = current_task.kernel();
            let mut inotify_events = register_notify_hook(&kernel);
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let node = root
                .create_node(
                    current_task,
                    "selinux_file".into(),
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create selinux_file");
            node.entry
                .node
                .chown(current_task, &node.mount, Some(1000), Some(1000))
                .expect("chown selinux_file");
            set_security_capability(current_task, &node);
            assert!(has_security_capability(current_task, &node));

            let dir_node = root
                .create_node(
                    current_task,
                    "selinux_dir".into(),
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    DeviceId::NONE,
                )
                .expect("create selinux_dir");
            dir_node
                .entry
                .node
                .chown(current_task, &dir_node.mount, Some(1000), Some(1000))
                .expect("chown selinux_dir");

            let file =
                node.open(current_task, OpenAccessCheck::skip(OpenFlags::RDWR)).expect("open");
            let watch_key = WeakKey::from(&file);
            node.entry.node.ensure_watchers().add(
                InotifyMask::ALL_EVENTS,
                WdNumber::from_raw(1),
                watch_key.clone(),
            );

            let dir_file = dir_node
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open dir");
            let dir_watch_key = WeakKey::from(&dir_file);
            dir_node.entry.node.ensure_watchers().add(
                InotifyMask::ALL_EVENTS,
                WdNumber::from_raw(2),
                dir_watch_key.clone(),
            );

            let owner_creds =
                Arc::new(unprivileged_creds(1000, 1000, vec![], Capabilities::empty()));
            with_proxy::<fio::FileMarker, _>(
                current_task,
                &file,
                owner_creds.clone(),
                async |proxy| {
                    // Load a policy that does not grant `setattr` to `kernel_t` on
                    // `unlabeled_file_t`.
                    let policy_bytes = selinux_test_policies::HOOKS_TESTS_POLICY.to_vec();
                    security_server.set_enforcing(true);
                    security::selinuxfs_load_policy(current_task, policy_bytes)
                        .expect("load policy");

                    // In enforcing mode, a no-op UpdateAttributes passing the current uid must be
                    // denied, must not strip `security.capability`, and must not emit
                    // `InotifyMask::ATTRIB`.
                    assert_eq!(
                        update_file_attrs(
                            proxy,
                            &fio::MutableNodeAttributes { uid: Some(1000), ..Default::default() },
                        )
                        .await,
                        Err(zx::Status::ACCESS_DENIED)
                    );
                    assert!(has_security_capability(current_task, &node));
                    assert!(inotify_events.try_recv().is_err());

                    // A no-op mode update and a real mode change must also be denied without
                    // inotify.
                    assert_eq!(
                        update_file_attrs(
                            proxy,
                            &fio::MutableNodeAttributes { mode: Some(0o644), ..Default::default() },
                        )
                        .await,
                        Err(zx::Status::ACCESS_DENIED)
                    );
                    assert_eq!(
                        update_file_attrs(
                            proxy,
                            &fio::MutableNodeAttributes { mode: Some(0o600), ..Default::default() },
                        )
                        .await,
                        Err(zx::Status::ACCESS_DENIED)
                    );
                    assert_eq!(
                        node.entry.node.info().mode,
                        FileMode::IFREG | FileMode::from_bits(0o644)
                    );
                    assert!(has_security_capability(current_task, &node));
                    assert!(inotify_events.try_recv().is_err());

                    // In permissive mode, the no-op owner update succeeds, strips
                    // `security.capability`, and emits `InotifyMask::ATTRIB`, and chmod succeeds.
                    security_server.set_enforcing(false);
                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes { uid: Some(1000), ..Default::default() },
                    )
                    .await
                    .expect("permissive no-op uid update");
                    assert!(!has_security_capability(current_task, &node));
                    assert_eq!(inotify_events.try_recv(), Ok(InotifyMask::ATTRIB));

                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes { mode: Some(0o600), ..Default::default() },
                    )
                    .await
                    .expect("permissive mode update");
                    assert_eq!(
                        node.entry.node.info().mode,
                        FileMode::IFREG | FileMode::from_bits(0o600)
                    );
                    assert_eq!(inotify_events.try_recv(), Ok(InotifyMask::ATTRIB));
                },
            )
            .await;

            // Directory `UpdateAttributes` must enforce SELinux `setattr` identically.
            with_writable_dir_proxy(current_task, &dir_file, owner_creds, async |dir_proxy| {
                // Synchronize while permissive so `handle_file` completes its initial open
                // before switching back to enforcing mode.
                dir_proxy
                    .get_attributes(fio::NodeAttributesQuery::MODE)
                    .await
                    .expect("sync dir get_attributes fidl")
                    .map_err(zx::Status::err_from_raw)
                    .expect("sync dir get_attributes");

                security_server.set_enforcing(true);
                assert_eq!(
                    update_dir_attrs(
                        dir_proxy,
                        &fio::MutableNodeAttributes { mode: Some(0o700), ..Default::default() },
                    )
                    .await,
                    Err(zx::Status::ACCESS_DENIED)
                );
                assert_eq!(
                    dir_node.entry.node.info().mode,
                    FileMode::IFDIR | FileMode::from_bits(0o755)
                );
                assert!(inotify_events.try_recv().is_err());

                security_server.set_enforcing(false);
                update_dir_attrs(
                    dir_proxy,
                    &fio::MutableNodeAttributes { mode: Some(0o700), ..Default::default() },
                )
                .await
                .expect("permissive dir mode update");
                assert_eq!(
                    dir_node.entry.node.info().mode,
                    FileMode::IFDIR | FileMode::from_bits(0o700)
                );
                assert_eq!(inotify_events.try_recv(), Ok(InotifyMask::ATTRIB));
            })
            .await;

            dir_node.entry.node.ensure_watchers().remove(&dir_watch_key);
            node.entry.node.ensure_watchers().remove(&watch_key);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn update_attributes_emits_inotify_and_propagates_fs_errors() {
        spawn_kernel_and_run(async |current_task| {
            struct TrackingAttrsNodeOps {
                update_error: Arc<AtomicU32>,
            }

            impl FsNodeOps for TrackingAttrsNodeOps {
                fs_node_impl_not_dir!();

                fn create_file_ops(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    Ok(Box::new(DummyFileOps))
                }

                fn update_attributes(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _info: &FsNodeInfo,
                    _has: FsNodeAttrFlags,
                    _info_write_proof: WriteProofToken<'_, FsNodeInfo>,
                ) -> Result<(), Errno> {
                    match self.update_error.load(Ordering::Relaxed) {
                        0 => Ok(()),
                        code if code == uapi::EIO => error!(EIO),
                        code if code == uapi::ENOSPC => error!(ENOSPC),
                        _ => error!(EINVAL),
                    }
                }
            }

            let kernel = current_task.kernel();
            let mut inotify_events = register_notify_hook(&kernel);
            let fs = TmpFs::new_fs(&kernel);

            let update_error = Arc::new(AtomicU32::new(0));
            let ino = fs.allocate_ino();
            let info = FsNodeInfo::new(
                FileMode::IFREG | FileMode::from_bits(0o644),
                current_task.current_fscred(),
            );
            let node = fs.create_node(
                ino,
                TrackingAttrsNodeOps { update_error: update_error.clone() },
                info,
            );
            let dir_entry = DirEntry::new(node.clone(), None, "tracked".into());
            let name = NamespaceNode::new_anonymous(dir_entry);
            let file =
                name.open(current_task, OpenAccessCheck::skip(OpenFlags::RDWR)).expect("open");
            let watch_key = WeakKey::from(&file);
            node.ensure_watchers().add(
                InotifyMask::ALL_EVENTS,
                WdNumber::from_raw(1),
                watch_key.clone(),
            );

            with_proxy::<fio::FileMarker, _>(
                current_task,
                &file,
                Credentials::root(),
                async |proxy| {
                    // Empty attribute update emits no inotify event.
                    update_file_attrs(proxy, &fio::MutableNodeAttributes::default())
                        .await
                        .expect("empty update");
                    assert!(inotify_events.try_recv().is_err());

                    // access_time-only emits ACCESS; modification_time-only emits MODIFY; both emit
                    // ATTRIB.
                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes {
                            access_time: Some(100),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("atime update");
                    assert_eq!(inotify_events.try_recv(), Ok(InotifyMask::ACCESS));

                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes {
                            modification_time: Some(200),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("mtime update");
                    assert_eq!(inotify_events.try_recv(), Ok(InotifyMask::MODIFY));

                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes {
                            access_time: Some(300),
                            modification_time: Some(400),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("atime + mtime update");
                    assert_eq!(inotify_events.try_recv(), Ok(InotifyMask::ATTRIB));

                    // Combined chown + chmod emits ATTRIB.
                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes {
                            uid: Some(1000),
                            gid: Some(1000),
                            mode: Some(0o600),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("combined chown + chmod");
                    assert_eq!(inotify_events.try_recv(), Ok(InotifyMask::ATTRIB));
                    assert!(inotify_events.try_recv().is_err());

                    // Combining uid/gid/mode with a single timestamp emits ATTRIB and the
                    // corresponding ACCESS/MODIFY event separately.
                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes {
                            mode: Some(0o600),
                            access_time: Some(500),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("mode + atime update");
                    assert_eq!(inotify_events.try_recv(), Ok(InotifyMask::ATTRIB));
                    assert_eq!(inotify_events.try_recv(), Ok(InotifyMask::ACCESS));
                    assert!(inotify_events.try_recv().is_err());

                    update_file_attrs(
                        proxy,
                        &fio::MutableNodeAttributes {
                            uid: Some(1000),
                            modification_time: Some(600),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("uid + mtime update");
                    assert_eq!(inotify_events.try_recv(), Ok(InotifyMask::ATTRIB));
                    assert_eq!(inotify_events.try_recv(), Ok(InotifyMask::MODIFY));
                    assert!(inotify_events.try_recv().is_err());

                    // Backing `FsNodeOps::update_attributes` errors propagate to the FIDL caller, leave
                    // node metadata unchanged, and do not emit inotify events.
                    update_error.store(uapi::EIO, Ordering::Relaxed);
                    assert_eq!(
                        update_file_attrs(
                            proxy,
                            &fio::MutableNodeAttributes { mode: Some(0o700), ..Default::default() },
                        )
                        .await,
                        Err(zx::Status::IO)
                    );
                    assert_eq!(node.info().mode, FileMode::IFREG | FileMode::from_bits(0o600));
                    assert!(inotify_events.try_recv().is_err());

                    update_error.store(uapi::ENOSPC, Ordering::Relaxed);
                    assert_eq!(
                        update_file_attrs(
                            proxy,
                            &fio::MutableNodeAttributes { uid: Some(2000), ..Default::default() },
                        )
                        .await,
                        Err(zx::Status::NO_SPACE)
                    );
                    assert_eq!(node.info().uid, 1000);
                    assert!(inotify_events.try_recv().is_err());
                },
            )
            .await;

            node.ensure_watchers().remove(&watch_key);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn get_attributes_refreshes_node_info_and_propagates_errors() {
        spawn_kernel_and_run(async |current_task| {
            struct RefreshingNodeOps {
                refresh_error: Arc<AtomicBool>,
                negative_timestamps: Arc<AtomicBool>,
            }

            impl FsNodeOps for RefreshingNodeOps {
                fs_node_impl_not_dir!();

                fn create_file_ops(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    Ok(Box::new(DummyFileOps))
                }

                fn fetch_and_refresh_info<'a>(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    info: &'a DynamicLockDepRwLock<FsNodeInfo>,
                    _flags: StatxFlags,
                ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
                    if self.refresh_error.load(Ordering::Relaxed) {
                        return error!(EIO);
                    }
                    {
                        let mut guard = info.write();
                        guard.chmod(FileMode::from_bits(0o640));
                        guard.uid = 1234;
                        guard.gid = 5678;
                        guard.rdev = DeviceId::new(10, 20);
                        guard.size = 4096;
                        guard.blocks = 7;
                        guard.link_count = 3;
                        if self.negative_timestamps.load(Ordering::Relaxed) {
                            guard.time_access = UtcInstant::from_nanos(-1);
                            guard.time_modify = UtcInstant::from_nanos(-2);
                            guard.time_status_change = UtcInstant::from_nanos(-3);
                        } else {
                            guard.time_access = UtcInstant::from_nanos(1111);
                            guard.time_modify = UtcInstant::from_nanos(2222);
                            guard.time_status_change = UtcInstant::from_nanos(3333);
                        }
                    }
                    Ok(info.read())
                }
            }

            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let refresh_error = Arc::new(AtomicBool::new(false));
            let negative_timestamps = Arc::new(AtomicBool::new(false));
            let ino = fs.allocate_ino();
            let info = FsNodeInfo::new(
                FileMode::IFREG | FileMode::from_bits(0o644),
                current_task.current_fscred(),
            );
            let node = fs.create_node(
                ino,
                RefreshingNodeOps {
                    refresh_error: refresh_error.clone(),
                    negative_timestamps: negative_timestamps.clone(),
                },
                info,
            );
            let dir_entry = DirEntry::new(node, None, "refreshing".into());
            let name = NamespaceNode::new_anonymous(dir_entry);
            let file =
                name.open(current_task, OpenAccessCheck::skip(OpenFlags::RDONLY)).expect("open");

            let query = fio::NodeAttributesQuery::CREATION_TIME
                | fio::NodeAttributesQuery::ACCESS_TIME
                | fio::NodeAttributesQuery::MODIFICATION_TIME
                | fio::NodeAttributesQuery::CHANGE_TIME
                | fio::NodeAttributesQuery::MODE
                | fio::NodeAttributesQuery::UID
                | fio::NodeAttributesQuery::GID
                | fio::NodeAttributesQuery::RDEV
                | fio::NodeAttributesQuery::CONTENT_SIZE
                | fio::NodeAttributesQuery::STORAGE_SIZE
                | fio::NodeAttributesQuery::LINK_COUNT
                | fio::NodeAttributesQuery::ID;

            with_proxy::<fio::FileMarker, _>(
                current_task,
                &file,
                Credentials::root(),
                async |proxy| {
                    let (mutable, immutable) = proxy
                        .get_attributes(query)
                        .await
                        .expect("get_attributes fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("get_attributes");
                    assert_eq!(mutable.creation_time, None);
                    assert_eq!(mutable.access_time, Some(1111));
                    assert_eq!(mutable.modification_time, Some(2222));
                    assert_eq!(
                        mutable.mode,
                        Some((FileMode::IFREG | FileMode::from_bits(0o640)).bits())
                    );
                    assert_eq!(mutable.uid, Some(1234));
                    assert_eq!(mutable.gid, Some(5678));
                    assert_eq!(mutable.rdev, Some(DeviceId::new(10, 20).bits()));
                    assert_eq!(immutable.protocols, None);
                    assert_eq!(immutable.abilities, None);
                    assert_eq!(immutable.content_size, Some(4096));
                    assert_eq!(immutable.storage_size, Some((7 * DEFAULT_BYTES_PER_BLOCK) as u64));
                    assert_eq!(immutable.link_count, Some(3));
                    assert_eq!(immutable.id, Some(ino));
                    assert_eq!(immutable.change_time, Some(3333));

                    // Attributes omitted from `query` must be returned as `None`.
                    let (partial_mutable, partial_immutable) = proxy
                        .get_attributes(
                            fio::NodeAttributesQuery::UID | fio::NodeAttributesQuery::CONTENT_SIZE,
                        )
                        .await
                        .expect("partial get_attributes fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("partial get_attributes");
                    assert_eq!(partial_mutable.creation_time, None);
                    assert_eq!(partial_mutable.access_time, None);
                    assert_eq!(partial_mutable.modification_time, None);
                    assert_eq!(partial_mutable.mode, None);
                    assert_eq!(partial_mutable.uid, Some(1234));
                    assert_eq!(partial_mutable.gid, None);
                    assert_eq!(partial_mutable.rdev, None);
                    assert_eq!(partial_immutable.protocols, None);
                    assert_eq!(partial_immutable.abilities, None);
                    assert_eq!(partial_immutable.content_size, Some(4096));
                    assert_eq!(partial_immutable.storage_size, None);
                    assert_eq!(partial_immutable.link_count, None);
                    assert_eq!(partial_immutable.id, None);
                    assert_eq!(partial_immutable.change_time, None);

                    // Pre-1970 (negative) timestamps must clamp to 0.
                    negative_timestamps.store(true, Ordering::Relaxed);
                    let (mutable, immutable) = proxy
                        .get_attributes(query)
                        .await
                        .expect("negative timestamps fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("negative timestamps");
                    assert_eq!(mutable.creation_time, None);
                    assert_eq!(mutable.access_time, Some(0));
                    assert_eq!(mutable.modification_time, Some(0));
                    assert_eq!(immutable.change_time, Some(0));

                    // Refresh errors propagate to the FIDL caller.
                    refresh_error.store(true, Ordering::Relaxed);
                    assert_eq!(
                        proxy
                            .get_attributes(fio::NodeAttributesQuery::CONTENT_SIZE)
                            .await
                            .expect("get_attributes fidl")
                            .map_err(zx::Status::err_from_raw),
                        Err(zx::Status::IO)
                    );
                },
            )
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_get_size_refreshes_stale_node_size() {
        struct SeekableDummyFileOps;
        impl FileOps for SeekableDummyFileOps {
            fileops_impl_dataless!();
            fileops_impl_seekable!();
            fileops_impl_noop_sync!();
        }

        struct StaleSizeNodeOps {
            live_size: Arc<AtomicUsize>,
            fail_with_io: Arc<AtomicBool>,
        }
        impl FsNodeOps for StaleSizeNodeOps {
            fs_node_impl_not_dir!();

            fn create_file_ops(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _flags: OpenFlags,
            ) -> Result<Box<dyn FileOps>, Errno> {
                Ok(Box::new(SeekableDummyFileOps))
            }

            fn get_size(&self, _node: &FsNode, current_task: &CurrentTask) -> Result<usize, Errno> {
                // Schedule a future on the kernel's async executor and wait synchronously for it
                // so that blocking the executor thread during `get_size` or `seek` (for example
                // via synchronous `spawn_task`) would deadlock instead of completing.
                let (tx, rx) = sync_channel(1);
                current_task.kernel().kthreads.spawn_future(
                    move || async move {
                        let _ = tx.send(());
                    },
                    "test_get_size_executor_progress",
                );
                rx.recv().expect("async executor must remain unblocked during get_size");
                if self.fail_with_io.load(Ordering::Relaxed) {
                    return error!(EIO);
                }
                Ok(self.live_size.load(Ordering::Relaxed))
            }
        }

        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(kernel);
            let live_size = Arc::new(AtomicUsize::new(4));
            let fail_with_io = Arc::new(AtomicBool::new(false));
            let mut info = FsNodeInfo::new(
                FileMode::IFREG | FileMode::from_bits(0o644),
                current_task.current_fscred(),
            );
            info.size = 4;
            let node = fs.create_node(
                fs.allocate_ino(),
                StaleSizeNodeOps {
                    live_size: live_size.clone(),
                    fail_with_io: fail_with_io.clone(),
                },
                info,
            );
            let entry = DirEntry::new(node.clone(), None, "stale".into());
            let name = NamespaceNode::new_anonymous(entry);
            let file =
                name.open(current_task, OpenAccessCheck::skip(OpenFlags::RDONLY)).expect("open");

            // Advance live size while leaving cached `info().size` stale at 4.
            live_size.store(20, Ordering::Relaxed);
            assert_eq!(node.info().size, 4);

            // Exercise `file::File::get_size` directly (since `create_connection` uses
            // `RawIoConnection`, whose `Seek(End)` dispatches through `RawFileIoConnection::seek`).
            let conn = StarnixNodeConnection::from_opened_file(
                kernel,
                file.clone(),
                Credentials::root(),
                FileServerRegistry::get(kernel).get_stats("test"),
            );
            assert_eq!(file::File::get_size(conn.as_ref()).await, Ok(20));

            // Also verify FIDL `File.Seek(SeekOrigin::End, 0)` observes the refreshed size without
            // blocking the async executor, and that `get_size` errors propagate through both
            // `file::File::get_size` and FIDL `File.Seek`.
            assert_eq!(node.info().size, 4);
            with_proxy::<fio::FileMarker, _>(
                current_task,
                &file,
                Credentials::root(),
                async |proxy| {
                    let pos = proxy
                        .seek(fio::SeekOrigin::End, 0)
                        .await
                        .expect("seek fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("seek end");
                    assert_eq!(pos, 20);

                    fail_with_io.store(true, Ordering::Relaxed);
                    assert_eq!(file::File::get_size(conn.as_ref()).await, Err(zx::Status::IO));
                    assert_eq!(
                        proxy
                            .seek(fio::SeekOrigin::End, 0)
                            .await
                            .expect("seek error fidl")
                            .map_err(zx::Status::err_from_raw),
                        Err(zx::Status::IO)
                    );
                },
            )
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn get_attributes_reports_protocols_and_abilities_by_file_type() {
        spawn_kernel_and_run(async |current_task| {
            let fs = TmpFs::new_fs(&current_task.kernel());
            let ns = Namespace::new(fs.clone());
            let root = ns.root();

            // Sockets (`IFSOCK`) and block devices (`IFBLK`) have the `IFDIR` bit set in their
            // IFMT nibble; `get_attributes` must check `mode.is_dir()` and report `FILE` protocol
            // and file abilities rather than `DIRECTORY`.
            for (name_str, mode) in [
                ("sock", FileMode::IFSOCK | FileMode::from_bits(0o666)),
                ("blk", FileMode::IFBLK | FileMode::from_bits(0o660)),
            ] {
                let special_node = root
                    .create_node(current_task, name_str.into(), mode, DeviceId::NONE)
                    .expect("create special node");
                let special_file =
                    special_node.open(current_task, OpenFlags::PATH).expect("open special");
                with_proxy::<fio::NodeMarker, _>(
                    current_task,
                    &special_file,
                    Credentials::root(),
                    async |proxy| {
                        let (_, immutable) = proxy
                            .get_attributes(
                                fio::NodeAttributesQuery::PROTOCOLS
                                    | fio::NodeAttributesQuery::ABILITIES,
                            )
                            .await
                            .expect("special get_attributes fidl")
                            .map_err(zx::Status::err_from_raw)
                            .expect("special get_attributes");
                        assert_eq!(
                            immutable.protocols,
                            Some(fio::NodeProtocolKinds::FILE),
                            "expected FILE protocol for {name_str}"
                        );
                        assert_eq!(
                            immutable.abilities,
                            Some(
                                fio::Operations::GET_ATTRIBUTES
                                    | fio::Operations::UPDATE_ATTRIBUTES
                                    | fio::Operations::READ_BYTES
                                    | fio::Operations::WRITE_BYTES
                            ),
                            "expected file abilities for {name_str}"
                        );
                    },
                )
                .await;
            }

            // Symlinks (`IFLNK`) report `SYMLINK` protocol and `GET_ATTRIBUTES` ability.
            let link_node =
                root.create_symlink(current_task, "link".into(), "sock".into()).expect("symlink");
            let link_file = link_node
                .open(current_task, OpenFlags::PATH | OpenFlags::NOFOLLOW)
                .expect("open symlink");
            with_proxy::<fio::NodeMarker, _>(
                current_task,
                &link_file,
                Credentials::root(),
                async |proxy| {
                    let (_, immutable) = proxy
                        .get_attributes(
                            fio::NodeAttributesQuery::PROTOCOLS
                                | fio::NodeAttributesQuery::ABILITIES,
                        )
                        .await
                        .expect("symlink get_attributes fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("symlink get_attributes");
                    assert_eq!(immutable.protocols, Some(fio::NodeProtocolKinds::SYMLINK));
                    assert_eq!(immutable.abilities, Some(fio::Operations::GET_ATTRIBUTES));
                },
            )
            .await;

            // Directories (`IFDIR`) report `DIRECTORY` protocol and directory abilities.
            let dir_file = root.open(current_task, OpenFlags::RDONLY).expect("open dir");
            with_proxy::<fio::DirectoryMarker, _>(
                current_task,
                &dir_file,
                Credentials::root(),
                async |proxy| {
                    let (_, immutable) = proxy
                        .get_attributes(
                            fio::NodeAttributesQuery::PROTOCOLS
                                | fio::NodeAttributesQuery::ABILITIES,
                        )
                        .await
                        .expect("dir get_attributes fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("dir get_attributes");
                    assert_eq!(immutable.protocols, Some(fio::NodeProtocolKinds::DIRECTORY));
                    assert_eq!(
                        immutable.abilities,
                        Some(
                            fio::Operations::GET_ATTRIBUTES
                                | fio::Operations::UPDATE_ATTRIBUTES
                                | fio::Operations::ENUMERATE
                                | fio::Operations::TRAVERSE
                                | fio::Operations::MODIFY_DIRECTORY
                        )
                    );
                },
            )
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn get_attributes_enforces_selinux_getattr() {
        spawn_kernel_with_selinux_and_run(async |current_task, security_server| {
            struct CountingRefreshNodeOps {
                refreshes: Arc<AtomicU64>,
            }

            impl FsNodeOps for CountingRefreshNodeOps {
                fs_node_impl_not_dir!();

                fn create_file_ops(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    Ok(Box::new(DummyFileOps))
                }

                fn fetch_and_refresh_info<'a>(
                    &self,
                    _node: &FsNode,
                    current_task: &CurrentTask,
                    info: &'a DynamicLockDepRwLock<FsNodeInfo>,
                    _flags: StatxFlags,
                ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
                    assert_eq!(current_task.current_creds().euid, 1000);
                    self.refreshes.fetch_add(1, Ordering::Relaxed);
                    Ok(info.read())
                }
            }

            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);

            let refreshes = Arc::new(AtomicU64::new(0));
            let ino = fs.allocate_ino();
            let node = fs.create_node(
                ino,
                CountingRefreshNodeOps { refreshes: refreshes.clone() },
                FsNodeInfo::new(
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    current_task.current_fscred(),
                ),
            );
            let dir_entry = DirEntry::new(node, None, "selinux_file".into());
            security::fs_node_init_with_dentry_no_xattr(current_task, &dir_entry)
                .expect("init selinux label");
            let file = NamespaceNode::new_anonymous(dir_entry)
                .open(current_task, OpenAccessCheck::skip(OpenFlags::RDONLY))
                .expect("open file");
            let dir_file =
                fs.root().open_anonymous(current_task, OpenFlags::RDONLY).expect("open root");

            // Load a policy that does not grant `getattr` to `kernel_t` on `unlabeled_file_t`.
            // `handle_file` reopens the served file with `OpenAccessCheck::skip`, so permissive
            // mode here is just for the initial permissive `get_attributes` check before we toggle
            // enforcing mode.
            let policy_bytes = selinux_test_policies::HOOKS_TESTS_POLICY.to_vec();
            security_server.set_enforcing(false);
            security::selinuxfs_load_policy(current_task, policy_bytes).expect("load policy");

            let creds = Arc::new(Credentials::with_ids(1000, 1000));
            with_proxy::<fio::FileMarker, _>(current_task, &file, creds.clone(), async |proxy| {
                proxy
                    .get_attributes(fio::NodeAttributesQuery::CONTENT_SIZE)
                    .await
                    .expect("permissive get_attributes fidl")
                    .map_err(zx::Status::err_from_raw)
                    .expect("permissive get_attributes");
                assert_eq!(refreshes.load(Ordering::Relaxed), 1);

                // In enforcing mode, `GetAttributes` must be denied before calling
                // `fetch_and_refresh_info`.
                security_server.set_enforcing(true);
                assert_eq!(
                    proxy
                        .get_attributes(fio::NodeAttributesQuery::CONTENT_SIZE)
                        .await
                        .expect("enforcing get_attributes fidl")
                        .map_err(zx::Status::err_from_raw),
                    Err(zx::Status::ACCESS_DENIED)
                );
                assert_eq!(refreshes.load(Ordering::Relaxed), 1);

                // Switching back to permissive allows `GetAttributes` and refreshes node info.
                security_server.set_enforcing(false);
                proxy
                    .get_attributes(fio::NodeAttributesQuery::CONTENT_SIZE)
                    .await
                    .expect("permissive get_attributes fidl")
                    .map_err(zx::Status::err_from_raw)
                    .expect("permissive get_attributes");
                assert_eq!(refreshes.load(Ordering::Relaxed), 2);
            })
            .await;

            // Directory `GetAttributes` must enforce SELinux `getattr` as well.
            with_proxy::<fio::DirectoryMarker, _>(current_task, &dir_file, creds, async |proxy| {
                proxy
                    .get_attributes(fio::NodeAttributesQuery::PROTOCOLS)
                    .await
                    .expect("permissive dir get_attributes fidl")
                    .map_err(zx::Status::err_from_raw)
                    .expect("permissive dir get_attributes");

                security_server.set_enforcing(true);
                assert_eq!(
                    proxy
                        .get_attributes(fio::NodeAttributesQuery::PROTOCOLS)
                        .await
                        .expect("enforcing dir get_attributes fidl")
                        .map_err(zx::Status::err_from_raw),
                    Err(zx::Status::ACCESS_DENIED)
                );

                security_server.set_enforcing(false);
                proxy
                    .get_attributes(fio::NodeAttributesQuery::PROTOCOLS)
                    .await
                    .expect("permissive dir get_attributes fidl")
                    .map_err(zx::Status::err_from_raw)
                    .expect("permissive dir get_attributes");
            })
            .await;
        })
        .await;
    }

    async fn assert_node_closed_with(
        node_proxy: fio::NodeProxy,
        expected: zx::Status,
        context: &str,
    ) {
        let mut events = node_proxy.take_event_stream();
        let err = events.next().await.expect("event").expect_err("expected epitaph");
        assert!(
            matches!(
                err,
                fidl::Error::ClientChannelClosed {
                    epitaph: fidl::Epitaph::Explicit(Err(status)),
                    ..
                } if status == expected
            ),
            "expected {expected:?} for {context}, got {err:?}"
        );
    }

    async fn assert_open_fails(
        dir_proxy: &fio::DirectoryProxy,
        path: &str,
        flags: fio::Flags,
        expected: zx::Status,
    ) {
        let (node_proxy, node_server) = fidl::endpoints::create_proxy::<fio::NodeMarker>();
        dir_proxy
            .open(
                path,
                flags | fio::Flags::FLAG_SEND_REPRESENTATION,
                &fio::Options::default(),
                node_server.into_channel(),
            )
            .expect("open fidl");
        assert_node_closed_with(node_proxy, expected, &format!("open({path:?}, {flags:?})")).await;
    }

    async fn assert_dir_is_read_only(dir_proxy: &fio::DirectoryProxy, child: &str) {
        assert_eq!(
            update_dir_attrs(
                dir_proxy,
                &fio::MutableNodeAttributes { mode: Some(0o700), ..Default::default() },
            )
            .await,
            Err(zx::Status::BAD_HANDLE)
        );
        assert_eq!(
            dir_proxy
                .unlink(child, &fio::UnlinkOptions::default())
                .await
                .expect("unlink fidl")
                .map_err(zx::Status::err_from_raw),
            Err(zx::Status::ACCESS_DENIED)
        );
        for disallowed_flags in [
            fio::PERM_WRITABLE | fio::Flags::PROTOCOL_FILE,
            fio::Flags::PERM_UPDATE_ATTRIBUTES | fio::Flags::PROTOCOL_FILE,
        ] {
            assert_open_fails(dir_proxy, child, disallowed_flags, zx::Status::ACCESS_DENIED).await;
        }
    }

    async fn get_dir_mode(dir_proxy: &fio::DirectoryProxy) -> u32 {
        let (mutable, _) = dir_proxy
            .get_attributes(fio::NodeAttributesQuery::MODE)
            .await
            .expect("get_attributes fidl")
            .map_err(zx::Status::err_from_raw)
            .expect("get_attributes");
        mutable.mode.expect("mode")
    }

    async fn create_and_verify_file(dir_proxy: &fio::DirectoryProxy, path: &str, data: &[u8]) {
        let (file_proxy, file_server) = fidl::endpoints::create_proxy::<fio::FileMarker>();
        dir_proxy
            .open(
                path,
                fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::FLAG_MUST_CREATE
                    | fio::Flags::PROTOCOL_FILE,
                &fio::Options::default(),
                file_server.into_channel(),
            )
            .expect("open file fidl");
        let written = file_proxy
            .write(data)
            .await
            .expect("write fidl")
            .map_err(zx::Status::err_from_raw)
            .expect("write file");
        assert_eq!(written, data.len() as u64);
        file_proxy
            .seek(fio::SeekOrigin::Start, 0)
            .await
            .expect("seek fidl")
            .map_err(zx::Status::err_from_raw)
            .expect("seek file");
        let contents = file_proxy
            .read(data.len() as u64 + 16)
            .await
            .expect("read fidl")
            .map_err(zx::Status::err_from_raw)
            .expect("read file");
        assert_eq!(contents, data);
    }

    #[::fuchsia::test]
    async fn rdonly_directory_rejects_write_and_update_attributes() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            root.create_node(
                current_task,
                "child".into(),
                FileMode::IFREG | FileMode::from_bits(0o644),
                DeviceId::NONE,
            )
            .expect("create child");

            let dir_file = root
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open rdonly dir");
            with_proxy::<fio::DirectoryMarker, _>(
                current_task,
                &dir_file,
                Credentials::root(),
                async |dir_proxy| {
                    // Reading attributes, flags, and listing entries succeed on an O_RDONLY
                    // directory handle without granting writable rights.
                    assert_eq!(
                        get_dir_mode(dir_proxy).await,
                        (FileMode::IFDIR | FileMode::from_bits(0o1777)).bits()
                    );
                    let flags = dir_proxy
                        .get_flags()
                        .await
                        .expect("get_flags fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("get_flags");
                    assert!(
                        flags.contains(fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE),
                        "expected readable directory flags, got {flags:?}"
                    );
                    assert!(
                        !flags.intersects(
                            fio::Flags::PERM_WRITE_BYTES
                                | fio::Flags::PERM_MODIFY_DIRECTORY
                                | fio::Flags::PERM_UPDATE_ATTRIBUTES
                        ),
                        "O_RDONLY directory handle must not carry writable flags: {flags:?}"
                    );

                    assert!(
                        fuchsia_fs::directory::dir_contains(dir_proxy, "child")
                            .await
                            .expect("dir_contains")
                    );

                    // Cloning an O_RDONLY directory handle preserves PERM_READABLE / enumeration
                    // while rejecting writes and UPDATE_ATTRIBUTES.
                    let (cloned_proxy, cloned_server) =
                        fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                    dir_proxy.clone(cloned_server.into_channel().into()).expect("clone fidl");
                    let cloned_flags = cloned_proxy
                        .get_flags()
                        .await
                        .expect("cloned get_flags fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("cloned get_flags");
                    assert!(
                        cloned_flags.contains(fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE),
                        "expected readable cloned directory flags, got {cloned_flags:?}"
                    );
                    assert!(
                        !cloned_flags.intersects(
                            fio::Flags::PERM_WRITE_BYTES
                                | fio::Flags::PERM_MODIFY_DIRECTORY
                                | fio::Flags::PERM_UPDATE_ATTRIBUTES
                        ),
                        "cloned O_RDONLY directory must not carry writable flags: {cloned_flags:?}"
                    );
                    assert!(
                        fuchsia_fs::directory::dir_contains(&cloned_proxy, "child")
                            .await
                            .expect("cloned dir_contains")
                    );
                    assert_dir_is_read_only(&cloned_proxy, "child").await;

                    // Opening a child with readable rights succeeds, while UpdateAttributes,
                    // Unlink, and writable/UPDATE_ATTRIBUTES child opens must be rejected.
                    let (child_ro, child_ro_server) =
                        fidl::endpoints::create_proxy::<fio::FileMarker>();
                    dir_proxy
                        .open(
                            "child",
                            fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE,
                            &fio::Options::default(),
                            child_ro_server.into_channel(),
                        )
                        .expect("open fidl");
                    assert!(
                        child_ro
                            .get_attributes(fio::NodeAttributesQuery::MODE)
                            .await
                            .expect("child get_attributes fidl")
                            .is_ok()
                    );
                    assert_dir_is_read_only(dir_proxy, "child").await;

                    // PERM_INHERIT_WRITE must be stripped on an O_RDONLY directory handle
                    // (directory connections expand PERM_INHERIT_WRITE when the parent has write
                    // rights).
                    let (dir_inherit, dir_inherit_server) =
                        fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                    dir_proxy
                        .open(
                            ".",
                            fio::PERM_READABLE
                                | fio::Flags::PERM_INHERIT_WRITE
                                | fio::Flags::PROTOCOL_DIRECTORY,
                            &fio::Options::default(),
                            dir_inherit_server.into_channel(),
                        )
                        .expect("open fidl");
                    assert_dir_is_read_only(&dir_inherit, "child").await;
                },
            )
            .await;

            std::mem::drop(ns);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn rdonly_directory_serve_file_strips_write_and_preserves_non_readable() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            root.create_node(
                current_task,
                "child".into(),
                FileMode::IFREG | FileMode::from_bits(0o644),
                DeviceId::NONE,
            )
            .expect("create child");

            // Readable directory FileObjects carrying internal write/append flags (e.g. O_RDWR)
            // must be exported with strictly read-only (`R_STAR_DIR`) rights via `serve_file`.
            for write_flags in [OpenFlags::RDWR, OpenFlags::RDWR | OpenFlags::APPEND] {
                let dir_file = root
                    .open(current_task, OpenAccessCheck::skip(write_flags))
                    .expect("open dir with write flags");
                with_proxy::<fio::DirectoryMarker, _>(
                    current_task,
                    &dir_file,
                    Credentials::root(),
                    async |dir_proxy| {
                        let _ = get_dir_mode(dir_proxy).await;
                        let flags = dir_proxy
                            .get_flags()
                            .await
                            .expect("get_flags fidl")
                            .map_err(zx::Status::err_from_raw)
                            .expect("get_flags");
                        assert!(
                            flags.contains(fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE),
                            "expected readable directory flags for {write_flags:?}, got {flags:?}"
                        );
                        assert!(
                            !flags.intersects((fio::Flags::PERM_WRITE_BYTES | fio::Flags::PERM_MODIFY_DIRECTORY | fio::Flags::PERM_UPDATE_ATTRIBUTES) | fio::Flags::FILE_APPEND),
                            "expected write/append stripped for {write_flags:?}, got {flags:?}"
                        );
                        assert!(
                            fuchsia_fs::directory::dir_contains(dir_proxy, "child")
                                .await
                                .expect("dir_contains")
                        );
                        assert_dir_is_read_only(dir_proxy, "child").await;
                    },
                )
                .await;
            }

            // Non-readable directory FileObjects (O_WRONLY, O_ACCMODE, O_PATH) must not gain
            // read or write rights when served.
            for non_readable_flags in [
                OpenFlags::WRONLY | OpenFlags::DIRECTORY,
                OpenFlags::ACCESS_MASK | OpenFlags::DIRECTORY,
                OpenFlags::PATH,
                OpenFlags::PATH | OpenFlags::DIRECTORY,
                OpenFlags::PATH | OpenFlags::RDWR | OpenFlags::DIRECTORY | OpenFlags::APPEND,
            ] {
                let dir_file = root
                    .open(current_task, OpenAccessCheck::skip(non_readable_flags))
                    .expect("open non-readable dir");
                with_proxy::<fio::DirectoryMarker, _>(
                    current_task,
                    &dir_file,
                    Credentials::root(),
                    async |dir_proxy| {
                        let _ = get_dir_mode(dir_proxy).await;
                        let flags = dir_proxy
                            .get_flags()
                            .await
                            .expect("get_flags fidl")
                            .map_err(zx::Status::err_from_raw)
                            .expect("get_flags");
                        assert!(
                            !flags.intersects(
                                fio::Flags::PERM_ENUMERATE
                                    | fio::Flags::PERM_READ_BYTES
                                    | fio::Flags::PERM_WRITE_BYTES
                                    | fio::Flags::PERM_MODIFY_DIRECTORY
                                    | fio::Flags::PERM_UPDATE_ATTRIBUTES
                                    | fio::Flags::FILE_APPEND
                            ),
                            "expected non-readable directory flags for {non_readable_flags:?}, got {flags:?}"
                        );
                        let (status, _) =
                            dir_proxy.read_dirents(fio::MAX_BUF).await.expect("read_dirents fidl");
                        assert_eq!(
                            zx::Status::ok(status),
                            Err(zx::Status::ACCESS_DENIED),
                            "expected ACCESS_DENIED for read_dirents with {non_readable_flags:?}"
                        );
                        assert_dir_is_read_only(dir_proxy, "child").await;
                        assert_open_fails(
                            dir_proxy,
                            "child",
                            fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE,
                            zx::Status::ACCESS_DENIED,
                        )
                        .await;
                    },
                )
                .await;
            }

            std::mem::drop(ns);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn opath_directory_clone_and_reopen_on_non_readable_dir() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let exec_only_mode = FileMode::IFDIR | FileMode::from_bits(0o111);
            let exec_only = root
                .create_node(current_task, "exec_only".into(), exec_only_mode, DeviceId::NONE)
                .expect("create exec_only");
            assert_eq!(exec_only.entry.node.info().mode, exec_only_mode);

            let creds = Arc::new(unprivileged_creds(1000, 1000, vec![], Capabilities::empty()));
            let dir_file = exec_only
                .open(current_task, OpenFlags::PATH | OpenFlags::DIRECTORY)
                .expect("open O_PATH dir");
            with_proxy::<fio::DirectoryMarker, _>(
                current_task,
                &dir_file,
                creds,
                async |dir_proxy| {
                    // `Directory::Clone` on an `O_PATH` handle to a mode `0o111` directory does
                    // not request `ENUMERATE` and must reopen with `O_PATH` so it succeeds under
                    // unprivileged credentials without granting enumeration rights.
                    let (cloned_proxy, cloned_server) =
                        fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                    dir_proxy.clone(cloned_server.into_channel().into()).expect("clone fidl");
                    assert_eq!(get_dir_mode(&cloned_proxy).await, exec_only_mode.bits());
                    let (status, _) = cloned_proxy
                        .read_dirents(fio::MAX_BUF)
                        .await
                        .expect("cloned read_dirents fidl");
                    assert_eq!(zx::Status::ok(status), Err(zx::Status::ACCESS_DENIED));

                    // Reopening "." as a directory without `ENUMERATE` and as a node reference
                    // must also succeed via `O_PATH`.
                    let (reopened_proxy, reopened_server) =
                        fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                    dir_proxy
                        .open(
                            ".",
                            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PERM_GET_ATTRIBUTES,
                            &fio::Options::default(),
                            reopened_server.into_channel(),
                        )
                        .expect("reopen dir fidl");
                    assert_eq!(get_dir_mode(&reopened_proxy).await, exec_only_mode.bits());
                    let (status, _) = reopened_proxy
                        .read_dirents(fio::MAX_BUF)
                        .await
                        .expect("reopened read_dirents");
                    assert_eq!(zx::Status::ok(status), Err(zx::Status::ACCESS_DENIED));

                    let (node_proxy, node_server) =
                        fidl::endpoints::create_proxy::<fio::NodeMarker>();
                    dir_proxy
                        .open(
                            ".",
                            fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                            &fio::Options::default(),
                            node_server.into_channel(),
                        )
                        .expect("reopen node fidl");
                    let (mutable, _) = node_proxy
                        .get_attributes(fio::NodeAttributesQuery::MODE)
                        .await
                        .expect("node get_attributes fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("node get_attributes");
                    assert_eq!(mutable.mode, Some(exec_only_mode.bits()));

                    assert_open_fails(
                        dir_proxy,
                        ".",
                        fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PERM_ENUMERATE,
                        zx::Status::ACCESS_DENIED,
                    )
                    .await;
                },
            )
            .await;

            std::mem::drop(ns);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn serve_file_at_with_flags_exposes_writable_root() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            root.create_node(
                current_task,
                "target".into(),
                FileMode::IFREG | FileMode::from_bits(0o644),
                DeviceId::NONE,
            )
            .expect("create target");

            // Open root O_RDONLY (as Linux requires for directories) and serve it with explicit
            // rw* rights, matching `expose_root`.
            let root_file =
                root.open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY).expect("open");
            with_writable_dir_proxy(
                current_task,
                &root_file,
                Credentials::root(),
                async |dir_proxy| {
                    update_dir_attrs(
                        dir_proxy,
                        &fio::MutableNodeAttributes { mode: Some(0o755), ..Default::default() },
                    )
                    .await
                    .expect("root update_attributes");

                    let (file_proxy, file_server) =
                        fidl::endpoints::create_proxy::<fio::FileMarker>();
                    dir_proxy
                        .open(
                            "target",
                            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::PROTOCOL_FILE,
                            &fio::Options::default(),
                            file_server.into_channel(),
                        )
                        .expect("open fidl");
                    let written = file_proxy
                        .write(b"ok")
                        .await
                        .expect("write fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("write");
                    assert_eq!(written, 2);

                    update_file_attrs(
                        &file_proxy,
                        &fio::MutableNodeAttributes { mode: Some(0o600), ..Default::default() },
                    )
                    .await
                    .expect("target update_attributes");
                },
            )
            .await;

            std::mem::drop(ns);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn serve_file_at_with_flags_validates_directory_and_readability() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let reg_node = root
                .create_node(
                    current_task,
                    "regular".into(),
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create regular");

            // Serving a non-directory with `serve_file_at_with_flags` fails with ENOTDIR.
            for flags in [OpenFlags::RDONLY, OpenFlags::RDWR] {
                let reg_file = reg_node.open(current_task, flags).expect("open regular");
                let (_client, server) = fidl::endpoints::create_endpoints::<fio::NodeMarker>();
                let err = serve_file_at_with_flags(
                    server,
                    current_task,
                    &reg_file,
                    Credentials::root(),
                    fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE,
                )
                .expect_err("expected ENOTDIR for regular file");
                assert_eq!(err, errno!(ENOTDIR));
            }

            // Serving a non-readable directory with flags expanding to PERM_ENUMERATE fails with
            // EBADF.
            for non_readable_flags in [
                OpenFlags::PATH,
                OpenFlags::PATH | OpenFlags::DIRECTORY,
                OpenFlags::WRONLY | OpenFlags::DIRECTORY,
                OpenFlags::ACCESS_MASK | OpenFlags::DIRECTORY,
            ] {
                let dir_file = root
                    .open(current_task, OpenAccessCheck::skip(non_readable_flags))
                    .expect("open non-readable dir");
                for enum_flags in [
                    fio::PERM_READABLE,
                    fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PERM_ENUMERATE,
                    fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PERM_INHERIT_WRITE,
                    fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE | fio::PERM_WRITABLE,
                ] {
                    let (_client, server) = fidl::endpoints::create_endpoints::<fio::NodeMarker>();
                    let err = serve_file_at_with_flags(
                        server,
                        current_task,
                        &dir_file,
                        Credentials::root(),
                        enum_flags,
                    )
                    .expect_err("expected EBADF for PERM_ENUMERATE on non-readable dir");
                    assert_eq!(
                        err,
                        errno!(EBADF),
                        "expected EBADF for {non_readable_flags:?} with {enum_flags:?}"
                    );
                }

                // Non-enumerating flags on a non-readable directory still succeed.
                let (client, server) = fidl::endpoints::create_endpoints::<fio::NodeMarker>();
                let scope = serve_file_at_with_flags(
                    server,
                    current_task,
                    &dir_file,
                    Credentials::root(),
                    fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PERM_GET_ATTRIBUTES,
                )
                .expect("non-enumerating dir serve should succeed");
                with_served_proxy::<fio::DirectoryMarker, _>(client, scope, async |dir_proxy| {
                    let _ = get_dir_mode(dir_proxy).await;
                    let (status, _) =
                        dir_proxy.read_dirents(fio::MAX_BUF).await.expect("read_dirents fidl");
                    assert_eq!(zx::Status::ok(status), Err(zx::Status::ACCESS_DENIED));
                })
                .await;

                let (node_client, node_server) =
                    fidl::endpoints::create_endpoints::<fio::NodeMarker>();
                let node_scope = serve_file_at_with_flags(
                    node_server,
                    current_task,
                    &dir_file,
                    Credentials::root(),
                    fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                )
                .expect("PROTOCOL_NODE serve should succeed");
                with_served_proxy::<fio::NodeMarker, _>(
                    node_client,
                    node_scope,
                    async |node_proxy| {
                        assert!(
                            node_proxy
                                .get_attributes(fio::NodeAttributesQuery::MODE)
                                .await
                                .expect("node get_attributes fidl")
                                .is_ok()
                        );
                    },
                )
                .await;
            }

            // Serving a directory with invalid directory/node flags fails synchronously before
            // spawning a connection, regardless of whether the underlying handle is readable.
            let readable_dir = root
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open readable dir");
            let path_dir = root
                .open(current_task, OpenAccessCheck::skip(OpenFlags::PATH | OpenFlags::DIRECTORY))
                .expect("open path dir");
            for dir_file in [&readable_dir, &path_dir] {
                for (invalid_flags, expected_errno) in [
                    (fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE, errno!(EISDIR)),
                    (fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::FILE_TRUNCATE, errno!(EINVAL)),
                    (fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::FILE_APPEND, errno!(EINVAL)),
                    (
                        fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::FLAG_MAYBE_CREATE,
                        errno!(EINVAL),
                    ),
                    (fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::FLAG_MUST_CREATE, errno!(EINVAL)),
                    (fio::Flags::PROTOCOL_NODE | fio::Flags::FILE_TRUNCATE, errno!(EINVAL)),
                    (fio::Flags::PROTOCOL_NODE | fio::Flags::FILE_APPEND, errno!(EINVAL)),
                ] {
                    let (_client, server) = fidl::endpoints::create_endpoints::<fio::NodeMarker>();
                    let err = serve_file_at_with_flags(
                        server,
                        current_task,
                        dir_file,
                        Credentials::root(),
                        invalid_flags,
                    )
                    .expect_err("expected error for invalid directory/node flags");
                    assert_eq!(
                        err, expected_errno,
                        "unexpected errno for invalid flags {invalid_flags:?}"
                    );
                }
            }

            std::mem::drop(ns);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn open_symlink_semantics() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let ns = Namespace::new(TmpFs::new_fs(&kernel));
            let root = ns.root();

            let target_file = root
                .create_node(
                    current_task,
                    b"target_file".into(),
                    FileMode::IFREG | FileMode::ALLOW_ALL,
                    DeviceId::NONE,
                )
                .expect("create target_file");
            target_file
                .open(current_task, OpenAccessCheck::skip(OpenFlags::RDWR))
                .expect("open target_file")
                .write(current_task, &mut VecInputBuffer::new(b"secret"))
                .expect("write target_file");

            let target_dir = root
                .create_node(
                    current_task,
                    b"target_dir".into(),
                    FileMode::IFDIR | FileMode::ALLOW_ALL,
                    DeviceId::NONE,
                )
                .expect("create target_dir");
            target_dir
                .create_node(
                    current_task,
                    b"inside".into(),
                    FileMode::IFREG | FileMode::ALLOW_ALL,
                    DeviceId::NONE,
                )
                .expect("create inside");

            root.create_symlink(current_task, b"file_link".into(), b"target_file".into())
                .expect("create file_link");
            root.create_symlink(current_task, b"dir_link".into(), b"target_dir".into())
                .expect("create dir_link");
            root.create_symlink(current_task, b"dangling_link".into(), b"does_not_exist".into())
                .expect("create dangling_link");

            let magic_target = target_file.clone();
            let magic_node = root.entry.node.fs().create_node_and_allocate_node_id(
                CallbackSymlinkNode::new(move || Ok(SymlinkTarget::Node(magic_target.clone()))),
                FsNodeInfo::new(
                    FileMode::IFLNK | FileMode::ALLOW_ALL,
                    current_task.current_fscred(),
                ),
            );
            root.entry
                .create_entry(
                    current_task,
                    &MountInfo::detached(),
                    b"magic_link".into(),
                    |_, _, _| Ok(magic_node),
                )
                .expect("create magic_link");

            let oversized_node = root.entry.node.fs().create_node_and_allocate_node_id(
                CallbackSymlinkNode::new(|| {
                    let target = vec![b'a'; fio::MAX_PATH_LENGTH as usize + 1];
                    Ok(SymlinkTarget::Path(target.into()))
                }),
                FsNodeInfo::new(
                    FileMode::IFLNK | FileMode::ALLOW_ALL,
                    current_task.current_fscred(),
                ),
            );
            root.entry
                .create_entry(
                    current_task,
                    &MountInfo::detached(),
                    b"oversized_link".into(),
                    |_, _, _| Ok(oversized_node),
                )
                .expect("create oversized_link");

            let root_file =
                root.open(current_task, OpenAccessCheck::skip(OpenFlags::RDWR)).expect("open root");
            let (root_handle, scope) =
                serve_writable_dir(current_task, &root_file, Credentials::root());
            let dir_proxy =
                fidl::endpoints::ClientEnd::<fio::DirectoryMarker>::new(root_handle.into_channel())
                    .into_proxy();

            // Exercise Symlink::Describe without FLAG_SEND_REPRESENTATION.
            for (path, expected_target) in [
                ("file_link", b"target_file".as_slice()),
                ("magic_link", b"/target_file".as_slice()),
            ] {
                let (link_proxy, link_server) =
                    fidl::endpoints::create_proxy::<fio::SymlinkMarker>();
                dir_proxy
                    .open(
                        path,
                        fio::Flags::PROTOCOL_SYMLINK | fio::Flags::PERM_GET_ATTRIBUTES,
                        &fio::Options::default(),
                        link_server.into_channel(),
                    )
                    .expect("open symlink via Directory::Open");
                let info = link_proxy.describe().await.expect("Symlink::Describe");
                assert_eq!(info.target.as_deref(), Some(expected_target), "path={path}");
            }

            // Oversized symlink targets fail with BAD_PATH on Symlink::Describe instead of
            // failing FIDL encoding.
            {
                let (link_proxy, link_server) =
                    fidl::endpoints::create_proxy::<fio::SymlinkMarker>();
                dir_proxy
                    .open(
                        "oversized_link",
                        fio::Flags::PROTOCOL_SYMLINK | fio::Flags::PERM_GET_ATTRIBUTES,
                        &fio::Options::default(),
                        link_server.into_channel(),
                    )
                    .expect("open oversized_link via Directory::Open");
                assert!(matches!(
                    link_proxy.describe().await,
                    Err(fidl::Error::ClientChannelClosed {
                        epitaph: fidl::Epitaph::Explicit(Err(zx::Status::BAD_PATH)),
                        ..
                    })
                ));
            }

            let root_channel =
                dir_proxy.into_channel().expect("into_channel").into_zx_channel().into();
            fuchsia_async::unblock(move || {
                let root_zxio = Zxio::create(root_channel).expect("zxio create failed");
                let mut buf = [0u8; 16];

                let link_zxio = root_zxio
                    .open("file_link", fio::PERM_READABLE, ZxioOpenOptions::default())
                    .expect("open file_link");
                assert_eq!(link_zxio.read_link().expect("read_link"), b"target_file");
                assert_eq!(link_zxio.read(&mut buf), Err(zx::Status::WRONG_TYPE));

                for (path, flags, expected_target) in [
                    (
                        "file_link",
                        fio::PERM_WRITABLE
                            | fio::Flags::PERM_GET_ATTRIBUTES
                            | fio::Flags::FILE_TRUNCATE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PROTOCOL_SYMLINK,
                        b"target_file".as_slice(),
                    ),
                    ("magic_link", fio::PERM_READABLE, b"/target_file".as_slice()),
                    ("dangling_link", fio::PERM_READABLE, b"does_not_exist".as_slice()),
                ] {
                    let zxio = root_zxio
                        .open(path, flags, ZxioOpenOptions::default())
                        .unwrap_or_else(|e| panic!("open {path} ({flags:?}): {e}"));
                    assert_eq!(zxio.read_link().expect("read_link"), expected_target);
                }

                let node_zxio = root_zxio
                    .open(
                        "file_link",
                        fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                        ZxioOpenOptions::default(),
                    )
                    .expect("open symlink with PROTOCOL_NODE");
                let node_attrs = node_zxio
                    .attr_get(zxio_node_attr_has_t {
                        protocols: true,
                        mode: true,
                        ..Default::default()
                    })
                    .expect("attr_get on symlink node");
                assert_eq!(node_attrs.protocols, syncio::zxio::ZXIO_NODE_PROTOCOL_SYMLINK);
                assert_eq!(FileMode::from_bits(node_attrs.mode) & FileMode::IFMT, FileMode::IFLNK);

                let err_cases = [
                    (
                        "file_link",
                        fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE,
                        zx::Status::WRONG_TYPE,
                    ),
                    // zxio uses FLAG_SEND_REPRESENTATION, which must also surface BAD_PATH.
                    ("oversized_link", fio::PERM_READABLE, zx::Status::BAD_PATH),
                    ("file_link", fio::Flags::PROTOCOL_SYMLINK, zx::Status::INVALID_ARGS),
                    (
                        "file_link",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                        zx::Status::WRONG_TYPE,
                    ),
                    ("dir_link/inside", fio::PERM_READABLE, zx::Status::NOT_DIR),
                    ("dir_link/", fio::PERM_READABLE, zx::Status::NOT_DIR),
                    (
                        "file_link",
                        fio::Flags::PROTOCOL_FILE
                            | fio::Flags::FLAG_MAYBE_CREATE
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE,
                        zx::Status::WRONG_TYPE,
                    ),
                    (
                        "file_link",
                        fio::Flags::PROTOCOL_FILE
                            | fio::Flags::FLAG_MUST_CREATE
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE,
                        zx::Status::ALREADY_EXISTS,
                    ),
                    (
                        "dangling_link",
                        fio::Flags::PROTOCOL_FILE
                            | fio::Flags::FLAG_MAYBE_CREATE
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE,
                        zx::Status::WRONG_TYPE,
                    ),
                    (
                        "dir_link",
                        fio::Flags::PROTOCOL_FILE
                            | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE,
                        zx::Status::NOT_DIR,
                    ),
                ];
                for (path, flags, expected) in err_cases {
                    assert_eq!(
                        root_zxio.open(path, flags, ZxioOpenOptions::default()).err(),
                        Some(expected),
                        "path={path}, flags={flags:?}"
                    );
                }

                // Symlink opens and creates must not create dangling target or truncate target_file.
                assert_eq!(
                    root_zxio
                        .open("does_not_exist", fio::PERM_READABLE, ZxioOpenOptions::default())
                        .err(),
                    Some(zx::Status::NOT_FOUND)
                );
                let target_zxio = root_zxio
                    .open("target_file", fio::PERM_READABLE, ZxioOpenOptions::default())
                    .expect("open target_file");
                let n = target_zxio.read(&mut buf).expect("read target_file");
                assert_eq!(&buf[..n], b"secret");
            })
            .await;

            drop(target_file);
            scope.shutdown();
            scope.wait().await;
            std::mem::drop(ns);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn expose_root_clone_and_reopen_on_readonly_root_mount() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let rw_setup_ns = Namespace::new(root_fs.clone());
            rw_setup_ns
                .root()
                .create_node(
                    current_task,
                    "subdir".into(),
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    DeviceId::NONE,
                )
                .expect("create subdir");
            rw_setup_ns
                .root()
                .create_node(
                    current_task,
                    "rw_mount".into(),
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    DeviceId::NONE,
                )
                .expect("create rw_mount");
            rw_setup_ns
                .root()
                .create_node(
                    current_task,
                    "ro_file".into(),
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create ro_file");

            // Mount the root filesystem read-only (modeling a read-only container rootfs such as
            // `remote_bundle` `/`) with a writable submount underneath it.
            let ro_ns = Namespace::new_with_flags(root_fs, MountpointFlags::RDONLY);
            let ro_root = ro_ns.root();
            let submount_point = ro_root
                .lookup_child(current_task, &mut LookupContext::default(), "rw_mount".into())
                .expect("lookup rw_mount");
            let rw_subfs = TmpFs::new_fs(&kernel);
            submount_point
                .mount(WhatToMount::Fs(rw_subfs), MountpointFlags::empty())
                .expect("mount writable subfs");

            let root_file = ro_root
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open ro root");
            with_writable_dir_proxy(
                current_task,
                &root_file,
                Credentials::root(),
                async |root_proxy| {
                    // `Directory::Clone`, `open(".", PERM_READABLE | PERM_WRITABLE)`,
                    // `open(".", PROTOCOL_DIRECTORY | PERM_INHERIT_WRITE)`, and
                    // `open(".", PROTOCOL_NODE | PERM_GET_ATTRIBUTES)` must succeed on the
                    // read-only root mount, and directory handles must retain enumeration rights.
                    let (cloned_proxy, cloned_server) =
                        fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                    root_proxy.clone(cloned_server.into_channel().into()).expect("clone fidl");
                    let _ = get_dir_mode(&cloned_proxy).await;
                    assert!(
                        fuchsia_fs::directory::dir_contains(&cloned_proxy, "rw_mount")
                            .await
                            .expect("cloned dir_contains")
                    );

                    let (reopened_proxy, reopened_server) =
                        fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                    root_proxy
                        .open(
                            ".",
                            fio::PERM_READABLE | fio::PERM_WRITABLE,
                            &fio::Options::default(),
                            reopened_server.into_channel(),
                        )
                        .expect("reopen dot fidl");
                    let _ = get_dir_mode(&reopened_proxy).await;
                    assert!(
                        fuchsia_fs::directory::dir_contains(&reopened_proxy, "rw_mount")
                            .await
                            .expect("reopened dir_contains")
                    );

                    let (inherit_proxy, inherit_server) =
                        fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                    root_proxy
                        .open(
                            ".",
                            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PERM_INHERIT_WRITE,
                            &fio::Options::default(),
                            inherit_server.into_channel(),
                        )
                        .expect("reopen dot inherit_write fidl");
                    assert!(
                        fuchsia_fs::directory::dir_contains(&inherit_proxy, "rw_mount")
                            .await
                            .expect("inherit_write dir_contains")
                    );
                    let inherit_flags = inherit_proxy
                        .get_flags()
                        .await
                        .expect("inherit_write get_flags fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("inherit_write get_flags");
                    assert!(
                        inherit_flags.contains(
                            fio::Flags::PERM_MODIFY_DIRECTORY
                                | fio::Flags::PERM_WRITE_BYTES
                                | fio::Flags::PERM_UPDATE_ATTRIBUTES
                        ),
                        "expected inherited write flags, got {inherit_flags:?}"
                    );

                    // Reopening `.` with `PERM_READABLE | PERM_INHERIT_WRITE` grants `TRAVERSE`
                    // plus inherited write rights, allowing writes inside the writable submount.
                    let (rw_inherit_proxy, rw_inherit_server) =
                        fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                    root_proxy
                        .open(
                            ".",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::PERM_READABLE
                                | fio::Flags::PERM_INHERIT_WRITE,
                            &fio::Options::default(),
                            rw_inherit_server.into_channel(),
                        )
                        .expect("reopen dot readable inherit_write fidl");
                    create_and_verify_file(&rw_inherit_proxy, "rw_mount/inherit_out", b"ok").await;

                    for (invalid_flags, expected_status) in [
                        (fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE, zx::Status::NOT_FILE),
                        (
                            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::FILE_TRUNCATE,
                            zx::Status::INVALID_ARGS,
                        ),
                        (
                            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::FILE_APPEND,
                            zx::Status::INVALID_ARGS,
                        ),
                        (
                            fio::Flags::PROTOCOL_NODE | fio::Flags::PROTOCOL_FILE,
                            zx::Status::NOT_FILE,
                        ),
                        (
                            fio::Flags::PROTOCOL_NODE | fio::Flags::FILE_TRUNCATE,
                            zx::Status::INVALID_ARGS,
                        ),
                        (
                            fio::Flags::PROTOCOL_NODE | fio::Flags::FILE_APPEND,
                            zx::Status::INVALID_ARGS,
                        ),
                    ] {
                        assert_open_fails(root_proxy, ".", invalid_flags, expected_status).await;
                    }

                    let (node_proxy, node_server) =
                        fidl::endpoints::create_proxy::<fio::NodeMarker>();
                    root_proxy
                        .open(
                            ".",
                            fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                            &fio::Options::default(),
                            node_server.into_channel(),
                        )
                        .expect("reopen dot as node fidl");
                    assert!(
                        node_proxy
                            .get_attributes(fio::NodeAttributesQuery::MODE)
                            .await
                            .expect("node get_attributes fidl")
                            .is_ok()
                    );

                    // Opening an existing subdirectory under the RO root with writable rights
                    // (including maybe-create directory opens) succeeds (so traversal into
                    // writable submounts works), while mutating the RO root or opening an RO file
                    // for writing still fails with ACCESS_DENIED.
                    for flags in [
                        fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::PROTOCOL_DIRECTORY,
                        fio::PERM_READABLE | fio::PERM_WRITABLE,
                        fio::PERM_READABLE
                            | fio::PERM_WRITABLE
                            | fio::Flags::FLAG_MAYBE_CREATE
                            | fio::Flags::PROTOCOL_DIRECTORY,
                    ] {
                        let sub_proxy =
                            open_child::<fio::DirectoryMarker>(&cloned_proxy, "subdir", flags);
                        assert_empty_dir(
                            &sub_proxy,
                            Some(FileMode::IFDIR | FileMode::from_bits(0o755)),
                        )
                        .await;
                    }
                    assert_open_fails(
                        &cloned_proxy,
                        "missing_subdir",
                        fio::PERM_READABLE
                            | fio::PERM_WRITABLE
                            | fio::Flags::FLAG_MAYBE_CREATE
                            | fio::Flags::PROTOCOL_DIRECTORY,
                        zx::Status::ACCESS_DENIED,
                    )
                    .await;
                    assert_child_enoent(current_task, &ro_root, "missing_subdir");
                    assert_open_fails(
                        &cloned_proxy,
                        "subdir",
                        fio::PERM_READABLE
                            | fio::PERM_WRITABLE
                            | fio::Flags::FLAG_MUST_CREATE
                            | fio::Flags::PROTOCOL_DIRECTORY,
                        zx::Status::ALREADY_EXISTS,
                    )
                    .await;
                    assert_open_fails(
                        &cloned_proxy,
                        "missing_subdir",
                        fio::PERM_READABLE
                            | fio::PERM_WRITABLE
                            | fio::Flags::FLAG_MUST_CREATE
                            | fio::Flags::PROTOCOL_DIRECTORY,
                        zx::Status::ACCESS_DENIED,
                    )
                    .await;
                    assert_child_enoent(current_task, &ro_root, "missing_subdir");
                    assert_eq!(
                        update_dir_attrs(
                            &cloned_proxy,
                            &fio::MutableNodeAttributes { mode: Some(0o700), ..Default::default() },
                        )
                        .await,
                        Err(zx::Status::ACCESS_DENIED)
                    );
                    assert_open_fails(
                        &cloned_proxy,
                        "ro_file",
                        fio::PERM_WRITABLE | fio::Flags::PROTOCOL_FILE,
                        zx::Status::ACCESS_DENIED,
                    )
                    .await;

                    // Creating files and directories inside the writable submount via the cloned
                    // root proxy succeeds.
                    create_and_verify_file(&cloned_proxy, "rw_mount/out", b"ok").await;
                    let rw_mount_proxy = open_child::<fio::DirectoryMarker>(
                        &cloned_proxy,
                        "rw_mount",
                        fio::PERM_READABLE
                            | fio::PERM_WRITABLE
                            | fio::Flags::FLAG_MAYBE_CREATE
                            | fio::Flags::PROTOCOL_DIRECTORY,
                    );
                    assert_eq!(
                        FileMode::from_bits(get_dir_mode(&rw_mount_proxy).await) & FileMode::IFMT,
                        FileMode::IFDIR
                    );
                    assert!(
                        fuchsia_fs::directory::dir_contains(&rw_mount_proxy, "out")
                            .await
                            .expect("rw_mount dir_contains out")
                    );
                    for (sub_name, create_flag) in [
                        ("rw_mount/new_dir", fio::Flags::FLAG_MUST_CREATE),
                        ("rw_mount/new_dir", fio::Flags::FLAG_MAYBE_CREATE),
                        ("rw_mount/maybe_dir", fio::Flags::FLAG_MAYBE_CREATE),
                    ] {
                        let created_proxy = open_child::<fio::DirectoryMarker>(
                            &cloned_proxy,
                            sub_name,
                            fio::PERM_READABLE
                                | fio::PERM_WRITABLE
                                | create_flag
                                | fio::Flags::PROTOCOL_DIRECTORY,
                        );
                        assert_empty_dir(&created_proxy, None).await;
                    }
                    for dir_name in ["new_dir", "maybe_dir"] {
                        assert!(
                            fuchsia_fs::directory::dir_contains(&rw_mount_proxy, dir_name)
                                .await
                                .expect("rw_mount dir_contains subdir"),
                            "rw_mount should contain {dir_name}"
                        );
                    }
                },
            )
            .await;

            std::mem::drop(ro_ns);
            std::mem::drop(rw_setup_ns);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn serve_file_strips_append_for_directory() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let reg_node = root
                .create_node(
                    current_task,
                    "child".into(),
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create child");

            // Exporting a directory opened with O_RDONLY | O_APPEND (or with O_APPEND later set
            // via fcntl(F_SETFL)) must succeed as a read-only directory instead of failing with
            // INVALID_ARGS.
            let dir_open_append = root
                .open(current_task, OpenFlags::RDONLY | OpenFlags::APPEND)
                .expect("open dir with O_APPEND");
            assert!(dir_open_append.flags().contains(OpenFlags::APPEND));
            with_proxy::<fio::DirectoryMarker, _>(
                current_task,
                &dir_open_append,
                Credentials::root(),
                async |dir_proxy| {
                    let _ = get_dir_mode(dir_proxy).await;
                    assert_dir_is_read_only(dir_proxy, "child").await;
                },
            )
            .await;

            // Also verify `to_handle` after setting O_APPEND via `update_file_flags` (F_SETFL).
            let dir_setfl_append = root
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open dir");
            dir_setfl_append.update_file_flags(OpenFlags::APPEND, OpenFlags::APPEND);
            let handle =
                dir_setfl_append.to_handle(current_task).expect("to_handle").expect("handle");
            let dir_proxy = ClientEnd::<fio::DirectoryMarker>::new(handle.into()).into_proxy();
            let _ = get_dir_mode(&dir_proxy).await;
            assert_dir_is_read_only(&dir_proxy, "child").await;
            let _ = dir_proxy.close().await;
            drop(dir_proxy);

            // Regular files must retain O_APPEND when served via `serve_file`.
            let init_file = reg_node.open(current_task, OpenFlags::RDWR).expect("open init");
            init_file.write(current_task, &mut VecInputBuffer::new(b"hello")).expect("write init");
            drop(init_file);

            let append_file = reg_node
                .open(current_task, OpenFlags::RDWR | OpenFlags::APPEND)
                .expect("open append");
            with_proxy::<fio::FileMarker, _>(
                current_task,
                &append_file,
                Credentials::root(),
                async |file_proxy| {
                    let flags = file_proxy
                        .get_flags()
                        .await
                        .expect("get_flags fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("get_flags");
                    assert!(
                        flags.contains(fio::Flags::FILE_APPEND),
                        "expected FILE_APPEND in file flags, got {flags:?}"
                    );
                    let written = file_proxy
                        .write(b" world")
                        .await
                        .expect("write fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("write append");
                    assert_eq!(written, 6);
                    file_proxy
                        .seek(fio::SeekOrigin::Start, 0)
                        .await
                        .expect("seek fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("seek");
                    let contents = file_proxy
                        .read(16)
                        .await
                        .expect("read fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("read");
                    assert_eq!(contents, b"hello world");
                },
            )
            .await;

            std::mem::drop(ns);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn serve_directory_reopens_with_safe_flags() {
        spawn_kernel_and_run(async |current_task| {
            // Custom directory node that records the `OpenFlags` passed to `create_file_ops` and
            // rejects writable opens (like a locked encrypted `RemoteNode` directory returning
            // `ENOKEY`).
            struct RecordingDirOps {
                recorded_flags: Arc<starnix_sync::Mutex<Vec<OpenFlags>>>,
            }

            impl FsNodeOps for RecordingDirOps {
                fs_node_impl_dir_readonly_ops!();

                fn create_file_ops(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    if flags.can_write() {
                        return error!(ENOKEY);
                    }
                    self.recorded_flags.lock().push(flags);
                    Ok(Box::new(MemoryDirectoryFile::new()))
                }

                fn lookup(
                    &self,
                    _entry: &DirEntry,
                    _current_task: &CurrentTask,
                    _name: &FsStr,
                ) -> Result<FsNodeHandle, Errno> {
                    error!(ENOENT)
                }
            }

            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let recorded_flags = Arc::new(starnix_sync::Mutex::new(Vec::new()));
            let dir_node = fs.create_node(
                fs.allocate_ino(),
                RecordingDirOps { recorded_flags: recorded_flags.clone() },
                FsNodeInfo::new(
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    current_task.current_fscred(),
                ),
            );
            let dir_ns =
                NamespaceNode::new_anonymous(DirEntry::new(dir_node, None, "rec_dir".into()));

            // 1. Exporting an `O_RDWR` directory via `serve_file` must reopen inside `handle_file`
            // with `RDONLY | DIRECTORY` rather than `O_RDWR` (so `create_file_ops` never sees
            // `can_write() == true`).
            let rdwr_file = FileObject::new(
                current_task,
                Box::new(MemoryDirectoryFile::new()),
                dir_ns.clone(),
                OpenFlags::RDWR | OpenFlags::DIRECTORY,
            )
            .expect("FileObject::new O_RDWR dir");
            recorded_flags.lock().clear();
            with_proxy::<fio::DirectoryMarker, _>(
                current_task,
                &rdwr_file,
                Credentials::root(),
                async |dir_proxy| {
                    assert!(
                        dir_proxy
                            .get_attributes(fio::NodeAttributesQuery::MODE)
                            .await
                            .expect("get_attributes fidl")
                            .is_ok()
                    );
                    let (status, _) =
                        dir_proxy.read_dirents(fio::MAX_BUF).await.expect("read_dirents fidl");
                    zx::Status::ok(status).expect("read_dirents");
                },
            )
            .await;
            assert_eq!(*recorded_flags.lock(), vec![OpenFlags::RDONLY | OpenFlags::DIRECTORY]);

            // 2. Exporting a non-readable directory (`O_WRONLY | O_DIRECTORY`) via `serve_file`
            // must reopen with `O_PATH` (never calling `create_file_ops` or passing write flags).
            let wronly_file = FileObject::new(
                current_task,
                Box::new(MemoryDirectoryFile::new()),
                dir_ns.clone(),
                OpenFlags::WRONLY | OpenFlags::DIRECTORY,
            )
            .expect("FileObject::new O_WRONLY dir");
            recorded_flags.lock().clear();
            with_proxy::<fio::DirectoryMarker, _>(
                current_task,
                &wronly_file,
                Credentials::root(),
                async |dir_proxy| {
                    assert!(
                        dir_proxy
                            .get_attributes(fio::NodeAttributesQuery::MODE)
                            .await
                            .expect("get_attributes fidl")
                            .is_ok()
                    );
                },
            )
            .await;
            assert!(
                recorded_flags.lock().is_empty(),
                "non-readable directory export should reopen with O_PATH without create_file_ops"
            );

            // 3. `serve_file_at_with_flags` on an `O_RDONLY` directory with non-enumerating flags
            // (`PROTOCOL_DIRECTORY | PERM_GET_ATTRIBUTES` or `PROTOCOL_NODE | PERM_GET_ATTRIBUTES`)
            // reopens with `O_PATH` (skipping `create_file_ops`), whereas writable enumerating
            // exports reopen with `RDONLY | DIRECTORY`.
            let rdonly_file = dir_ns
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open rdonly dir");
            for non_enum_flags in [
                fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PERM_GET_ATTRIBUTES,
                fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
            ] {
                recorded_flags.lock().clear();
                let (client, server) = fidl::endpoints::create_endpoints::<fio::NodeMarker>();
                let scope = serve_file_at_with_flags(
                    server,
                    current_task,
                    &rdonly_file,
                    Credentials::root(),
                    non_enum_flags,
                )
                .expect("serve non-enumerating dir");
                with_served_proxy::<fio::NodeMarker, _>(client, scope, async |node_proxy| {
                    assert!(
                        node_proxy
                            .get_attributes(fio::NodeAttributesQuery::MODE)
                            .await
                            .expect("get_attributes fidl")
                            .is_ok()
                    );
                })
                .await;
                assert!(
                    recorded_flags.lock().is_empty(),
                    "non-enumerating export {non_enum_flags:?} should reopen with O_PATH"
                );
            }

            recorded_flags.lock().clear();
            with_writable_dir_proxy(
                current_task,
                &rdonly_file,
                Credentials::root(),
                async |dir_proxy| {
                    assert!(
                        dir_proxy
                            .get_attributes(fio::NodeAttributesQuery::MODE)
                            .await
                            .expect("get_attributes fidl")
                            .is_ok()
                    );
                },
            )
            .await;
            assert_eq!(*recorded_flags.lock(), vec![OpenFlags::RDONLY | OpenFlags::DIRECTORY]);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn protocol_node_open_uses_opath() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let mut open_close_events = register_notify_hook_with_mask(
                &kernel,
                InotifyMask::OPEN | InotifyMask::CLOSE_NOWRITE,
            );

            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let unreadable_mode = FileMode::IFREG | FileMode::from_bits(0o000);
            let secret = root
                .create_node(current_task, "secret".into(), unreadable_mode, DeviceId::NONE)
                .expect("create secret");
            assert_eq!(secret.entry.node.info().mode, unreadable_mode);

            let no_read_dir_mode = FileMode::IFDIR | FileMode::from_bits(0o111);
            let no_read_dir = root
                .create_node(current_task, "no_read_dir".into(), no_read_dir_mode, DeviceId::NONE)
                .expect("create no_read_dir");

            let fifo_mode = FileMode::IFIFO | FileMode::from_bits(0o644);
            let fifo = root
                .create_node(current_task, "fifo".into(), fifo_mode, DeviceId::NONE)
                .expect("create fifo");

            let sock_mode = FileMode::IFSOCK | FileMode::from_bits(0o644);
            root.create_node(current_task, "sock".into(), sock_mode, DeviceId::NONE)
                .expect("create sock");

            root.create_symlink(current_task, "link_to_secret".into(), "secret".into())
                .expect("create link_to_secret");
            root.create_symlink(current_task, "link_to_secret_slash".into(), "secret/".into())
                .expect("create link_to_secret_slash");
            root.create_symlink(current_task, "link_to_no_read_dir".into(), "no_read_dir".into())
                .expect("create link_to_no_read_dir");
            root.create_symlink(current_task, "dangling_link".into(), "missing_target".into())
                .expect("create dangling_link");

            let writable_mode = FileMode::IFREG | FileMode::from_bits(0o666);
            let writable = root
                .create_node(current_task, "writable".into(), writable_mode, DeviceId::NONE)
                .expect("create writable");
            let writable_file =
                writable.open(current_task, OpenFlags::WRONLY).expect("open writable");
            let mut input = VecInputBuffer::new(b"keep-me");
            assert_eq!(writable_file.write(current_task, &mut input).expect("write"), 7);
            drop(writable_file);

            let creds = Arc::new(unprivileged_creds(1000, 1000, vec![], Capabilities::empty()));
            let dir_file = root
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open root dir");
            let watch_key = WeakKey::from(&dir_file);
            for (wd, watched) in [(1, &secret), (2, &no_read_dir), (3, &fifo)] {
                watched.entry.node.ensure_watchers().add(
                    InotifyMask::OPEN | InotifyMask::CLOSE_NOWRITE,
                    WdNumber::from_raw(wd),
                    watch_key.clone(),
                );
            }

            // Valid `PROTOCOL_NODE` opens resolved to a directory select `O_PATH | O_DIRECTORY`.
            for dir_node_flags in [
                fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                fio::Flags::PROTOCOL_NODE
                    | fio::Flags::PROTOCOL_DIRECTORY
                    | fio::Flags::PERM_GET_ATTRIBUTES,
                fio::Flags::PROTOCOL_NODE
                    | fio::Flags::PROTOCOL_DIRECTORY
                    | fio::Flags::PROTOCOL_FILE
                    | fio::Flags::PERM_GET_ATTRIBUTES,
                fio::Flags::PROTOCOL_NODE | fio::PERM_READABLE | fio::PERM_WRITABLE,
            ] {
                assert_eq!(
                    try_directory_open_flags(dir_node_flags),
                    Ok(OpenFlags::PATH | OpenFlags::DIRECTORY),
                    "PROTOCOL_NODE directory flags {dir_node_flags:?} should open with O_PATH | O_DIRECTORY"
                );
            }
            assert_eq!(
                try_directory_open_flags(
                    fio::Flags::PROTOCOL_NODE | fio::Flags::from_bits_retain(1 << 63)
                ),
                Err(zx::Status::INVALID_ARGS),
                "try_directory_open_flags should reject unknown flag bits with PROTOCOL_NODE"
            );

            with_writable_dir_proxy(current_task, &dir_file, creds, async |dir_proxy| {
                // Protocol mismatches with `PROTOCOL_NODE` fail before creating a `FileObject`
                // (`NOT_DIR`, `NOT_FILE`, or `WRONG_TYPE`) and must emit zero `IN_OPEN` /
                // `IN_CLOSE_NOWRITE` events, while non-node `PROTOCOL_FILE | PERM_READABLE` on an
                // unreadable file fails with `ACCESS_DENIED` (also before opening).
                for (path, mismatched_flags, expected_status) in [
                    (
                        "secret",
                        fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE,
                        zx::Status::ACCESS_DENIED,
                    ),
                    (
                        "secret",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                        zx::Status::NOT_DIR,
                    ),
                    (
                        "fifo",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                        zx::Status::NOT_DIR,
                    ),
                    (
                        "no_read_dir",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                        zx::Status::NOT_FILE,
                    ),
                    (
                        "secret",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_SYMLINK
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                        zx::Status::WRONG_TYPE,
                    ),
                    (
                        "no_read_dir",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_SYMLINK
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                        zx::Status::WRONG_TYPE,
                    ),
                    (
                        "secret",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_SERVICE
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                        zx::Status::WRONG_TYPE,
                    ),
                    (
                        "no_read_dir",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_SERVICE
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                        zx::Status::WRONG_TYPE,
                    ),
                    (
                        "link_to_secret",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                        zx::Status::WRONG_TYPE,
                    ),
                    (
                        "link_to_no_read_dir",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                        zx::Status::WRONG_TYPE,
                    ),
                ] {
                    assert_open_fails(dir_proxy, path, mismatched_flags, expected_status).await;
                }
                assert!(
                    open_close_events.try_recv().is_err(),
                    "mismatched PROTOCOL_NODE child opens must not emit IN_OPEN or IN_CLOSE_NOWRITE"
                );

                // Opening an unreadable (mode 0o000) regular file, non-readable (mode 0o111)
                // directory, FIFO, or UNIX socket with `PROTOCOL_NODE` maps to `O_PATH` and
                // succeeds under unprivileged credentials (even when paired with
                // `PERM_READABLE | PERM_WRITABLE`, retaining only `PROTOCOL_NODE |
                // PERM_GET_ATTRIBUTES`).
                for (name, flags, expected_mode) in [
                    (
                        "secret",
                        fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                        unreadable_mode,
                    ),
                    (
                        "secret",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                        unreadable_mode,
                    ),
                    (
                        "secret",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                        unreadable_mode,
                    ),
                    (
                        "secret",
                        fio::Flags::PROTOCOL_NODE | fio::PERM_READABLE | fio::PERM_WRITABLE,
                        unreadable_mode,
                    ),
                    (
                        "no_read_dir",
                        fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                        no_read_dir_mode,
                    ),
                    (
                        "no_read_dir",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                        no_read_dir_mode,
                    ),
                    (
                        "no_read_dir",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                        no_read_dir_mode,
                    ),
                    (
                        "no_read_dir",
                        fio::Flags::PROTOCOL_NODE | fio::PERM_READABLE | fio::PERM_WRITABLE,
                        no_read_dir_mode,
                    ),
                    (
                        "fifo",
                        fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                        fifo_mode,
                    ),
                    (
                        "fifo",
                        fio::Flags::PROTOCOL_NODE | fio::PERM_READABLE | fio::PERM_WRITABLE,
                        fifo_mode,
                    ),
                    (
                        "sock",
                        fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                        sock_mode,
                    ),
                    (
                        "sock",
                        fio::Flags::PROTOCOL_NODE | fio::PERM_READABLE | fio::PERM_WRITABLE,
                        sock_mode,
                    ),
                    (
                        "link_to_secret",
                        fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                        FileMode::IFLNK | FileMode::ALLOW_ALL,
                    ),
                    (
                        "link_to_secret_slash",
                        fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                        FileMode::IFLNK | FileMode::ALLOW_ALL,
                    ),
                    (
                        "link_to_no_read_dir",
                        fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                        FileMode::IFLNK | FileMode::ALLOW_ALL,
                    ),
                    (
                        "dangling_link",
                        fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                        FileMode::IFLNK | FileMode::ALLOW_ALL,
                    ),
                ] {
                    let (node_proxy, node_server) =
                        fidl::endpoints::create_proxy::<fio::NodeMarker>();
                    dir_proxy
                        .open(name, flags, &fio::Options::default(), node_server.into_channel())
                        .expect("open node fidl");
                    assert_eq!(
                        node_proxy.query().await.expect("node query"),
                        fio::NodeMarker::PROTOCOL_NAME.as_bytes()
                    );
                    let actual_flags = node_proxy
                        .get_flags()
                        .await
                        .expect("node get_flags fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("node get_flags");
                    assert_eq!(
                        actual_flags,
                        fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                        "expected node-only flags for {name} with {flags:?}"
                    );
                    let (mutable, _) = node_proxy
                        .get_attributes(fio::NodeAttributesQuery::MODE)
                        .await
                        .expect("node get_attributes fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("node get_attributes");
                    assert_eq!(mutable.mode, Some(expected_mode.bits()));
                }
                assert!(
                    matches!(open_close_events.try_recv(), Ok(mask) if mask.contains(InotifyMask::OPEN)),
                    "valid PROTOCOL_NODE opens should emit IN_OPEN on watched nodes"
                );

                // `PROTOCOL_NODE | FLAG_SEND_REPRESENTATION` succeeds and delivers a
                // `Representation::Node` event without granting `PERM_GET_ATTRIBUTES`.
                for name in ["secret", "no_read_dir"] {
                    let (repr_proxy, repr_server) =
                        fidl::endpoints::create_proxy::<fio::NodeMarker>();
                    dir_proxy
                        .open(
                            name,
                            fio::Flags::PROTOCOL_NODE | fio::Flags::FLAG_SEND_REPRESENTATION,
                            &fio::Options::default(),
                            repr_server.into_channel(),
                        )
                        .expect("open node representation fidl");
                    let mut events = repr_proxy.take_event_stream();
                    let event = events
                        .next()
                        .await
                        .expect("representation event")
                        .expect("representation event ok");
                    assert!(
                        matches!(
                            event,
                            fio::NodeEvent::OnRepresentation {
                                payload: fio::Representation::Node(_)
                            }
                        ),
                        "expected Representation::Node for {name}, got {event:?}"
                    );
                    assert_eq!(
                        repr_proxy
                            .get_flags()
                            .await
                            .expect("repr get_flags fidl")
                            .map_err(zx::Status::err_from_raw),
                        Ok(fio::Flags::PROTOCOL_NODE),
                        "expected bare PROTOCOL_NODE flags for {name}"
                    );
                    assert_eq!(
                        repr_proxy
                            .get_attributes(fio::NodeAttributesQuery::MODE)
                            .await
                            .expect("repr get_attributes fidl")
                            .map_err(zx::Status::err_from_raw),
                        Err(zx::Status::ACCESS_DENIED),
                        "expected ACCESS_DENIED without PERM_GET_ATTRIBUTES for {name}"
                    );
                }

                // Incompatible creation, truncate, append, and unknown flags with `PROTOCOL_NODE`
                // must be rejected upfront (returning `INVALID_ARGS` or `NOT_SUPPORTED` rather
                // than `NOT_FOUND` even for missing paths, and never creating or modifying files).
                for (path, bad_flags, expected_status) in [
                    (
                        "nonexistent_must",
                        fio::Flags::PROTOCOL_NODE | fio::Flags::FLAG_MUST_CREATE,
                        zx::Status::NOT_SUPPORTED,
                    ),
                    (
                        "nonexistent_maybe",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::FLAG_MAYBE_CREATE,
                        zx::Status::INVALID_ARGS,
                    ),
                    (
                        "nonexistent_tmp",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY,
                        zx::Status::INVALID_ARGS,
                    ),
                    (
                        "no_read_dir",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY,
                        zx::Status::INVALID_ARGS,
                    ),
                    (
                        "nonexistent_trunc",
                        fio::Flags::PROTOCOL_NODE | fio::Flags::FILE_TRUNCATE,
                        zx::Status::INVALID_ARGS,
                    ),
                    (
                        "nonexistent_append",
                        fio::Flags::PROTOCOL_NODE | fio::Flags::FILE_APPEND,
                        zx::Status::INVALID_ARGS,
                    ),
                    (
                        "nonexistent_unknown",
                        fio::Flags::PROTOCOL_NODE | fio::Flags::from_bits_retain(1 << 63),
                        zx::Status::INVALID_ARGS,
                    ),
                    (
                        "writable",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::FILE_TRUNCATE,
                        zx::Status::INVALID_ARGS,
                    ),
                    (
                        "writable",
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::FILE_APPEND,
                        zx::Status::INVALID_ARGS,
                    ),
                    (
                        "writable",
                        fio::Flags::PROTOCOL_NODE | fio::Flags::from_bits_retain(1 << 63),
                        zx::Status::INVALID_ARGS,
                    ),
                    (
                        ".",
                        fio::Flags::PROTOCOL_NODE | fio::Flags::from_bits_retain(1 << 63),
                        zx::Status::INVALID_ARGS,
                    ),
                ] {
                    assert_open_fails(dir_proxy, path, bad_flags, expected_status).await;
                }
            })
            .await;

            let (_client, server) = fidl::endpoints::create_endpoints::<fio::NodeMarker>();
            assert_eq!(
                serve_file_at_with_flags(
                    server,
                    current_task,
                    &dir_file,
                    Credentials::root(),
                    fio::Flags::PROTOCOL_NODE | fio::Flags::from_bits_retain(1 << 63),
                )
                .unwrap_err(),
                errno!(EINVAL),
                "serve_file_at_with_flags must reject unknown flag bits with PROTOCOL_NODE"
            );

            assert!(
                !root.entry.copy_child_names().contains(&FsString::from("nonexistent_must"))
                    && !root
                        .entry
                        .copy_child_names()
                        .contains(&FsString::from("nonexistent_maybe")),
                "rejected PROTOCOL_NODE create flags must not create entries"
            );
            assert_eq!(
                writable.entry.node.info().size,
                7,
                "rejected PROTOCOL_NODE | FILE_TRUNCATE must not truncate file"
            );

            std::mem::drop(ns);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn reopen_enforces_selinux_file_open() {
        spawn_kernel_with_selinux_and_run(async |current_task, security_server| {
            struct AllowAccessFileHandle;

            impl FileOps for AllowAccessFileHandle {
                fileops_impl_seekable!();
                fileops_impl_noop_sync!();

                fn read(
                    &self,
                    file: &FileObject,
                    _current_task: &CurrentTask,
                    offset: usize,
                    data: &mut dyn OutputBuffer,
                ) -> Result<usize, Errno> {
                    let content: &[u8] = if file.flags().contains(OpenFlags::APPEND) {
                        b"append"
                    } else {
                        b"child"
                    };
                    if offset >= content.len() {
                        return Ok(0);
                    }
                    data.write(&content[offset..])
                }

                fn write(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                    _offset: usize,
                    _data: &mut dyn InputBuffer,
                ) -> Result<usize, Errno> {
                    error!(EINVAL)
                }
            }

            // Custom regular file whose `check_access` always succeeds so non-`O_PATH` opens reach
            // `create_file_ops` and `security::file_open` directly.
            struct AllowAccessFileOps {
                create_file_ops_calls: Arc<AtomicUsize>,
            }

            impl FsNodeOps for AllowAccessFileOps {
                fs_node_impl_not_dir!();

                fn check_access(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _access: security::PermissionFlags,
                    _info: &DynamicLockDepRwLock<FsNodeInfo>,
                    _reason: CheckAccessReason,
                    _audit_context: security::Auditable<'_>,
                ) -> Result<(), Errno> {
                    Ok(())
                }

                fn create_file_ops(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    self.create_file_ops_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(Box::new(AllowAccessFileHandle))
                }
            }

            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let create_file_ops_calls = Arc::new(AtomicUsize::new(0));
            let subdir_create_file_ops_calls = Arc::new(AtomicUsize::new(0));
            let file_create_file_ops_calls = Arc::new(AtomicUsize::new(0));
            let child_node = fs.create_node(
                fs.allocate_ino(),
                AllowAccessFileOps { create_file_ops_calls: file_create_file_ops_calls.clone() },
                FsNodeInfo::new(
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    current_task.current_fscred(),
                ),
            );
            let subdir_node = fs.create_node(
                fs.allocate_ino(),
                AllowAccessDirOps {
                    create_file_ops_calls: subdir_create_file_ops_calls.clone(),
                    children: vec![],
                },
                FsNodeInfo::new(
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    current_task.current_fscred(),
                ),
            );
            let node = fs.create_node(
                fs.allocate_ino(),
                AllowAccessDirOps {
                    create_file_ops_calls: create_file_ops_calls.clone(),
                    children: vec![("child", child_node), ("subdir", subdir_node)],
                },
                FsNodeInfo::new(
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    current_task.current_fscred(),
                ),
            );
            let dir_entry = DirEntry::new(node, None, "selinux_reopen_dir".into());
            security::fs_node_init_with_dentry_no_xattr(current_task, &dir_entry)
                .expect("init selinux label");
            let dir_ns = NamespaceNode::new_anonymous(dir_entry);
            for child_name in ["child", "subdir"] {
                let child_ns = dir_ns
                    .lookup_child(current_task, &mut LookupContext::default(), child_name.into())
                    .expect("lookup child");
                security::fs_node_init_with_dentry_no_xattr(current_task, &child_ns.entry)
                    .expect("init child selinux label");
            }
            let dir_file = dir_ns
                .open(current_task, OpenAccessCheck::skip(OpenFlags::RDONLY | OpenFlags::DIRECTORY))
                .expect("open dir");

            // Load a policy that does not grant `open` to `kernel_t` on `unlabeled_file_t`.
            let policy_bytes = selinux_test_policies::HOOKS_TESTS_POLICY.to_vec();
            security_server.set_enforcing(false);
            security::selinuxfs_load_policy(current_task, policy_bytes).expect("load policy");

            with_writable_dir_proxy(
                current_task,
                &dir_file,
                Credentials::root(),
                async |dir_proxy| {
                    let open_and_verify = async |path: &str,
                                                 flags: fio::Flags,
                                                 expected_protocol: &str,
                                                 expected_attrs: Result<(), zx::Status>|
                           -> fio::NodeProxy {
                        let (node_proxy, node_server) =
                            fidl::endpoints::create_proxy::<fio::NodeMarker>();
                        dir_proxy
                            .open(path, flags, &fio::Options::default(), node_server.into_channel())
                            .expect("open fidl");
                        assert_eq!(
                            node_proxy.query().await.expect("query"),
                            expected_protocol.as_bytes()
                        );
                        assert_eq!(
                            node_proxy
                                .get_attributes(fio::NodeAttributesQuery::MODE)
                                .await
                                .expect("get_attributes fidl")
                                .map(|_| ())
                                .map_err(zx::Status::err_from_raw),
                            expected_attrs
                        );
                        node_proxy
                    };

                    // Synchronize with `handle_file` while still in permissive mode so its initial
                    // reopen finishes before we sample `create_file_ops_calls`.
                    dir_proxy
                        .get_attributes(fio::NodeAttributesQuery::MODE)
                        .await
                        .expect("sync get_attributes fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("sync get_attributes");
                    let before = create_file_ops_calls.load(Ordering::SeqCst);

                    // In enforcing mode, reopening "." with `PERM_ENUMERATE` (`PERM_READABLE`)
                    // and `Directory::Clone` both run `file.name.open` (`create_file_ops`
                    // succeeds) and are rejected by `security::file_open` with ACCESS_DENIED.
                    security_server.set_enforcing(true);
                    assert_open_fails(
                        dir_proxy,
                        ".",
                        fio::PERM_READABLE,
                        zx::Status::ACCESS_DENIED,
                    )
                    .await;
                    assert_eq!(
                        create_file_ops_calls.load(Ordering::SeqCst),
                        before + 1,
                        "reopen should reach security::file_open after create_file_ops"
                    );

                    let (cloned_proxy, cloned_server) =
                        fidl::endpoints::create_proxy::<fio::NodeMarker>();
                    dir_proxy.clone(cloned_server.into_channel().into()).expect("clone fidl");
                    assert_node_closed_with(
                        cloned_proxy,
                        zx::Status::ACCESS_DENIED,
                        "dir_proxy.clone",
                    )
                    .await;
                    assert_eq!(
                        create_file_ops_calls.load(Ordering::SeqCst),
                        before + 2,
                        "Directory::Clone should reach security::file_open after create_file_ops"
                    );

                    // `O_PATH` reopens (`PROTOCOL_NODE` and non-enumerating directory handles)
                    // skip `security::file_open` and succeed even in enforcing mode.
                    drop(
                        open_and_verify(
                            ".",
                            fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                            fio::NodeMarker::PROTOCOL_NAME,
                            Err(zx::Status::ACCESS_DENIED),
                        )
                        .await,
                    );
                    let opath_dir_proxy = open_and_verify(
                        ".",
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PERM_GET_ATTRIBUTES
                            | fio::Flags::PERM_TRAVERSE,
                        fio::DirectoryMarker::PROTOCOL_NAME,
                        Err(zx::Status::ACCESS_DENIED),
                    )
                    .await;
                    let (cloned_opath_proxy, cloned_opath_server) =
                        fidl::endpoints::create_proxy::<fio::NodeMarker>();
                    opath_dir_proxy
                        .clone(cloned_opath_server.into_channel().into())
                        .expect("opath clone fidl");
                    assert_eq!(
                        cloned_opath_proxy.query().await.expect("cloned opath query"),
                        fio::DirectoryMarker::PROTOCOL_NAME.as_bytes()
                    );
                    drop(cloned_opath_proxy);
                    drop(opath_dir_proxy);
                    assert_eq!(
                        create_file_ops_calls.load(Ordering::SeqCst),
                        before + 2,
                        "O_PATH reopens and clones should not invoke create_file_ops"
                    );

                    // Opening a child directory without `PERM_ENUMERATE` (whether via
                    // `PROTOCOL_DIRECTORY`, protocol-less flags, `PROTOCOL_DIRECTORY |
                    // PROTOCOL_FILE`, `PROTOCOL_DIRECTORY | PROTOCOL_SYMLINK`, `PROTOCOL_NODE`, or
                    // `PERM_WRITE_BYTES` without `PERM_ENUMERATE`) uses `O_PATH` and skips
                    // `create_file_ops` and `security::file_open` in enforcing mode, including when
                    // cloned.
                    for (non_enum_dir_flags, expected_protocol) in [
                        (
                            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PERM_GET_ATTRIBUTES,
                            fio::DirectoryMarker::PROTOCOL_NAME,
                        ),
                        (fio::Flags::PERM_GET_ATTRIBUTES, fio::DirectoryMarker::PROTOCOL_NAME),
                        (
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_FILE
                                | fio::Flags::PERM_GET_ATTRIBUTES,
                            fio::DirectoryMarker::PROTOCOL_NAME,
                        ),
                        (
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_SYMLINK
                                | fio::Flags::PERM_GET_ATTRIBUTES,
                            fio::DirectoryMarker::PROTOCOL_NAME,
                        ),
                        (
                            fio::Flags::PERM_WRITE_BYTES | fio::Flags::PERM_GET_ATTRIBUTES,
                            fio::DirectoryMarker::PROTOCOL_NAME,
                        ),
                        (
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_FILE
                                | fio::Flags::PERM_WRITE_BYTES
                                | fio::Flags::PERM_GET_ATTRIBUTES,
                            fio::DirectoryMarker::PROTOCOL_NAME,
                        ),
                        (
                            fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                            fio::NodeMarker::PROTOCOL_NAME,
                        ),
                    ] {
                        let subdir_opath_proxy = open_and_verify(
                            "subdir",
                            non_enum_dir_flags,
                            expected_protocol,
                            Err(zx::Status::ACCESS_DENIED),
                        )
                        .await;
                        let (cloned_subdir_proxy, cloned_subdir_server) =
                            fidl::endpoints::create_proxy::<fio::NodeMarker>();
                        subdir_opath_proxy
                            .clone(cloned_subdir_server.into_channel().into())
                            .expect("subdir opath clone fidl");
                        assert_eq!(
                            cloned_subdir_proxy.query().await.expect("cloned subdir opath query"),
                            expected_protocol.as_bytes()
                        );
                        drop(cloned_subdir_proxy);
                        drop(subdir_opath_proxy);
                    }
                    // Disallowed directory opens (`PROTOCOL_FILE`, `PROTOCOL_SYMLINK`,
                    // `PROTOCOL_SERVICE`, or directory-incompatible `FILE_APPEND`/`FILE_TRUNCATE`)
                    // must fail before invoking `create_file_ops` or `security::file_open`.
                    for (disallowed_dir_flags, expected_status) in [
                        (fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE, zx::Status::NOT_FILE),
                        (
                            fio::Flags::PROTOCOL_FILE
                                | fio::Flags::FILE_APPEND
                                | fio::PERM_READABLE,
                            zx::Status::NOT_FILE,
                        ),
                        (
                            fio::Flags::PROTOCOL_FILE
                                | fio::PERM_WRITABLE
                                | fio::Flags::FILE_TRUNCATE,
                            zx::Status::NOT_FILE,
                        ),
                        (
                            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::FILE_APPEND,
                            zx::Status::INVALID_ARGS,
                        ),
                        (
                            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::FILE_TRUNCATE,
                            zx::Status::INVALID_ARGS,
                        ),
                        (
                            fio::Flags::PROTOCOL_SYMLINK | fio::Flags::PERM_GET_ATTRIBUTES,
                            zx::Status::WRONG_TYPE,
                        ),
                        (fio::Flags::PROTOCOL_SERVICE, zx::Status::WRONG_TYPE),
                        (fio::PERM_READABLE | fio::Flags::FILE_APPEND, zx::Status::INVALID_ARGS),
                        (fio::PERM_READABLE | fio::Flags::FILE_TRUNCATE, zx::Status::INVALID_ARGS),
                        (
                            fio::Flags::PROTOCOL_NODE | fio::Flags::FILE_TRUNCATE,
                            zx::Status::INVALID_ARGS,
                        ),
                        (fio::PERM_WRITABLE | fio::Flags::FILE_TRUNCATE, zx::Status::INVALID_ARGS),
                        (
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_FILE
                                | fio::PERM_WRITABLE
                                | fio::Flags::FILE_TRUNCATE,
                            zx::Status::INVALID_ARGS,
                        ),
                    ] {
                        assert_open_fails(
                            dir_proxy,
                            "subdir",
                            disallowed_dir_flags,
                            expected_status,
                        )
                        .await;
                    }
                    assert_eq!(
                        subdir_create_file_ops_calls.load(Ordering::SeqCst),
                        0,
                        "non-enumerating and disallowed child directory opens must not invoke create_file_ops"
                    );

                    let enum_dir_flags_cases = [
                        fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE,
                        fio::PERM_READABLE,
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_FILE
                            | fio::PERM_READABLE,
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_FILE
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE,
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_SYMLINK
                            | fio::Flags::PERM_ENUMERATE
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                        fio::PERM_READABLE | fio::PERM_WRITABLE,
                        fio::PERM_WRITABLE | fio::Flags::PERM_GET_ATTRIBUTES,
                    ];
                    let child_file_flags_cases = [
                        fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE,
                        fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE | fio::Flags::FILE_APPEND,
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_FILE
                            | fio::PERM_READABLE,
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_FILE
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE,
                    ];

                    for (idx, enum_dir_flags) in enum_dir_flags_cases.into_iter().enumerate() {
                        assert_open_fails(
                            dir_proxy,
                            "subdir",
                            enum_dir_flags,
                            zx::Status::ACCESS_DENIED,
                        )
                        .await;
                        assert_eq!(
                            subdir_create_file_ops_calls.load(Ordering::SeqCst),
                            idx + 1,
                            "enumerating child directory open should reach security::file_open"
                        );
                    }

                    // Opening a regular file with `PROTOCOL_NODE` uses `O_PATH`, and disallowed
                    // non-file protocols fail upfront with `WRONG_TYPE` instead of `ACCESS_DENIED`;
                    // neither reaches `create_file_ops` or `security::file_open`, unlike
                    // `PROTOCOL_FILE | PERM_READABLE`.
                    drop(
                        open_and_verify(
                            "child",
                            fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                            fio::NodeMarker::PROTOCOL_NAME,
                            Err(zx::Status::ACCESS_DENIED),
                        )
                        .await,
                    );
                    for disallowed_file_flags in [
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_SYMLINK
                            | fio::Flags::PERM_ENUMERATE,
                        fio::Flags::PROTOCOL_SYMLINK | fio::Flags::PERM_GET_ATTRIBUTES,
                        fio::Flags::PROTOCOL_SERVICE,
                    ] {
                        assert_open_fails(
                            dir_proxy,
                            "child",
                            disallowed_file_flags,
                            zx::Status::WRONG_TYPE,
                        )
                        .await;
                    }
                    assert_eq!(
                        file_create_file_ops_calls.load(Ordering::SeqCst),
                        0,
                        "PROTOCOL_NODE and disallowed non-file opens on regular file should not invoke create_file_ops"
                    );

                    for (idx, file_flags) in child_file_flags_cases.into_iter().enumerate() {
                        assert_open_fails(
                            dir_proxy,
                            "child",
                            file_flags,
                            zx::Status::ACCESS_DENIED,
                        )
                        .await;
                        assert_eq!(
                            file_create_file_ops_calls.load(Ordering::SeqCst),
                            idx + 1,
                            "child file open should reach security::file_open after create_file_ops"
                        );
                    }

                    // Switching back to permissive mode allows reopening "." and opening child
                    // directories and regular files directly, invoking `create_file_ops` only
                    // once without a redundant reopen.
                    security_server.set_enforcing(false);
                    let perm_dir = fio::DirectoryProxy::from_channel(
                        open_and_verify(
                            ".",
                            fio::PERM_READABLE,
                            fio::DirectoryMarker::PROTOCOL_NAME,
                            Ok(()),
                        )
                        .await
                        .into_channel()
                        .expect("into_channel"),
                    );
                    let (status, _) =
                        perm_dir.read_dirents(fio::MAX_BUF).await.expect("read_dirents fidl");
                    zx::Status::ok(status).expect("read_dirents");
                    drop(perm_dir);
                    assert_eq!(
                        create_file_ops_calls.load(Ordering::SeqCst),
                        before + 3,
                        "permissive reopen should invoke create_file_ops once without a second reopen in handle_file"
                    );

                    for (idx, enum_dir_flags) in enum_dir_flags_cases.into_iter().enumerate() {
                        let subdir_proxy = fio::DirectoryProxy::from_channel(
                            open_and_verify(
                                "subdir",
                                enum_dir_flags,
                                fio::DirectoryMarker::PROTOCOL_NAME,
                                Ok(()),
                            )
                            .await
                            .into_channel()
                            .expect("into_channel"),
                        );
                        let (status, _) = subdir_proxy
                            .read_dirents(fio::MAX_BUF)
                            .await
                            .expect("subdir read_dirents");
                        zx::Status::ok(status).expect("subdir read_dirents");
                        drop(subdir_proxy);
                        assert_eq!(
                            subdir_create_file_ops_calls.load(Ordering::SeqCst),
                            enum_dir_flags_cases.len() + idx + 1,
                            "permissive child directory open should invoke create_file_ops once without a recursive reopen"
                        );
                    }

                    for (idx, file_flags) in child_file_flags_cases.into_iter().enumerate() {
                        let file_proxy = fio::FileProxy::from_channel(
                            open_and_verify(
                                "child",
                                file_flags,
                                fio::FileMarker::PROTOCOL_NAME,
                                Ok(()),
                            )
                            .await
                            .into_channel()
                            .expect("into_channel"),
                        );
                        let actual_flags = file_proxy
                            .get_flags()
                            .await
                            .expect("child get_flags fidl")
                            .map_err(zx::Status::err_from_raw)
                            .expect("child get_flags");
                        assert_eq!(
                            actual_flags.contains(fio::Flags::FILE_APPEND),
                            file_flags.contains(fio::Flags::FILE_APPEND),
                            "child file flags should preserve FILE_APPEND for {file_flags:?}"
                        );
                        let expected_bytes: &[u8] = if file_flags.contains(fio::Flags::FILE_APPEND)
                        {
                            b"append"
                        } else {
                            b"child"
                        };
                        assert_eq!(
                            fuchsia_fs::file::read(&file_proxy).await.expect("child read"),
                            expected_bytes,
                            "child file read should observe adopted FileHandle flags for {file_flags:?}"
                        );
                        drop(file_proxy);
                        assert_eq!(
                            file_create_file_ops_calls.load(Ordering::SeqCst),
                            child_file_flags_cases.len() + idx + 1,
                            "permissive child file open should invoke create_file_ops once without a recursive reopen"
                        );
                    }
                },
            )
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn create_and_open_dir_enforces_selinux_file_open() {
        spawn_kernel_with_selinux_and_run(async |current_task, security_server| {
            // Under `aosp_sepolicy`, `u:r:init:s0` has `dir:{search,add_name,write,create,getattr}`
            // on `u:object_r:vm_data_file:s0` (which associates with `tmpfs` and has no directory
            // type transition), but lacks `dir:{read,open}`. This lets `create_node` succeed in
            // enforcing mode so newly created directory opens reach `security::file_open`.
            let policy_bytes =
                include_bytes!("../../../lib/selinux/testdata/policies/aosp_sepolicy").to_vec();
            security_server.set_enforcing(false);
            security::selinuxfs_load_policy(current_task, policy_bytes).expect("load policy");

            let fs = TmpFs::new_fs(current_task.kernel());
            security::file_system_resolve_security(current_task, &fs).expect("resolve fs security");
            let root = Namespace::new(fs).root();

            let vm_data_sid = security_server
                .security_context_to_sid(b"u:object_r:vm_data_file:s0".into())
                .expect("resolve vm_data_file context");
            let mut create_creds = Credentials::clone(&current_task.current_creds());
            create_creds.security_state.fscreate_sid = Some(vm_data_sid);
            let parent = current_task.override_creds(create_creds.into(), || {
                root.create_node(
                    current_task,
                    "vm_data_parent".into(),
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    DeviceId::NONE,
                )
                .expect("create labeled parent")
            });
            let parent_file = parent
                .open(current_task, OpenAccessCheck::skip(OpenFlags::RDONLY | OpenFlags::DIRECTORY))
                .expect("open parent");

            let init_sid = security_server
                .security_context_to_sid(b"u:r:init:s0".into())
                .expect("resolve init context");
            let mut init_creds = Credentials::clone(&Credentials::root());
            init_creds.security_state.current_sid = init_sid;
            init_creds.security_state.fscreate_sid = None;

            with_writable_dir_proxy(
                current_task,
                &parent_file,
                init_creds.into(),
                async |dir_proxy| {
                    // Synchronize with `handle_file` while still in permissive mode so its initial
                    // open completes before we switch to enforcing mode.
                    dir_proxy
                        .get_attributes(fio::NodeAttributesQuery::MODE)
                        .await
                        .expect("sync get_attributes fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("sync get_attributes");

                    // In enforcing mode, creating a directory with `PERM_ENUMERATE`
                    // (`PERM_READABLE`) succeeds in `create_node` (the child entry is created) and
                    // must then be rejected by `security::file_open` with ACCESS_DENIED.
                    security_server.set_enforcing(true);
                    for (name, create_flag) in [
                        ("enforcing_enum_must", fio::Flags::FLAG_MUST_CREATE),
                        ("enforcing_enum_maybe", fio::Flags::FLAG_MAYBE_CREATE),
                    ] {
                        assert_open_fails(
                            dir_proxy,
                            name,
                            fio::Flags::PROTOCOL_DIRECTORY | create_flag | fio::PERM_READABLE,
                            zx::Status::ACCESS_DENIED,
                        )
                        .await;
                        assert!(
                            parent.entry.copy_child_names().contains(&FsString::from(name)),
                            "{name} should be created before security::file_open denies the handle"
                        );
                    }

                    // Reopening an already-existing directory via
                    // `FLAG_MAYBE_CREATE | PROTOCOL_DIRECTORY` (`CreationStatus::Existed`) must
                    // likewise enforce `security::file_open` for enumerating opens while
                    // succeeding via `O_PATH` when `PERM_ENUMERATE` is omitted.
                    assert_open_fails(
                        dir_proxy,
                        "enforcing_enum_maybe",
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::FLAG_MAYBE_CREATE
                            | fio::PERM_READABLE,
                        zx::Status::ACCESS_DENIED,
                    )
                    .await;
                    let existed_opath_proxy = open_child::<fio::DirectoryMarker>(
                        dir_proxy,
                        "enforcing_enum_maybe",
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::FLAG_MAYBE_CREATE
                            | fio::Flags::PERM_GET_ATTRIBUTES
                            | fio::Flags::PERM_TRAVERSE,
                    );
                    assert_eq!(
                        existed_opath_proxy.query().await.expect("existed opath query fidl"),
                        fio::DirectoryMarker::PROTOCOL_NAME.as_bytes()
                    );
                    assert_eq!(
                        FileMode::from_bits(get_dir_mode(&existed_opath_proxy).await)
                            & FileMode::IFMT,
                        FileMode::IFDIR
                    );
                    assert_readdir_denied(&existed_opath_proxy).await;

                    // Directory creation with incompatible file flags must fail upfront with
                    // `INVALID_ARGS` without creating the entry.
                    for (name, invalid_flag) in [
                        ("invalid_append_dir", fio::Flags::FILE_APPEND),
                        ("invalid_truncate_dir", fio::Flags::FILE_TRUNCATE),
                    ] {
                        assert_open_fails(
                            dir_proxy,
                            name,
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::FLAG_MUST_CREATE
                                | invalid_flag,
                            zx::Status::INVALID_ARGS,
                        )
                        .await;
                        assert!(
                            !parent.entry.copy_child_names().contains(&FsString::from(name)),
                            "{name} must not be created when directory flags fail validation"
                        );
                    }

                    // Creating a directory without `PERM_ENUMERATE` opens it `O_PATH | O_DIRECTORY`
                    // and skips `security::file_open`, so it succeeds even in enforcing mode.
                    let (opath_proxy, opath_server) =
                        fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                    dir_proxy
                        .open(
                            "enforcing_opath",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::FLAG_MUST_CREATE
                                | fio::Flags::PERM_GET_ATTRIBUTES
                                | fio::Flags::PERM_TRAVERSE,
                            &fio::Options::default(),
                            opath_server.into_channel(),
                        )
                        .expect("open enforcing_opath fidl");
                    assert_eq!(
                        opath_proxy.query().await.expect("opath query fidl"),
                        fio::DirectoryMarker::PROTOCOL_NAME.as_bytes()
                    );
                    let (mutable, _) = opath_proxy
                        .get_attributes(fio::NodeAttributesQuery::MODE)
                        .await
                        .expect("opath get_attributes fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("opath get_attributes");
                    assert_eq!(
                        mutable.mode.map(|m| FileMode::from_bits(m) & FileMode::IFMT),
                        Some(FileMode::IFDIR)
                    );

                    // In permissive mode, creating a directory with `PERM_READABLE` succeeds.
                    security_server.set_enforcing(false);
                    let (permissive_proxy, permissive_server) =
                        fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                    dir_proxy
                        .open(
                            "permissive_enum",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::FLAG_MUST_CREATE
                                | fio::PERM_READABLE,
                            &fio::Options::default(),
                            permissive_server.into_channel(),
                        )
                        .expect("open permissive_enum fidl");
                    permissive_proxy
                        .get_attributes(fio::NodeAttributesQuery::MODE)
                        .await
                        .expect("permissive get_attributes fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("permissive get_attributes");
                    assert!(
                        fuchsia_fs::directory::readdir(&permissive_proxy)
                            .await
                            .expect("permissive readdir")
                            .is_empty()
                    );
                },
            )
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn child_dir_opath_and_trailing_slash_checks() {
        spawn_kernel_and_run(async |current_task| {
            let fs = TmpFs::new_fs(current_task.kernel());
            let root = Namespace::new(fs).root();
            root.entry
                .node
                .chmod(current_task, &root.mount, FileMode::from_bits(0o755))
                .expect("chmod root");
            let exec_only_dir = root
                .create_node(
                    current_task,
                    "exec_only_dir".into(),
                    FileMode::IFDIR | FileMode::from_bits(0o111),
                    DeviceId::NONE,
                )
                .expect("create exec_only_dir");
            exec_only_dir
                .entry
                .node
                .chmod(current_task, &exec_only_dir.mount, FileMode::from_bits(0o111))
                .expect("chmod exec_only_dir");
            root.create_node(
                current_task,
                "subdir".into(),
                FileMode::IFDIR | FileMode::from_bits(0o755),
                DeviceId::NONE,
            )
            .expect("create subdir");
            root.create_node(
                current_task,
                "child".into(),
                FileMode::IFREG | FileMode::from_bits(0o644),
                DeviceId::NONE,
            )
            .expect("create child");
            root.create_symlink(current_task, "link_to_child_slash".into(), "child/".into())
                .expect("create link_to_child_slash");
            root.create_symlink(current_task, "link_to_subdir_slash".into(), "subdir/".into())
                .expect("create link_to_subdir_slash");

            let root_file = root
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open root");
            let unprivileged_creds = Arc::new(Credentials::with_ids(1000, 1000));

            with_writable_dir_proxy(
                current_task,
                &root_file,
                unprivileged_creds,
                async |dir_proxy| {
                    // Non-enumerating opens on a non-readable `0o111` child directory use `O_PATH`
                    // and succeed under unprivileged DAC checks.
                    for (flags, expected_protocol) in [
                        (
                            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PERM_GET_ATTRIBUTES,
                            fio::DirectoryMarker::PROTOCOL_NAME,
                        ),
                        (fio::Flags::PERM_GET_ATTRIBUTES, fio::DirectoryMarker::PROTOCOL_NAME),
                        (
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_FILE
                                | fio::Flags::PERM_GET_ATTRIBUTES,
                            fio::DirectoryMarker::PROTOCOL_NAME,
                        ),
                        (
                            fio::Flags::PERM_WRITE_BYTES | fio::Flags::PERM_GET_ATTRIBUTES,
                            fio::DirectoryMarker::PROTOCOL_NAME,
                        ),
                        (
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_FILE
                                | fio::Flags::PERM_WRITE_BYTES
                                | fio::Flags::PERM_GET_ATTRIBUTES,
                            fio::DirectoryMarker::PROTOCOL_NAME,
                        ),
                        (
                            fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                            fio::NodeMarker::PROTOCOL_NAME,
                        ),
                    ] {
                        let (node_proxy, node_server) =
                            fidl::endpoints::create_proxy::<fio::NodeMarker>();
                        dir_proxy
                            .open(
                                "exec_only_dir",
                                flags,
                                &fio::Options::default(),
                                node_server.into_channel(),
                            )
                            .expect("open exec_only_dir fidl");
                        assert_eq!(
                            node_proxy.query().await.expect("exec_only_dir query"),
                            expected_protocol.as_bytes(),
                            "unexpected protocol for {flags:?}"
                        );
                        let (mutable, _) = node_proxy
                            .get_attributes(fio::NodeAttributesQuery::MODE)
                            .await
                            .expect("exec_only_dir get_attributes fidl")
                            .map_err(zx::Status::err_from_raw)
                            .expect("exec_only_dir get_attributes");
                        assert_eq!(
                            mutable.mode.map(|m| FileMode::from_bits(m) & FileMode::PERMISSIONS),
                            Some(FileMode::from_bits(0o111)),
                            "unexpected mode for {flags:?}"
                        );
                    }

                    // Enumerating opens on the `0o111` child directory must enforce DAC read
                    // checks and fail with `ACCESS_DENIED`.
                    for enum_flags in [
                        fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE,
                        fio::PERM_READABLE,
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_FILE
                            | fio::PERM_READABLE,
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_FILE
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE,
                        fio::PERM_READABLE | fio::PERM_WRITABLE,
                        fio::PERM_WRITABLE | fio::Flags::PERM_GET_ATTRIBUTES,
                    ] {
                        assert_open_fails(
                            dir_proxy,
                            "exec_only_dir",
                            enum_flags,
                            zx::Status::ACCESS_DENIED,
                        )
                        .await;
                    }

                    // Trailing-slash paths must still enforce `MustBeDirectory`; symlinks whose
                    // target ends in `/` are served as symlink nodes rather than followed.
                    for flags in [
                        fio::PERM_READABLE,
                        fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE,
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_FILE
                            | fio::PERM_READABLE,
                        fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                        fio::PERM_READABLE | fio::PERM_WRITABLE,
                        fio::PERM_WRITABLE | fio::Flags::FILE_TRUNCATE,
                    ] {
                        assert_open_fails(dir_proxy, "child/", flags, zx::Status::NOT_DIR).await;
                    }

                    for flags in [
                        fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE,
                        fio::Flags::PERM_GET_ATTRIBUTES,
                    ] {
                        let (node_proxy, node_server) =
                            fidl::endpoints::create_proxy::<fio::NodeMarker>();
                        dir_proxy
                            .open(
                                "subdir/",
                                flags,
                                &fio::Options::default(),
                                node_server.into_channel(),
                            )
                            .expect("open dir trailing slash fidl");
                        assert_eq!(
                            node_proxy.query().await.expect("dir trailing slash query"),
                            fio::DirectoryMarker::PROTOCOL_NAME.as_bytes(),
                            "unexpected protocol for subdir/ with {flags:?}"
                        );
                    }

                    for (link_path, expected_target) in [
                        ("link_to_child_slash", b"child/".as_slice()),
                        ("link_to_subdir_slash", b"subdir/".as_slice()),
                    ] {
                        assert_open_fails(
                            dir_proxy,
                            link_path,
                            fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE,
                            zx::Status::WRONG_TYPE,
                        )
                        .await;
                        let (link_proxy, link_server) =
                            fidl::endpoints::create_proxy::<fio::SymlinkMarker>();
                        dir_proxy
                            .open(
                                link_path,
                                fio::Flags::PERM_GET_ATTRIBUTES,
                                &fio::Options::default(),
                                link_server.into_channel(),
                            )
                            .expect("open trailing-slash target symlink fidl");
                        assert_eq!(
                            link_proxy.query().await.expect("symlink query"),
                            fio::SymlinkMarker::PROTOCOL_NAME.as_bytes(),
                            "unexpected protocol for {link_path}"
                        );
                        assert_eq!(
                            link_proxy
                                .describe()
                                .await
                                .expect("symlink describe")
                                .target
                                .as_deref(),
                            Some(expected_target),
                            "unexpected target for {link_path}"
                        );
                    }
                },
            )
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn open_truncate_without_write_fails_before_touching_entry() {
        spawn_kernel_and_run(async |current_task| {
            struct CountingFileOps {
                create_file_ops_calls: Arc<AtomicUsize>,
            }

            impl FsNodeOps for CountingFileOps {
                fs_node_impl_not_dir!();

                fn create_file_ops(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    self.create_file_ops_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(Box::new(DummyFileOps))
                }
            }

            let fs = TmpFs::new_fs(current_task.kernel());
            let ns = Namespace::new(fs);
            let root = ns.root();
            root.entry
                .node
                .chmod(current_task, &root.mount, FileMode::from_bits(0o777))
                .expect("chmod root");

            let create_file = |name: &str, mode: u32, contents: &[u8]| {
                let node = root
                    .create_node(
                        current_task,
                        name.into(),
                        FileMode::IFREG | FileMode::from_bits(0o666),
                        DeviceId::NONE,
                    )
                    .expect("create file");
                let file = node.open(current_task, OpenFlags::WRONLY).expect("open file");
                assert_eq!(
                    file.write(current_task, &mut VecInputBuffer::new(contents)).expect("write"),
                    contents.len()
                );
                drop(file);
                node.entry
                    .node
                    .chmod(current_task, &node.mount, FileMode::from_bits(mode))
                    .expect("chmod file");
                node
            };

            let _existing = create_file("existing", 0o666, b"keep");
            let _readonly = create_file("readonly_file", 0o444, b"ro");
            let unreadable = create_file("unreadable_file", 0o000, b"no");

            root.create_node(
                current_task,
                "subdir".into(),
                FileMode::IFDIR | FileMode::from_bits(0o755),
                DeviceId::NONE,
            )
            .expect("create subdir");

            let counted_opens = Arc::new(AtomicUsize::new(0));
            root.entry
                .create_entry(current_task, &root.mount, "counted".into(), |dir, _mount, _name| {
                    Ok(dir.fs().create_node(
                        dir.fs().allocate_ino(),
                        CountingFileOps { create_file_ops_calls: counted_opens.clone() },
                        FsNodeInfo::new(
                            FileMode::IFREG | FileMode::from_bits(0o666),
                            current_task.current_fscred(),
                        ),
                    ))
                })
                .expect("create counted");

            let root_file =
                root.open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY).expect("open");
            let creds = Arc::new(unprivileged_creds(1000, 1000, vec![], Capabilities::empty()));

            // Calling `Directory::open` directly (outside `BaseConnection::handle_open`) with a
            // non-file/non-directory or `PROTOCOL_NODE` creation mode must fail upfront without
            // creating an entry.
            let direct_scope = execution_scope::ExecutionScope::new();
            let direct_dir = StarnixNodeConnection::new(
                current_task.kernel(),
                root_file.to_file_handle(),
                OpenFlags::RDONLY | OpenFlags::DIRECTORY,
                creds.clone(),
                FileServerRegistry::get(current_task.kernel()).get_stats("test"),
            );
            for (bad_create_flags, expected_status) in [
                (
                    fio::Flags::PROTOCOL_SYMLINK
                        | fio::Flags::FLAG_MAYBE_CREATE
                        | fio::Flags::FILE_TRUNCATE,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    fio::Flags::PROTOCOL_SYMLINK
                        | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                        | fio::Flags::FILE_TRUNCATE,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    fio::Flags::PROTOCOL_NODE
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_MAYBE_CREATE,
                    zx::Status::INVALID_ARGS,
                ),
                (
                    fio::Flags::PROTOCOL_NODE
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_MUST_CREATE,
                    zx::Status::INVALID_ARGS,
                ),
                (
                    fio::Flags::PROTOCOL_NODE
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                        | fio::PERM_WRITABLE,
                    zx::Status::INVALID_ARGS,
                ),
            ] {
                let (_proxy, open_result) = direct_open::<fio::NodeMarker>(
                    &direct_dir,
                    &direct_scope,
                    path::Path::validate_and_split("direct_missing").expect("valid path"),
                    bad_create_flags,
                );
                assert_eq!(
                    open_result,
                    Err(expected_status),
                    "direct invalid creation must fail upfront for {bad_create_flags:?}"
                );
            }
            assert!(
                !root.entry.copy_child_names().contains(&FsString::from("direct_missing")),
                "rejected direct invalid creation must not create an entry"
            );
            direct_scope.shutdown();
            direct_scope.wait().await;

            with_writable_dir_proxy(current_task, &root_file, creds, async |dir_proxy| {
                // Invalid file/node truncate requests fail upfront with `INVALID_ARGS` before
                // looking up, creating, or opening any entry (including existing directories,
                // unwritable/unreadable files under non-root credentials, and missing paths).
                for upfront_invalid_flags in [
                    fio::Flags::FILE_TRUNCATE,
                    fio::Flags::PERM_INHERIT_WRITE | fio::Flags::FILE_TRUNCATE,
                    fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE | fio::Flags::FILE_TRUNCATE,
                    fio::Flags::PROTOCOL_NODE | fio::Flags::FILE_TRUNCATE,
                    fio::Flags::PROTOCOL_NODE
                        | fio::Flags::PROTOCOL_FILE
                        | fio::PERM_WRITABLE
                        | fio::Flags::FILE_TRUNCATE,
                    fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_MUST_CREATE
                        | fio::PERM_READABLE
                        | fio::Flags::FILE_TRUNCATE,
                    fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_MAYBE_CREATE
                        | fio::PERM_READABLE
                        | fio::Flags::FILE_TRUNCATE,
                    fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                        | fio::PERM_READABLE
                        | fio::Flags::FILE_TRUNCATE,
                ] {
                    for path in [
                        "existing",
                        "readonly_file",
                        "unreadable_file",
                        "subdir",
                        "counted",
                        "missing",
                    ] {
                        assert_open_fails(
                            dir_proxy,
                            path,
                            upfront_invalid_flags,
                            zx::Status::INVALID_ARGS,
                        )
                        .await;
                    }
                }

                // Writable truncate opens that also allow directories must reject an existing
                // directory with `INVALID_ARGS` rather than `NOT_FILE`.
                for dir_trunc_flags in [
                    fio::PERM_WRITABLE | fio::Flags::FILE_TRUNCATE,
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_FILE
                        | fio::PERM_WRITABLE
                        | fio::Flags::FILE_TRUNCATE,
                ] {
                    assert_open_fails(
                        dir_proxy,
                        "subdir",
                        dir_trunc_flags,
                        zx::Status::INVALID_ARGS,
                    )
                    .await;
                }

                // Non-file protocol requests with `FILE_TRUNCATE` (even with `PERM_WRITABLE`)
                // must not convert to write/truncate flags or open the entry before failing with
                // target-appropriate errors on existing entries (and `NOT_FOUND` on missing paths).
                for (non_file_trunc_flags, expected_file_status, expected_dir_status) in [
                    (
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::PERM_WRITABLE
                            | fio::Flags::FILE_TRUNCATE,
                        zx::Status::NOT_DIR,
                        zx::Status::INVALID_ARGS,
                    ),
                    (
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_SYMLINK
                            | fio::Flags::FILE_TRUNCATE,
                        zx::Status::WRONG_TYPE,
                        zx::Status::INVALID_ARGS,
                    ),
                    (
                        fio::Flags::PROTOCOL_SYMLINK | fio::Flags::FILE_TRUNCATE,
                        zx::Status::WRONG_TYPE,
                        zx::Status::WRONG_TYPE,
                    ),
                    (
                        fio::Flags::PROTOCOL_SYMLINK
                            | fio::PERM_WRITABLE
                            | fio::Flags::FILE_TRUNCATE,
                        zx::Status::WRONG_TYPE,
                        zx::Status::WRONG_TYPE,
                    ),
                    (
                        fio::Flags::PROTOCOL_SERVICE | fio::Flags::FILE_TRUNCATE,
                        zx::Status::WRONG_TYPE,
                        zx::Status::WRONG_TYPE,
                    ),
                    (
                        fio::Flags::PROTOCOL_SERVICE
                            | fio::PERM_WRITABLE
                            | fio::Flags::FILE_TRUNCATE,
                        zx::Status::WRONG_TYPE,
                        zx::Status::WRONG_TYPE,
                    ),
                ] {
                    for path in ["existing", "readonly_file", "unreadable_file", "counted"] {
                        assert_open_fails(
                            dir_proxy,
                            path,
                            non_file_trunc_flags,
                            expected_file_status,
                        )
                        .await;
                    }
                    assert_open_fails(
                        dir_proxy,
                        "subdir",
                        non_file_trunc_flags,
                        expected_dir_status,
                    )
                    .await;
                    assert_open_fails(
                        dir_proxy,
                        "missing",
                        non_file_trunc_flags,
                        zx::Status::NOT_FOUND,
                    )
                    .await;
                }

                assert_eq!(
                    counted_opens.load(Ordering::SeqCst),
                    0,
                    "rejected FILE_TRUNCATE opens must not invoke create_file_ops"
                );

                // `FLAG_MUST_CREATE | PERM_WRITABLE | FILE_TRUNCATE` on an existing file must
                // fail with `ALREADY_EXISTS` without truncating it.
                assert_open_fails(
                    dir_proxy,
                    "existing",
                    fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_MUST_CREATE
                        | fio::PERM_WRITABLE
                        | fio::Flags::FILE_TRUNCATE,
                    zx::Status::ALREADY_EXISTS,
                )
                .await;

                for (path, expected_contents) in
                    [("existing", b"keep".as_slice()), ("readonly_file", b"ro".as_slice())]
                {
                    let (read_proxy, read_server) =
                        fidl::endpoints::create_proxy::<fio::FileMarker>();
                    dir_proxy
                        .open(
                            path,
                            fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE,
                            &fio::Options::default(),
                            read_server.into_channel(),
                        )
                        .expect("reopen file fidl");
                    assert_eq!(
                        fuchsia_fs::file::read(&read_proxy).await.expect("read file"),
                        expected_contents,
                        "rejected FILE_TRUNCATE must not truncate {path}"
                    );
                }
                assert_eq!(
                    unreadable.entry.node.info().size,
                    2,
                    "rejected FILE_TRUNCATE must not truncate unreadable_file"
                );
                assert!(
                    !root.entry.copy_child_names().contains(&FsString::from("missing")),
                    "rejected FILE_TRUNCATE must not create missing entry"
                );

                // Positive check: a valid writable `FILE_TRUNCATE` open truncates `"existing"`.
                let (trunc_proxy, trunc_server) =
                    fidl::endpoints::create_proxy::<fio::FileMarker>();
                dir_proxy
                    .open(
                        "existing",
                        fio::Flags::PROTOCOL_FILE
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE
                            | fio::Flags::FILE_TRUNCATE,
                        &fio::Options::default(),
                        trunc_server.into_channel(),
                    )
                    .expect("truncate existing fidl");
                assert!(
                    fuchsia_fs::file::read(&trunc_proxy).await.expect("read truncated").is_empty(),
                    "valid writable FILE_TRUNCATE should truncate existing file"
                );
            })
            .await;
            std::mem::drop(ns);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn open_existing_subdirectory_rights_and_creation() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let subdir_mode = FileMode::IFDIR | FileMode::from_bits(0o750);
            let subdir = root
                .create_node(current_task, "subdir".into(), subdir_mode, DeviceId::NONE)
                .expect("create subdir");
            let regular_mode = FileMode::IFREG | FileMode::from_bits(0o644);
            let regular = root
                .create_node(current_task, "regular".into(), regular_mode, DeviceId::NONE)
                .expect("create regular");
            let ro_parent = root
                .create_node(
                    current_task,
                    "ro_parent".into(),
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    DeviceId::NONE,
                )
                .expect("create ro_parent");
            let existing_child_mode = FileMode::IFDIR | FileMode::from_bits(0o755);
            let existing_child = ro_parent
                .create_node(
                    current_task,
                    "existing_child".into(),
                    existing_child_mode,
                    DeviceId::NONE,
                )
                .expect("create existing_child");
            ro_parent
                .entry
                .node
                .chmod(current_task, &ro_parent.mount, FileMode::from_bits(0o555))
                .expect("chmod ro_parent 0o555");

            let root_file =
                root.open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY).expect("open");
            with_writable_dir_proxy(
                current_task,
                &root_file,
                Credentials::root(),
                async |dir_proxy| {
                    // Opening an existing subdirectory with
                    // `FLAG_MAYBE_CREATE | PROTOCOL_DIRECTORY` reopens the existing directory
                    // with enumeration rights.
                    let sub_proxy = open_child::<fio::DirectoryMarker>(
                        dir_proxy,
                        "subdir",
                        fio::PERM_READABLE
                            | fio::PERM_WRITABLE
                            | fio::Flags::FLAG_MAYBE_CREATE
                            | fio::Flags::PROTOCOL_DIRECTORY,
                    );
                    assert_empty_dir(&sub_proxy, Some(subdir_mode)).await;

                    // Creating a new directory with non-enumerating flags also succeeds for both
                    // `FLAG_MUST_CREATE` and `FLAG_MAYBE_CREATE`, returning a non-enumerating
                    // directory connection.
                    for (name, create_flag) in [
                        ("new_non_enum_dir", fio::Flags::FLAG_MUST_CREATE),
                        ("new_non_enum_maybe_dir", fio::Flags::FLAG_MAYBE_CREATE),
                    ] {
                        let created_non_enum = open_child::<fio::DirectoryMarker>(
                            dir_proxy,
                            name,
                            create_flag
                                | fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PERM_GET_ATTRIBUTES,
                        );
                        assert_eq!(
                            FileMode::from_bits(get_dir_mode(&created_non_enum).await)
                                & FileMode::IFMT,
                            FileMode::IFDIR,
                            "{name} should be created as a directory"
                        );
                        assert_readdir_denied(&created_non_enum).await;
                        assert!(
                            root.lookup_child(
                                current_task,
                                &mut LookupContext::default(),
                                name.into(),
                            )
                            .is_ok(),
                            "{name} should exist on disk after non-enumerating creation"
                        );
                    }

                    let created_enum = open_child::<fio::DirectoryMarker>(
                        dir_proxy,
                        "new_enum_maybe_dir",
                        fio::Flags::FLAG_MAYBE_CREATE
                            | fio::Flags::PROTOCOL_DIRECTORY
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE,
                    );
                    assert_empty_dir(&created_enum, None).await;
                    assert!(
                        root.lookup_child(
                            current_task,
                            &mut LookupContext::default(),
                            "new_enum_maybe_dir".into(),
                        )
                        .is_ok(),
                        "new_enum_maybe_dir should exist on disk after creation"
                    );

                    let created_slash_dir = open_child::<fio::DirectoryMarker>(
                        dir_proxy,
                        "new_slash_dir/",
                        fio::Flags::FLAG_MUST_CREATE
                            | fio::Flags::PROTOCOL_DIRECTORY
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE,
                    );
                    assert_empty_dir(&created_slash_dir, None).await;
                    let created_slash_node = root
                        .lookup_child(
                            current_task,
                            &mut LookupContext::default(),
                            "new_slash_dir".into(),
                        )
                        .expect("new_slash_dir should exist on disk after trailing-slash creation");

                    // `FLAG_MAYBE_CREATE | PROTOCOL_DIRECTORY` also supports trailing-slash paths,
                    // both when creating a new directory and when reopening existing directories.
                    let created_slash_maybe = open_child::<fio::DirectoryMarker>(
                        dir_proxy,
                        "new_slash_maybe_dir/",
                        fio::Flags::FLAG_MAYBE_CREATE
                            | fio::Flags::PROTOCOL_DIRECTORY
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE,
                    );
                    assert_empty_dir(&created_slash_maybe, None).await;
                    assert!(
                        root.lookup_child(
                            current_task,
                            &mut LookupContext::default(),
                            "new_slash_maybe_dir".into(),
                        )
                        .is_ok(),
                        "new_slash_maybe_dir should exist on disk after trailing-slash maybe-create"
                    );
                    for (slash_path, expected_mode, expected_ino) in [
                        ("subdir/", Some(subdir_mode), subdir.entry.node.ino),
                        ("new_slash_dir/", None, created_slash_node.entry.node.ino),
                    ] {
                        let slash_proxy = open_child::<fio::DirectoryMarker>(
                            dir_proxy,
                            slash_path,
                            fio::Flags::FLAG_MAYBE_CREATE
                                | fio::Flags::PROTOCOL_DIRECTORY
                                | fio::PERM_READABLE
                                | fio::PERM_WRITABLE,
                        );
                        assert_empty_dir(&slash_proxy, expected_mode).await;
                        let (_, immutable) = slash_proxy
                            .get_attributes(fio::NodeAttributesQuery::ID)
                            .await
                            .expect("trailing-slash reopen get_attributes fidl")
                            .map_err(zx::Status::err_from_raw)
                            .expect("trailing-slash reopen get_attributes");
                        assert_eq!(
                            immutable.id,
                            Some(expected_ino),
                            "{slash_path} should reopen the existing directory node"
                        );
                    }

                    // Creating or opening a directory through a non-directory parent fails with
                    // `NOT_DIR` for both `FLAG_MUST_CREATE` and `FLAG_MAYBE_CREATE`, leaving the
                    // parent regular file untouched.
                    for create_flag in [fio::Flags::FLAG_MUST_CREATE, fio::Flags::FLAG_MAYBE_CREATE]
                    {
                        assert_open_fails(
                            dir_proxy,
                            "regular/child",
                            fio::PERM_READABLE
                                | fio::PERM_WRITABLE
                                | create_flag
                                | fio::Flags::PROTOCOL_DIRECTORY,
                            zx::Status::NOT_DIR,
                        )
                        .await;
                    }
                    let regular_after = root
                        .lookup_child(current_task, &mut LookupContext::default(), "regular".into())
                        .expect("lookup regular after non-dir parent opens");
                    assert_eq!(regular_after.entry.node.ino, regular.entry.node.ino);
                    assert_eq!(regular_after.entry.node.info().mode, regular_mode);

                    // FLAG_MUST_CREATE | PROTOCOL_DIRECTORY fails with ALREADY_EXISTS on both
                    // existing directories and regular files (including trailing-slash paths);
                    // FLAG_MAYBE_CREATE | PROTOCOL_DIRECTORY fails with NOT_DIR on regular files.
                    for existing_target in ["subdir", "subdir/", "regular", "regular/"] {
                        assert_open_fails(
                            dir_proxy,
                            existing_target,
                            fio::PERM_READABLE
                                | fio::PERM_WRITABLE
                                | fio::Flags::FLAG_MUST_CREATE
                                | fio::Flags::PROTOCOL_DIRECTORY,
                            zx::Status::ALREADY_EXISTS,
                        )
                        .await;
                    }
                    for regular_target in ["regular", "regular/"] {
                        assert_open_fails(
                            dir_proxy,
                            regular_target,
                            fio::PERM_READABLE
                                | fio::PERM_WRITABLE
                                | fio::Flags::FLAG_MAYBE_CREATE
                                | fio::Flags::PROTOCOL_DIRECTORY,
                            zx::Status::NOT_DIR,
                        )
                        .await;
                    }
                    // Trailing-slash file creates fail with NOT_FILE when missing and
                    // ALREADY_EXISTS on existing files under FLAG_MUST_CREATE.
                    for (path, flags, expected) in [
                        (
                            "new_file/",
                            fio::Flags::PROTOCOL_FILE
                                | fio::Flags::FLAG_MAYBE_CREATE
                                | fio::PERM_READABLE
                                | fio::PERM_WRITABLE,
                            zx::Status::NOT_FILE,
                        ),
                        (
                            "regular/",
                            fio::Flags::PROTOCOL_FILE
                                | fio::Flags::FLAG_MUST_CREATE
                                | fio::PERM_READABLE
                                | fio::PERM_WRITABLE,
                            zx::Status::ALREADY_EXISTS,
                        ),
                    ] {
                        assert_open_fails(dir_proxy, path, flags, expected).await;
                    }

                    // Directory-only creation with file-only flags (`FILE_TRUNCATE` /
                    // `FILE_APPEND`) must fail upfront with `INVALID_ARGS` without creating an
                    // entry on disk.
                    for (name, invalid_dir_create_flags) in [
                        (
                            "must_not_create_trunc_dir",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::FLAG_MUST_CREATE
                                | fio::Flags::FILE_TRUNCATE,
                        ),
                        (
                            "must_not_create_append_dir",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::FLAG_MUST_CREATE
                                | fio::Flags::FILE_APPEND,
                        ),
                        (
                            "maybe_not_create_trunc_dir",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::FLAG_MAYBE_CREATE
                                | fio::Flags::FILE_TRUNCATE,
                        ),
                        (
                            "maybe_not_create_append_dir",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::FLAG_MAYBE_CREATE
                                | fio::Flags::FILE_APPEND,
                        ),
                    ] {
                        assert_open_fails(
                            dir_proxy,
                            name,
                            invalid_dir_create_flags,
                            zx::Status::INVALID_ARGS,
                        )
                        .await;
                        assert_child_enoent(current_task, &root, name);
                    }
                },
            )
            .await;

            // `FLAG_MAYBE_CREATE | PROTOCOL_DIRECTORY` on an existing directory inside a 0o555
            // read-only parent succeeds under unprivileged credentials with enumeration rights
            // while mutations (`update_attributes` and child creation) still fail with
            // ACCESS_DENIED, and a missing child fails with ACCESS_DENIED.
            // `FLAG_MUST_CREATE | PROTOCOL_DIRECTORY` preserves ALREADY_EXISTS on the existing
            // child and fails with ACCESS_DENIED on the missing child.
            let user_creds =
                Arc::new(unprivileged_creds(1000, 1000, vec![], Capabilities::empty()));
            with_writable_dir_proxy(current_task, &root_file, user_creds, async |user_dir_proxy| {
                let maybe_create_dir_flags = fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::FLAG_MAYBE_CREATE
                    | fio::Flags::PROTOCOL_DIRECTORY;
                let child_proxy = open_child::<fio::DirectoryMarker>(
                    user_dir_proxy,
                    "ro_parent/existing_child",
                    maybe_create_dir_flags,
                );
                assert_empty_dir(&child_proxy, Some(existing_child_mode)).await;
                assert_eq!(
                    update_dir_attrs(
                        &child_proxy,
                        &fio::MutableNodeAttributes { mode: Some(0o700), ..Default::default() },
                    )
                    .await,
                    Err(zx::Status::ACCESS_DENIED),
                    "update_attributes on ro_parent/existing_child must fail"
                );
                assert_open_fails(
                    &child_proxy,
                    "denied_child",
                    fio::Flags::FLAG_MUST_CREATE | fio::Flags::PROTOCOL_FILE | fio::PERM_WRITABLE,
                    zx::Status::ACCESS_DENIED,
                )
                .await;
                assert_child_enoent(current_task, &existing_child, "denied_child");
                assert_open_fails(
                    user_dir_proxy,
                    "ro_parent/missing_child",
                    maybe_create_dir_flags,
                    zx::Status::ACCESS_DENIED,
                )
                .await;
                assert_child_enoent(current_task, &ro_parent, "missing_child");
                let must_create_dir_flags = fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::FLAG_MUST_CREATE
                    | fio::Flags::PROTOCOL_DIRECTORY;
                assert_open_fails(
                    user_dir_proxy,
                    "ro_parent/existing_child",
                    must_create_dir_flags,
                    zx::Status::ALREADY_EXISTS,
                )
                .await;
                assert_open_fails(
                    user_dir_proxy,
                    "ro_parent/missing_child",
                    must_create_dir_flags,
                    zx::Status::ACCESS_DENIED,
                )
                .await;
            })
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn create_directory_symlink_handling() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let subdir_mode = FileMode::IFDIR | FileMode::from_bits(0o755);
            root.create_node(current_task, "subdir".into(), subdir_mode, DeviceId::NONE)
                .expect("create subdir");
            root.create_node(
                current_task,
                "regular".into(),
                FileMode::IFREG | FileMode::from_bits(0o644),
                DeviceId::NONE,
            )
            .expect("create regular");
            root.create_symlink(current_task, "link_to_dir".into(), "subdir".into())
                .expect("create link_to_dir");
            root.create_symlink(current_task, "link_to_file".into(), "regular".into())
                .expect("create link_to_file");
            root.create_symlink(current_task, "link_dangling".into(), "missing_target".into())
                .expect("create link_dangling");

            let root_file =
                root.open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY).expect("open");
            with_writable_dir_proxy(
                current_task,
                &root_file,
                Credentials::root(),
                async |dir_proxy| {
                    let maybe_create_dir_flags = fio::PERM_READABLE
                        | fio::PERM_WRITABLE
                        | fio::Flags::FLAG_MAYBE_CREATE
                        | fio::Flags::PROTOCOL_DIRECTORY;
                    let must_create_dir_flags = fio::PERM_READABLE
                        | fio::PERM_WRITABLE
                        | fio::Flags::FLAG_MUST_CREATE
                        | fio::Flags::PROTOCOL_DIRECTORY;
                    let must_and_maybe_dir_flags =
                        must_create_dir_flags | fio::Flags::FLAG_MAYBE_CREATE;

                    // `fuchsia.io` does not follow symlinks, so `PROTOCOL_DIRECTORY |
                    // FLAG_MAYBE_CREATE` fails with `WRONG_TYPE` on symlinks regardless of target
                    // type.
                    for target in ["link_to_dir", "link_to_file", "link_dangling"] {
                        assert_open_fails(
                            dir_proxy,
                            target,
                            maybe_create_dir_flags,
                            zx::Status::WRONG_TYPE,
                        )
                        .await;
                    }

                    // `FLAG_MUST_CREATE` fails with `ALREADY_EXISTS` on symlinks regardless of
                    // target type, and takes precedence over `FLAG_MAYBE_CREATE` on existing
                    // directories and symlinks.
                    for target in ["link_to_dir", "link_to_file", "link_dangling"] {
                        assert_open_fails(
                            dir_proxy,
                            target,
                            must_create_dir_flags,
                            zx::Status::ALREADY_EXISTS,
                        )
                        .await;
                    }
                    for target in ["subdir", "link_to_dir", "link_to_file", "link_dangling"] {
                        assert_open_fails(
                            dir_proxy,
                            target,
                            must_and_maybe_dir_flags,
                            zx::Status::ALREADY_EXISTS,
                        )
                        .await;
                    }

                    // Intermediate symlinks fail with `NOT_DIR` even under `FLAG_MAYBE_CREATE`.
                    assert_open_fails(
                        dir_proxy,
                        "link_to_dir/child",
                        maybe_create_dir_flags,
                        zx::Status::NOT_DIR,
                    )
                    .await;
                },
            )
            .await;

            let dangling_entry = root
                .lookup_child(
                    current_task,
                    &mut LookupContext::new(SymlinkMode::NoFollow),
                    "link_dangling".into(),
                )
                .expect("lookup link_dangling");
            assert!(
                dangling_entry.entry.node.is_lnk(),
                "dangling symlink must remain intact after failed directory create opens"
            );
            assert_child_enoent(current_task, &root, "missing_target");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn create_directory_on_non_readable_directories() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let exec_only_subdir = root
                .create_node(
                    current_task,
                    "exec_only_subdir".into(),
                    FileMode::IFDIR | FileMode::from_bits(0o111),
                    DeviceId::NONE,
                )
                .expect("create exec_only_subdir");
            exec_only_subdir
                .entry
                .node
                .chown(current_task, &exec_only_subdir.mount, Some(1000), Some(1000))
                .expect("chown exec_only_subdir");
            let no_perm_parent = root
                .create_node(
                    current_task,
                    "no_perm_parent".into(),
                    FileMode::IFDIR | FileMode::from_bits(0o000),
                    DeviceId::NONE,
                )
                .expect("create no_perm_parent");
            no_perm_parent
                .create_node(
                    current_task,
                    "child_dir".into(),
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    DeviceId::NONE,
                )
                .expect("create no_perm_parent/child_dir");

            let root_file =
                root.open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY).expect("open");
            let user_creds =
                Arc::new(unprivileged_creds(1000, 1000, vec![], Capabilities::empty()));
            with_writable_dir_proxy(current_task, &root_file, user_creds, async |user_dir_proxy| {
                // `FLAG_MAYBE_CREATE | PROTOCOL_DIRECTORY` on a non-readable (0o111) existing
                // directory succeeds without `PERM_ENUMERATE` (opened `O_PATH | O_DIRECTORY`) and
                // fails with `ACCESS_DENIED` when `PERM_ENUMERATE` is requested.
                let sub_proxy = open_child::<fio::DirectoryMarker>(
                    user_dir_proxy,
                    "exec_only_subdir",
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::FLAG_MAYBE_CREATE
                        | fio::Flags::PERM_GET_ATTRIBUTES,
                );
                assert_eq!(
                    get_dir_mode(&sub_proxy).await,
                    (FileMode::IFDIR | FileMode::from_bits(0o111)).bits(),
                    "0o111 subdir maybe-create open returned wrong mode"
                );
                assert_readdir_denied(&sub_proxy).await;

                assert_open_fails(
                    user_dir_proxy,
                    "exec_only_subdir",
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::FLAG_MAYBE_CREATE
                        | fio::PERM_READABLE,
                    zx::Status::ACCESS_DENIED,
                )
                .await;

                for dir_create_flags in [
                    fio::Flags::FLAG_MAYBE_CREATE
                        | fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PERM_GET_ATTRIBUTES,
                    fio::Flags::FLAG_MUST_CREATE
                        | fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PERM_GET_ATTRIBUTES,
                ] {
                    assert_open_fails(
                        user_dir_proxy,
                        "no_perm_parent/child_dir",
                        dir_create_flags,
                        zx::Status::ACCESS_DENIED,
                    )
                    .await;
                }
            })
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn open_existing_subdirectory_rights() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let subdir = root
                .create_node(
                    current_task,
                    "subdir".into(),
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    DeviceId::NONE,
                )
                .expect("create subdir");
            root.create_node(
                current_task,
                "regular".into(),
                FileMode::IFREG | FileMode::from_bits(0o644),
                DeviceId::NONE,
            )
            .expect("create regular");
            let ro_parent = root
                .create_node(
                    current_task,
                    "ro_parent".into(),
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    DeviceId::NONE,
                )
                .expect("create ro_parent");
            let existing_child_mode = FileMode::IFDIR | FileMode::from_bits(0o755);
            let existing_child = ro_parent
                .create_node(
                    current_task,
                    "existing_child".into(),
                    existing_child_mode,
                    DeviceId::NONE,
                )
                .expect("create existing_child");
            ro_parent
                .entry
                .node
                .chmod(current_task, &ro_parent.mount, FileMode::from_bits(0o555))
                .expect("chmod ro_parent 0o555");

            let root_file =
                root.open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY).expect("open");
            with_writable_dir_proxy(
                current_task,
                &root_file,
                Credentials::root(),
                async |dir_proxy| {
                    // Opening an existing subdirectory with PERM_UPDATE_ATTRIBUTES |
                    // PROTOCOL_DIRECTORY succeeds and allows updating directory attributes.
                    let sub_attr = open_child::<fio::DirectoryMarker>(
                        dir_proxy,
                        "subdir",
                        fio::Flags::PERM_UPDATE_ATTRIBUTES | fio::Flags::PROTOCOL_DIRECTORY,
                    );
                    update_dir_attrs(
                        &sub_attr,
                        &fio::MutableNodeAttributes { mode: Some(0o750), ..Default::default() },
                    )
                    .await
                    .expect("subdir update_attributes");
                    let subdir_mode = FileMode::IFDIR | FileMode::from_bits(0o750);
                    assert_eq!(subdir.entry.node.info().mode, subdir_mode);
                    drop(sub_attr);

                    // Opening an existing subdirectory with MODIFY_DIRECTORY | ENUMERATE
                    // succeeds and permits creating and unlinking children.
                    let sub_mod = open_child::<fio::DirectoryMarker>(
                        dir_proxy,
                        "subdir",
                        fio::Flags::PERM_MODIFY_DIRECTORY
                            | fio::Flags::PERM_ENUMERATE
                            | fio::Flags::PERM_TRAVERSE
                            | fio::Flags::PROTOCOL_DIRECTORY,
                    );
                    let created_proxy = open_child::<fio::FileMarker>(
                        &sub_mod,
                        "entry",
                        fio::Flags::FLAG_MUST_CREATE | fio::Flags::PROTOCOL_FILE,
                    );
                    assert_eq!(
                        created_proxy.query().await.expect("entry query fidl"),
                        fio::FileMarker::PROTOCOL_NAME.as_bytes()
                    );
                    drop(created_proxy);
                    assert!(
                        fuchsia_fs::directory::dir_contains(&sub_mod, "entry")
                            .await
                            .expect("sub_mod dir_contains"),
                        "sub_mod should enumerate the newly created entry"
                    );
                    sub_mod
                        .unlink("entry", &fio::UnlinkOptions::default())
                        .await
                        .expect("unlink fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("unlink entry");
                    drop(sub_mod);

                    // Opening an existing subdirectory with PERM_READABLE | PERM_WRITABLE
                    // (both with and without PROTOCOL_DIRECTORY) succeeds with enumeration rights,
                    // as does PROTOCOL_DIRECTORY | PROTOCOL_SYMLINK | PERM_ENUMERATE.
                    for flags in [
                        fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::PROTOCOL_DIRECTORY,
                        fio::PERM_READABLE | fio::PERM_WRITABLE,
                    ] {
                        let sub_proxy =
                            open_child::<fio::DirectoryMarker>(dir_proxy, "subdir", flags);
                        assert_empty_dir(&sub_proxy, Some(subdir_mode)).await;
                    }
                    let dir_or_symlink_enum = open_child::<fio::DirectoryMarker>(
                        dir_proxy,
                        "subdir",
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_SYMLINK
                            | fio::Flags::PERM_ENUMERATE,
                    );
                    assert!(
                        fuchsia_fs::directory::readdir(&dir_or_symlink_enum)
                            .await
                            .expect("dir_or_symlink readdir")
                            .is_empty()
                    );

                    // Non-enumerating directory-only opens on regular files (with or without a
                    // trailing slash) fail with `NOT_DIR`.
                    for regular_target in ["regular", "regular/"] {
                        assert_open_fails(
                            dir_proxy,
                            regular_target,
                            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PERM_GET_ATTRIBUTES,
                            zx::Status::NOT_DIR,
                        )
                        .await;
                    }
                },
            )
            .await;

            // Writable non-creating opens on an existing directory inside a 0o555 read-only parent
            // succeed under unprivileged credentials with enumeration rights while mutations
            // (`update_attributes` and child creation) still fail with ACCESS_DENIED.
            let user_creds =
                Arc::new(unprivileged_creds(1000, 1000, vec![], Capabilities::empty()));
            with_writable_dir_proxy(current_task, &root_file, user_creds, async |user_dir_proxy| {
                for ro_dir_flags in [
                    fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE | fio::PERM_WRITABLE,
                    fio::PERM_READABLE | fio::PERM_WRITABLE,
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_FILE
                        | fio::PERM_READABLE
                        | fio::PERM_WRITABLE,
                ] {
                    let child_proxy = open_child::<fio::DirectoryMarker>(
                        user_dir_proxy,
                        "ro_parent/existing_child",
                        ro_dir_flags,
                    );
                    assert_empty_dir(&child_proxy, Some(existing_child_mode)).await;
                    assert_eq!(
                        update_dir_attrs(
                            &child_proxy,
                            &fio::MutableNodeAttributes { mode: Some(0o700), ..Default::default() },
                        )
                        .await,
                        Err(zx::Status::ACCESS_DENIED),
                        "update_attributes on ro_parent/existing_child ({ro_dir_flags:?}) must fail"
                    );
                    assert_open_fails(
                        &child_proxy,
                        "denied_child",
                        fio::Flags::FLAG_MUST_CREATE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::PERM_WRITABLE,
                        zx::Status::ACCESS_DENIED,
                    )
                    .await;
                    assert_child_enoent(current_task, &existing_child, "denied_child");
                }
            })
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn open_multiprotocol_and_symlink_compatibility() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let subdir_mode = FileMode::IFDIR | FileMode::from_bits(0o755);
            root.create_node(current_task, "subdir".into(), subdir_mode, DeviceId::NONE)
                .expect("create subdir");
            root.create_node(
                current_task,
                "regular".into(),
                FileMode::IFREG | FileMode::from_bits(0o644),
                DeviceId::NONE,
            )
            .expect("create regular");
            root.create_symlink(current_task, "link_to_dir".into(), "subdir".into())
                .expect("create link_to_dir");
            root.create_symlink(current_task, "link_to_file".into(), "regular".into())
                .expect("create link_to_file");
            root.create_symlink(current_task, "link_dangling".into(), "missing_target".into())
                .expect("create link_dangling");

            let root_file =
                root.open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY).expect("open");
            with_writable_dir_proxy(
                current_task,
                &root_file,
                Credentials::root(),
                async |dir_proxy| {
                    // Seed `"regular"` beforehand so read-only multi-protocol opens verify known
                    // contents independently, and write a distinct payload per writable case.
                    let seed_proxy = open_child::<fio::FileMarker>(
                        dir_proxy,
                        "regular",
                        fio::Flags::PROTOCOL_FILE | fio::PERM_WRITABLE,
                    );
                    assert_eq!(
                        seed_proxy
                            .write_at(b"seed", 0)
                            .await
                            .expect("seed write_at fidl")
                            .map_err(zx::Status::err_from_raw),
                        Ok(4),
                        "seed write_at should succeed"
                    );
                    drop(seed_proxy);
                    let mut expected_bytes: &[u8] = b"seed";

                    // Multi-protocol opens (including write-only) on regular files negotiate the
                    // `File` protocol and allow reading and writing, while mismatched non-file
                    // opens on regular files return `WRONG_TYPE`.
                    for (multi_flags, write_payload) in [
                        (
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_FILE
                                | fio::PERM_READABLE,
                            None,
                        ),
                        (
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_FILE
                                | fio::Flags::PERM_WRITE_BYTES,
                            Some(b"wr_b".as_slice()),
                        ),
                        (
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_FILE
                                | fio::PERM_READABLE
                                | fio::PERM_WRITABLE,
                            Some(b"rw_p".as_slice()),
                        ),
                    ] {
                        let node_proxy =
                            open_child::<fio::NodeMarker>(dir_proxy, "regular", multi_flags);
                        assert_eq!(
                            node_proxy.query().await.expect("query fidl"),
                            fio::FileMarker::PROTOCOL_NAME.as_bytes(),
                            "multi-protocol open(regular, {multi_flags:?}) negotiated wrong protocol"
                        );
                        let file_proxy = fio::FileProxy::from_channel(
                            node_proxy.into_channel().expect("into_channel"),
                        );
                        if let Some(payload) = write_payload {
                            assert_eq!(
                                file_proxy
                                    .write_at(payload, 0)
                                    .await
                                    .expect("write_at fidl")
                                    .map_err(zx::Status::err_from_raw),
                                Ok(payload.len() as u64),
                                "multi-protocol open(regular, {multi_flags:?}) should allow write_at"
                            );
                            expected_bytes = payload;
                        } else {
                            assert_eq!(
                                file_proxy
                                    .write_at(b"nope", 0)
                                    .await
                                    .expect("write_at fidl")
                                    .map_err(zx::Status::err_from_raw),
                                Err(zx::Status::BAD_HANDLE),
                                "read-only multi-protocol open(regular, {multi_flags:?}) must reject write_at"
                            );
                        }
                        if multi_flags.contains(fio::Flags::PERM_READ_BYTES) {
                            assert_file_read_at(&file_proxy, expected_bytes).await;
                        } else {
                            assert_eq!(
                                file_proxy
                                    .read_at(1, 0)
                                    .await
                                    .expect("read_at fidl")
                                    .map_err(zx::Status::err_from_raw),
                                Err(zx::Status::BAD_HANDLE),
                                "write-only multi-protocol open(regular, {multi_flags:?}) must reject read_at"
                            );
                            assert_child_file_read(dir_proxy, "regular", expected_bytes).await;
                        }
                    }

                    assert_open_fails(
                        dir_proxy,
                        "regular",
                        fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PROTOCOL_SYMLINK,
                        zx::Status::WRONG_TYPE,
                    )
                    .await;

                    // Maybe-create regular-file opens against an existing directory fail with
                    // `NOT_FILE` (both writable and read-only).
                    for maybe_file_flags in [
                        fio::Flags::PROTOCOL_FILE
                            | fio::Flags::FLAG_MAYBE_CREATE
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE,
                        fio::Flags::PROTOCOL_FILE
                            | fio::Flags::FLAG_MAYBE_CREATE
                            | fio::PERM_READABLE,
                    ] {
                        assert_open_fails(
                            dir_proxy,
                            "subdir",
                            maybe_file_flags,
                            zx::Status::NOT_FILE,
                        )
                        .await;
                    }

                    // Non-creating opens do not follow symlinks: symlinks (including dangling ones)
                    // open as `Symlink` when allowed (or `Node` with `PROTOCOL_NODE`) and fail with
                    // `WRONG_TYPE` for directory-only or file-only opens.
                    for link_name in ["link_to_dir", "link_to_file", "link_dangling"] {
                        for (link_flags, expected_protocol) in [
                            (
                                fio::Flags::PROTOCOL_DIRECTORY
                                    | fio::Flags::PROTOCOL_SYMLINK
                                    | fio::Flags::PERM_GET_ATTRIBUTES
                                    | fio::Flags::PERM_ENUMERATE,
                                fio::SymlinkMarker::PROTOCOL_NAME,
                            ),
                            (
                                fio::PERM_READABLE | fio::PERM_WRITABLE,
                                fio::SymlinkMarker::PROTOCOL_NAME,
                            ),
                            (
                                fio::Flags::PROTOCOL_SYMLINK | fio::Flags::PERM_GET_ATTRIBUTES,
                                fio::SymlinkMarker::PROTOCOL_NAME,
                            ),
                            (
                                fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                                fio::NodeMarker::PROTOCOL_NAME,
                            ),
                        ] {
                            let proxy =
                                open_child::<fio::NodeMarker>(dir_proxy, link_name, link_flags);
                            assert_eq!(
                                proxy.query().await.expect("symlink query fidl"),
                                expected_protocol.as_bytes(),
                                "open({link_name}, {link_flags:?}) negotiated wrong protocol"
                            );
                        }
                        for bad_flags in [
                            fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE,
                            fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE,
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_FILE
                                | fio::PERM_READABLE
                                | fio::PERM_WRITABLE,
                            fio::Flags::PROTOCOL_FILE | fio::PERM_WRITABLE,
                            fio::Flags::PROTOCOL_FILE
                                | fio::PERM_WRITABLE
                                | fio::Flags::FILE_TRUNCATE,
                            fio::Flags::PROTOCOL_FILE
                                | fio::PERM_WRITABLE
                                | fio::Flags::FLAG_MAYBE_CREATE,
                        ] {
                            assert_open_fails(
                                dir_proxy,
                                link_name,
                                bad_flags,
                                zx::Status::WRONG_TYPE,
                            )
                            .await;
                        }
                    }
                    assert_child_file_read(dir_proxy, "regular", expected_bytes).await;
                },
            )
            .await;

            let dangling_entry = root
                .lookup_child(
                    current_task,
                    &mut LookupContext::new(SymlinkMode::NoFollow),
                    "link_dangling".into(),
                )
                .expect("lookup link_dangling");
            assert!(
                dangling_entry.entry.node.is_lnk(),
                "dangling symlink must remain intact after failed non-creating open"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn open_non_readable_subdirectory_checks() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let exec_only_subdir = root
                .create_node(
                    current_task,
                    "exec_only_subdir".into(),
                    FileMode::IFDIR | FileMode::from_bits(0o111),
                    DeviceId::NONE,
                )
                .expect("create exec_only_subdir");
            exec_only_subdir
                .entry
                .node
                .chown(current_task, &exec_only_subdir.mount, Some(1000), Some(1000))
                .expect("chown exec_only_subdir");
            exec_only_subdir
                .create_node(
                    current_task,
                    "readable_child".into(),
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create exec_only_subdir/readable_child");
            root.create_node(
                current_task,
                "no_perm_file".into(),
                FileMode::IFREG | FileMode::from_bits(0o000),
                DeviceId::NONE,
            )
            .expect("create no_perm_file");
            let no_perm_parent = root
                .create_node(
                    current_task,
                    "no_perm_parent".into(),
                    FileMode::IFDIR | FileMode::from_bits(0o000),
                    DeviceId::NONE,
                )
                .expect("create no_perm_parent");
            no_perm_parent
                .create_node(
                    current_task,
                    "child_file".into(),
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create no_perm_parent/child_file");
            no_perm_parent
                .create_node(
                    current_task,
                    "child_dir".into(),
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    DeviceId::NONE,
                )
                .expect("create no_perm_parent/child_dir");

            let root_file =
                root.open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY).expect("open");
            let user_creds =
                Arc::new(unprivileged_creds(1000, 1000, vec![], Capabilities::empty()));
            with_writable_dir_proxy(current_task, &root_file, user_creds, async |user_dir_proxy| {
                // Non-creating opens on a non-readable (0o111) child directory under unprivileged
                // credentials succeed with non-enumerating flags (opened `O_PATH | O_DIRECTORY`)
                // and fail with ACCESS_DENIED when `PERM_ENUMERATE` is requested. Opening a 0o000
                // regular file or a child under a 0o000 parent must preserve ACCESS_DENIED.
                let sub_proxy = open_child::<fio::DirectoryMarker>(
                    user_dir_proxy,
                    "exec_only_subdir",
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_SYMLINK
                        | fio::Flags::PERM_GET_ATTRIBUTES,
                );
                assert_eq!(
                    get_dir_mode(&sub_proxy).await,
                    (FileMode::IFDIR | FileMode::from_bits(0o111)).bits(),
                    "0o111 subdir non-enumerating open returned wrong mode"
                );
                assert_readdir_denied(&sub_proxy).await;

                let modify_flags = fio::Flags::PERM_MODIFY_DIRECTORY | fio::Flags::PERM_TRAVERSE;
                let modify_proxy = open_child::<fio::DirectoryMarker>(
                    user_dir_proxy,
                    "exec_only_subdir",
                    modify_flags,
                );
                assert_eq!(
                    modify_proxy.query().await.expect("0o111 subdir modify query fidl"),
                    fio::DirectoryMarker::PROTOCOL_NAME.as_bytes()
                );
                assert_eq!(
                    modify_proxy
                        .get_flags()
                        .await
                        .expect("0o111 subdir modify get_flags fidl")
                        .map_err(zx::Status::err_from_raw),
                    Ok(modify_flags | fio::Flags::PROTOCOL_DIRECTORY)
                );
                assert_readdir_denied(&modify_proxy).await;
                let traversed_child = open_child::<fio::NodeMarker>(
                    &modify_proxy,
                    "readable_child",
                    fio::Flags::PROTOCOL_FILE,
                );
                assert_eq!(
                    traversed_child.query().await.expect("0o111 subdir traverse child query fidl"),
                    fio::FileMarker::PROTOCOL_NAME.as_bytes()
                );
                assert_open_fails(
                    &modify_proxy,
                    "denied_child",
                    fio::Flags::FLAG_MUST_CREATE | fio::Flags::PROTOCOL_FILE,
                    zx::Status::ACCESS_DENIED,
                )
                .await;
                assert_child_enoent(current_task, &exec_only_subdir, "denied_child");
                for (update_flags, expected_mtime) in [
                    (fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PERM_UPDATE_ATTRIBUTES, 100),
                    (fio::Flags::PERM_UPDATE_ATTRIBUTES, 200),
                    (fio::Flags::PERM_UPDATE_ATTRIBUTES | fio::Flags::PERM_WRITE_BYTES, 300),
                ] {
                    let sub_proxy = open_child::<fio::DirectoryMarker>(
                        user_dir_proxy,
                        "exec_only_subdir",
                        update_flags,
                    );
                    update_dir_attrs(
                        &sub_proxy,
                        &fio::MutableNodeAttributes {
                            modification_time: Some(expected_mtime),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("0o111 subdir update_attributes");
                    assert_eq!(
                        exec_only_subdir.entry.node.info().time_modify,
                        UtcInstant::from_nanos(expected_mtime as i64),
                        "0o111 subdir update_attributes ({update_flags:?}) did not update mtime"
                    );
                }
                for enum_flags in [
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_SYMLINK
                        | fio::Flags::PERM_ENUMERATE,
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_SYMLINK
                        | fio::Flags::PERM_INHERIT_WRITE,
                    fio::Flags::PERM_INHERIT_WRITE,
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::PERM_INHERIT_WRITE,
                ] {
                    assert_open_fails(
                        user_dir_proxy,
                        "exec_only_subdir",
                        enum_flags,
                        zx::Status::ACCESS_DENIED,
                    )
                    .await;
                }
                for invalid_subdir_flags in [
                    fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::FILE_TRUNCATE,
                    fio::PERM_WRITABLE | fio::Flags::FILE_APPEND,
                    fio::Flags::PERM_GET_ATTRIBUTES | fio::Flags::FILE_APPEND,
                ] {
                    assert_open_fails(
                        user_dir_proxy,
                        "exec_only_subdir",
                        invalid_subdir_flags,
                        zx::Status::INVALID_ARGS,
                    )
                    .await;
                }
                for non_file_flags in [
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_SYMLINK
                        | fio::Flags::PERM_ENUMERATE,
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_SYMLINK
                        | fio::Flags::PERM_GET_ATTRIBUTES,
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_SYMLINK
                        | fio::PERM_WRITABLE,
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_SYMLINK
                        | fio::Flags::PERM_WRITE_BYTES,
                    fio::Flags::PROTOCOL_SYMLINK | fio::Flags::PERM_GET_ATTRIBUTES,
                    fio::Flags::PROTOCOL_SYMLINK | fio::PERM_WRITABLE,
                    fio::Flags::PROTOCOL_SERVICE,
                    fio::Flags::PROTOCOL_SERVICE | fio::Flags::PERM_WRITE_BYTES,
                ] {
                    assert_open_fails(
                        user_dir_proxy,
                        "no_perm_file",
                        non_file_flags,
                        zx::Status::WRONG_TYPE,
                    )
                    .await;
                }
                for dir_service_flags in [
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_SERVICE
                        | fio::PERM_WRITABLE,
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_SERVICE
                        | fio::Flags::PERM_WRITE_BYTES,
                ] {
                    assert_open_fails(
                        user_dir_proxy,
                        "no_perm_file",
                        dir_service_flags,
                        zx::Status::NOT_DIR,
                    )
                    .await;
                }
                for denied_path in
                    ["no_perm_file", "no_perm_parent/child_file", "no_perm_parent/child_dir"]
                {
                    for denied_flags in [
                        fio::Flags::PERM_GET_ATTRIBUTES | fio::Flags::PERM_TRAVERSE,
                        fio::Flags::PERM_GET_ATTRIBUTES | fio::Flags::FILE_APPEND,
                        fio::Flags::PERM_MODIFY_DIRECTORY | fio::Flags::PERM_TRAVERSE,
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PERM_WRITE_BYTES,
                    ] {
                        assert_open_fails(
                            user_dir_proxy,
                            denied_path,
                            denied_flags,
                            zx::Status::ACCESS_DENIED,
                        )
                        .await;
                    }
                }
                for denied_parent_child in ["no_perm_parent/child_file", "no_perm_parent/child_dir"]
                {
                    for node_flags in [
                        fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PERM_GET_ATTRIBUTES,
                    ] {
                        assert_open_fails(
                            user_dir_proxy,
                            denied_parent_child,
                            node_flags,
                            zx::Status::ACCESS_DENIED,
                        )
                        .await;
                    }
                }
            })
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn non_file_protocols_reject_fifo_and_socket_without_blocking() {
        let dir_service_cases = [
            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PROTOCOL_SERVICE,
            fio::Flags::PROTOCOL_DIRECTORY
                | fio::Flags::PROTOCOL_SERVICE
                | fio::Flags::PERM_ENUMERATE,
            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PROTOCOL_SERVICE | fio::PERM_WRITABLE,
            fio::Flags::PROTOCOL_DIRECTORY
                | fio::Flags::PROTOCOL_SERVICE
                | fio::Flags::PERM_WRITE_BYTES,
        ];

        let non_file_flags = [
            fio::Flags::PROTOCOL_DIRECTORY
                | fio::Flags::PROTOCOL_SYMLINK
                | fio::Flags::PERM_GET_ATTRIBUTES,
            fio::Flags::PROTOCOL_DIRECTORY
                | fio::Flags::PROTOCOL_SYMLINK
                | fio::Flags::PERM_ENUMERATE,
            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PROTOCOL_SYMLINK | fio::PERM_READABLE,
            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PROTOCOL_SYMLINK | fio::PERM_WRITABLE,
            fio::Flags::PROTOCOL_DIRECTORY
                | fio::Flags::PROTOCOL_SYMLINK
                | fio::Flags::PERM_WRITE_BYTES,
            fio::Flags::PROTOCOL_DIRECTORY
                | fio::Flags::PROTOCOL_SYMLINK
                | fio::Flags::PERM_INHERIT_WRITE,
            fio::Flags::PROTOCOL_SYMLINK | fio::Flags::PERM_GET_ATTRIBUTES,
            fio::Flags::PROTOCOL_SYMLINK | fio::PERM_WRITABLE,
            fio::Flags::PROTOCOL_SERVICE,
            fio::Flags::PROTOCOL_SERVICE | fio::Flags::PERM_WRITE_BYTES,
        ];

        // Verify opening a FIFO or UNIX socket with non-file protocols is rejected by
        // `start_directory_entry_open` before opening the node (returning `WRONG_TYPE` or
        // `NOT_DIR`) rather than blocking in `O_RDONLY` or failing with `ENXIO`.
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            root.create_node(
                current_task,
                "fifo".into(),
                FileMode::IFIFO | FileMode::from_bits(0o644),
                DeviceId::NONE,
            )
            .expect("create fifo");
            root.create_node(
                current_task,
                "sock".into(),
                FileMode::IFSOCK | FileMode::from_bits(0o644),
                DeviceId::NONE,
            )
            .expect("create sock");

            let root_file =
                root.open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY).expect("open");
            with_writable_dir_proxy(
                current_task,
                &root_file,
                Credentials::root(),
                async move |dir_proxy| {
                    for target in ["fifo", "sock"] {
                        for dir_service_flags in dir_service_cases {
                            assert_open_fails(
                                dir_proxy,
                                target,
                                dir_service_flags,
                                zx::Status::NOT_DIR,
                            )
                            .await;
                        }
                        for flags in non_file_flags {
                            assert_open_fails(dir_proxy, target, flags, zx::Status::WRONG_TYPE)
                                .await;
                        }
                    }
                },
            )
            .await;
            std::mem::drop(ns);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn non_file_opens_avoid_spurious_inotify_events() {
        spawn_kernel_with_selinux_and_run(async |current_task, security_server| {
            let kernel = current_task.kernel();
            let mut open_close_events = register_notify_hook_with_mask(
                &kernel,
                InotifyMask::OPEN | InotifyMask::CLOSE_NOWRITE,
            );

            // Under `aosp_sepolicy`, `u:r:init:s0` has `dir:{search,getattr}` on
            // `u:object_r:vm_data_file:s0` but lacks `dir:{read,open}`.
            let policy_bytes =
                include_bytes!("../../../lib/selinux/testdata/policies/aosp_sepolicy").to_vec();
            security_server.set_enforcing(false);
            security::selinuxfs_load_policy(current_task, policy_bytes).expect("load policy");

            let fs = TmpFs::new_fs(&kernel);
            security::file_system_resolve_security(current_task, &fs).expect("resolve fs security");
            let ns = Namespace::new(fs);
            let root = ns.root();

            let vm_data_sid = security_server
                .security_context_to_sid(b"u:object_r:vm_data_file:s0".into())
                .expect("resolve vm_data_file context");
            let mut create_creds = Credentials::clone(&current_task.current_creds());
            create_creds.security_state.fscreate_sid = Some(vm_data_sid);
            let create_creds = Arc::new(create_creds);

            let (parent, reg_file, readable_dir, no_read_dir) =
                current_task.override_creds(create_creds, || {
                    let parent = root
                        .create_node(
                            current_task,
                            "inotify_parent".into(),
                            FileMode::IFDIR | FileMode::from_bits(0o755),
                            DeviceId::NONE,
                        )
                        .expect("create parent");
                    let reg_file = parent
                        .create_node(
                            current_task,
                            "reg_file".into(),
                            FileMode::IFREG | FileMode::from_bits(0o644),
                            DeviceId::NONE,
                        )
                        .expect("create reg_file");
                    let readable_dir = parent
                        .create_node(
                            current_task,
                            "readable_dir".into(),
                            FileMode::IFDIR | FileMode::from_bits(0o755),
                            DeviceId::NONE,
                        )
                        .expect("create readable_dir");
                    let no_read_dir = parent
                        .create_node(
                            current_task,
                            "no_read_dir".into(),
                            FileMode::IFDIR | FileMode::from_bits(0o111),
                            DeviceId::NONE,
                        )
                        .expect("create no_read_dir");
                    (parent, reg_file, readable_dir, no_read_dir)
                });

            let parent_file = parent
                .open(current_task, OpenAccessCheck::skip(OpenFlags::RDONLY | OpenFlags::DIRECTORY))
                .expect("open parent");
            let readable_dir_file = readable_dir
                .open(current_task, OpenAccessCheck::skip(OpenFlags::PATH | OpenFlags::DIRECTORY))
                .expect("open readable_dir");
            let watch_key = WeakKey::from(&parent_file);
            for (wd, watched) in [(1, &reg_file), (2, &readable_dir), (3, &no_read_dir)] {
                watched.entry.node.ensure_watchers().add(
                    InotifyMask::OPEN | InotifyMask::CLOSE_NOWRITE,
                    WdNumber::from_raw(wd),
                    watch_key.clone(),
                );
            }

            // Direct `Directory::open` calls with invalid or non-creatable creation flags
            // (bypassing `BaseConnection::handle_open`) must fail upfront without creating an
            // entry, reopening an existing directory, or emitting inotify events.
            let direct_dir = StarnixNodeConnection::new(
                &kernel,
                parent_file.clone(),
                OpenFlags::RDONLY | OpenFlags::DIRECTORY,
                Credentials::root(),
                FileServerRegistry::get(&kernel).get_stats("test"),
            );
            let direct_watched_dir = StarnixNodeConnection::from_opened_file(
                &kernel,
                readable_dir_file.clone(),
                Credentials::root(),
                FileServerRegistry::get(&kernel).get_stats("test"),
            );
            let direct_scope = execution_scope::ExecutionScope::new();
            for (target, bad_create_flags, expected_status) in [
                (
                    "readable_dir",
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_SYMLINK
                        | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    "readable_dir",
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                        | fio::Flags::FLAG_MUST_CREATE,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    "readable_dir",
                    fio::Flags::PROTOCOL_SYMLINK | fio::Flags::FLAG_MAYBE_CREATE,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    "should_not_exist",
                    fio::Flags::PROTOCOL_SERVICE | fio::Flags::FLAG_MUST_CREATE,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    "readable_dir",
                    fio::Flags::PROTOCOL_SERVICE | fio::Flags::FLAG_MAYBE_CREATE,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    "readable_dir",
                    fio::Flags::PROTOCOL_SERVICE | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    "should_not_exist",
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_SYMLINK
                        | fio::Flags::FLAG_MUST_CREATE,
                    zx::Status::INVALID_ARGS,
                ),
                (
                    "should_not_exist",
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_MUST_CREATE,
                    zx::Status::INVALID_ARGS,
                ),
                (
                    "readable_dir",
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_MAYBE_CREATE
                        | fio::Flags::PERM_ENUMERATE,
                    zx::Status::INVALID_ARGS,
                ),
                (
                    "reg_file",
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_MAYBE_CREATE
                        | fio::PERM_READABLE,
                    zx::Status::INVALID_ARGS,
                ),
                (
                    "should_not_exist",
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_MAYBE_CREATE
                        | fio::PERM_WRITABLE,
                    zx::Status::INVALID_ARGS,
                ),
                ("should_not_exist", fio::Flags::FLAG_MAYBE_CREATE, zx::Status::INVALID_ARGS),
                (
                    "readable_dir",
                    fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY | fio::PERM_WRITABLE,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    "readable_dir",
                    fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY | fio::Flags::FILE_TRUNCATE,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    "should_not_exist",
                    fio::Flags::PROTOCOL_NODE | fio::Flags::FLAG_MUST_CREATE,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    "readable_dir",
                    fio::Flags::PROTOCOL_NODE | fio::Flags::FLAG_MAYBE_CREATE,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    "readable_dir",
                    fio::Flags::PROTOCOL_NODE | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    "readable_dir",
                    fio::Flags::PROTOCOL_NODE
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                        | fio::PERM_WRITABLE,
                    zx::Status::INVALID_ARGS,
                ),
            ] {
                let (_proxy, open_result) = direct_open::<fio::NodeMarker>(
                    &direct_dir,
                    &direct_scope,
                    path::Path::validate_and_split(target).expect("valid path"),
                    bad_create_flags,
                );
                assert_eq!(
                    open_result,
                    Err(expected_status),
                    "direct Directory::open({target:?}, {bad_create_flags:?}) should fail upfront"
                );
            }
            let drained_path = || {
                let mut path = path::Path::validate_and_split("sub").expect("valid path");
                assert_eq!(path.next(), Some("sub"));
                assert!(!path.is_dot() && path.is_empty());
                path
            };
            for (bad_empty_flags, expected_status) in [
                (fio::Flags::FLAG_MUST_CREATE, zx::Status::INVALID_ARGS),
                (
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::FLAG_MUST_CREATE
                        | fio::Flags::PERM_ENUMERATE,
                    zx::Status::ALREADY_EXISTS,
                ),
                (
                    fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MUST_CREATE,
                    zx::Status::ALREADY_EXISTS,
                ),
                (
                    fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MAYBE_CREATE,
                    zx::Status::NOT_FILE,
                ),
                (
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_MAYBE_CREATE
                        | fio::Flags::PERM_ENUMERATE,
                    zx::Status::INVALID_ARGS,
                ),
                (
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                        | fio::Flags::PERM_ENUMERATE,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    fio::Flags::PROTOCOL_NODE | fio::Flags::FLAG_MUST_CREATE,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    fio::Flags::PROTOCOL_SYMLINK | fio::Flags::FLAG_MAYBE_CREATE,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    fio::Flags::PROTOCOL_SERVICE | fio::Flags::FLAG_MUST_CREATE,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    fio::Flags::PROTOCOL_FILE | fio::Flags::FILE_TRUNCATE,
                    zx::Status::NOT_FILE,
                ),
                (
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                        | fio::Flags::PERM_ENUMERATE,
                    zx::Status::INVALID_ARGS,
                ),
                (
                    fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY,
                    zx::Status::INVALID_ARGS,
                ),
                (
                    fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                        | fio::Flags::FLAG_MUST_CREATE,
                    zx::Status::INVALID_ARGS,
                ),
            ] {
                for (label, empty_path) in
                    [(".", path::Path::dot()), ("drained_path", drained_path())]
                {
                    let (_proxy, open_result) = direct_open::<fio::NodeMarker>(
                        &direct_watched_dir,
                        &direct_scope,
                        empty_path,
                        bad_empty_flags,
                    );
                    assert_eq!(
                        open_result,
                        Err(expected_status),
                        "direct Directory::open({label}, {bad_empty_flags:?}) should fail upfront"
                    );
                }
            }
            assert_child_enoent(current_task, &parent, "should_not_exist");
            assert_child_enoent(current_task, &readable_dir, "sub");
            drop(direct_watched_dir);
            assert!(
                open_close_events.try_recv().is_err(),
                "rejected non-file creation opens must not emit IN_OPEN or IN_CLOSE_NOWRITE"
            );

            // Reopening "." or a drained `Path` via direct `Directory::open` with `AllowExisting`
            // and `PROTOCOL_DIRECTORY` succeeds.
            let reopen_flags = fio::Flags::PROTOCOL_DIRECTORY
                | fio::Flags::FLAG_MAYBE_CREATE
                | fio::Flags::PERM_ENUMERATE;
            for reopen_path in [path::Path::dot(), drained_path()] {
                let (reopened_proxy, reopen_result) = direct_open::<fio::DirectoryMarker>(
                    &direct_dir,
                    &direct_scope,
                    reopen_path,
                    reopen_flags,
                );
                assert_eq!(reopen_result, Ok(()));
                let entries = fuchsia_fs::directory::readdir(&reopened_proxy)
                    .await
                    .expect("readdir reopened direct_dir");
                assert!(
                    entries.iter().any(|entry| entry.name == "readable_dir"),
                    "reopened direct_dir should enumerate parent entries: {entries:?}"
                );
                drop(reopened_proxy);
            }
            drop(direct_dir);
            direct_scope.shutdown();
            direct_scope.wait().await;
            assert!(
                open_close_events.try_recv().is_err(),
                "reopening unwatched parent must not emit watched child IN_OPEN or IN_CLOSE_NOWRITE"
            );

            // 1. Rejected non-file / mismatched-protocol opens (including writable permissions) on
            // files and directories, and a DAC-denied `PROTOCOL_DIRECTORY | PROTOCOL_SYMLINK |
            // PERM_ENUMERATE` open on a `0o111` directory, must emit zero `IN_OPEN` /
            // `IN_CLOSE_NOWRITE` events.
            let unpriv_creds =
                Arc::new(unprivileged_creds(1000, 1000, vec![], Capabilities::empty()));
            with_writable_dir_proxy(
                current_task,
                &parent_file,
                unpriv_creds,
                async |dir_proxy| {
                    for (path, flags, expected_status) in [
                        (
                            "reg_file",
                            fio::Flags::PROTOCOL_SYMLINK | fio::Flags::PERM_GET_ATTRIBUTES,
                            zx::Status::WRONG_TYPE,
                        ),
                        (
                            "reg_file",
                            fio::Flags::PROTOCOL_SYMLINK | fio::PERM_WRITABLE,
                            zx::Status::WRONG_TYPE,
                        ),
                        ("reg_file", fio::Flags::PROTOCOL_SERVICE, zx::Status::WRONG_TYPE),
                        (
                            "reg_file",
                            fio::Flags::PROTOCOL_SERVICE | fio::Flags::PERM_WRITE_BYTES,
                            zx::Status::WRONG_TYPE,
                        ),
                        (
                            "reg_file",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_SYMLINK
                                | fio::Flags::PERM_ENUMERATE,
                            zx::Status::WRONG_TYPE,
                        ),
                        (
                            "reg_file",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_SYMLINK
                                | fio::PERM_WRITABLE,
                            zx::Status::WRONG_TYPE,
                        ),
                        (
                            "reg_file",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_SYMLINK
                                | fio::Flags::PERM_WRITE_BYTES,
                            zx::Status::WRONG_TYPE,
                        ),
                        (
                            "reg_file",
                            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PERM_GET_ATTRIBUTES,
                            zx::Status::NOT_DIR,
                        ),
                        (
                            "reg_file",
                            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PROTOCOL_SERVICE,
                            zx::Status::NOT_DIR,
                        ),
                        (
                            "reg_file",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_SERVICE
                                | fio::PERM_WRITABLE,
                            zx::Status::NOT_DIR,
                        ),
                        (
                            "readable_dir",
                            fio::Flags::PROTOCOL_SYMLINK | fio::Flags::PERM_GET_ATTRIBUTES,
                            zx::Status::WRONG_TYPE,
                        ),
                        (
                            "readable_dir",
                            fio::Flags::PROTOCOL_SYMLINK | fio::PERM_WRITABLE,
                            zx::Status::WRONG_TYPE,
                        ),
                        ("readable_dir", fio::Flags::PROTOCOL_SERVICE, zx::Status::WRONG_TYPE),
                        (
                            "readable_dir",
                            fio::Flags::PROTOCOL_SERVICE | fio::Flags::PERM_WRITE_BYTES,
                            zx::Status::WRONG_TYPE,
                        ),
                        (
                            "reg_file",
                            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::FILE_APPEND,
                            zx::Status::NOT_DIR,
                        ),
                        (
                            "missing_entry",
                            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::FILE_APPEND,
                            zx::Status::NOT_FOUND,
                        ),
                        (
                            "readable_dir",
                            fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::FILE_APPEND,
                            zx::Status::INVALID_ARGS,
                        ),
                        (
                            "reg_file",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_SYMLINK
                                | fio::Flags::FILE_TRUNCATE,
                            zx::Status::WRONG_TYPE,
                        ),
                        (
                            "missing_entry",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_SYMLINK
                                | fio::Flags::FILE_TRUNCATE,
                            zx::Status::NOT_FOUND,
                        ),
                        (
                            "readable_dir",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_SYMLINK
                                | fio::Flags::FILE_TRUNCATE,
                            zx::Status::INVALID_ARGS,
                        ),
                        (
                            "no_read_dir",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_SYMLINK
                                | fio::Flags::PERM_ENUMERATE,
                            zx::Status::ACCESS_DENIED,
                        ),
                    ] {
                        assert_open_fails(dir_proxy, path, flags, expected_status).await;
                    }
                    assert!(
                        open_close_events.try_recv().is_err(),
                        "rejected non-file and DAC-denied opens must not emit IN_OPEN or IN_CLOSE_NOWRITE"
                    );
                },
            )
            .await;

            // 2. Under enforcing SELinux, `aosp_sepolicy` denies `dir:read` before a `FileObject` is
            // created, so `PROTOCOL_DIRECTORY | PROTOCOL_SYMLINK | PERM_ENUMERATE` emits no
            // `IN_OPEN` or `IN_CLOSE_NOWRITE` events (unlike a `dir:open`-only denial). Once allowed
            // in permissive mode, it emits one `IN_OPEN` and no premature `IN_CLOSE_NOWRITE`.
            let init_sid = security_server
                .security_context_to_sid(b"u:r:init:s0".into())
                .expect("resolve init context");
            let mut init_creds = Credentials::clone(&Credentials::root());
            init_creds.security_state.current_sid = init_sid;
            init_creds.security_state.fscreate_sid = None;

            with_writable_dir_proxy(
                current_task,
                &parent_file,
                init_creds.into(),
                async |dir_proxy| {
                    // Synchronize `handle_file` while permissive before enabling enforcing mode.
                    let _ = get_dir_mode(dir_proxy).await;

                    security_server.set_enforcing(true);
                    assert_open_fails(
                        dir_proxy,
                        "readable_dir",
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_SYMLINK
                            | fio::Flags::PERM_ENUMERATE,
                        zx::Status::ACCESS_DENIED,
                    )
                    .await;
                    assert!(
                        open_close_events.try_recv().is_err(),
                        "SELinux-denied directory+symlink open must not emit IN_OPEN or IN_CLOSE_NOWRITE"
                    );

                    security_server.set_enforcing(false);
                    let enum_proxy = open_child::<fio::DirectoryMarker>(
                        dir_proxy,
                        "readable_dir",
                        fio::Flags::PROTOCOL_DIRECTORY
                            | fio::Flags::PROTOCOL_SYMLINK
                            | fio::Flags::PERM_ENUMERATE,
                    );
                    assert!(
                        fuchsia_fs::directory::readdir(&enum_proxy)
                            .await
                            .expect("readdir on readable_dir")
                            .is_empty()
                    );
                    let open_event = open_close_events
                        .try_recv()
                        .expect("expected single IN_OPEN event for readable_dir");
                    assert!(
                        open_event.contains(InotifyMask::OPEN)
                            && !open_event.contains(InotifyMask::CLOSE_NOWRITE),
                        "expected IN_OPEN without CLOSE_NOWRITE, got {open_event:?}"
                    );
                    assert!(
                        open_close_events.try_recv().is_err(),
                        "permitted directory+symlink open must not emit duplicate IN_OPEN or premature IN_CLOSE_NOWRITE while open"
                    );

                    let _ = enum_proxy.close().await;
                    drop(enum_proxy);
                    let close_event = open_close_events
                        .next()
                        .await
                        .expect("expected IN_CLOSE_NOWRITE after closing readable_dir");
                    assert!(
                        close_event.contains(InotifyMask::CLOSE_NOWRITE),
                        "expected IN_CLOSE_NOWRITE on close, got {close_event:?}"
                    );
                },
            )
            .await;

            std::mem::drop(ns);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn directory_sync_forwards_to_backing_ops() {
        spawn_kernel_and_run(async |current_task| {
            struct SyncRecordingDirectory {
                file_sync_count: Arc<AtomicUsize>,
                fail_sync: Arc<AtomicBool>,
            }
            impl FileOps for SyncRecordingDirectory {
                fileops_impl_directory!();
                fileops_impl_unbounded_seek!();

                fn readdir(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                    _sink: &mut dyn DirentSink,
                ) -> Result<(), Errno> {
                    Ok(())
                }

                fn sync(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                ) -> Result<(), Errno> {
                    self.file_sync_count.fetch_add(1, Ordering::SeqCst);
                    if self.fail_sync.load(Ordering::SeqCst) { error!(EIO) } else { Ok(()) }
                }
            }

            struct SyncRecordingDirectoryNode {
                file_sync_count: Arc<AtomicUsize>,
                node_sync_count: Arc<AtomicUsize>,
                fail_sync: Arc<AtomicBool>,
            }
            impl FsNodeOps for SyncRecordingDirectoryNode {
                fs_node_impl_dir_readonly!();

                fn create_file_ops(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    Ok(Box::new(SyncRecordingDirectory {
                        file_sync_count: Arc::clone(&self.file_sync_count),
                        fail_sync: Arc::clone(&self.fail_sync),
                    }))
                }

                fn sync(&self, _node: &FsNode, _current_task: &CurrentTask) -> Result<(), Errno> {
                    self.node_sync_count.fetch_add(1, Ordering::SeqCst);
                    if self.fail_sync.load(Ordering::SeqCst) { error!(EIO) } else { Ok(()) }
                }

                fn lookup(
                    &self,
                    _entry: &DirEntry,
                    _current_task: &CurrentTask,
                    _name: &FsStr,
                ) -> Result<FsNodeHandle, Errno> {
                    error!(ENOENT)
                }
            }

            let file_sync_count = Arc::new(AtomicUsize::new(0));
            let node_sync_count = Arc::new(AtomicUsize::new(0));
            let fail_sync = Arc::new(AtomicBool::new(false));
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);

            let ino = fs.allocate_ino();
            let info = FsNodeInfo::new(
                FileMode::from_bits(0o777) | FileMode::IFDIR,
                current_task.current_fscred(),
            );
            let node = fs.create_node(
                ino,
                SyncRecordingDirectoryNode {
                    file_sync_count: Arc::clone(&file_sync_count),
                    node_sync_count: Arc::clone(&node_sync_count),
                    fail_sync: Arc::clone(&fail_sync),
                },
                info,
            );
            let dir_entry = DirEntry::new(node, None, "sync_dir".into());
            let name = NamespaceNode::new_anonymous(dir_entry);
            let file = FileObject::new(
                current_task,
                Box::new(SyncRecordingDirectory {
                    file_sync_count: Arc::clone(&file_sync_count),
                    fail_sync: Arc::clone(&fail_sync),
                }),
                name,
                OpenFlags::DIRECTORY | OpenFlags::RDONLY,
            )
            .expect("FileObject::new failed");

            let (root_handle, scope) =
                serve_file(current_task, &file, Credentials::root()).expect("serve_file failed");
            let dir_proxy =
                ClientEnd::<fio::DirectoryMarker>::new(root_handle.into_channel()).into_proxy();

            // Enumerable connection forwards to FileOps::sync and propagates errors.
            dir_proxy
                .sync()
                .await
                .expect("dir sync fidl")
                .map_err(zx::Status::err_from_raw)
                .expect("dir sync should succeed");
            assert_eq!(file_sync_count.load(Ordering::SeqCst), 1);
            assert_eq!(node_sync_count.load(Ordering::SeqCst), 0);

            fail_sync.store(true, Ordering::SeqCst);
            assert_eq!(
                dir_proxy
                    .sync()
                    .await
                    .expect("dir sync error fidl")
                    .map_err(zx::Status::err_from_raw),
                Err(zx::Status::IO)
            );
            assert_eq!(file_sync_count.load(Ordering::SeqCst), 2);
            assert_eq!(node_sync_count.load(Ordering::SeqCst), 0);

            // Non-enumerable connection is backed by an O_PATH FileObject whose FileOps::sync
            // is a no-op; MutableDirectory::sync must fall back to FsNodeOps::sync.
            fail_sync.store(false, Ordering::SeqCst);
            let (opath_proxy, opath_server) =
                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            dir_proxy
                .open(
                    ".",
                    fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PERM_GET_ATTRIBUTES,
                    &fio::Options::default(),
                    opath_server.into_channel(),
                )
                .expect("open non-enumerable dir fidl");
            opath_proxy
                .sync()
                .await
                .expect("opath sync fidl")
                .map_err(zx::Status::err_from_raw)
                .expect("opath sync should succeed");
            assert_eq!(file_sync_count.load(Ordering::SeqCst), 2);
            assert_eq!(node_sync_count.load(Ordering::SeqCst), 1);

            fail_sync.store(true, Ordering::SeqCst);
            assert_eq!(
                opath_proxy
                    .sync()
                    .await
                    .expect("opath sync error fidl")
                    .map_err(zx::Status::err_from_raw),
                Err(zx::Status::IO)
            );
            assert_eq!(file_sync_count.load(Ordering::SeqCst), 2);
            assert_eq!(node_sync_count.load(Ordering::SeqCst), 2);

            drop(opath_proxy);
            drop(dir_proxy);
            scope.shutdown();
            scope.wait().await;
        })
        .await;
    }

    const UNSUPPORTED_UNNAMED_TMP_FLAGS: [fio::Flags; 4] = [
        fio::Flags::PROTOCOL_DIRECTORY
            .union(fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY)
            .union(fio::PERM_READABLE)
            .union(fio::PERM_WRITABLE),
        fio::Flags::PROTOCOL_DIRECTORY
            .union(fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY)
            .union(fio::FLAG_TEMPORARY_AS_NOT_LINKABLE)
            .union(fio::PERM_READABLE)
            .union(fio::PERM_WRITABLE),
        fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
            .union(fio::PERM_READABLE)
            .union(fio::PERM_WRITABLE),
        fio::Flags::PROTOCOL_SYMLINK
            .union(fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY)
            .union(fio::PERM_WRITABLE),
    ];

    #[::fuchsia::test]
    async fn open_subdir_unnamed_temporary_file() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            root.create_node(
                current_task,
                "subdir".into(),
                FileMode::IFDIR | FileMode::from_bits(0o755),
                DeviceId::NONE,
            )
            .expect("create subdir");

            let root_file =
                root.open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY).expect("open");
            with_writable_dir_proxy(
                current_task,
                &root_file,
                Credentials::root(),
                async |dir_proxy| {
                    // Unnamed temporary creation with PROTOCOL_FILE | PROTOCOL_DIRECTORY creates
                    // an unnamed temporary regular file (`O_TMPFILE`), while PROTOCOL_DIRECTORY
                    // without PROTOCOL_FILE is rejected with NOT_SUPPORTED.
                    for path in ["subdir", "subdir/"] {
                        assert_tmpfile_rw(
                            dir_proxy,
                            path,
                            fio::PERM_READABLE
                                | fio::PERM_WRITABLE
                                | fio::Flags::PROTOCOL_FILE
                                | fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY,
                            b"tmp",
                        )
                        .await;
                    }

                    for unsupported_tmp_flags in UNSUPPORTED_UNNAMED_TMP_FLAGS {
                        assert_open_fails(
                            dir_proxy,
                            "subdir",
                            unsupported_tmp_flags,
                            zx::Status::NOT_SUPPORTED,
                        )
                        .await;
                    }
                },
            )
            .await;
        })
        .await;
    }

    fn create_user_subdir(
        current_task: &CurrentTask,
        parent: &NamespaceNode,
        name: &str,
        mode: u32,
    ) -> (NamespaceNode, FileHandle) {
        let subdir = parent
            .create_node(
                current_task,
                name.into(),
                FileMode::IFDIR | FileMode::from_bits(mode),
                DeviceId::NONE,
            )
            .expect("create subdir");
        subdir
            .entry
            .node
            .chown(current_task, &subdir.mount, Some(1000), Some(1000))
            .expect("chown subdir");
        let subdir_file = subdir
            .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
            .expect("open subdir");
        (subdir, subdir_file)
    }

    fn partial_path(raw: &str, prefix: &str) -> path::Path {
        let mut path = path::Path::validate_and_split(raw).expect("valid path");
        assert_eq!(path.next(), Some(prefix));
        path
    }

    #[::fuchsia::test]
    async fn open_dot_unnamed_temporary_file() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let root_file =
                root.open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY).expect("open");
            with_writable_dir_proxy(
                current_task,
                &root_file,
                Credentials::root(),
                async |dir_proxy| {
                    // Opening "." or "/" (both normalized to `Path::dot()`) with
                    // FLAG_CREATE_AS_UNNAMED_TEMPORARY (linkable, unlinkable, combined with
                    // PROTOCOL_DIRECTORY, or combined with FLAG_MAYBE_CREATE, which fuchsia.io
                    // specifies is ignored) creates an unnamed regular file in the current
                    // directory without adding a directory entry.
                    for dot_path in [".", "/"] {
                        for tmp_flags in [
                            fio::Flags::PROTOCOL_FILE
                                | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                                | fio::PERM_READABLE
                                | fio::PERM_WRITABLE,
                            fio::Flags::PROTOCOL_FILE
                                | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                                | fio::FLAG_TEMPORARY_AS_NOT_LINKABLE
                                | fio::PERM_READABLE
                                | fio::PERM_WRITABLE,
                            fio::Flags::PROTOCOL_FILE
                                | fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                                | fio::PERM_READABLE
                                | fio::PERM_WRITABLE,
                            fio::Flags::PROTOCOL_FILE
                                | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                                | fio::Flags::FLAG_MAYBE_CREATE
                                | fio::PERM_READABLE
                                | fio::PERM_WRITABLE,
                        ] {
                            assert_tmpfile_rw(dir_proxy, dot_path, tmp_flags, b"temp data").await;
                        }
                        assert!(
                            fuchsia_fs::directory::readdir(dir_proxy)
                                .await
                                .expect("readdir")
                                .is_empty(),
                            "unnamed temporary files must not create directory entries"
                        );

                        // Opening "." or "/" as an unnamed temporary file without PROTOCOL_FILE
                        // (e.g. directory, symlink, or empty protocol) must fail with
                        // NOT_SUPPORTED instead of silently reopening ".".
                        for unsupported_tmp_flags in UNSUPPORTED_UNNAMED_TMP_FLAGS {
                            assert_open_fails(
                                dir_proxy,
                                dot_path,
                                unsupported_tmp_flags,
                                zx::Status::NOT_SUPPORTED,
                            )
                            .await;
                        }

                        // Opening "." or "/" as an unnamed temporary file without write rights
                        // fails with INVALID_ARGS.
                        assert_open_fails(
                            dir_proxy,
                            dot_path,
                            fio::Flags::PROTOCOL_FILE
                                | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                                | fio::PERM_READABLE,
                            zx::Status::INVALID_ARGS,
                        )
                        .await;
                    }
                },
            )
            .await;

            // Call `Directory::open` directly (bypassing `BaseConnection::handle_open`) so
            // `start_directory_entry_open`'s creation-mode handling on `path.is_empty()` is
            // exercised directly instead of silently reopening ".".
            let direct_dir = StarnixNodeConnection::new(
                &kernel,
                root_file,
                OpenFlags::RDONLY | OpenFlags::DIRECTORY,
                Credentials::root(),
                FileServerRegistry::get(&kernel).get_stats("test"),
            );
            let direct_scope = execution_scope::ExecutionScope::new();
            for unsupported_tmp_flags in UNSUPPORTED_UNNAMED_TMP_FLAGS {
                let (_proxy, open_result) = direct_open::<fio::NodeMarker>(
                    &direct_dir,
                    &direct_scope,
                    path::Path::dot(),
                    unsupported_tmp_flags,
                );
                assert_eq!(
                    open_result,
                    Err(zx::Status::NOT_SUPPORTED),
                    "direct Directory::open on dot with {unsupported_tmp_flags:?} should return NOT_SUPPORTED"
                );
            }
            drop(direct_dir);
            direct_scope.shutdown();
            direct_scope.wait().await;

            let user_creds =
                Arc::new(unprivileged_creds(1000, 1000, vec![], Capabilities::empty()));

            // Unprivileged creds on a 0o700 directory they own (having both WRITE and EXEC) can
            // create unnamed temporary files via "." and "/", confirming the ACCESS_DENIED cases
            // below stem specifically from missing WRITE or EXEC bits.
            let (_user_subdir, user_subdir_file) =
                create_user_subdir(current_task, &root, "user_subdir", 0o700);
            with_writable_dir_proxy(
                current_task,
                &user_subdir_file,
                user_creds.clone(),
                async |user_dir_proxy| {
                    for dot_path in [".", "/"] {
                        assert_tmpfile_rw(
                            user_dir_proxy,
                            dot_path,
                            fio::Flags::PROTOCOL_FILE
                                | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                                | fio::PERM_READABLE
                                | fio::PERM_WRITABLE,
                            b"user temp",
                        )
                        .await;
                    }
                    assert!(
                        fuchsia_fs::directory::readdir(user_dir_proxy)
                            .await
                            .expect("readdir user_subdir")
                            .is_empty(),
                        "unnamed temporary files must not create directory entries"
                    );
                },
            )
            .await;

            // Unprivileged callers without directory write (`ro_subdir`, 0o555) or search
            // (`no_exec_subdir`, 0o600) permissions cannot create an unnamed temporary file via
            // "." or "/".
            for (name, mode) in [("ro_subdir", 0o555), ("no_exec_subdir", 0o600)] {
                let (_subdir, subdir_file) = create_user_subdir(current_task, &root, name, mode);
                with_writable_dir_proxy(
                    current_task,
                    &subdir_file,
                    user_creds.clone(),
                    async |user_dir_proxy| {
                        for dot_path in [".", "/"] {
                            assert_open_fails(
                                user_dir_proxy,
                                dot_path,
                                fio::Flags::PROTOCOL_FILE
                                    | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                                    | fio::PERM_WRITABLE,
                                zx::Status::ACCESS_DENIED,
                            )
                            .await;
                        }
                    },
                )
                .await;
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn direct_open_partial_and_drained_paths() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let user_creds =
                Arc::new(unprivileged_creds(1000, 1000, vec![], Capabilities::empty()));

            let (user_subdir, user_subdir_file) =
                create_user_subdir(current_task, &root, "user_subdir", 0o700);
            let (_no_exec_subdir, no_exec_subdir_file) =
                create_user_subdir(current_task, &root, "no_exec_subdir", 0o600);
            let (nested_dir, _nested_file) =
                create_user_subdir(current_task, &user_subdir, "nested", 0o700);
            let leaf = nested_dir
                .create_node(
                    current_task,
                    "leaf".into(),
                    FileMode::IFREG | FileMode::from_bits(0o600),
                    DeviceId::NONE,
                )
                .expect("create nested/leaf");
            leaf.entry
                .node
                .chown(current_task, &leaf.mount, Some(1000), Some(1000))
                .expect("chown nested/leaf");

            let direct_scope = execution_scope::ExecutionScope::new();
            let direct_user_dir = StarnixNodeConnection::new(
                &kernel,
                user_subdir_file,
                OpenFlags::RDONLY | OpenFlags::DIRECTORY,
                user_creds.clone(),
                FileServerRegistry::get(&kernel).get_stats("test"),
            );
            let direct_no_exec_dir = StarnixNodeConnection::new(
                &kernel,
                no_exec_subdir_file,
                OpenFlags::RDONLY | OpenFlags::DIRECTORY,
                user_creds,
                FileServerRegistry::get(&kernel).get_stats("test"),
            );

            let drained_path = || {
                let path = partial_path("a", "a");
                assert!(!path.is_dot() && path.is_empty());
                path
            };

            // 1. An unnamed temporary open on a drained `Path` (`!is_dot() && is_empty()`,
            // `as_str() == "a"`) still targets the current directory rather than looking up `"a"`,
            // and enforces search permission (`ACCESS_DENIED` on `no_exec_subdir`).
            let (drained_tmp_proxy, open_result) = direct_open::<fio::FileMarker>(
                &direct_user_dir,
                &direct_scope,
                drained_path(),
                fio::Flags::PROTOCOL_FILE
                    | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE,
            );
            assert_eq!(
                open_result,
                Ok(()),
                "unnamed temporary open on drained Path should resolve current directory"
            );
            assert_file_proxy_rw(&drained_tmp_proxy, b"drained tmp").await;
            drop(drained_tmp_proxy);
            assert_child_enoent(current_task, &user_subdir, "a");

            let (denied_proxy, _open_result) = direct_open::<fio::NodeMarker>(
                &direct_no_exec_dir,
                &direct_scope,
                drained_path(),
                fio::Flags::PROTOCOL_FILE
                    | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                    | fio::PERM_WRITABLE
                    | fio::Flags::FLAG_SEND_REPRESENTATION,
            );
            assert_node_closed_with(
                denied_proxy,
                zx::Status::ACCESS_DENIED,
                "drained Path unnamed temporary open on no_exec_subdir",
            )
            .await;

            // 2. Non-temporary opens and `PROTOCOL_DIRECTORY | FLAG_MAYBE_CREATE` on a drained
            // `Path` reopen `no_exec_subdir` without parent search, while `FLAG_MUST_CREATE` and
            // invalid creation protocols fail upfront matching `BaseConnection::handle_open`.
            for reopen_flags in [
                fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE,
                fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::FLAG_MAYBE_CREATE | fio::PERM_READABLE,
            ] {
                let (reopened_proxy, open_result) = direct_open::<fio::DirectoryMarker>(
                    &direct_no_exec_dir,
                    &direct_scope,
                    drained_path(),
                    reopen_flags,
                );
                assert_eq!(
                    open_result,
                    Ok(()),
                    "expected reopen on drained Path for {reopen_flags:?}"
                );
                assert_empty_dir(&reopened_proxy, None).await;
            }
            for (bad_empty_flags, expected_status) in [
                (
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::FLAG_MUST_CREATE
                        | fio::PERM_READABLE
                        | fio::PERM_WRITABLE,
                    zx::Status::ALREADY_EXISTS,
                ),
                (
                    fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_MUST_CREATE
                        | fio::PERM_READABLE
                        | fio::PERM_WRITABLE,
                    zx::Status::ALREADY_EXISTS,
                ),
                (
                    fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_MAYBE_CREATE
                        | fio::PERM_READABLE
                        | fio::PERM_WRITABLE,
                    zx::Status::NOT_FILE,
                ),
                (fio::Flags::FLAG_MUST_CREATE | fio::PERM_WRITABLE, zx::Status::INVALID_ARGS),
                (fio::Flags::FLAG_MAYBE_CREATE | fio::PERM_WRITABLE, zx::Status::INVALID_ARGS),
                (
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_MUST_CREATE
                        | fio::PERM_WRITABLE,
                    zx::Status::INVALID_ARGS,
                ),
                (
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_MAYBE_CREATE
                        | fio::PERM_WRITABLE,
                    zx::Status::INVALID_ARGS,
                ),
                (
                    fio::Flags::PROTOCOL_SYMLINK | fio::Flags::FLAG_MUST_CREATE,
                    zx::Status::NOT_SUPPORTED,
                ),
                (
                    fio::Flags::PROTOCOL_SYMLINK | fio::Flags::FLAG_MAYBE_CREATE,
                    zx::Status::NOT_SUPPORTED,
                ),
            ] {
                let (_proxy, open_result) = direct_open::<fio::NodeMarker>(
                    &direct_no_exec_dir,
                    &direct_scope,
                    drained_path(),
                    bad_empty_flags,
                );
                assert_eq!(
                    open_result,
                    Err(expected_status),
                    "direct Directory::open on drained Path with {bad_empty_flags:?}"
                );
            }

            // 3. Partially consumed multi-component `Path` values still resolve only their remaining
            // components for both regular file opens and directory creation.
            let partial_file = partial_path("consumed/nested/leaf", "consumed");
            assert_eq!(partial_file.as_ref(), "nested/leaf");
            let (partial_proxy, open_result) = direct_open::<fio::FileMarker>(
                &direct_user_dir,
                &direct_scope,
                partial_file,
                fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE | fio::PERM_WRITABLE,
            );
            assert_eq!(
                open_result,
                Ok(()),
                "partially consumed multi-component Path should resolve remaining components"
            );
            assert_file_proxy_rw(&partial_proxy, b"partial leaf").await;
            drop(partial_proxy);
            assert_eq!(
                leaf.entry.node.info().size,
                b"partial leaf".len(),
                "write via partially consumed Path should update nested/leaf"
            );

            for (raw_path, child_name, create_flag) in [
                ("consumed/nested/new_dir", "new_dir", fio::Flags::FLAG_MUST_CREATE),
                ("consumed/nested/maybe_dir", "maybe_dir", fio::Flags::FLAG_MAYBE_CREATE),
                // Repeat `maybe_dir` to exercise opening an already-existing directory
                // (`CreationStatus::Existed`).
                ("consumed/nested/maybe_dir", "maybe_dir", fio::Flags::FLAG_MAYBE_CREATE),
            ] {
                let partial_dir = partial_path(raw_path, "consumed");
                let (created_dir_proxy, open_result) = direct_open::<fio::DirectoryMarker>(
                    &direct_user_dir,
                    &direct_scope,
                    partial_dir,
                    fio::Flags::PROTOCOL_DIRECTORY
                        | create_flag
                        | fio::PERM_READABLE
                        | fio::PERM_WRITABLE,
                );
                assert_eq!(
                    open_result,
                    Ok(()),
                    "directory creation should resolve remaining path for {raw_path} ({create_flag:?})"
                );
                assert_empty_dir(&created_dir_proxy, None).await;
                assert!(
                    nested_dir
                        .lookup_child(
                            current_task,
                            &mut LookupContext::default(),
                            child_name.into()
                        )
                        .is_ok(),
                    "nested/{child_name} should exist after directory creation open"
                );
            }
            assert_child_enoent(current_task, &user_subdir, "consumed");

            drop(direct_user_dir);
            drop(direct_no_exec_dir);
            direct_scope.shutdown();
            direct_scope.wait().await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn lookup_parent_rename_resolves_remaining_path() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let user_creds =
                Arc::new(unprivileged_creds(1000, 1000, vec![], Capabilities::empty()));

            let (user_subdir, user_subdir_file) =
                create_user_subdir(current_task, &root, "user_subdir", 0o700);
            let (nested_dir, _nested_file) =
                create_user_subdir(current_task, &user_subdir, "nested", 0o700);
            let (other_dir, other_dir_file) =
                create_user_subdir(current_task, &root, "other_dir", 0o700);
            let (target_sub, _target_sub_file) =
                create_user_subdir(current_task, &other_dir, "target_sub", 0o700);
            let leaf = nested_dir
                .create_node(
                    current_task,
                    "leaf".into(),
                    FileMode::IFREG | FileMode::from_bits(0o600),
                    DeviceId::NONE,
                )
                .expect("create nested/leaf");
            leaf.entry
                .node
                .chown(current_task, &leaf.mount, Some(1000), Some(1000))
                .expect("chown nested/leaf");

            let direct_user_dir = StarnixNodeConnection::new(
                &kernel,
                user_subdir_file,
                OpenFlags::RDONLY | OpenFlags::DIRECTORY,
                user_creds.clone(),
                FileServerRegistry::get(&kernel).get_stats("test"),
            );
            let direct_other_dir = StarnixNodeConnection::new(
                &kernel,
                other_dir_file,
                OpenFlags::RDONLY | OpenFlags::DIRECTORY,
                user_creds,
                FileServerRegistry::get(&kernel).get_stats("test"),
            );

            #[track_caller]
            fn assert_child_ino(
                current_task: &CurrentTask,
                dir: &NamespaceNode,
                name: &str,
                expected_ino: starnix_uapi::ino_t,
            ) {
                assert_eq!(
                    dir.lookup_child(current_task, &mut LookupContext::default(), name.into())
                        .unwrap_or_else(|e| panic!("lookup {name}: {e:?}"))
                        .entry
                        .node
                        .ino,
                    expected_ino
                );
            }

            // `MutableDirectory::rename` resolves remaining path components via
            // `file_server::lookup_parent` (same-directory and cross-directory) and passes `"."`
            // for `Path::dot()` and drained `Path` values so renaming `"."` fails with
            // `UNAVAILABLE` (`EBUSY`).
            assert_eq!(
                directory::entry_container::MutableDirectory::rename(
                    direct_user_dir.clone(),
                    direct_user_dir.clone(),
                    partial_path("consumed/nested/leaf", "consumed"),
                    partial_path("consumed/nested/renamed_leaf", "consumed"),
                )
                .await,
                Ok(()),
                "same-directory rename with partially consumed paths should succeed"
            );
            assert_child_enoent(current_task, &nested_dir, "leaf");
            assert_child_ino(current_task, &nested_dir, "renamed_leaf", leaf.entry.node.ino);
            assert_child_enoent(current_task, &user_subdir, "consumed");

            assert_eq!(
                directory::entry_container::MutableDirectory::rename(
                    direct_other_dir.clone(),
                    direct_user_dir.clone(),
                    partial_path("consumed/nested/renamed_leaf", "consumed"),
                    partial_path("ignored/target_sub/moved_leaf", "ignored"),
                )
                .await,
                Ok(()),
                "cross-directory rename with partially consumed paths should succeed"
            );
            assert_child_enoent(current_task, &nested_dir, "renamed_leaf");
            assert_child_ino(current_task, &target_sub, "moved_leaf", leaf.entry.node.ino);
            assert_child_enoent(current_task, &other_dir, "ignored");

            // A drained `Path` whose consumed component matches an existing directory
            // (`"target_sub"` or `"nested"`) must resolve to `"."` via `path.as_ref()` rather than
            // targeting that entry via `path.as_str()`, across both same-directory and
            // cross-directory (`!Arc::ptr_eq(&src_dir, &this)`) renames.
            let drained_path = |name: &str| {
                let path = partial_path(name, name);
                assert!(!path.is_dot() && path.is_empty());
                assert_eq!(path.as_ref(), ".");
                path
            };
            for (dst_dir, src_dir, src_path, dst_path) in [
                (
                    &direct_other_dir,
                    &direct_other_dir,
                    path::Path::dot(),
                    partial_path("ignored/target_sub/moved_leaf", "ignored"),
                ),
                (
                    &direct_other_dir,
                    &direct_other_dir,
                    partial_path("ignored/target_sub/moved_leaf", "ignored"),
                    path::Path::dot(),
                ),
                (&direct_other_dir, &direct_other_dir, path::Path::dot(), path::Path::dot()),
                (
                    &direct_other_dir,
                    &direct_other_dir,
                    drained_path("target_sub"),
                    partial_path("ignored/renamed_target_sub", "ignored"),
                ),
                (
                    &direct_other_dir,
                    &direct_other_dir,
                    partial_path("ignored/target_sub/moved_leaf", "ignored"),
                    drained_path("target_sub"),
                ),
                (
                    &direct_other_dir,
                    &direct_other_dir,
                    drained_path("target_sub"),
                    drained_path("target_sub"),
                ),
                (
                    &direct_other_dir,
                    &direct_user_dir,
                    drained_path("nested"),
                    partial_path("ignored/moved_nested", "ignored"),
                ),
                (
                    &direct_other_dir,
                    &direct_user_dir,
                    path::Path::dot(),
                    partial_path("ignored/moved_nested", "ignored"),
                ),
                (
                    &direct_other_dir,
                    &direct_user_dir,
                    partial_path("consumed/nested", "consumed"),
                    drained_path("target_sub"),
                ),
            ] {
                assert_eq!(
                    directory::entry_container::MutableDirectory::rename(
                        dst_dir.clone(),
                        src_dir.clone(),
                        src_path,
                        dst_path,
                    )
                    .await,
                    Err(zx::Status::UNAVAILABLE),
                    "rename involving Path::dot() or drained Path should fail with UNAVAILABLE (EBUSY)"
                );
            }
            assert_child_enoent(current_task, &other_dir, "renamed_target_sub");
            assert_child_enoent(current_task, &other_dir, "moved_nested");
            assert_child_ino(current_task, &user_subdir, "nested", nested_dir.entry.node.ino);
            assert_child_ino(current_task, &target_sub, "moved_leaf", leaf.entry.node.ino);
        })
        .await;
    }

    #[derive(Default)]
    struct BlockingGate {
        state: starnix_sync::Mutex<
            Option<(futures::channel::oneshot::Sender<()>, std::sync::mpsc::Receiver<()>)>,
        >,
    }

    impl BlockingGate {
        fn arm(&self) -> (futures::channel::oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
            let (entered_tx, entered_rx) = futures::channel::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            *self.state.lock() = Some((entered_tx, release_rx));
            (entered_rx, release_tx)
        }

        fn wait_if_armed(&self) {
            let gate = self.state.lock().take();
            if let Some((entered_tx, release_rx)) = gate {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }
        }
    }

    async fn yield_kthreads(kernel: &Kernel) {
        let (tx, rx) = futures::channel::oneshot::channel();
        kernel.kthreads.spawn_future(
            move || async move {
                let _ = tx.send(());
            },
            "yield_kthreads",
        );
        rx.await.expect("yield_kthreads");
    }

    #[::fuchsia::test]
    async fn pipelined_open_awaits_connection_creation_before_next_request() {
        spawn_kernel_and_run(async |current_task| {
            // Gate `fetch_and_refresh_info` (invoked asynchronously by `get_representation`
            // during `create_connection` when `FLAG_SEND_REPRESENTATION` requests attributes) so
            // a fire-and-forget `create_connection_sync` would allow a pipelined `Sync` on the
            // same directory proxy to return before connection creation finishes.
            struct DelayedRefreshFileOps {
                gate: Arc<BlockingGate>,
                refreshed: Arc<AtomicBool>,
            }

            impl FsNodeOps for DelayedRefreshFileOps {
                fs_node_impl_not_dir!();

                fn create_file_ops(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    Ok(Box::new(DummyFileOps))
                }

                fn fetch_and_refresh_info<'a>(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    info: &'a DynamicLockDepRwLock<FsNodeInfo>,
                    _flags: StatxFlags,
                ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
                    self.gate.wait_if_armed();
                    self.refreshed.store(true, Ordering::SeqCst);
                    Ok(info.read())
                }
            }

            struct DelayedRefreshDirFile {
                inner: MemoryDirectoryFile,
                child_refreshed: Arc<AtomicBool>,
                dir_refreshed: Arc<AtomicBool>,
                sync_saw_child_refreshed: Arc<AtomicBool>,
                sync_saw_dir_refreshed: Arc<AtomicBool>,
            }

            impl FileOps for DelayedRefreshDirFile {
                fileops_impl_directory!();
                fileops_impl_unbounded_seek!();

                fn readdir(
                    &self,
                    file: &FileObject,
                    current_task: &CurrentTask,
                    sink: &mut dyn DirentSink,
                ) -> Result<(), Errno> {
                    self.inner.readdir(file, current_task, sink)
                }

                fn sync(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                ) -> Result<(), Errno> {
                    self.sync_saw_child_refreshed
                        .store(self.child_refreshed.load(Ordering::SeqCst), Ordering::SeqCst);
                    self.sync_saw_dir_refreshed
                        .store(self.dir_refreshed.load(Ordering::SeqCst), Ordering::SeqCst);
                    Ok(())
                }
            }

            struct DelayedRefreshDirOps {
                child_node: FsNodeHandle,
                gate: Arc<BlockingGate>,
                refreshed: Arc<AtomicBool>,
                child_refreshed: Arc<AtomicBool>,
                sync_saw_child_refreshed: Arc<AtomicBool>,
                sync_saw_dir_refreshed: Arc<AtomicBool>,
            }

            impl FsNodeOps for DelayedRefreshDirOps {
                fs_node_impl_dir_readonly_ops!();

                fn create_file_ops(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    Ok(Box::new(DelayedRefreshDirFile {
                        inner: MemoryDirectoryFile::new(),
                        child_refreshed: self.child_refreshed.clone(),
                        dir_refreshed: self.refreshed.clone(),
                        sync_saw_child_refreshed: self.sync_saw_child_refreshed.clone(),
                        sync_saw_dir_refreshed: self.sync_saw_dir_refreshed.clone(),
                    }))
                }

                fn fetch_and_refresh_info<'a>(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    info: &'a DynamicLockDepRwLock<FsNodeInfo>,
                    _flags: StatxFlags,
                ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
                    self.gate.wait_if_armed();
                    self.refreshed.store(true, Ordering::SeqCst);
                    Ok(info.read())
                }

                fn lookup(
                    &self,
                    _entry: &DirEntry,
                    _current_task: &CurrentTask,
                    name: &FsStr,
                ) -> Result<FsNodeHandle, Errno> {
                    if name == "delayed" { Ok(self.child_node.clone()) } else { error!(ENOENT) }
                }
            }

            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let file_gate = Arc::new(BlockingGate::default());
            let dir_gate = Arc::new(BlockingGate::default());
            let file_refreshed = Arc::new(AtomicBool::new(false));
            let dir_refreshed = Arc::new(AtomicBool::new(false));
            let sync_saw_file_refreshed = Arc::new(AtomicBool::new(false));
            let sync_saw_dir_refreshed = Arc::new(AtomicBool::new(false));
            let file_node = fs.create_node(
                fs.allocate_ino(),
                DelayedRefreshFileOps {
                    gate: file_gate.clone(),
                    refreshed: file_refreshed.clone(),
                },
                FsNodeInfo::new(
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    current_task.current_fscred(),
                ),
            );
            let dir_node = fs.create_node(
                fs.allocate_ino(),
                DelayedRefreshDirOps {
                    child_node: file_node,
                    gate: dir_gate.clone(),
                    refreshed: dir_refreshed.clone(),
                    child_refreshed: file_refreshed.clone(),
                    sync_saw_child_refreshed: sync_saw_file_refreshed.clone(),
                    sync_saw_dir_refreshed: sync_saw_dir_refreshed.clone(),
                },
                FsNodeInfo::new(
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    current_task.current_fscred(),
                ),
            );
            let dir_ns = NamespaceNode::new_anonymous(DirEntry::new(
                dir_node,
                None,
                "async_open_dir".into(),
            ));
            let dir_file = dir_ns
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open dir");

            with_writable_dir_proxy(
                current_task,
                &dir_file,
                Credentials::root(),
                async |dir_proxy| {
                    for (path, flags, attribute, gate, refreshed, sync_saw_refreshed, label) in [
                        (
                            "delayed",
                            fio::PERM_READABLE
                                | fio::Flags::PROTOCOL_FILE
                                | fio::Flags::FLAG_SEND_REPRESENTATION,
                            fio::NodeAttributesQuery::CONTENT_SIZE,
                            &file_gate,
                            &file_refreshed,
                            &sync_saw_file_refreshed,
                            "file connection creation",
                        ),
                        (
                            ".",
                            fio::PERM_READABLE
                                | fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::FLAG_SEND_REPRESENTATION,
                            fio::NodeAttributesQuery::MODE,
                            &dir_gate,
                            &dir_refreshed,
                            &sync_saw_dir_refreshed,
                            "directory reopen connection creation",
                        ),
                    ] {
                        refreshed.store(false, Ordering::SeqCst);
                        sync_saw_refreshed.store(false, Ordering::SeqCst);
                        let (entered, release) = gate.arm();
                        let (_proxy, server) = fidl::endpoints::create_proxy::<fio::NodeMarker>();
                        dir_proxy
                            .open(
                                path,
                                flags,
                                &fio::Options { attributes: Some(attribute), ..Default::default() },
                                server.into_channel(),
                            )
                            .expect("open fidl");

                        // Immediately pipeline `Sync` on the same directory handle without
                        // awaiting `_proxy`.
                        let sync_fut = dir_proxy.sync();
                        futures::pin_mut!(sync_fut);

                        entered.await.expect("refresh entered");
                        yield_kthreads(kernel).await;
                        assert!(
                            futures::poll!(sync_fut.as_mut()).is_pending(),
                            "pipelined Sync must remain pending while open_async awaits {label}"
                        );
                        assert!(
                            !refreshed.load(Ordering::SeqCst),
                            "{label} refresh should still be blocked on gate"
                        );
                        assert!(
                            !sync_saw_refreshed.load(Ordering::SeqCst),
                            "pipelined Sync must not execute before {label} completes"
                        );

                        release.send(()).expect("release refresh");
                        sync_fut
                            .await
                            .expect("sync fidl")
                            .map_err(zx::Status::err_from_raw)
                            .expect("sync");

                        assert!(
                            refreshed.load(Ordering::SeqCst),
                            "open_async must await {label} before pipelined directory requests"
                        );
                        assert!(
                            sync_saw_refreshed.load(Ordering::SeqCst),
                            "dir_proxy Sync must run on worker after {label} refreshes node info"
                        );
                    }
                },
            )
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn serve_file_immediate_scope_shutdown_cancels_connection() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let ns = Namespace::new(TmpFs::new_fs(&kernel));
            let dir_file = ns
                .root()
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open root");
            let stats = FileServerRegistry::get(kernel).get_stats("default");
            assert_eq!(stats.serving.load(Ordering::Relaxed), 0);

            // Calling `scope.shutdown()` immediately after `serve_file_at_with_flags` returns must
            // cancel the synchronously spawned connection task rather than no-oping on an
            // uninitialized scope.
            let (client, server) = fidl::endpoints::create_endpoints::<fio::NodeMarker>();
            let scope = serve_file_at_with_flags(
                server,
                current_task,
                &dir_file,
                Credentials::root(),
                fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE,
            )
            .expect("serve dir");
            assert_eq!(
                stats.serving.load(Ordering::Relaxed),
                1,
                "serve_file_at_with_flags must increment serving synchronously"
            );
            let wait_fut = scope.wait();
            futures::pin_mut!(wait_fut);
            assert!(
                futures::poll!(wait_fut.as_mut()).is_pending(),
                "scope.wait() must remain pending while the initial connection task is active"
            );
            scope.shutdown();
            // TODO(https://fxbug.dev/591937934): Remove this workaround once `fuchsia-async`'s
            // `ScopeState::abort_tasks_and_mark_finished` calls `notify_task_ready` after pushing
            // aborted tasks onto `ready_tasks`. Without waking `kernel.kthreads` after a
            // cross-executor `scope.shutdown()`, aborted tasks sit unpolled while `client` stays
            // open.
            yield_kthreads(kernel).await;
            wait_fut.await;
            // Wait for `serve_file_at`'s asynchronous `stats.serving` decrement on
            // `kernel.kthreads` after `scope.wait()` completes (`fuchsia_async::Condition` drains
            // wakers in LIFO order, so `wait_fut` can wake before `serve_file_at` is re-queued).
            for _ in 0..10 {
                if stats.serving.load(Ordering::Relaxed) == 0 {
                    break;
                }
                yield_kthreads(kernel).await;
            }
            assert_eq!(
                stats.serving.load(Ordering::Relaxed),
                0,
                "serving count must return to 0 after scope shutdown completes"
            );
            let closed_proxy =
                ClientEnd::<fio::DirectoryMarker>::new(client.into_channel()).into_proxy();
            assert!(
                closed_proxy.sync().await.is_err(),
                "immediate scope.shutdown() must cancel the connection spawned by serve_file_at_internal"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn blocked_open_and_reopen_do_not_stall_executor() {
        spawn_kernel_and_run(async |current_task| {
            // Deterministically verify (without sleep) that a blocked child open (`lookup`),
            // dot reopen (`create_file_ops`), or `Clone` does not stall the single-threaded async
            // executor serving another directory proxy, and that synchronous `work_sender`
            // enqueueing in `Directory::open` prevents a pipelined `UpdateAttributes` from
            // overtaking `Clone`.
            struct BlockingDirOps {
                child_node: FsNodeHandle,
                lookup_gate: Arc<BlockingGate>,
                reopen_gate: Arc<BlockingGate>,
            }

            impl FsNodeOps for BlockingDirOps {
                fs_node_impl_dir_readonly_ops!();

                fn create_file_ops(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    self.reopen_gate.wait_if_armed();
                    Ok(Box::new(MemoryDirectoryFile::new()))
                }

                fn lookup(
                    &self,
                    _entry: &DirEntry,
                    _current_task: &CurrentTask,
                    name: &FsStr,
                ) -> Result<FsNodeHandle, Errno> {
                    if name == "blocked" || name == "blocked_pause" {
                        self.lookup_gate.wait_if_armed();
                        Ok(self.child_node.clone())
                    } else {
                        error!(ENOENT)
                    }
                }
            }

            let kernel = current_task.kernel();
            // Use ramfs (POSIX ACLs disabled) for synthetic `FsNodeOps` nodes.
            let fs = TmpFs::new_fs_with_name(&kernel, "ramfs".into());
            let lookup_gate = Arc::new(BlockingGate::default());
            let reopen_gate = Arc::new(BlockingGate::default());
            let file_node = fs.create_node(
                fs.allocate_ino(),
                crate::vfs::pseudo::simple_file::SimpleFileNode::new(|_| Ok(DummyFileOps)),
                FsNodeInfo::new(
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    current_task.current_fscred(),
                ),
            );
            let dir_node = fs.create_node(
                fs.allocate_ino(),
                BlockingDirOps {
                    child_node: file_node,
                    lookup_gate: lookup_gate.clone(),
                    reopen_gate: reopen_gate.clone(),
                },
                FsNodeInfo::new(
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    current_task.current_fscred(),
                ),
            );
            let blocked_ns =
                NamespaceNode::new_anonymous(DirEntry::new(dir_node, None, "blocking_dir".into()));
            blocked_ns
                .entry
                .node
                .chown(current_task, &blocked_ns.mount, Some(1000), Some(1000))
                .expect("chown blocking_dir");
            let blocked_file = blocked_ns
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open blocking_dir");

            let other_ns = Namespace::new(TmpFs::new_fs(&kernel));
            let other_file = other_ns
                .root()
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open other_dir");

            let user_creds =
                Arc::new(unprivileged_creds(1000, 1000, vec![], Capabilities::empty()));
            with_writable_dir_proxy(
                current_task,
                &blocked_file,
                user_creds,
                async |blocked_proxy| {
                    with_writable_dir_proxy(
                        current_task,
                        &other_file,
                        Credentials::root(),
                        async |other_proxy| {
                            // Ensure `handle_file`'s initial reopen completed before arming gates.
                            let _ = get_dir_mode(blocked_proxy).await;

                            // 1. Blocked child `lookup` must not stall `other_proxy`.
                            let (lookup_entered, lookup_release) = lookup_gate.arm();
                            let child_proxy = open_child::<fio::FileMarker>(
                                blocked_proxy,
                                "blocked",
                                fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE,
                            );
                            lookup_entered.await.expect("lookup entered");
                            let _ = get_dir_mode(other_proxy).await;
                            lookup_release.send(()).expect("release lookup");
                            child_proxy
                                .get_attributes(fio::NodeAttributesQuery::MODE)
                                .await
                                .expect("child get_attributes fidl")
                                .map_err(zx::Status::err_from_raw)
                                .expect("child get_attributes");

                            // 2. Blocked dot reopen (`create_file_ops`) must not stall
                            //    `other_proxy`.
                            let (reopen_entered, reopen_release) = reopen_gate.arm();
                            let reopened_proxy = open_child::<fio::DirectoryMarker>(
                                blocked_proxy,
                                ".",
                                fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE,
                            );
                            reopen_entered.await.expect("reopen entered");
                            let _ = get_dir_mode(other_proxy).await;
                            reopen_release.send(()).expect("release reopen");
                            let _ = get_dir_mode(&reopened_proxy).await;

                            // 3. `Clone` (synchronous `Directory::open`) enqueues onto
                            //    `work_sender` before a pipelined `UpdateAttributes` (chmod 0o000)
                            //    and does not stall `other_proxy`. Pause `blocked_proxy` on
                            //    `lookup_gate` while sending both messages so `Clone` and
                            //    `UpdateAttributes` are already buffered in the channel together,
                            //    and race `clone_entered` against `chmod_fut` to fail fast if
                            //    `UpdateAttributes` overtakes `Clone`.
                            let (pause_entered, pause_release) = lookup_gate.arm();
                            let pause_child = open_child::<fio::FileMarker>(
                                blocked_proxy,
                                "blocked_pause",
                                fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE,
                            );
                            pause_entered.await.expect("pause lookup entered");

                            let (clone_entered, clone_release) = reopen_gate.arm();
                            let (cloned_proxy, cloned_server) =
                                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                            blocked_proxy
                                .clone(cloned_server.into_channel().into())
                                .expect("clone fidl");
                            let chmod_fut =
                                blocked_proxy.update_attributes(&fio::MutableNodeAttributes {
                                    mode: Some(0o000),
                                    ..Default::default()
                                });
                            pause_release.send(()).expect("release pause lookup");

                            futures::pin_mut!(clone_entered, chmod_fut);
                            match futures::future::select(clone_entered, chmod_fut).await {
                                futures::future::Either::Left((entered, chmod_fut)) => {
                                    entered.expect("clone reopen entered before chmod");
                                    let _ = get_dir_mode(other_proxy).await;
                                    clone_release.send(()).expect("release clone reopen");
                                    chmod_fut
                                        .await
                                        .expect("chmod fidl")
                                        .map_err(zx::Status::err_from_raw)
                                        .expect("chmod");
                                }
                                futures::future::Either::Right((chmod_res, _)) => {
                                    panic!(
                                        "pipelined UpdateAttributes overtook Clone before reopen entered: {chmod_res:?}"
                                    );
                                }
                            }
                            pause_child
                                .get_attributes(fio::NodeAttributesQuery::MODE)
                                .await
                                .expect("pause child get_attributes fidl")
                                .map_err(zx::Status::err_from_raw)
                                .expect("pause child get_attributes");
                            assert_eq!(
                                get_dir_mode(&cloned_proxy).await,
                                (FileMode::IFDIR | FileMode::from_bits(0o000)).bits()
                            );
                            assert_open_fails(
                                blocked_proxy,
                                ".",
                                fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE,
                                zx::Status::ACCESS_DENIED,
                            )
                            .await;
                        },
                    )
                    .await;
                },
            )
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn open_truncate_and_append_flag_validation() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let child_node = root
                .create_node(
                    current_task,
                    "child".into(),
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create child");
            let init_file = child_node.open(current_task, OpenFlags::RDWR).expect("open init");
            init_file.write(current_task, &mut VecInputBuffer::new(b"keep me")).expect("write");
            drop(init_file);

            root.create_node(
                current_task,
                "subdir".into(),
                FileMode::IFDIR | FileMode::from_bits(0o755),
                DeviceId::NONE,
            )
            .expect("create subdir");

            // 1. On an O_RDONLY directory handle, FILE_TRUNCATE must fail with INVALID_ARGS
            //    without truncating the target file, while FILE_APPEND without write rights is
            //    still allowed for files.
            let ro_dir_file = root
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open ro dir");
            with_proxy::<fio::DirectoryMarker, _>(
                current_task,
                &ro_dir_file,
                Credentials::root(),
                async |ro_dir_proxy| {
                    for invalid_flags in [
                        fio::Flags::FILE_TRUNCATE,
                        fio::PERM_READABLE | fio::Flags::FILE_TRUNCATE,
                        fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FILE_TRUNCATE,
                    ] {
                        assert_open_fails(
                            ro_dir_proxy,
                            "child",
                            invalid_flags,
                            zx::Status::INVALID_ARGS,
                        )
                        .await;
                        assert_eq!(read_node_bytes(current_task, &child_node), b"keep me");
                    }

                    let ro_append_proxy = open_child::<fio::FileMarker>(
                        ro_dir_proxy,
                        "child",
                        fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FILE_APPEND,
                    );
                    assert_file_read_at(&ro_append_proxy, b"keep me").await;
                },
            )
            .await;

            // 2. On a writable directory handle, invalid FILE_TRUNCATE / FILE_APPEND and
            //    directory-incompatible dot/subdir opens must be rejected before modifying
            //    entries.
            with_writable_dir_proxy(
                current_task,
                &ro_dir_file,
                Credentials::root(),
                async |rw_dir_proxy| {
                    for invalid_existing_flags in [
                        fio::Flags::PERM_UPDATE_ATTRIBUTES
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::FILE_TRUNCATE,
                        fio::Flags::PROTOCOL_NODE | fio::Flags::FILE_APPEND,
                    ] {
                        assert_open_fails(
                            rw_dir_proxy,
                            "child",
                            invalid_existing_flags,
                            zx::Status::INVALID_ARGS,
                        )
                        .await;
                        assert_eq!(read_node_bytes(current_task, &child_node), b"keep me");
                    }

                    // Directory-incompatible dot opens must fail upfront without reopening,
                    // returning `NOT_FILE` for `PROTOCOL_FILE` before child-open flag checks.
                    for (dot_flags, expected_status) in [
                        (fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE, zx::Status::NOT_FILE),
                        (
                            fio::Flags::PROTOCOL_FILE | fio::Flags::FILE_TRUNCATE,
                            zx::Status::NOT_FILE,
                        ),
                        (
                            fio::Flags::PROTOCOL_FILE
                                | fio::PERM_WRITABLE
                                | fio::Flags::FILE_TRUNCATE,
                            zx::Status::NOT_FILE,
                        ),
                        (
                            fio::Flags::PROTOCOL_NODE | fio::Flags::PROTOCOL_FILE,
                            zx::Status::NOT_FILE,
                        ),
                        (
                            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::FILE_TRUNCATE,
                            zx::Status::INVALID_ARGS,
                        ),
                        (fio::PERM_WRITABLE | fio::Flags::FILE_APPEND, zx::Status::INVALID_ARGS),
                    ] {
                        assert_open_fails(rw_dir_proxy, ".", dot_flags, expected_status).await;
                    }

                    // Protocol-less `FILE_APPEND` against an existing subdirectory must fail with
                    // `INVALID_ARGS` rather than opening the directory, while `PROTOCOL_FILE` with
                    // `FILE_TRUNCATE` / `FILE_APPEND` against a subdirectory must return
                    // `NOT_FILE`.
                    for invalid_subdir_flags in [
                        fio::PERM_WRITABLE | fio::Flags::FILE_APPEND,
                        fio::PERM_READABLE | fio::Flags::FILE_APPEND,
                    ] {
                        assert_open_fails(
                            rw_dir_proxy,
                            "subdir",
                            invalid_subdir_flags,
                            zx::Status::INVALID_ARGS,
                        )
                        .await;
                    }
                    for not_file_subdir_flags in [
                        fio::Flags::PROTOCOL_FILE | fio::PERM_WRITABLE | fio::Flags::FILE_TRUNCATE,
                        fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE | fio::Flags::FILE_APPEND,
                    ] {
                        assert_open_fails(
                            rw_dir_proxy,
                            "subdir",
                            not_file_subdir_flags,
                            zx::Status::NOT_FILE,
                        )
                        .await;
                    }

                    for target in ["child", "subdir"] {
                        for wrong_type_append_flags in [
                            fio::Flags::PROTOCOL_SYMLINK | fio::Flags::FILE_APPEND,
                            fio::Flags::PROTOCOL_SERVICE | fio::Flags::FILE_APPEND,
                        ] {
                            assert_open_fails(
                                rw_dir_proxy,
                                target,
                                wrong_type_append_flags,
                                zx::Status::WRONG_TYPE,
                            )
                            .await;
                        }
                    }
                },
            )
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn open_truncate_creates_and_truncates_files() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let child_node = root
                .create_node(
                    current_task,
                    "child".into(),
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create child");
            let init_file = child_node.open(current_task, OpenFlags::RDWR).expect("open init");
            init_file.write(current_task, &mut VecInputBuffer::new(b"keep me")).expect("write");
            drop(init_file);

            let ro_for_user_node = root
                .create_node(
                    current_task,
                    "ro_for_user".into(),
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create ro_for_user");
            let ro_for_user_init =
                ro_for_user_node.open(current_task, OpenFlags::RDWR).expect("open ro_for_user");
            ro_for_user_init
                .write(current_task, &mut VecInputBuffer::new(b"keep user ro"))
                .expect("write ro_for_user");
            drop(ro_for_user_init);

            let ro_dir_file = root
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open ro dir");

            // Valid FILE_TRUNCATE with PERM_WRITE_BYTES succeeds for existing files,
            // `FLAG_MUST_CREATE` / `FLAG_MAYBE_CREATE` (both missing and existing non-empty
            // files), and unnamed temporary files, truncating via `RawIoConnection::create`;
            // unnamed temporary creation with `FILE_TRUNCATE` without write rights fails upfront
            // with `INVALID_ARGS`.
            with_writable_dir_proxy(
                current_task,
                &ro_dir_file,
                Credentials::root(),
                async |rw_dir_proxy| {
                    let trunc_proxy = open_child::<fio::FileMarker>(
                        rw_dir_proxy,
                        "child",
                        fio::PERM_READABLE
                            | fio::PERM_WRITABLE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::FILE_TRUNCATE,
                    );
                    assert_eq!(
                        trunc_proxy
                            .read(16)
                            .await
                            .expect("read fidl")
                            .map_err(zx::Status::err_from_raw),
                        Ok(vec![])
                    );
                    assert_eq!(read_node_bytes(current_task, &child_node), b"");

                    for (name, create_flag, payload) in [
                        ("must_create_trunc", fio::Flags::FLAG_MUST_CREATE, b"must".as_slice()),
                        ("maybe_create_trunc", fio::Flags::FLAG_MAYBE_CREATE, b"before".as_slice()),
                    ] {
                        let created_proxy = open_child::<fio::FileMarker>(
                            rw_dir_proxy,
                            name,
                            create_flag
                                | fio::Flags::PROTOCOL_FILE
                                | fio::PERM_READABLE
                                | fio::PERM_WRITABLE
                                | fio::Flags::FILE_TRUNCATE,
                        );
                        assert_eq!(
                            created_proxy
                                .read(16)
                                .await
                                .expect("created trunc read fidl")
                                .map_err(zx::Status::err_from_raw),
                            Ok(vec![]),
                            "newly created {name:?} with FILE_TRUNCATE should start empty"
                        );
                        assert_eq!(
                            created_proxy
                                .write(payload)
                                .await
                                .expect("created trunc write fidl")
                                .map_err(zx::Status::err_from_raw),
                            Ok(payload.len() as u64),
                            "newly created {name:?} should be writable"
                        );
                        let created_node = root
                            .lookup_child(current_task, &mut LookupContext::default(), name.into())
                            .expect("lookup newly created trunc file");
                        assert_eq!(read_node_bytes(current_task, &created_node), payload);
                    }
                    let maybe_existing_node = root
                        .lookup_child(
                            current_task,
                            &mut LookupContext::default(),
                            "maybe_create_trunc".into(),
                        )
                        .expect("lookup maybe_create_trunc");
                    let maybe_existing_proxy = open_child::<fio::FileMarker>(
                        rw_dir_proxy,
                        "maybe_create_trunc",
                        fio::Flags::FLAG_MAYBE_CREATE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE
                            | fio::Flags::FILE_TRUNCATE,
                    );
                    assert_eq!(
                        maybe_existing_proxy
                            .read(16)
                            .await
                            .expect("maybe existing trunc read fidl")
                            .map_err(zx::Status::err_from_raw),
                        Ok(vec![]),
                        "FLAG_MAYBE_CREATE | FILE_TRUNCATE on existing file should truncate"
                    );
                    assert_eq!(read_node_bytes(current_task, &maybe_existing_node), b"");

                    assert_tmpfile_rw(
                        rw_dir_proxy,
                        ".",
                        fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                            | fio::Flags::PROTOCOL_FILE
                            | fio::PERM_READABLE
                            | fio::PERM_WRITABLE
                            | fio::Flags::FILE_TRUNCATE,
                        b"tmp-trunc",
                    )
                    .await;
                    assert_open_fails(
                        rw_dir_proxy,
                        ".",
                        fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                            | fio::Flags::PROTOCOL_FILE
                            | fio::PERM_READABLE
                            | fio::Flags::FILE_TRUNCATE,
                        zx::Status::INVALID_ARGS,
                    )
                    .await;
                },
            )
            .await;

            // Opening a readable-but-unwritable regular file with `PERM_WRITE_BYTES |
            // FILE_TRUNCATE` (with or without `FLAG_MAYBE_CREATE`) must fail with `ACCESS_DENIED`
            // without truncating its contents.
            let user_creds =
                Arc::new(unprivileged_creds(1000, 1000, vec![], Capabilities::empty()));
            with_writable_dir_proxy(
                current_task,
                &ro_dir_file,
                user_creds,
                async |user_rw_dir_proxy| {
                    for trunc_flags in [
                        fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PERM_WRITE_BYTES
                            | fio::Flags::FILE_TRUNCATE,
                        fio::Flags::FLAG_MAYBE_CREATE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PERM_WRITE_BYTES
                            | fio::Flags::FILE_TRUNCATE,
                    ] {
                        assert_open_fails(
                            user_rw_dir_proxy,
                            "ro_for_user",
                            trunc_flags,
                            zx::Status::ACCESS_DENIED,
                        )
                        .await;
                        assert_eq!(
                            read_node_bytes(current_task, &ro_for_user_node),
                            b"keep user ro",
                            "ACCESS_DENIED truncate open ({trunc_flags:?}) must not truncate ro_for_user"
                        );
                    }
                },
            )
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn open_executable_flag_validation() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let child_node = root
                .create_node(
                    current_task,
                    "child".into(),
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create child");
            let init_file = child_node.open(current_task, OpenFlags::RDWR).expect("open init");
            init_file.write(current_task, &mut VecInputBuffer::new(b"keep me")).expect("write");
            drop(init_file);

            root.create_node(
                current_task,
                "subdir".into(),
                FileMode::IFDIR | FileMode::from_bits(0o755),
                DeviceId::NONE,
            )
            .expect("create subdir");
            root.create_node(
                current_task,
                "fifo".into(),
                FileMode::IFIFO | FileMode::from_bits(0o644),
                DeviceId::NONE,
            )
            .expect("create fifo");
            root.create_node(
                current_task,
                "sock".into(),
                FileMode::IFSOCK | FileMode::from_bits(0o644),
                DeviceId::NONE,
            )
            .expect("create sock");

            let ro_dir_file = root
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open ro dir");

            // When a parent directory has PERM_EXECUTABLE:
            // - Creating a directory with `PERM_EXECUTE` and opening `"subdir"` with
            //   `PERM_EXECUTABLE` succeed.
            // - Non-creating opens with `PERM_EXECUTE` (including `PERM_EXECUTABLE` and
            //   `PERM_WRITE_BYTES | PERM_EXECUTE | FILE_TRUNCATE`) fail upfront on non-directories
            //   with `ACCESS_DENIED` before opening or truncating, so `"child"` is not truncated,
            //   `"fifo"` does not block, and `"sock"` returns `ACCESS_DENIED` rather than `ENXIO`
            //   (while preserving `NOT_FILE` on `"subdir"`, `NOT_DIR` for `PROTOCOL_DIRECTORY`,
            //   `WRONG_TYPE` for symlink/service protocols, and `NOT_FOUND` on missing entries).
            // - `FLAG_MUST_CREATE` / `FLAG_MAYBE_CREATE` with `PROTOCOL_FILE | PERM_WRITE_BYTES |
            //   PERM_EXECUTE` and `PROTOCOL_DIRECTORY | PROTOCOL_FILE |
            //   FLAG_CREATE_AS_UNNAMED_TEMPORARY | PERM_WRITE_BYTES | PERM_EXECUTE` are rejected
            //   upfront with ACCESS_DENIED without creating an entry on disk.
            // - Non-writable unnamed temporary opens with `PERM_EXECUTE` report `INVALID_ARGS`
            //   ahead of `ACCESS_DENIED`.
            with_dir_proxy_with_flags(
                current_task,
                &ro_dir_file,
                Credentials::root(),
                fio::PERM_READABLE | fio::PERM_WRITABLE | fio::PERM_EXECUTABLE,
                async |rwx_dir_proxy| {
                    let created_exec_dir = open_child::<fio::DirectoryMarker>(
                        rwx_dir_proxy,
                        "created_exec_dir",
                        fio::Flags::FLAG_MUST_CREATE
                            | fio::Flags::PROTOCOL_DIRECTORY
                            | fio::PERM_WRITABLE
                            | fio::Flags::PERM_EXECUTE,
                    );
                    assert_eq!(
                        created_exec_dir
                            .get_flags()
                            .await
                            .expect("created_exec_dir get_flags fidl")
                            .map_err(zx::Status::err_from_raw),
                        Ok(fio::Flags::PROTOCOL_DIRECTORY
                            | fio::PERM_WRITABLE
                            | fio::Flags::PERM_EXECUTE)
                    );
                    let exec_subdir = open_child::<fio::DirectoryMarker>(
                        rwx_dir_proxy,
                        "subdir",
                        fio::PERM_EXECUTABLE,
                    );
                    assert_eq!(
                        exec_subdir
                            .get_flags()
                            .await
                            .expect("exec_subdir get_flags fidl")
                            .map_err(zx::Status::err_from_raw),
                        Ok(fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_EXECUTABLE)
                    );

                    for non_creating_exec_trunc in [
                        fio::Flags::PERM_WRITE_BYTES
                            | fio::Flags::PERM_EXECUTE
                            | fio::Flags::FILE_TRUNCATE,
                        fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PERM_WRITE_BYTES
                            | fio::Flags::PERM_EXECUTE
                            | fio::Flags::FILE_TRUNCATE,
                    ] {
                        assert_open_fails(
                            rwx_dir_proxy,
                            "child",
                            non_creating_exec_trunc,
                            zx::Status::ACCESS_DENIED,
                        )
                        .await;
                        assert_eq!(read_node_bytes(current_task, &child_node), b"keep me");
                    }
                    assert_open_fails(
                        rwx_dir_proxy,
                        "subdir",
                        fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PERM_WRITE_BYTES
                            | fio::Flags::PERM_EXECUTE
                            | fio::Flags::FILE_TRUNCATE,
                        zx::Status::NOT_FILE,
                    )
                    .await;
                    for (name, create_flag) in [
                        ("must_not_create_exec_file", fio::Flags::FLAG_MUST_CREATE),
                        ("maybe_not_create_exec_file", fio::Flags::FLAG_MAYBE_CREATE),
                    ] {
                        assert_open_fails(
                            rwx_dir_proxy,
                            name,
                            create_flag
                                | fio::Flags::PROTOCOL_FILE
                                | fio::Flags::PERM_WRITE_BYTES
                                | fio::Flags::PERM_EXECUTE,
                            zx::Status::ACCESS_DENIED,
                        )
                        .await;
                        assert_child_enoent(current_task, &root, name);
                    }
                    for tmp_target in ["subdir", ".", "child", "nonexistent_tmp_exec"] {
                        for extra_tmp_flag in
                            [fio::Flags::empty(), fio::FLAG_TEMPORARY_AS_NOT_LINKABLE]
                        {
                            assert_open_fails(
                                rwx_dir_proxy,
                                tmp_target,
                                fio::Flags::PROTOCOL_DIRECTORY
                                    | fio::Flags::PROTOCOL_FILE
                                    | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                                    | extra_tmp_flag
                                    | fio::Flags::PERM_WRITE_BYTES
                                    | fio::Flags::PERM_EXECUTE,
                                zx::Status::ACCESS_DENIED,
                            )
                            .await;
                            assert_open_fails(
                                rwx_dir_proxy,
                                tmp_target,
                                fio::Flags::PROTOCOL_FILE
                                    | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                                    | extra_tmp_flag
                                    | fio::Flags::PERM_READ_BYTES
                                    | fio::Flags::PERM_EXECUTE,
                                zx::Status::INVALID_ARGS,
                            )
                            .await;
                        }
                    }
                    // `PROTOCOL_SYMLINK` / `PROTOCOL_SERVICE` opens with `PERM_EXECUTABLE` must
                    // report `WRONG_TYPE`, `FILE_TRUNCATE` without `PERM_WRITE_BYTES` must report
                    // `INVALID_ARGS` ahead of `EXECUTE`, and non-creating `PROTOCOL_FILE |
                    // PERM_EXECUTE` must report `NOT_FILE` on a directory and `NOT_FOUND` on a
                    // missing entry.
                    for target in ["child", "subdir"] {
                        for wrong_type_flags in [
                            fio::Flags::PROTOCOL_SYMLINK | fio::PERM_EXECUTABLE,
                            fio::Flags::PROTOCOL_SERVICE | fio::PERM_EXECUTABLE,
                        ] {
                            assert_open_fails(
                                rwx_dir_proxy,
                                target,
                                wrong_type_flags,
                                zx::Status::WRONG_TYPE,
                            )
                            .await;
                        }
                    }
                    assert_eq!(read_node_bytes(current_task, &child_node), b"keep me");
                    for trunc_exec_flags in [
                        fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PERM_EXECUTE
                            | fio::Flags::FILE_TRUNCATE,
                        fio::Flags::FLAG_MUST_CREATE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PERM_EXECUTE
                            | fio::Flags::FILE_TRUNCATE,
                    ] {
                        assert_open_fails(
                            rwx_dir_proxy,
                            "child",
                            trunc_exec_flags,
                            zx::Status::INVALID_ARGS,
                        )
                        .await;
                        assert_eq!(read_node_bytes(current_task, &child_node), b"keep me");
                    }
                    assert_open_fails(
                        rwx_dir_proxy,
                        "subdir",
                        fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_EXECUTE,
                        zx::Status::NOT_FILE,
                    )
                    .await;
                    assert_open_fails(
                        rwx_dir_proxy,
                        "missing_exec_file",
                        fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_EXECUTE,
                        zx::Status::NOT_FOUND,
                    )
                    .await;
                    assert_open_fails(
                        rwx_dir_proxy,
                        "child",
                        fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_EXECUTE,
                        zx::Status::ACCESS_DENIED,
                    )
                    .await;
                    assert_open_fails(
                        rwx_dir_proxy,
                        "child",
                        fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_EXECUTABLE,
                        zx::Status::NOT_DIR,
                    )
                    .await;
                    for node_exec_flags in [
                        fio::Flags::PROTOCOL_NODE | fio::PERM_EXECUTABLE,
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PERM_EXECUTE,
                    ] {
                        let node_proxy =
                            open_child::<fio::NodeMarker>(rwx_dir_proxy, "child", node_exec_flags);
                        assert_eq!(
                            node_proxy.query().await.expect("child node exec query fidl"),
                            fio::NodeMarker::PROTOCOL_NAME.as_bytes(),
                            "PROTOCOL_NODE open with {node_exec_flags:?} should succeed as Node"
                        );
                    }
                    // Rejecting `PERM_EXECUTE` upfront on non-directories ensures FIFOs do not
                    // block and UNIX sockets report `ACCESS_DENIED` rather than `ENXIO`.
                    for non_dir_target in ["fifo", "sock"] {
                        for exec_flags in [
                            fio::PERM_EXECUTABLE,
                            fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_EXECUTE,
                            fio::Flags::PROTOCOL_FILE
                                | fio::Flags::PERM_WRITE_BYTES
                                | fio::Flags::PERM_EXECUTE
                                | fio::Flags::FILE_TRUNCATE,
                        ] {
                            assert_open_fails(
                                rwx_dir_proxy,
                                non_dir_target,
                                exec_flags,
                                zx::Status::ACCESS_DENIED,
                            )
                            .await;
                        }
                    }
                    // Dot opens validate directory protocol compatibility before child-open
                    // `EXECUTE` checks, so both non-creating and creating `PROTOCOL_FILE |
                    // PERM_EXECUTE` return `NOT_FILE`.
                    for dot_exec_flags in [
                        fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_EXECUTE,
                        fio::Flags::FLAG_MAYBE_CREATE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PERM_EXECUTE,
                    ] {
                        assert_open_fails(rwx_dir_proxy, ".", dot_exec_flags, zx::Status::NOT_FILE)
                            .await;
                    }
                },
            )
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn unnamed_temporary_upfront_rejection_skips_create_tmpfile() {
        spawn_kernel_and_run(async |current_task| {
            // Verify `create_tmpfile` is not invoked when an unnamed temporary open is rejected
            // upfront (for `PROTOCOL_NODE`, for missing `PERM_WRITE_BYTES` with or without
            // `PERM_EXECUTE`/`FILE_TRUNCATE`, or for requesting `PERM_EXECUTE`).
            struct CountingTmpfileDirOps {
                create_tmpfile_calls: Arc<AtomicUsize>,
            }
            impl FsNodeOps for CountingTmpfileDirOps {
                fs_node_impl_dir_readonly_ops!();

                fn create_file_ops(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    Ok(Box::new(MemoryDirectoryFile::new()))
                }

                fn lookup(
                    &self,
                    _entry: &DirEntry,
                    _current_task: &CurrentTask,
                    _name: &FsStr,
                ) -> Result<FsNodeHandle, Errno> {
                    error!(ENOENT)
                }

                fn create_tmpfile(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _mode: FileMode,
                    _owner: FsCred,
                ) -> Result<FsNodeHandle, Errno> {
                    self.create_tmpfile_calls.fetch_add(1, Ordering::SeqCst);
                    error!(EOPNOTSUPP)
                }
            }

            let kernel = current_task.kernel();
            let tmpfile_calls = Arc::new(AtomicUsize::new(0));
            let counting_fs = TmpFs::new_fs(&kernel);
            let counting_dir_node = counting_fs.create_node(
                counting_fs.allocate_ino(),
                CountingTmpfileDirOps { create_tmpfile_calls: tmpfile_calls.clone() },
                FsNodeInfo::new(
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    current_task.current_fscred(),
                ),
            );
            let counting_dir_ns = NamespaceNode::new_anonymous(DirEntry::new(
                counting_dir_node,
                None,
                "counting_tmpfile_dir".into(),
            ));
            let counting_dir_file = counting_dir_ns
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open counting dir");

            with_dir_proxy_with_flags(
                current_task,
                &counting_dir_file,
                Credentials::root(),
                fio::PERM_READABLE | fio::PERM_WRITABLE | fio::PERM_EXECUTABLE,
                async |cnt_dir_proxy| {
                    for extra_tmp_flag in [fio::Flags::empty(), fio::FLAG_TEMPORARY_AS_NOT_LINKABLE]
                    {
                        assert_open_fails(
                            cnt_dir_proxy,
                            ".",
                            fio::Flags::PROTOCOL_DIRECTORY
                                | fio::Flags::PROTOCOL_FILE
                                | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                                | extra_tmp_flag
                                | fio::Flags::PERM_WRITE_BYTES
                                | fio::Flags::PERM_EXECUTE,
                            zx::Status::ACCESS_DENIED,
                        )
                        .await;
                        for invalid_tmp_flags in [
                            fio::Flags::PROTOCOL_NODE
                                | fio::Flags::PROTOCOL_FILE
                                | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                                | extra_tmp_flag,
                            fio::Flags::PROTOCOL_FILE
                                | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                                | extra_tmp_flag
                                | fio::Flags::PERM_READ_BYTES,
                            fio::Flags::PROTOCOL_FILE
                                | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                                | extra_tmp_flag
                                | fio::PERM_READABLE
                                | fio::Flags::FILE_TRUNCATE,
                            fio::Flags::PROTOCOL_FILE
                                | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                                | extra_tmp_flag
                                | fio::Flags::PERM_READ_BYTES
                                | fio::Flags::PERM_EXECUTE,
                        ] {
                            assert_open_fails(
                                cnt_dir_proxy,
                                ".",
                                invalid_tmp_flags,
                                zx::Status::INVALID_ARGS,
                            )
                            .await;
                        }
                    }
                },
            )
            .await;

            assert_eq!(
                tmpfile_calls.load(Ordering::SeqCst),
                0,
                "create_tmpfile must not be invoked when unnamed temporary open is rejected upfront"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn pipelined_open_with_truncate_completes_before_next_request() {
        spawn_kernel_and_run(async |current_task| {
            // Gate `truncate` on a regular file so a fire-and-forget `create_connection_sync`
            // would return to the directory's request loop before truncation runs, allowing a
            // pipelined `Sync` or `Open` on the same directory proxy to observe untruncated data.
            struct DelayedTruncateFileOps {
                inner: MemoryRegularNode,
                gate: Arc<BlockingGate>,
                truncate_calls: Arc<AtomicUsize>,
            }

            impl FsNodeOps for DelayedTruncateFileOps {
                fs_node_impl_not_dir!();

                fn create_file_ops(
                    &self,
                    node: &FsNode,
                    current_task: &CurrentTask,
                    flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    self.inner.create_file_ops(node, current_task, flags)
                }

                fn truncate(
                    &self,
                    guard: &AppendLockWriteGuard<'_>,
                    node: &FsNode,
                    current_task: &CurrentTask,
                    file: Option<&FileObject>,
                    length: u64,
                ) -> Result<(), Errno> {
                    self.gate.wait_if_armed();
                    self.inner.truncate(guard, node, current_task, file, length)?;
                    self.truncate_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            }

            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let truncate_gate = Arc::new(BlockingGate::default());
            let truncate_calls = Arc::new(AtomicUsize::new(0));
            let file_node = fs.create_node(
                fs.allocate_ino(),
                DelayedTruncateFileOps {
                    inner: MemoryRegularNode::new(&kernel).expect("MemoryRegularNode"),
                    gate: truncate_gate.clone(),
                    truncate_calls: truncate_calls.clone(),
                },
                FsNodeInfo::new(
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    current_task.current_fscred(),
                ),
            );
            let dir_node = fs.create_node(
                fs.allocate_ino(),
                AllowAccessDirOps {
                    create_file_ops_calls: Default::default(),
                    children: vec![("delayed", file_node)],
                },
                FsNodeInfo::new(
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    current_task.current_fscred(),
                ),
            );
            let dir_ns =
                NamespaceNode::new_anonymous(DirEntry::new(dir_node, None, "trunc_dir".into()));
            let child_ns = dir_ns
                .lookup_child(current_task, &mut LookupContext::default(), "delayed".into())
                .expect("lookup delayed");
            let init_file = child_ns.open(current_task, OpenFlags::RDWR).expect("open init");
            init_file
                .write(current_task, &mut VecInputBuffer::new(b"before-truncate"))
                .expect("write");
            drop(init_file);

            let dir_file = dir_ns
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open dir");
            with_writable_dir_proxy(
                current_task,
                &dir_file,
                Credentials::root(),
                async |dir_proxy| {
                    let (entered, release) = truncate_gate.arm();
                    let _trunc_proxy = open_child::<fio::FileMarker>(
                        dir_proxy,
                        "delayed",
                        fio::PERM_READABLE
                            | fio::PERM_WRITABLE
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::FILE_TRUNCATE,
                    );

                    // Immediately pipeline another `Open` and a `Sync` on the same directory
                    // handle without awaiting `_trunc_proxy`.
                    let reader_proxy = open_child::<fio::FileMarker>(
                        dir_proxy,
                        "delayed",
                        fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE,
                    );
                    let sync_fut = dir_proxy.sync();
                    futures::pin_mut!(sync_fut);

                    entered.await.expect("truncate entered");
                    yield_kthreads(&kernel).await;
                    assert!(
                        futures::poll!(sync_fut.as_mut()).is_pending(),
                        "pipelined Sync must remain pending while open_async awaits deferred truncate"
                    );
                    assert_eq!(
                        truncate_calls.load(Ordering::SeqCst),
                        0,
                        "truncate should still be blocked on gate"
                    );

                    release.send(()).expect("release truncate");
                    sync_fut
                        .await
                        .expect("sync fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("sync");

                    assert_eq!(
                        truncate_calls.load(Ordering::SeqCst),
                        1,
                        "deferred truncate must run exactly once before subsequent pipelined directory requests"
                    );
                    let data = reader_proxy
                        .read(32)
                        .await
                        .expect("read fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("read");
                    assert_eq!(data, b"");
                },
            )
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn update_attributes_only_child_open_enforces_write_access() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs.clone());
            let root = ns.root();

            let root_owned = root
                .create_node(
                    current_task,
                    "root_owned".into(),
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create root_owned");
            let user_owned = root
                .create_node(
                    current_task,
                    "user_owned".into(),
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create user_owned");
            let init_file = user_owned.open(current_task, OpenFlags::RDWR).expect("open init");
            init_file.write(current_task, &mut VecInputBuffer::new(b"hello")).expect("write");
            drop(init_file);
            user_owned
                .entry
                .node
                .chown(current_task, &user_owned.mount, Some(1000), Some(1000))
                .expect("chown user_owned");

            let user_subdir = root
                .create_node(
                    current_task,
                    "user_subdir".into(),
                    FileMode::IFDIR | FileMode::from_bits(0o755),
                    DeviceId::NONE,
                )
                .expect("create user_subdir");
            user_subdir
                .entry
                .node
                .chown(current_task, &user_subdir.mount, Some(1000), Some(1000))
                .expect("chown user_subdir");

            let dir_file = root
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open dir");
            let user_creds =
                Arc::new(unprivileged_creds(1000, 1000, vec![], Capabilities::empty()));
            with_writable_dir_proxy(current_task, &dir_file, user_creds, async |dir_proxy| {
                async fn assert_node_read_only_attrs(
                    dir_proxy: &fio::DirectoryProxy,
                    path: &str,
                    expected_mode: FileMode,
                    attempted_mode: u32,
                ) {
                    let node_proxy = open_child::<fio::NodeMarker>(
                        dir_proxy,
                        path,
                        fio::Flags::PROTOCOL_NODE
                            | fio::Flags::PERM_GET_ATTRIBUTES
                            | fio::Flags::PERM_UPDATE_ATTRIBUTES,
                    );
                    let (mutable, _) = node_proxy
                        .get_attributes(fio::NodeAttributesQuery::MODE)
                        .await
                        .expect("node get_attributes fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("node get_attributes");
                    assert_eq!(mutable.mode, Some(expected_mode.bits()));
                    assert_eq!(
                        node_proxy
                            .update_attributes(&fio::MutableNodeAttributes {
                                mode: Some(attempted_mode),
                                ..Default::default()
                            })
                            .await
                            .expect("node update_attributes fidl")
                            .map_err(zx::Status::err_from_raw),
                        Err(zx::Status::BAD_HANDLE)
                    );
                }

                async fn assert_file_update_attrs_no_write(
                    file_proxy: &fio::FileProxy,
                    target: &NamespaceNode,
                    new_mode: u32,
                ) {
                    update_file_attrs(
                        file_proxy,
                        &fio::MutableNodeAttributes { mode: Some(new_mode), ..Default::default() },
                    )
                    .await
                    .expect("owner update_attributes");
                    assert_eq!(
                        target.entry.node.info().mode,
                        FileMode::IFREG | FileMode::from_bits(new_mode)
                    );
                    assert_eq!(
                        file_proxy
                            .write(b"x")
                            .await
                            .expect("write fidl")
                            .map_err(zx::Status::err_from_raw),
                        Err(zx::Status::BAD_HANDLE)
                    );
                }

                // Opening a root-owned 0o644 regular file with UPDATE_ATTRIBUTES (with or without
                // READ_BYTES, explicit PROTOCOL_FILE, FLAG_MAYBE_CREATE, or multi-protocol flags)
                // must be denied because the user lacks write permission.
                for flags in [
                    fio::Flags::PERM_UPDATE_ATTRIBUTES | fio::Flags::PROTOCOL_FILE,
                    fio::Flags::PERM_READ_BYTES
                        | fio::Flags::PERM_UPDATE_ATTRIBUTES
                        | fio::Flags::PROTOCOL_FILE,
                    fio::Flags::FLAG_MAYBE_CREATE
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::PERM_UPDATE_ATTRIBUTES,
                    fio::Flags::PERM_UPDATE_ATTRIBUTES,
                    fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::PERM_UPDATE_ATTRIBUTES,
                ] {
                    assert_open_fails(dir_proxy, "root_owned", flags, zx::Status::ACCESS_DENIED)
                        .await;
                }
                assert_eq!(
                    root_owned.entry.node.info().mode,
                    FileMode::IFREG | FileMode::from_bits(0o644)
                );

                // PROTOCOL_NODE | PERM_UPDATE_ATTRIBUTES on a read-only regular file opens via
                // O_PATH without requiring write permission, and rejects update_attributes with
                // BAD_HANDLE.
                assert_node_read_only_attrs(
                    dir_proxy,
                    "root_owned",
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    0o600,
                )
                .await;

                // Opening a writable regular file with PERM_READ_BYTES | PERM_UPDATE_ATTRIBUTES |
                // PROTOCOL_FILE permits read and update_attributes while still rejecting write
                // with BAD_HANDLE (promoting `try_file_open_flags` to O_RDWR must not grant FIDL
                // write rights).
                let ro_attr_proxy = open_child::<fio::FileMarker>(
                    dir_proxy,
                    "user_owned",
                    fio::Flags::PERM_READ_BYTES
                        | fio::Flags::PERM_UPDATE_ATTRIBUTES
                        | fio::Flags::PROTOCOL_FILE,
                );
                let data = ro_attr_proxy
                    .read(5)
                    .await
                    .expect("read fidl")
                    .map_err(zx::Status::err_from_raw)
                    .expect("read user_owned");
                assert_eq!(data, b"hello");
                assert_file_update_attrs_no_write(&ro_attr_proxy, &user_owned, 0o640).await;
                drop(ro_attr_proxy);

                // Protocol-less PERM_UPDATE_ATTRIBUTES on a writable regular file likewise permits
                // update_attributes while rejecting write with BAD_HANDLE.
                let proto_less_file_proxy = open_child::<fio::FileMarker>(
                    dir_proxy,
                    "user_owned",
                    fio::Flags::PERM_UPDATE_ATTRIBUTES,
                );
                assert_file_update_attrs_no_write(&proto_less_file_proxy, &user_owned, 0o620).await;
                drop(proto_less_file_proxy);

                // Opening a user-owned writable file with UPDATE_ATTRIBUTES | PROTOCOL_FILE
                // succeeds and permits chmod, while still rejecting write with BAD_HANDLE.
                let owned_proxy = open_child::<fio::FileMarker>(
                    dir_proxy,
                    "user_owned",
                    fio::Flags::PERM_UPDATE_ATTRIBUTES | fio::Flags::PROTOCOL_FILE,
                );
                assert_file_update_attrs_no_write(&owned_proxy, &user_owned, 0o600).await;

                // On a write-only (`0o200`) regular file, `PERM_UPDATE_ATTRIBUTES | PROTOCOL_FILE`
                // still opens (`O_WRONLY`) and updates attributes, while adding `PERM_READ_BYTES`
                // (`O_RDWR`) fails with `ACCESS_DENIED`.
                assert_file_update_attrs_no_write(&owned_proxy, &user_owned, 0o200).await;
                drop(owned_proxy);
                assert_open_fails(
                    dir_proxy,
                    "user_owned",
                    fio::Flags::PERM_READ_BYTES
                        | fio::Flags::PERM_UPDATE_ATTRIBUTES
                        | fio::Flags::PROTOCOL_FILE,
                    zx::Status::ACCESS_DENIED,
                )
                .await;
                let wo_proxy = open_child::<fio::FileMarker>(
                    dir_proxy,
                    "user_owned",
                    fio::Flags::PERM_UPDATE_ATTRIBUTES | fio::Flags::PROTOCOL_FILE,
                );

                // Regular-file `UPDATE_ATTRIBUTES` intentionally requires DAC write permission:
                // once `chmod`'d to `0o444`, the unprivileged owner cannot reopen the file with
                // `PERM_UPDATE_ATTRIBUTES | PROTOCOL_FILE`, though `PROTOCOL_NODE` still succeeds.
                assert_file_update_attrs_no_write(&wo_proxy, &user_owned, 0o444).await;
                drop(wo_proxy);
                assert_open_fails(
                    dir_proxy,
                    "user_owned",
                    fio::Flags::PERM_UPDATE_ATTRIBUTES | fio::Flags::PROTOCOL_FILE,
                    zx::Status::ACCESS_DENIED,
                )
                .await;
                assert_node_read_only_attrs(
                    dir_proxy,
                    "user_owned",
                    FileMode::IFREG | FileMode::from_bits(0o444),
                    0o644,
                )
                .await;

                // Creating a regular file with `FLAG_MUST_CREATE` or `FLAG_MAYBE_CREATE` and only
                // `PERM_UPDATE_ATTRIBUTES` opens it writable so `update_attributes` succeeds while
                // both read and write remain rejected with `BAD_HANDLE`.
                for (child_name, create_flag, new_mode) in [
                    ("created_attr_only", fio::Flags::FLAG_MUST_CREATE, 0o600),
                    ("maybe_created_attr_only", fio::Flags::FLAG_MAYBE_CREATE, 0o620),
                ] {
                    let created_proxy = open_child::<fio::FileMarker>(
                        dir_proxy,
                        &format!("user_subdir/{child_name}"),
                        create_flag
                            | fio::Flags::PROTOCOL_FILE
                            | fio::Flags::PERM_UPDATE_ATTRIBUTES,
                    );
                    assert_eq!(
                        created_proxy
                            .read(1)
                            .await
                            .expect("read fidl")
                            .map_err(zx::Status::err_from_raw),
                        Err(zx::Status::BAD_HANDLE)
                    );
                    let created_node = user_subdir
                        .lookup_child(
                            current_task,
                            &mut LookupContext::default(),
                            child_name.into(),
                        )
                        .expect("lookup created child");
                    assert_file_update_attrs_no_write(&created_proxy, &created_node, new_mode)
                        .await;
                }

                // Opening an existing subdirectory with protocol-less PERM_UPDATE_ATTRIBUTES,
                // PERM_ENUMERATE | PERM_UPDATE_ATTRIBUTES, or PROTOCOL_NODE |
                // PERM_UPDATE_ATTRIBUTES succeeds rather than failing with NOT_FILE.
                let subdir_attr = open_child::<fio::DirectoryMarker>(
                    dir_proxy,
                    "user_subdir",
                    fio::Flags::PERM_UPDATE_ATTRIBUTES,
                );
                update_dir_attrs(
                    &subdir_attr,
                    &fio::MutableNodeAttributes { mode: Some(0o750), ..Default::default() },
                )
                .await
                .expect("protocol-less subdir update_attributes");
                assert_eq!(
                    user_subdir.entry.node.info().mode,
                    FileMode::IFDIR | FileMode::from_bits(0o750)
                );
                drop(subdir_attr);

                let subdir_enum_attr = open_child::<fio::DirectoryMarker>(
                    dir_proxy,
                    "user_subdir",
                    fio::Flags::PERM_ENUMERATE | fio::Flags::PERM_UPDATE_ATTRIBUTES,
                );
                let (status, _) = subdir_enum_attr
                    .read_dirents(fio::MAX_BUF)
                    .await
                    .expect("subdir read_dirents fidl");
                zx::Status::ok(status).expect("subdir read_dirents");
                update_dir_attrs(
                    &subdir_enum_attr,
                    &fio::MutableNodeAttributes { mode: Some(0o700), ..Default::default() },
                )
                .await
                .expect("enum+update_attributes subdir update_attributes");
                assert_eq!(
                    user_subdir.entry.node.info().mode,
                    FileMode::IFDIR | FileMode::from_bits(0o700)
                );
                drop(subdir_enum_attr);

                let subdir_node = open_child::<fio::NodeMarker>(
                    dir_proxy,
                    "user_subdir",
                    fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_UPDATE_ATTRIBUTES,
                );
                let flags = subdir_node
                    .get_flags()
                    .await
                    .expect("subdir node get_flags fidl")
                    .map_err(zx::Status::err_from_raw)
                    .expect("subdir node get_flags");
                assert_eq!(flags, fio::Flags::PROTOCOL_NODE);
                assert_eq!(
                    subdir_node
                        .update_attributes(&fio::MutableNodeAttributes {
                            mode: Some(0o755),
                            ..Default::default()
                        })
                        .await
                        .expect("subdir node update_attributes fidl")
                        .map_err(zx::Status::err_from_raw),
                    Err(zx::Status::BAD_HANDLE)
                );
                drop(subdir_node);
            })
            .await;

            // On a read-only mount, opening a regular file with PERM_UPDATE_ATTRIBUTES must fail.
            let ro_ns = Namespace::new_with_flags(fs, MountpointFlags::RDONLY);
            let ro_dir_file = ro_ns
                .root()
                .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open ro dir");
            with_writable_dir_proxy(
                current_task,
                &ro_dir_file,
                Credentials::root(),
                async |ro_dir_proxy| {
                    assert_open_fails(
                        ro_dir_proxy,
                        "root_owned",
                        fio::Flags::PERM_UPDATE_ATTRIBUTES | fio::Flags::PROTOCOL_FILE,
                        zx::Status::ACCESS_DENIED,
                    )
                    .await;
                },
            )
            .await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn serve_file_rdonly_and_wronly_regular_files_enforce_rights() {
        async fn assert_serve_at_denied(
            current_task: &CurrentTask,
            file: &FileObject,
            flags: fio::Flags,
            reopen_flags: OpenFlags,
            context: &str,
        ) {
            let (client, server) = fidl::endpoints::create_endpoints::<fio::NodeMarker>();
            let scope = serve_file_at_internal(
                server,
                current_task,
                file,
                Credentials::root(),
                flags | fio::Flags::FLAG_SEND_REPRESENTATION,
                reopen_flags,
                "default",
            )
            .expect("serve_file_at_internal");
            assert_node_closed_with(client.into_proxy(), zx::Status::ACCESS_DENIED, context).await;
            scope.shutdown();
            scope.wait().await;
        }

        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let root = ns.root();

            let node = root
                .create_node(
                    current_task,
                    "data".into(),
                    FileMode::IFREG | FileMode::from_bits(0o644),
                    DeviceId::NONE,
                )
                .expect("create data");
            let init_file = node.open(current_task, OpenFlags::RDWR).expect("open rdwr");
            init_file.write(current_task, &mut VecInputBuffer::new(b"hello")).expect("write");
            drop(init_file);

            // 1. O_RDONLY file via `serve_file` allows read/get_attributes and rejects
            //    write/update_attributes.
            let rdonly_file = node.open(current_task, OpenFlags::RDONLY).expect("open rdonly");
            with_proxy::<fio::FileMarker, _>(
                current_task,
                &rdonly_file,
                Credentials::root(),
                async |ro_proxy| {
                    let read_bytes = ro_proxy
                        .read(5)
                        .await
                        .expect("read fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("read");
                    assert_eq!(read_bytes, b"hello");
                    assert_eq!(
                        ro_proxy
                            .write(b"x")
                            .await
                            .expect("write fidl")
                            .map_err(zx::Status::err_from_raw),
                        Err(zx::Status::BAD_HANDLE)
                    );
                    assert_eq!(
                        update_file_attrs(
                            ro_proxy,
                            &fio::MutableNodeAttributes { mode: Some(0o600), ..Default::default() },
                        )
                        .await,
                        Err(zx::Status::BAD_HANDLE)
                    );
                },
            )
            .await;

            // 2. Serving an O_RDONLY regular file with write or UPDATE_ATTRIBUTES flags via
            //    `serve_file_at_internal` is rejected by `file::File::{writable, open_file}`.
            for disallowed in [
                fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_WRITE_BYTES,
                fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_UPDATE_ATTRIBUTES,
            ] {
                assert_serve_at_denied(
                    current_task,
                    &rdonly_file,
                    disallowed,
                    rdonly_file.flags(),
                    &format!("O_RDONLY file with {disallowed:?}"),
                )
                .await;
            }

            // 3. O_WRONLY file via `serve_file` allows write/update_attributes and rejects read.
            let wronly_file = node.open(current_task, OpenFlags::WRONLY).expect("open wronly");
            with_proxy::<fio::FileMarker, _>(
                current_task,
                &wronly_file,
                Credentials::root(),
                async |wo_proxy| {
                    assert_eq!(
                        wo_proxy
                            .read(5)
                            .await
                            .expect("read fidl")
                            .map_err(zx::Status::err_from_raw),
                        Err(zx::Status::BAD_HANDLE)
                    );
                    let written = wo_proxy
                        .write(b"world")
                        .await
                        .expect("write fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("write");
                    assert_eq!(written, 5);
                    update_file_attrs(
                        wo_proxy,
                        &fio::MutableNodeAttributes { mode: Some(0o600), ..Default::default() },
                    )
                    .await
                    .expect("wronly update_attributes");
                    assert_eq!(
                        node.entry.node.info().mode,
                        FileMode::IFREG | FileMode::from_bits(0o600)
                    );
                },
            )
            .await;

            // 4. Serving an O_WRONLY regular file with READ_BYTES via `serve_file_at_internal`
            //    is rejected by `file::File::readable`.
            assert_serve_at_denied(
                current_task,
                &wronly_file,
                fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_READ_BYTES,
                wronly_file.flags(),
                "O_WRONLY file with READ_BYTES",
            )
            .await;

            // 5. O_PATH regular files and O_PATH | O_NOFOLLOW symlinks via `serve_file` serve
            //    `fuchsia.io/Node` via `NODE_REFERENCE` (allowing `get_attributes` and closing
            //    `File` / `Symlink` requests).
            let path_file = node.open(current_task, OpenFlags::PATH).expect("open path");
            with_proxy::<fio::FileMarker, _>(
                current_task,
                &path_file,
                Credentials::root(),
                async |path_proxy| {
                    assert_eq!(
                        path_proxy.query().await.expect("O_PATH query fidl"),
                        fio::NodeMarker::PROTOCOL_NAME.as_bytes()
                    );
                    let (mutable, _) = path_proxy
                        .get_attributes(fio::NodeAttributesQuery::MODE)
                        .await
                        .expect("O_PATH get_attributes fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("O_PATH get_attributes");
                    assert_eq!(
                        mutable.mode,
                        Some((FileMode::IFREG | FileMode::from_bits(0o600)).bits())
                    );
                    assert!(matches!(
                        path_proxy.read(5).await,
                        Err(fidl::Error::ClientChannelClosed { .. })
                    ));
                },
            )
            .await;

            let link_node = root
                .create_symlink(current_task, "link".into(), "data".into())
                .expect("create link");
            let opath_link = current_task
                .open_namespace_node_at(
                    root.clone(),
                    "link".into(),
                    OpenFlags::PATH | OpenFlags::NOFOLLOW,
                    FileMode::default(),
                    ResolveFlags::empty(),
                )
                .expect("open O_PATH | O_NOFOLLOW symlink");
            let (link_handle, link_scope) =
                serve_file(current_task, &opath_link, Credentials::root())
                    .expect("serve O_PATH symlink");
            let link_proxy = link_handle.into_proxy();
            assert_eq!(
                link_proxy.query().await.expect("O_PATH symlink query fidl"),
                fio::NodeMarker::PROTOCOL_NAME.as_bytes()
            );
            let link_channel =
                link_proxy.into_channel().expect("into_channel").into_zx_channel().into();
            fuchsia_async::unblock(move || {
                let mut buf = [0u8; 8];
                let link_zxio = Zxio::create(link_channel).expect("zxio create");
                let attrs = link_zxio
                    .attr_get(zxio_node_attr_has_t {
                        protocols: true,
                        mode: true,
                        ..Default::default()
                    })
                    .expect("attr_get");
                assert_eq!(attrs.protocols, syncio::zxio::ZXIO_NODE_PROTOCOL_SYMLINK);
                assert_eq!(FileMode::from_bits(attrs.mode) & FileMode::IFMT, FileMode::IFLNK);
                assert_eq!(link_zxio.read(&mut buf), Err(zx::Status::WRONG_TYPE));
                assert_eq!(link_zxio.read_link(), Err(zx::Status::NOT_SUPPORTED));
            })
            .await;
            drop(link_node);
            link_scope.shutdown();
            link_scope.wait().await;

            // 6. Serving an O_PATH regular file with READ_BYTES, WRITE_BYTES, or
            //    UPDATE_ATTRIBUTES via `serve_file_at_internal` is rejected with ACCESS_DENIED.
            for disallowed in [
                fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_READ_BYTES,
                fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_WRITE_BYTES,
                fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_UPDATE_ATTRIBUTES,
            ] {
                assert_serve_at_denied(
                    current_task,
                    &path_file,
                    disallowed,
                    path_file.flags(),
                    &format!("O_PATH file with {disallowed:?}"),
                )
                .await;
            }

            // 7. Serving an O_RDWR regular file with restricted `reopen_flags` (`O_RDONLY` or
            //    `O_PATH`) enforces the reopened access mode rather than the source handle's
            //    `O_RDWR` flags.
            let rdwr_file = node.open(current_task, OpenFlags::RDWR).expect("open rdwr");
            for (reopen_flags, disallowed) in [
                (OpenFlags::RDONLY, fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_WRITE_BYTES),
                (OpenFlags::RDONLY, fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_UPDATE_ATTRIBUTES),
                (OpenFlags::PATH, fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_READ_BYTES),
                (OpenFlags::PATH, fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_WRITE_BYTES),
                (OpenFlags::PATH, fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_UPDATE_ATTRIBUTES),
            ] {
                assert_serve_at_denied(
                    current_task,
                    &rdwr_file,
                    disallowed,
                    reopen_flags,
                    &format!("O_RDWR file reopened as {reopen_flags:?} with {disallowed:?}"),
                )
                .await;
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn same_connection_blocking_op_succeeds_after_sigpipe() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);

            let (pipe_read, pipe_write) = new_pipe(current_task).expect("new_pipe");
            drop(pipe_read);
            current_task.trigger_delayed_releaser();

            struct SignalThenBlockState {
                broken_pipe_write: FileHandle,
                write_worker_tx: futures::channel::mpsc::UnboundedSender<(
                    starnix_uapi::pid_t,
                    std::sync::Weak<Task>,
                )>,
                read_obs_tx: futures::channel::mpsc::UnboundedSender<(
                    starnix_uapi::pid_t,
                    TaskFlags,
                    bool,
                    SigSet,
                )>,
            }
            struct SignalThenBlockFile(Arc<SignalThenBlockState>);
            impl FileOps for SignalThenBlockFile {
                fileops_impl_nonseekable!();
                fileops_impl_noop_sync!();

                fn read(
                    &self,
                    _file: &FileObject,
                    current_task: &CurrentTask,
                    _offset: usize,
                    data: &mut dyn OutputBuffer,
                ) -> Result<usize, Errno> {
                    let tid = current_task.get_tid();
                    let flags = current_task.flags();
                    let interrupt_pending = current_task.is_interrupt_pending();
                    let pending_signals = current_task.read().task_specific_pending_signals();
                    self.0
                        .read_obs_tx
                        .unbounded_send((tid, flags, interrupt_pending, pending_signals))
                        .expect("send read obs");
                    let event = InterruptibleEvent::new();
                    let guard = event.begin_wait();
                    event.notify();
                    current_task.block_until(
                        guard,
                        zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(30)),
                    )?;
                    data.write(b"ok")
                }

                fn write(
                    &self,
                    _file: &FileObject,
                    current_task: &CurrentTask,
                    _offset: usize,
                    data: &mut dyn InputBuffer,
                ) -> Result<usize, Errno> {
                    let res = self.0.broken_pipe_write.write(current_task, data);
                    assert_eq!(res, error!(EPIPE));
                    assert!(current_task.flags().contains(TaskFlags::SIGNALS_AVAILABLE));
                    assert!(
                        current_task.read().task_specific_pending_signals().has_signal(SIGPIPE)
                    );
                    self.0
                        .write_worker_tx
                        .unbounded_send((current_task.get_tid(), current_task.weak_task()))
                        .expect("send write worker");
                    res
                }
            }
            struct SignalThenBlockNode(Arc<SignalThenBlockState>);
            impl FsNodeOps for SignalThenBlockNode {
                fs_node_impl_not_dir!();

                fn create_file_ops(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    Ok(Box::new(SignalThenBlockFile(Arc::clone(&self.0))))
                }
            }

            let (write_worker_tx, mut write_worker_rx) = futures::channel::mpsc::unbounded();
            let (read_obs_tx, mut read_obs_rx) = futures::channel::mpsc::unbounded();
            let state = Arc::new(SignalThenBlockState {
                broken_pipe_write: pipe_write,
                write_worker_tx,
                read_obs_tx,
            });
            let ino = fs.allocate_ino();
            let info = FsNodeInfo::new(
                FileMode::from_bits(0o666) | FileMode::IFREG,
                current_task.current_fscred(),
            );
            let node = fs.create_node(ino, SignalThenBlockNode(Arc::clone(&state)), info);
            let dir_entry = DirEntry::new(node, None, "signal_then_block".into());
            let name = NamespaceNode::new_anonymous(dir_entry);
            let file = FileObject::new(
                current_task,
                Box::new(SignalThenBlockFile(state)),
                name,
                OpenFlags::RDWR,
            )
            .expect("FileObject::new");

            with_proxy::<fio::FileMarker, _>(
                current_task,
                &file,
                Credentials::root(),
                async |proxy| {
                    // 1. Trigger `SIGPIPE` + `EPIPE` on `handle_file`'s worker via `File/Write`.
                    let err = proxy
                        .write(b"x")
                        .await
                        .expect("write fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect_err("broken pipe write should fail");
                    assert_eq!(err, zx::Status::PEER_CLOSED);
                    let (write_tid, worker_weak) =
                        write_worker_rx.next().await.expect("write worker");
                    let worker_task = worker_weak.upgrade().expect("handle_file worker alive");

                    // 2. A subsequent blocking `File/Read` on the same open connection must run on
                    // the same worker with clean signal state and succeed without `EINTR`.
                    let bytes = proxy
                        .read(16)
                        .await
                        .expect("read fidl")
                        .map_err(zx::Status::err_from_raw)
                        .expect("read after broken pipe write should succeed");
                    assert_eq!(bytes, b"ok");
                    let (read_tid, flags, interrupt_pending, pending_signals) =
                        read_obs_rx.next().await.expect("read obs");
                    assert_eq!(read_tid, write_tid);
                    assert!(!flags.intersects(TaskFlags::SIGNAL_STATE_FLAGS));
                    assert!(!interrupt_pending);
                    assert_eq!(pending_signals, SigSet::default());

                    // 3. Wait for the `handle_file` worker to park idle in `receiver.next().await`,
                    // then queue a signal while idle and verify the next operation still runs cleanly.
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                    while worker_task.state_code() != TaskStateCode::Sleeping {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "timed out waiting for handle_file worker to park idle"
                        );
                        fuchsia_async::Timer::new(std::time::Duration::from_millis(10)).await;
                    }
                    send_standard_signal(&worker_task, SignalInfo::kernel(SIGPIPE));
                    assert!(worker_task.flags().contains(TaskFlags::SIGNALS_AVAILABLE));

                    let bytes = proxy
                        .read(16)
                        .await
                        .expect("read fidl after idle signal")
                        .map_err(zx::Status::err_from_raw)
                        .expect("read after idle signal should succeed");
                    assert_eq!(bytes, b"ok");
                    let (read_tid2, flags2, interrupt_pending2, pending_signals2) =
                        read_obs_rx.next().await.expect("read obs 2");
                    assert_eq!(read_tid2, write_tid);
                    assert!(!flags2.intersects(TaskFlags::SIGNAL_STATE_FLAGS));
                    assert!(!interrupt_pending2);
                    assert_eq!(pending_signals2, SigSet::default());
                },
            )
            .await;
        })
        .await;
    }
}
