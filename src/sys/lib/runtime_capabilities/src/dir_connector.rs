// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{CapabilityBound, DirReceiver};
use cm_types::RelativePath;
#[cfg(target_os = "fuchsia")]
use fidl::endpoints::ServerEnd;
#[cfg(target_os = "fuchsia")]
use fidl_fuchsia_io as fio;
#[cfg(not(target_os = "fuchsia"))]
use fidl_fuchsia_io_common as fio;
use futures::channel::mpsc;
use std::fmt::Debug;
use std::sync::Arc;
#[cfg(target_os = "fuchsia")]
use std::sync::LazyLock;

/// These are the flags which may always be set when opening something through a DirConnector. See
/// the comment on [`DirConnectable::maximum_flags`] for more information.
#[cfg(target_os = "fuchsia")]
static ALWAYS_ALLOWED_FLAGS: LazyLock<fio::Flags> = LazyLock::new(|| {
    fio::Flags::PROTOCOL_NODE
        | fio::Flags::PROTOCOL_DIRECTORY
        | fio::Flags::PROTOCOL_FILE
        | fio::Flags::PROTOCOL_SYMLINK
        | fio::Flags::FLAG_SEND_REPRESENTATION
        | fio::Flags::FILE_APPEND
});

/// These are the flags which create an object when opening something through a DirConnector. They
/// may only be set if the DirConnector's maximum flags contain `PERM_MODIFY_DIRECTORY`. See the
/// comment on [`DirConnectable::maximum_flags`] for more information.
#[cfg(target_os = "fuchsia")]
static CREATE_FLAGS: LazyLock<fio::Flags> = LazyLock::new(|| {
    fio::Flags::FLAG_MAYBE_CREATE
        | fio::Flags::FLAG_MUST_CREATE
        | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
});

/// Types that implement [`DirConnectable`] let the holder send directory channels
/// to them. Any `DirConnectable` should be wrapped in a [`DirConnector`].
pub trait DirConnectable: Send + Sync + Debug {
    /// Returns the maximum set of flags that may be passed to this DirConnectable. For example, to
    /// disallow calling `send` with write permissions, this function could return
    /// `fidl_fuchsia_io::PERM_READABLE`.
    ///
    /// The following flags are always permitted, regardless of the returned value:
    ///
    /// - `fidl_fuchsia_io::Flags::PROTOCOL_NODE`
    /// - `fidl_fuchsia_io::Flags::PROTOCOL_DIRECTORY`
    /// - `fidl_fuchsia_io::Flags::PROTOCOL_FILE`
    /// - `fidl_fuchsia_io::Flags::PROTOCOL_SYMLINK`
    /// - `fidl_fuchsia_io::Flags::FLAG_SEND_REPRESENTATION`
    /// - `fidl_fuchsia_io::Flags::FILE_APPEND`
    ///
    /// `fidl_fuchsia_io::Flags::PROTOCOL_SERVICE` is permitted only if the returned value contains
    /// `fidl_fuchsia_io::Flags::PERM_CONNECT`, or if `fidl_fuchsia_io::Flags::PROTOCOL_NODE` is
    /// also set in the flags passed to `send`.
    ///
    /// `fidl_fuchsia_io::Flags::FLAG_MAYBE_CREATE`, `fidl_fuchsia_io::Flags::FLAG_MUST_CREATE`, and
    /// `fidl_fuchsia_io::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY` are permitted only if the
    /// returned value contains `fidl_fuchsia_io::Flags::PERM_MODIFY_DIRECTORY`.
    ///
    /// `fidl_fuchsia_io::Flags::FILE_TRUNCATE` is permitted only if the returned value contains
    /// `fidl_fuchsia_io::Flags::PERM_WRITE_BYTES`.
    ///
    /// If the returned value does not contain the set of flags
    /// `fidl_fuchsia_io::INHERITED_WRITE_PERMISSIONS`, then
    /// `fidl_fuchsia_io::Flags::PERM_INHERIT_WRITE` will be stripped from any flags passed to
    /// `send` if it is set.
    ///
    /// If the returned value does not contain `fidl_fuchsia_io::Flags::PERM_EXECUTE`, then
    /// `fidl_fuchsia_io::Flags::PERM_INHERIT_EXECUTE` will be stripped from any flags passed to
    /// `send` if it is set.
    ///
    /// When `fidl_fuchsia_io::Flags::PROTOCOL_SERVICE` is the only protocol flag set,
    /// `PERM_INHERIT_WRITE` and `PERM_INHERIT_EXECUTE` are neither stripped nor permitted because
    /// `PROTOCOL_SERVICE` cannot be combined with other flags, so stripping them would turn an
    /// invalid service open into a valid one.
    fn maximum_flags(&self) -> fio::Flags;

