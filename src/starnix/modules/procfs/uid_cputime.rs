// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use starnix_core::vfs::pseudo::simple_directory::SimpleDirectory;
use starnix_core::vfs::pseudo::stub_bytes_file::StubBytesFile;
use starnix_core::vfs::{FileSystemHandle, FsNodeHandle};
use starnix_logging::bug_ref;
use starnix_uapi::file_mode::mode;

pub fn uid_cputime_directory(fs: &FileSystemHandle) -> FsNodeHandle {
    let dir = SimpleDirectory::new();
    dir.edit(fs, |dir| {
        dir.entry(
            "remove_uid_range",
            StubBytesFile::new_node_read_only(bug_ref!("https://fxbug.dev/322894025"), b""),
            mode!(IFREG, 0o222),
        );
        dir.entry(
            "show_uid_stat",
            StubBytesFile::new_node_read_only(bug_ref!("https://fxbug.dev/322893886"), b""),
            mode!(IFREG, 0o444),
        );
    });
    dir.into_node(fs, 0o555)
}
