// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Canonical Fuchsia VFS relative path validation and channel rights checks.

use fidl_fuchsia_io::{MAX_NAME_LENGTH, MAX_PATH_LENGTH};
use vx_core::str::is_valid_utf8;
use vx_zx::{ObjectType, Rights};

/// Validate that `path` is a strict Fuchsia canonical relative path:
/// - `1 <= path.len() <= fidl_fuchsia_io::MAX_PATH_LENGTH`
/// - valid RFC-3629 UTF-8 (`vx_core::str::is_valid_utf8`)
/// - no leading `'/'`, no trailing `'/'`, no empty (`"//"`) segments
/// - no NUL (`0x00`) bytes
/// - no `"."` or `".."` segments
/// - every `'/'`-separated segment has length `1..=fidl_fuchsia_io::MAX_NAME_LENGTH`
#[curry::verified]
pub fn is_valid_canonical_path(path: &[u8]) -> bool {
    let len = path.len();
    if len == 0 || len > MAX_PATH_LENGTH as usize {
        return false;
    }

    let mut seg_len: usize = 0;
    let mut seg_dots: usize = 0;

    for &b in path {
        if b == 0 {
            return false;
        }
        if b == b'/' {
            // Rejects leading '/', adjacent "//", "." and "..".
            if seg_len == 0 || (seg_len <= 2 && seg_dots == seg_len) {
                return false;
            }
            seg_len = 0;
            seg_dots = 0;
        } else {
            seg_len += 1;
            if seg_len > MAX_NAME_LENGTH as usize {
                return false;
            }
            if b == b'.' {
                seg_dots += 1;
            }
        }
    }

    // Rejects trailing '/' and trailing "." / ".." segment.
    if seg_len == 0 || (seg_len <= 2 && seg_dots == seg_len) {
        return false;
    }

    is_valid_utf8(path)
}

/// Check that a transferred Zircon handle has object type [`ObjectType::CHANNEL`]
/// and possesses every required right bit in `required_rights`.
#[curry::verified]
pub fn check_channel_rights(obj_type: ObjectType, rights: Rights, required_rights: Rights) -> bool {
    obj_type == ObjectType::CHANNEL && rights.contains(required_rights)
}
