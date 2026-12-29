// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::volume::ErofsVolume;
use erofs::{FileNode, NodeInner, SpecialNode};
use fidl_fuchsia_io as fio;
use fuchsia_async as fasync;
use std::sync::Arc;
use storage_trace::TraceFutureExt as _;
use vfs::ObjectRequestRef;
use vfs::directory::entry::{DirectoryEntry, EntryInfo, GetEntryInfo, OpenRequest};
use vfs::execution_scope::ExecutionScope;
use vfs::file::connection::GetVmo;
use vfs::file::{FidlIoConnection, File, FileIo, FileLike, FileOptions, SyncMode};
use vfs::node::Node;

/// An implementation of an EROFS file backed by a Zircon Pager VMO.
pub struct ErofsFile {
    volume: Arc<ErofsVolume>,
    node: FileNode,
    vmo: zx::Vmo,
    registration_key: u64,
}

impl Drop for ErofsFile {
    fn drop(&mut self) {
        self.volume.pager().unregister(self.registration_key);
    }
}

impl ErofsFile {
    /// Creates a new pager-backed `ErofsFile` using `Arc::new_cyclic` to establish a weak
    /// self-reference within the registered `ErofsPacketReceiver`. This permits the file to be
    /// kept alive dynamically when being used by clients, and cleaned up when no longer in use.
    pub fn new(volume: Arc<ErofsVolume>, node: FileNode) -> Result<Arc<Self>, zx::Status> {
        let file = Arc::new_cyclic(|weak| {
            let (vmo, registration_key) = volume
                .pager()
                .create_vmo(weak.clone(), node.size())
                .expect("Failed to create pager VMO");
            Self { volume, node, vmo, registration_key }
        });
        Ok(file)
    }

    pub fn fs(&self) -> &erofs::ErofsFilesystem {
        self.volume.fs()
    }

    pub fn node(&self) -> &FileNode {
        &self.node
    }

    pub fn vmo(&self) -> &zx::Vmo {
        &self.vmo
    }

    pub(crate) fn register_zero_children_wait(&self) -> Result<(), zx::Status> {
        self.vmo.wait_async(
            fasync::EHandle::local().port(),
            self.registration_key,
            zx::Signals::VMO_ZERO_CHILDREN,
            zx::WaitAsyncOpts::empty(),
        )
    }

    /// Instructs the pager to watch for the `VMO_ZERO_CHILDREN` signal.
    ///
    /// If the VMO is currently held weakly by the packet receiver, this method upgrades it to a
    /// `Strong` reference to prevent the file from being deallocated while clients have active
    /// mappings, and registers the signal wait on the VMO. Returns `Ok(true)` if a transition to
    /// `Strong` occurred.
    pub fn watch_for_zero_children(&self) -> Result<bool, zx::Status> {
        self.volume.pager().watch_for_zero_children(self.registration_key, &self.vmo)
    }
}

impl DirectoryEntry for ErofsFile {
    fn open_entry(self: Arc<Self>, request: OpenRequest<'_>) -> Result<(), zx::Status> {
        request.open_file(self)
    }
}

impl GetEntryInfo for ErofsFile {
    fn entry_info(&self) -> EntryInfo {
        EntryInfo::new(self.node.nid(), fio::DirentType::File)
    }
}

impl Node for ErofsFile {
    async fn get_attributes(
        &self,
        requested_attributes: fio::NodeAttributesQuery,
    ) -> Result<fio::NodeAttributes2, zx::Status> {
        storage_trace::duration!("storage", "ErofsFile::get_attributes", "nid" => self.node.nid());
        Ok(file_node_attributes(
            &self.volume,
            &self.node,
            requested_attributes,
            None,
            fio::Operations::GET_ATTRIBUTES | fio::Operations::READ_BYTES,
        ))
    }

    async fn list_extended_attributes(&self) -> Result<Vec<Vec<u8>>, zx::Status> {
        list_node_xattrs(&self.volume, &self.node)
    }

    async fn get_extended_attribute(&self, name: Vec<u8>) -> Result<Vec<u8>, zx::Status> {
        get_node_xattr(&self.volume, &self.node, &name)
    }
}

