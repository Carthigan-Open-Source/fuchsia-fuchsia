// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::DirConnector;
use crate::dir_connector::DirConnectable;
use cm_types::{Name, RelativePath};
use fidl::endpoints::ServerEnd;
use fidl_fuchsia_io as fio;
use std::fmt;
use std::sync::Arc;
use vfs::directory::entry::{DirectoryEntry, EntryInfo, GetEntryInfo, OpenRequest};
use vfs::execution_scope::ExecutionScope;
use vfs::object_request::{ObjectRequest, ObjectRequestRef};
use vfs::remote::RemoteLike;

impl DirConnector {
    pub fn from_directory_entry(
        directory_entry: Arc<dyn DirectoryEntry>,
        flags: fio::Flags,
    ) -> Arc<Self> {
        assert_eq!(directory_entry.entry_info().type_(), fio::DirentType::Directory);
        DirConnector::new_sendable(DirectoryEntryDirConnector {
            directory_entry,
            scope: ExecutionScope::new(),
            flags,
        })
    }
}

struct DirectoryEntryDirConnector {
    directory_entry: Arc<dyn DirectoryEntry>,
    scope: ExecutionScope,
    flags: fio::Flags,
}

// We can't derive Debug on DirectoryEntryDirConnector because of `Arc<dyn DirectoryEntry>`
impl fmt::Debug for DirectoryEntryDirConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
        #[allow(dead_code)]
        #[derive(Debug)]
        struct DirectoryEntryDirConnector<'a> {
            scope: &'a ExecutionScope,
            flags: &'a fio::Flags,
        }
        fmt::Debug::fmt(&DirectoryEntryDirConnector { scope: &self.scope, flags: &self.flags }, f)
    }
}

impl DirConnectable for DirectoryEntryDirConnector {
    fn maximum_flags(&self) -> fio::Flags {
        self.flags
    }

    fn send(
        &self,
        channel: ServerEnd<fio::DirectoryMarker>,
        subdir: RelativePath,
        flags: Option<fio::Flags>,
    ) -> Result<(), ()> {
        let flags = flags.unwrap_or(self.flags);
        let mut object_request =
            ObjectRequest::new(flags, &fio::Options::default(), channel.into_channel());
        let path = vfs::path::Path::validate_and_split(format!("{}", subdir))
            .expect("relative path is invalid vfs path");
        let open_request = OpenRequest::new(self.scope.clone(), flags, path, &mut object_request);
        self.directory_entry.clone().open_entry(open_request).map_err(|_| ())
    }
}

pub struct DirConnectorDirectoryEntry {
    pub dir_connector: Arc<DirConnector>,
}

impl RemoteLike for DirConnectorDirectoryEntry {
    fn open(
        self: Arc<Self>,
        _scope: ExecutionScope,
        mut path: vfs::path::Path,
        flags: fio::Flags,
        object_request: ObjectRequestRef<'_>,
    ) -> Result<(), zx::Status> {
        let mut relative_path = RelativePath::dot();
        while let Some(segment) = path.next() {
            let name = Name::new(segment).map_err(|_e|
                // The VFS path isn't valid according to RelativePath.
                zx::Status::INVALID_ARGS)?;
            let success = relative_path.push(name);
            if !success {
                // The path is too long
                return Err(zx::Status::INVALID_ARGS);
            }
        }
        self.dir_connector
            .send(object_request.take().into_server_end(), relative_path, Some(flags))
            .map_err(|_| zx::Status::INTERNAL)
    }
}

impl DirectoryEntry for DirConnectorDirectoryEntry {
    fn open_entry(self: Arc<Self>, request: OpenRequest<'_>) -> Result<(), zx::Status> {
        request.open_remote(self)
    }
}

impl GetEntryInfo for DirConnectorDirectoryEntry {
    fn entry_info(&self) -> EntryInfo {
        EntryInfo::new(fio::INO_UNKNOWN, fio::DirentType::Directory)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CapabilityBound, Dictionary, WeakInstanceToken};
    use fuchsia_async as fasync;
    use fuchsia_sync::Mutex;
    use vfs::directory::entry::serve_directory;