    #[cfg(target_os = "fuchsia")]
    fn send(
        &self,
        dir: ServerEnd<fio::DirectoryMarker>,
        subdir: RelativePath,
        flags: Option<fio::Flags>,
    ) -> Result<(), ()>;
}

pub struct DirConnectorMessage {
    #[cfg(target_os = "fuchsia")]
    pub dir: ServerEnd<fio::DirectoryMarker>,
    pub subdir: RelativePath,
    pub flags: Option<fio::Flags>,
}

impl DirConnectable for mpsc::UnboundedSender<DirConnectorMessage> {
    /// An unbounded sender receiver channel does not restrict permissions on incoming directory
    /// connections. Returning full permissions allows callers (including VFS lookups that pass
    /// `PERM_READABLE`/`TRAVERSE`) to send directory requests without failing `DirConnector::send`
    /// permission validation.
    fn maximum_flags(&self) -> fio::Flags {
        fio::PERM_READABLE | fio::PERM_WRITABLE | fio::PERM_EXECUTABLE
    }

    #[cfg(target_os = "fuchsia")]
    fn send(
        &self,
        dir: ServerEnd<fio::DirectoryMarker>,
        subdir: RelativePath,
        flags: Option<fio::Flags>,
    ) -> Result<(), ()> {
        self.unbounded_send(DirConnectorMessage { dir, subdir, flags }).map_err(|_| ())
    }
}

/// A capability to obtain a channel to a [fuchsia.io/Directory]. As the name suggests, this is
/// similar to [Connector], except the channel type is always [fuchsia.io/Directory], and vfs
/// nodes that wrap this capability should have the `DIRECTORY` entry_type.
#[derive(Debug)]
pub struct DirConnector {
    inner: Box<dyn DirConnectable>,
}

impl CapabilityBound for DirConnector {
    fn debug_typename() -> &'static str {
        "DirConnector"
    }

    #[cfg(target_os = "fuchsia")]
    fn try_into_directory_entry(
        self: Arc<Self>,
        _scope: vfs::execution_scope::ExecutionScope,
        _token: Arc<crate::WeakInstanceToken>,
    ) -> Result<Arc<dyn vfs::directory::entry::DirectoryEntry>, crate::ConversionError> {
        Ok(Arc::new(crate::fidl::dir_connector::DirConnectorDirectoryEntry { dir_connector: self }))
    }
}

impl DirConnector {
    pub fn new() -> (DirReceiver, Arc<Self>) {
        let (sender, receiver) = mpsc::unbounded();
        let receiver = DirReceiver::new(receiver);
        let this = Self::new_sendable(sender);
        (receiver, this)
    }

    #[cfg(target_os = "fuchsia")]
    pub fn from_proxy(
        proxy: fio::DirectoryProxy,
        subdir: RelativePath,
        flags: fio::Flags,
    ) -> Arc<Self> {
        Self::new_sendable(DirectoryProxyForwarder { proxy, subdir, flags })
    }

    pub fn new_sendable(connector: impl DirConnectable + 'static) -> Arc<Self> {
        Arc::new(Self { inner: Box::new(connector) })
    }