impl GetVmo for ErofsFile {
    const PAGER_ON_FIDL_EXECUTOR: bool = true;

    fn get_vmo(&self) -> &zx::Vmo {
        &self.vmo
    }
}

impl File for ErofsFile {
    fn readable(&self) -> bool {
        true
    }

    fn writable(&self) -> bool {
        false
    }

    fn executable(&self) -> bool {
        false
    }

    async fn open_file(&self, _options: &FileOptions) -> Result<(), zx::Status> {
        Ok(())
    }

    async fn truncate(&self, _length: u64) -> Result<(), zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    async fn get_size(&self) -> Result<u64, zx::Status> {
        Ok(self.node.size())
    }

    async fn update_attributes(
        &self,
        _attributes: fio::MutableNodeAttributes,
    ) -> Result<(), zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    async fn get_backing_memory(&self, flags: fio::VmoFlags) -> Result<zx::Vmo, zx::Status> {
        storage_trace::duration!(
            "storage",
            "ErofsFile::get_backing_memory",
            "nid" => self.node.nid()
        );
        let mut vmo_rights = vmo_flags_to_rights(flags)
            | zx::Rights::BASIC
            | zx::Rights::MAP
            | zx::Rights::GET_PROPERTY;

        let child_vmo = if flags.contains(fio::VmoFlags::PRIVATE_CLONE) {
            vmo_rights |= zx::Rights::SET_PROPERTY;
            let mut child_options = zx::VmoChildOptions::SNAPSHOT_AT_LEAST_ON_WRITE;
            if flags.contains(fio::VmoFlags::WRITE) {
                child_options |= zx::VmoChildOptions::RESIZABLE;
                vmo_rights |= zx::Rights::RESIZE;
            }
            self.vmo.create_child(child_options, 0, self.node.size())?
        } else {
            self.vmo.create_child(zx::VmoChildOptions::REFERENCE, 0, 0)?
        };

        let child_vmo = child_vmo.replace_handle(vmo_rights)?;

        let _ = self.watch_for_zero_children()?;

        Ok(child_vmo)
    }

    async fn sync(&self, _mode: SyncMode) -> Result<(), zx::Status> {
        Ok(())
    }
}

impl FileLike for ErofsFile {
    fn open(
        self: Arc<Self>,
        scope: ExecutionScope,
        options: FileOptions,
        object_request: ObjectRequestRef<'_>,
    ) -> Result<(), zx::Status> {
        let request = object_request.take();
        let scope_clone = scope.clone();
        let nid = self.node.nid();
        scope.spawn(
            request
                .handle_async(async move |object_request_ref| {
                    vfs::file::StreamIoConnection::create(
                        scope_clone,
                        self,
                        options,
                        object_request_ref,
                    )
                    .await
                })
                .trace(storage_trace::trace_future_args!(
                    "storage",
                    "ErofsFile::open",
                    "nid" => nid
                )),
        );
        Ok(())
    }
}

/// An implementation of an EROFS POSIX special file (FIFO, character/block device, or socket).
///
/// Served via [`FidlIoConnection`] without allocating a pager VMO or `zx::Stream`, and rejects
/// data and backing-memory operations with `NOT_SUPPORTED`.
pub(crate) struct ErofsSpecialFile {
    volume: Arc<ErofsVolume>,
    node: SpecialNode,
}

impl ErofsSpecialFile {
    /// Creates a new `ErofsSpecialFile` for `node`.
    pub(crate) fn new(volume: Arc<ErofsVolume>, node: SpecialNode) -> Arc<Self> {
        Arc::new(Self { volume, node })
    }
}

impl GetEntryInfo for ErofsSpecialFile {
    fn entry_info(&self) -> EntryInfo {
        EntryInfo::new(self.node.nid(), fio::DirentType::File)
    }
}

impl DirectoryEntry for ErofsSpecialFile {
    fn open_entry(self: Arc<Self>, request: OpenRequest<'_>) -> Result<(), zx::Status> {
        request.open_file(self)
    }
}