    /// A directory that records the open requests that reach it. This stands in for a directory
    /// that a `DirConnector` forwards requests to over a connection with more rights than the
    /// `DirConnector` allows, such as component manager's connection to a component's outgoing
    /// directory.
    #[derive(Default)]
    struct RecordingDir {
        opens: Mutex<Vec<(String, fio::Flags)>>,
    }

    impl DirectoryEntry for RecordingDir {
        fn open_entry(self: Arc<Self>, request: OpenRequest<'_>) -> Result<(), zx::Status> {
            request.open_remote(self)
        }
    }

    impl GetEntryInfo for RecordingDir {
        fn entry_info(&self) -> EntryInfo {
            EntryInfo::new(fio::INO_UNKNOWN, fio::DirentType::Directory)
        }
    }

    impl RemoteLike for RecordingDir {
        fn open(
            self: Arc<Self>,
            _scope: ExecutionScope,
            path: vfs::path::Path,
            flags: fio::Flags,
            _object_request: ObjectRequestRef<'_>,
        ) -> Result<(), zx::Status> {
            self.opens.lock().push((path.as_ref().to_string(), flags));
            Ok(())
        }
    }

    /// Opens `path` in `dir` with `flags`, and waits for the server to close the new connection.
    async fn open_and_wait_for_close(dir: &fio::DirectoryProxy, path: &str, flags: fio::Flags) {
        let (client_end, server_end) = fidl::handle::Channel::create();
        dir.open(path, flags, &fio::Options::default(), server_end).unwrap();
        fasync::Channel::from_channel(client_end).on_closed().await.unwrap();
    }

    #[fuchsia::test]
    async fn create_and_truncate_require_rights() {
        let read_only_dir = Arc::new(RecordingDir::default());
        let read_write_dir = Arc::new(RecordingDir::default());
        let dict = Dictionary::new();
        let read_only =
            DirConnector::from_directory_entry(read_only_dir.clone(), fio::PERM_READABLE);
        assert!(dict.insert("read_only".parse().unwrap(), read_only.into()).is_none());
        let read_write = DirConnector::from_directory_entry(
            read_write_dir.clone(),
            fio::PERM_READABLE | fio::PERM_WRITABLE,
        );
        assert!(dict.insert("read_write".parse().unwrap(), read_write.into()).is_none());

        // Serve the dictionary with the flags that component manager uses for namespace entries
        // that are backed by dictionaries. The resulting connection may create objects, so it's up
        // to the `DirConnector`s to reject requests that they don't have the rights for.
        let scope = ExecutionScope::new();
        let dir = serve_directory(
            dict.try_into_directory_entry(scope.clone(), WeakInstanceToken::new_invalid()).unwrap(),
            &scope,
            fio::Flags::PROTOCOL_DIRECTORY
                | fio::PERM_READABLE
                | fio::Flags::PERM_INHERIT_WRITE
                | fio::Flags::PERM_INHERIT_EXECUTE,
        )
        .unwrap()
        .into_proxy();

        let create_flags = [
            fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MAYBE_CREATE,
            fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MUST_CREATE,
            fio::PERM_READABLE | fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::FLAG_MAYBE_CREATE,
            fio::PERM_READABLE
                | fio::Flags::PROTOCOL_FILE
                | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY,
        ];
        let open_flags = fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE;

        // Requests to create an object or to truncate a file aren't forwarded by the read-only
        // `DirConnector`, but requests to open an existing object are.
        for flags in
            create_flags.into_iter().chain([open_flags | fio::Flags::FILE_TRUNCATE, open_flags])
        {
            open_and_wait_for_close(&dir, "read_only/foo", flags).await;
        }
        assert_eq!(*read_only_dir.opens.lock(), vec![("foo".to_string(), open_flags)]);

        // The read-write `DirConnector` forwards requests to create an object or to truncate a
        // file.
        let read_write_flags: Vec<_> = create_flags
            .into_iter()
            .chain([open_flags | fio::Flags::PERM_WRITE_BYTES | fio::Flags::FILE_TRUNCATE])
            .collect();
        for flags in &read_write_flags {
            open_and_wait_for_close(&dir, "read_write/foo", *flags).await;
        }
        assert_eq!(
            *read_write_dir.opens.lock(),
            read_write_flags
                .into_iter()
                .map(|flags| ("foo".to_string(), flags))
                .collect::<Vec<_>>()
        );
    }
}