    #[cfg(target_os = "fuchsia")]
    pub fn send(
        &self,
        dir: ServerEnd<fio::DirectoryMarker>,
        subdir: RelativePath,
        mut flags: Option<fio::Flags>,
    ) -> Result<(), ()> {
        if let Some(flags) = flags.as_mut() {
            let maximum_flags = self.inner.maximum_flags();
            let mut maximum_flags_and_always_allowed = maximum_flags | *ALWAYS_ALLOWED_FLAGS;
            // Strip optional POSIX inherit flags that the backing directory lacks, unless
            // `PROTOCOL_SERVICE` is the only protocol requested. `PROTOCOL_SERVICE` forbids
            // combining other flags, so stripping `PERM_INHERIT_*` on a service-only open would
            // turn an invalid request into a valid one. Multi-protocol opens (e.g.
            // `PROTOCOL_SERVICE | PROTOCOL_DIRECTORY`) are allowed for non-service targets, so
            // still strip rights whenever other protocols are present.
            if flags.intersection(fio::MASK_KNOWN_PROTOCOLS) != fio::Flags::PROTOCOL_SERVICE {
                if flags.contains(fio::Flags::PERM_INHERIT_WRITE) {
                    if !maximum_flags_and_always_allowed.contains(
                        fio::Flags::from_bits(fio::INHERITED_WRITE_PERMISSIONS.bits()).unwrap(),
                    ) {
                        flags.remove(fio::Flags::PERM_INHERIT_WRITE);
                    } else {
                        maximum_flags_and_always_allowed.insert(fio::Flags::PERM_INHERIT_WRITE);
                    }
                }
                if flags.contains(fio::Flags::PERM_INHERIT_EXECUTE) {
                    if !maximum_flags_and_always_allowed.contains(fio::Flags::PERM_EXECUTE) {
                        flags.remove(fio::Flags::PERM_INHERIT_EXECUTE);
                    } else {
                        maximum_flags_and_always_allowed.insert(fio::Flags::PERM_INHERIT_EXECUTE);
                    }
                }
            }
            // Connecting to a service requires `PERM_CONNECT`, unless `PROTOCOL_NODE` is also set
            // (which opens the underlying node rather than connecting to the service).
            if flags.contains(fio::Flags::PROTOCOL_SERVICE) {
                if flags.contains(fio::Flags::PROTOCOL_NODE)
                    || maximum_flags.contains(fio::Flags::PERM_CONNECT)
                {
                    maximum_flags_and_always_allowed.insert(fio::Flags::PROTOCOL_SERVICE);
                } else {
                    return Err(());
                }
            }
            // Creating an object requires `PERM_MODIFY_DIRECTORY`, and truncating a file requires
            // `PERM_WRITE_BYTES`. Servers check for `PERM_MODIFY_DIRECTORY` on the connection that
            // an open request is sent over rather than in the request's flags, and `self.inner`
            // may send requests over a connection with more rights than `maximum_flags` (such as
            // a connection to a component's outgoing directory), so these flags must be checked
            // here.
            if maximum_flags.contains(fio::Flags::PERM_MODIFY_DIRECTORY) {
                maximum_flags_and_always_allowed.insert(*CREATE_FLAGS);
            }
            if maximum_flags.contains(fio::Flags::PERM_WRITE_BYTES) {
                maximum_flags_and_always_allowed.insert(fio::Flags::FILE_TRUNCATE);
            }
            if !maximum_flags_and_always_allowed.contains(*flags) {
                // The caller has requested greater permissions than is allowed.
                return Err(());
            }
        }
        self.inner.send(dir, subdir, flags)
    }

    pub fn with_subdir(self: Arc<Self>, subdir: RelativePath) -> Arc<Self> {
        Self::new_sendable(DirConnectorSubdir { parent_dir_connector: self, subdir })
    }
}

impl DirConnectable for DirConnector {
    fn maximum_flags(&self) -> fio::Flags {
        self.inner.maximum_flags()
    }

    #[cfg(target_os = "fuchsia")]
    fn send(
        &self,
        channel: ServerEnd<fio::DirectoryMarker>,
        subdir: RelativePath,
        flags: Option<fio::Flags>,
    ) -> Result<(), ()> {
        self.inner.send(channel, subdir, flags)
    }
}

#[derive(Debug)]
struct DirConnectorSubdir {
    parent_dir_connector: Arc<DirConnector>,
    #[cfg_attr(not(target_os = "fuchsia"), allow(dead_code))]
    subdir: RelativePath,
}

impl DirConnectable for DirConnectorSubdir {
    fn maximum_flags(&self) -> fio::Flags {
        self.parent_dir_connector.maximum_flags()
    }

    #[cfg(target_os = "fuchsia")]
    fn send(
        &self,
        channel: ServerEnd<fio::DirectoryMarker>,
        subdir: RelativePath,
        flags: Option<fio::Flags>,
    ) -> Result<(), ()> {
        let mut combined_subdir = self.subdir.clone();
        let success = combined_subdir.extend(subdir);
        if !success {
            // subdir is too long
            return Err(());
        }
        self.parent_dir_connector.send(channel, combined_subdir, flags)
    }
}