impl Node for ErofsSpecialFile {
    async fn get_attributes(
        &self,
        requested_attributes: fio::NodeAttributesQuery,
    ) -> Result<fio::NodeAttributes2, zx::Status> {
        storage_trace::duration!(
            "storage",
            "ErofsSpecialFile::get_attributes",
            "nid" => self.node.nid()
        );
        Ok(file_node_attributes(
            &self.volume,
            &self.node,
            requested_attributes,
            Some(self.node.rdev()),
            fio::Operations::GET_ATTRIBUTES,
        ))
    }

    async fn list_extended_attributes(&self) -> Result<Vec<Vec<u8>>, zx::Status> {
        list_node_xattrs(&self.volume, &self.node)
    }

    async fn get_extended_attribute(&self, name: Vec<u8>) -> Result<Vec<u8>, zx::Status> {
        get_node_xattr(&self.volume, &self.node, &name)
    }
}

impl File for ErofsSpecialFile {
    fn readable(&self) -> bool {
        // Required both because Starnix's `RemoteFs::lookup` opens nodes with `PERM_READABLE` and
        // because the Rust VFS gates `get_extended_attribute` and `list_extended_attributes` on
        // `Operations::READ_BYTES` (which requires `readable() == true`).
        true
    }

    fn writable(&self) -> bool {
        false
    }

    fn executable(&self) -> bool {
        false
    }

    async fn open_file(&self, _options: &FileOptions) -> Result<(), zx::Status> {
        Ok(())
    }

    async fn truncate(&self, _length: u64) -> Result<(), zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    async fn get_size(&self) -> Result<u64, zx::Status> {
        Ok(0)
    }

    async fn update_attributes(
        &self,
        _attributes: fio::MutableNodeAttributes,
    ) -> Result<(), zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    async fn get_backing_memory(&self, _flags: fio::VmoFlags) -> Result<zx::Vmo, zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    async fn sync(&self, _mode: SyncMode) -> Result<(), zx::Status> {
        Ok(())
    }
}

impl FileIo for ErofsSpecialFile {
    async fn read_at(&self, _offset: u64, _buffer: &mut [u8]) -> Result<u64, zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    async fn write_at(&self, _offset: u64, _content: &[u8]) -> Result<u64, zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }

    async fn append(&self, _content: &[u8]) -> Result<(u64, u64), zx::Status> {
        Err(zx::Status::NOT_SUPPORTED)
    }
}

impl FileLike for ErofsSpecialFile {
    fn open(
        self: Arc<Self>,
        scope: ExecutionScope,
        options: FileOptions,
        object_request: ObjectRequestRef<'_>,
    ) -> Result<(), zx::Status> {
        FidlIoConnection::create_sync(scope, self, options, object_request.take());
        Ok(())
    }
}

fn file_node_attributes(
    volume: &ErofsVolume,
    node: &NodeInner,
    requested_attributes: fio::NodeAttributesQuery,
    rdev: Option<u64>,
    abilities: fio::Operations,
) -> fio::NodeAttributes2 {
    let mtime = node.mtime_ns();
    let content_size = node.size();
    let storage_size = node.storage_size(volume.fs().block_size());
    vfs::attributes!(
        requested_attributes,
        Mutable {
            mode: node.mode() as u32,
            uid: node.uid(),
            gid: node.gid(),
            rdev: rdev,
            creation_time: mtime,
            modification_time: mtime,
            access_time: mtime,
            selinux_context: volume
                .fs()
                .get_xattr(node, fio::SELINUX_CONTEXT_NAME.as_bytes())
                .ok()
                .flatten()
                .map(|val| {
                    if val.len() <= fio::MAX_SELINUX_CONTEXT_ATTRIBUTE_LEN as usize {
                        fio::SelinuxContext::Data(val)
                    } else {
                        fio::SelinuxContext::UseExtendedAttributes(fio::EmptyStruct {})
                    }
                }),
        },
        Immutable {
            protocols: fio::NodeProtocolKinds::FILE,
            abilities: abilities,
            content_size: content_size,
            storage_size: storage_size,
            id: node.nid(),
            link_count: node.link_count() as u64,
            change_time: mtime,
        }
    )
}