#[cfg(target_os = "fuchsia")]
#[derive(Debug)]
struct DirectoryProxyForwarder {
    proxy: fio::DirectoryProxy,
    subdir: RelativePath,
    flags: fio::Flags,
}

#[cfg(target_os = "fuchsia")]
impl DirConnectable for DirectoryProxyForwarder {
    fn maximum_flags(&self) -> fio::Flags {
        self.flags
    }

    fn send(
        &self,
        server_end: ServerEnd<fio::DirectoryMarker>,
        subdir: RelativePath,
        flags: Option<fio::Flags>,
    ) -> Result<(), ()> {
        let flags = flags.unwrap_or(self.flags | fio::Flags::PROTOCOL_DIRECTORY);
        let mut combined_subdir = self.subdir.clone();
        let success = combined_subdir.extend(subdir);
        if !success {
            // The requested path is too long.
            return Err(());
        }
        self.proxy
            .open(
                &format!("{}", combined_subdir),
                flags,
                &fio::Options::default(),
                server_end.into_channel(),
            )
            .map_err(|_| ())
    }
}

#[cfg(all(test, target_os = "fuchsia"))]
mod tests {
    use super::*;
    use futures::StreamExt;

    // NOTE: sending-and-receiving tests are written in `receiver.rs`.

    #[fuchsia::test]
    async fn flags_check() {
        #[derive(Debug)]
        struct DirConnectableStruct {
            maximum_flags: fio::Flags,
            sender: mpsc::UnboundedSender<Option<fio::Flags>>,
        }
        impl DirConnectable for DirConnectableStruct {
            fn maximum_flags(&self) -> fio::Flags {
                self.maximum_flags
            }
            fn send(
                &self,
                _dir: ServerEnd<fio::DirectoryMarker>,
                _subdir: RelativePath,
                flags: Option<fio::Flags>,
            ) -> Result<(), ()> {
                self.sender.unbounded_send(flags).unwrap();
                Ok(())
            }
        }

        let (sender, mut receiver) = mpsc::unbounded();
        let dc1 = DirConnector::new_sendable(DirConnectableStruct {
            maximum_flags: fio::PERM_READABLE,
            sender: sender.clone(),
        });

        for (input_flags, expected_output_flags) in [
            (None, None),
            (Some(fio::PERM_READABLE), Some(fio::PERM_READABLE)),
            (
                Some(fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE),
                Some(fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE),
            ),
            (
                Some(fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FILE_APPEND),
                Some(fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FILE_APPEND),
            ),
            (Some(fio::Flags::PROTOCOL_SERVICE), Some(fio::Flags::PROTOCOL_SERVICE)),
            (
                Some(fio::Flags::PROTOCOL_NODE | fio::Flags::PROTOCOL_SERVICE),
                Some(fio::Flags::PROTOCOL_NODE | fio::Flags::PROTOCOL_SERVICE),
            ),
            (Some(fio::PERM_READABLE | fio::Flags::PERM_INHERIT_WRITE), Some(fio::PERM_READABLE)),
            (Some(fio::PERM_READABLE | fio::Flags::PERM_INHERIT_EXECUTE), Some(fio::PERM_READABLE)),
            (
                Some(
                    fio::Flags::PROTOCOL_SERVICE
                        | fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::PERM_INHERIT_WRITE,
                ),
                Some(fio::Flags::PROTOCOL_SERVICE | fio::Flags::PROTOCOL_DIRECTORY),
            ),
        ] {
            let (_client, server) = fidl::endpoints::create_endpoints::<fio::DirectoryMarker>();
            assert_eq!(
                Ok(()),
                dc1.send(server, RelativePath::dot(), input_flags),
                "failed to send input {input_flags:?}"
            );
            assert_eq!(expected_output_flags, receiver.next().await.unwrap());
        }

        let readable_without_connect = fio::PERM_READABLE.difference(fio::Flags::PERM_CONNECT);
        let dc_no_connect = DirConnector::new_sendable(DirConnectableStruct {
            maximum_flags: readable_without_connect,
            sender: sender.clone(),
        });
        for (input_flags, expected_output_flags) in [
            (
                Some(fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PERM_TRAVERSE),
                Some(fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PERM_TRAVERSE),
            ),
            (
                Some(fio::Flags::PROTOCOL_NODE | fio::Flags::PROTOCOL_SERVICE),
                Some(fio::Flags::PROTOCOL_NODE | fio::Flags::PROTOCOL_SERVICE),
            ),
        ] {
            let (_client, server) = fidl::endpoints::create_endpoints::<fio::DirectoryMarker>();
            assert_eq!(
                Ok(()),
                dc_no_connect.send(server, RelativePath::dot(), input_flags),
                "failed to send input {input_flags:?}"
            );
            assert_eq!(
                expected_output_flags,
                receiver.next().await.expect("expected forwarded flags")
            );
        }

        let dc2 = DirConnector::new_sendable(DirConnectableStruct {
            maximum_flags: fio::PERM_READABLE | fio::PERM_WRITABLE,
            sender: sender.clone(),
        });
        for (input_flags, expected_output_flags) in [
            (Some(fio::PERM_WRITABLE), Some(fio::PERM_WRITABLE)),
            (
                Some(fio::PERM_READABLE | fio::Flags::PERM_INHERIT_WRITE),
                Some(fio::PERM_READABLE | fio::Flags::PERM_INHERIT_WRITE),
            ),
            (Some(fio::PERM_READABLE | fio::Flags::PERM_INHERIT_EXECUTE), Some(fio::PERM_READABLE)),
            (
                Some(
                    fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MAYBE_CREATE,
                ),
                Some(
                    fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MAYBE_CREATE,
                ),
            ),
            (
                Some(
                    fio::PERM_READABLE
                        | fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::FLAG_MUST_CREATE,
                ),
                Some(
                    fio::PERM_READABLE
                        | fio::Flags::PROTOCOL_DIRECTORY
                        | fio::Flags::FLAG_MUST_CREATE,
                ),
            ),
            (
                Some(
                    fio::PERM_WRITABLE
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY,
                ),
                Some(
                    fio::PERM_WRITABLE
                        | fio::Flags::PROTOCOL_FILE
                        | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY,
                ),
            ),
            (
                Some(fio::PERM_WRITABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FILE_TRUNCATE),
                Some(fio::PERM_WRITABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FILE_TRUNCATE),
            ),
        ] {
            let (_client, server) = fidl::endpoints::create_endpoints::<fio::DirectoryMarker>();
            assert_eq!(
                Ok(()),
                dc2.send(server, RelativePath::dot(), input_flags),
                "failed to send input {input_flags:?}"
            );
            assert_eq!(expected_output_flags, receiver.next().await.unwrap());
        }

        let dc3 = DirConnector::new_sendable(DirConnectableStruct {
            maximum_flags: fio::PERM_READABLE | fio::PERM_EXECUTABLE,
            sender: sender.clone(),
        });
        for (input_flags, expected_output_flags) in [
            (Some(fio::PERM_EXECUTABLE), Some(fio::PERM_EXECUTABLE)),
            (Some(fio::PERM_READABLE | fio::Flags::PERM_INHERIT_WRITE), Some(fio::PERM_READABLE)),
            (
                Some(fio::PERM_READABLE | fio::Flags::PERM_INHERIT_EXECUTE),
                Some(fio::PERM_READABLE | fio::Flags::PERM_INHERIT_EXECUTE),
            ),
        ] {
            let (_client, server) = fidl::endpoints::create_endpoints::<fio::DirectoryMarker>();
            assert_eq!(
                Ok(()),
                dc3.send(server, RelativePath::dot(), input_flags),
                "failed to send input {input_flags:?}"
            );
            assert_eq!(expected_output_flags, receiver.next().await.unwrap());
        }

        // `PERM_MODIFY_DIRECTORY` is sufficient to create an object, and `PERM_WRITE_BYTES` is
        // sufficient to truncate a file.
        for (maximum_flags, input_flags) in [
            (
                fio::PERM_READABLE | fio::Flags::PERM_MODIFY_DIRECTORY,
                fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MAYBE_CREATE,
            ),
            (
                fio::PERM_READABLE | fio::Flags::PERM_WRITE_BYTES,
                fio::PERM_READABLE
                    | fio::Flags::PERM_WRITE_BYTES
                    | fio::Flags::PROTOCOL_FILE
                    | fio::Flags::FILE_TRUNCATE,
            ),
        ] {
            let dc = DirConnector::new_sendable(DirConnectableStruct {
                maximum_flags,
                sender: sender.clone(),
            });
            let (_client, server) = fidl::endpoints::create_endpoints::<fio::DirectoryMarker>();
            assert_eq!(
                Ok(()),
                dc.send(server, RelativePath::dot(), Some(input_flags)),
                "failed to send input {input_flags:?}"
            );
            assert_eq!(Some(input_flags), receiver.next().await.unwrap());
        }

        for (maximum_flags, input_flags) in [
            (fio::PERM_READABLE, fio::PERM_READABLE | fio::PERM_EXECUTABLE),
            (fio::PERM_READABLE | fio::PERM_WRITABLE, fio::PERM_EXECUTABLE),
            (fio::PERM_READABLE | fio::PERM_EXECUTABLE, fio::PERM_WRITABLE),
            (readable_without_connect, fio::Flags::PROTOCOL_SERVICE),
            (
                readable_without_connect,
                fio::Flags::PROTOCOL_SERVICE | fio::Flags::PROTOCOL_DIRECTORY,
            ),
            (fio::PERM_READABLE, fio::Flags::PROTOCOL_SERVICE | fio::Flags::PERM_INHERIT_WRITE),
            (fio::PERM_READABLE, fio::Flags::PROTOCOL_SERVICE | fio::Flags::PERM_INHERIT_EXECUTE),
            (
                fio::PERM_READABLE | fio::PERM_WRITABLE,
                fio::Flags::PROTOCOL_SERVICE | fio::Flags::PERM_INHERIT_WRITE,
            ),
            (
                fio::PERM_READABLE | fio::PERM_EXECUTABLE,
                fio::Flags::PROTOCOL_SERVICE | fio::Flags::PERM_INHERIT_EXECUTE,
            ),
            (
                fio::PERM_READABLE,
                fio::Flags::PROTOCOL_SERVICE | fio::Flags::from_bits_retain(1 << 63),
            ),
            // Creating an object requires `PERM_MODIFY_DIRECTORY`.
            (
                fio::PERM_READABLE,
                fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MAYBE_CREATE,
            ),
            (
                fio::PERM_READABLE,
                fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MUST_CREATE,
            ),
            (
                fio::PERM_READABLE,
                fio::PERM_READABLE | fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::FLAG_MAYBE_CREATE,
            ),
            (
                fio::PERM_READABLE,
                fio::PERM_READABLE
                    | fio::Flags::PROTOCOL_FILE
                    | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY,
            ),
            (
                fio::PERM_READABLE,
                fio::PERM_READABLE
                    | fio::Flags::PERM_INHERIT_WRITE
                    | fio::Flags::PROTOCOL_FILE
                    | fio::Flags::FLAG_MAYBE_CREATE,
            ),
            (
                fio::PERM_READABLE | fio::Flags::PERM_INHERIT_WRITE,
                fio::PERM_READABLE
                    | fio::Flags::PERM_INHERIT_WRITE
                    | fio::Flags::PROTOCOL_FILE
                    | fio::Flags::FLAG_MAYBE_CREATE,
            ),
            (
                fio::PERM_READABLE | fio::PERM_EXECUTABLE,
                fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MAYBE_CREATE,
            ),
            (
                fio::PERM_READABLE | fio::Flags::PERM_WRITE_BYTES,
                fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MAYBE_CREATE,
            ),
            // Truncating a file requires `PERM_WRITE_BYTES`.
            (
                fio::PERM_READABLE,
                fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FILE_TRUNCATE,
            ),
            (
                fio::PERM_READABLE | fio::PERM_EXECUTABLE,
                fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FILE_TRUNCATE,
            ),
            (
                fio::PERM_READABLE | fio::Flags::PERM_MODIFY_DIRECTORY,
                fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FILE_TRUNCATE,
            ),
        ] {
            let dc = DirConnector::new_sendable(DirConnectableStruct {
                maximum_flags,
                sender: sender.clone(),
            });
            let (_client, server) = fidl::endpoints::create_endpoints::<fio::DirectoryMarker>();
            assert_eq!(
                Err(()),
                dc.send(server, RelativePath::dot(), Some(input_flags)),
                "unexpectedly succeeded at sending input {input_flags:?}"
            );
        }
    }
}