fn list_node_xattrs(volume: &ErofsVolume, node: &NodeInner) -> Result<Vec<Vec<u8>>, zx::Status> {
    volume.fs().list_xattrs(node).map_err(|e| e.to_status())
}

fn get_node_xattr(
    volume: &ErofsVolume,
    node: &NodeInner,
    name: &[u8],
) -> Result<Vec<u8>, zx::Status> {
    volume.fs().get_xattr(node, name).map_err(|e| e.to_status())?.ok_or(zx::Status::NOT_FOUND)
}

/// Maps VMO flags to their respective rights.
fn vmo_flags_to_rights(vmo_flags: fio::VmoFlags) -> zx::Rights {
    let mut rights = zx::Rights::NONE;
    if vmo_flags.contains(fio::VmoFlags::READ) {
        rights |= zx::Rights::READ;
    }
    if vmo_flags.contains(fio::VmoFlags::WRITE) {
        rights |= zx::Rights::WRITE;
    }
    if vmo_flags.contains(fio::VmoFlags::EXECUTE) {
        rights |= zx::Rights::EXECUTE;
    }
    rights
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pager::ErofsPager;
    use erofs_serializer::{SerializerNode, SpecialNode, serialize};

    #[fuchsia::test]
    async fn test_special_file_rejects_writable_open() {
        let image = serialize(&[SerializerNode::Special(
            SpecialNode::char_dev("chr", 1, 3).permissions(0o660),
        )]);
        let backing_vmo = zx::Vmo::create(image.len() as u64).expect("create vmo");
        backing_vmo.write(&image, 0).expect("write vmo");

        let pager = Arc::new(ErofsPager::new().expect("ErofsPager::new"));
        let (root_client, root_server) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        // Serve the root with PERM_WRITABLE so open("chr", PERM_WRITABLE) reaches
        // `ErofsSpecialFile::writable()` rather than being rejected at the directory connection.
        ErofsVolume::serve(
            backing_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup vmo"),
            pager.clone(),
            fio::PERM_READABLE | fio::PERM_WRITABLE,
            root_server,
        )
        .expect("ErofsVolume::serve");

        let (file_proxy, file_server) = fidl::endpoints::create_proxy::<fio::FileMarker>();
        root_client
            .open(
                "chr",
                fio::Flags::PROTOCOL_FILE | fio::PERM_WRITABLE,
                &fio::Options::default(),
                file_server.into_channel().into(),
            )
            .expect("open FIDL call");
        match file_proxy.query().await {
            Err(fidl::Error::ClientChannelClosed {
                epitaph: fidl::Epitaph::Explicit(Err(zx::Status::ACCESS_DENIED)),
                ..
            }) => {}
            other => panic!("expected ACCESS_DENIED from writable open, got {other:?}"),
        }

        // Also verify `ErofsSpecialFile::writable()` directly via `vfs::file::serve`.
        let volume = Arc::new(ErofsVolume::new(backing_vmo, pager).expect("ErofsVolume::new"));
        let root_node = volume.fs().root_node();
        let erofs::Node::Special(special_node) =
            volume.fs().lookup(&root_node, "chr").expect("lookup").expect("chr exists")
        else {
            panic!("expected Node::Special");
        };
        assert!(!ErofsSpecialFile::new(volume.clone(), special_node.clone()).writable());
        let (direct_proxy, direct_server) = fidl::endpoints::create_proxy::<fio::FileMarker>();
        let scope = ExecutionScope::new();
        let flags = fio::Flags::PROTOCOL_FILE | fio::PERM_WRITABLE;
        let object_request =
            vfs::ObjectRequest::new(flags, &fio::Options::default(), direct_server.into_channel());
        object_request.handle(|req| {
            vfs::file::serve(ErofsSpecialFile::new(volume, special_node), scope, &flags, req)
        });
        match direct_proxy.query().await {
            Err(fidl::Error::ClientChannelClosed {
                epitaph: fidl::Epitaph::Explicit(Err(zx::Status::ACCESS_DENIED)),
                ..
            }) => {}
            other => panic!("expected ACCESS_DENIED from direct vfs::file::serve, got {other:?}"),
        }
    }
}
