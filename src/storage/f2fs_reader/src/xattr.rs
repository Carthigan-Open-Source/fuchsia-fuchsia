// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use anyhow::{Error, anyhow, ensure};
use enumn::N;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Ref, Unaligned};

pub const XATTR_MAGIC: u32 = 0xF2F52011;
/// Default number of 4-byte `i_addr` slots reserved for inline xattrs when
/// `FEATURE_FLEXIBLE_INLINE_XATTR` is not enabled (`DEFAULT_INLINE_XATTR_ADDRS` in Linux).
pub const DEFAULT_INLINE_XATTR_ADDRS: usize = 50;
/// Default byte size reserved for inline xattrs (`DEFAULT_INLINE_XATTR_ADDRS * 4`).
pub const DEFAULT_INLINE_XATTR_SIZE: usize = DEFAULT_INLINE_XATTR_ADDRS * 4;

#[repr(C, packed)]
#[derive(Copy, Clone, Debug, Immutable, KnownLayout, FromBytes, IntoBytes, Unaligned)]
pub struct XattrHeader {
    pub magic: u32, // XATTR_MAGIC
    pub ref_count: u32,
    _reserved: [u32; 4],
}

/// xattr have an attached 'index' that serves as a namespace/purpose.
#[derive(Copy, Clone, Debug, Eq, PartialEq, N)]
#[repr(u8)]
pub enum Index {
    Unused0 = 0,
    User = 1,
    PosixAclAccess = 2,
    PosixAclDefault = 3,
    Trusted = 4,
    Lustre = 5,
    Security = 6,
    IndexAdvise = 7,
    Unused8 = 8,
    Encryption = 9,
    Unused10 = 10,
    Verity = 11,
}

#[repr(C, packed)]
#[derive(Copy, Clone, Debug, Immutable, KnownLayout, FromBytes, IntoBytes, Unaligned)]
struct RawXattrEntry {
    name_index: u8,
    // Length in bytes of name.
    name_len: u8,
    // Length in bytes of value.
    value_size: u16,
    // Note: name follows, then value.
    // Struct should be padded to u32. i.e. (padding_len + name_len + value_len) % 4 = 0
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct XattrEntry {
    // Index dictates use. 1 -> user, 6 -> security, 9 -> encryption, 11 -> verity...
    pub index: Index,
    pub name: Box<[u8]>,
    pub value: Box<[u8]>,
}

/// Returns all xattr for this inode as a set of key/value pairs.
/// Requires another read to look up the xattr node.
pub fn decode_xattr(raw_data: &[u8]) -> Result<Vec<XattrEntry>, Error> {
    if raw_data.is_empty() {
        return Ok(vec![]);
    }
    let (header, mut rest): (Ref<_, XattrHeader>, _) =
        Ref::from_prefix(raw_data).map_err(|_| anyhow!("xattr too small"))?;
    if header.magic != XATTR_MAGIC {
        return Ok(vec![]);
    }

    let mut entries = Vec::new();
    while rest.len() >= std::mem::size_of::<RawXattrEntry>() {
        let (entry, remainder): (Ref<_, RawXattrEntry>, _) = Ref::from_prefix(rest).unwrap();
        rest = remainder;
        if entry.name_index > 0 {
            let index =
                Index::n(entry.name_index).ok_or_else(|| anyhow!("Unexpected xattr index"))?;
            let name_len = entry.name_len as usize;
            let value_len = entry.value_size as usize;
            let entry_len = (name_len + value_len).next_multiple_of(4);
            ensure!(entry_len <= rest.len(), "invalid name_len/value_size in xattr");

            let name = rest[..name_len].to_owned().into_boxed_slice();
            let value = rest[name_len..name_len + value_len].to_owned().into_boxed_slice();
            rest = &rest[entry_len..];
            entries.push(XattrEntry { index, name, value });
        } else {
            break;
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_xattrs(entries: &[(Index, &[u8], &[u8])]) -> Vec<u8> {
        let mut raw = Vec::new();
        let header = XattrHeader { magic: XATTR_MAGIC, ref_count: 1, _reserved: [0; 4] };
        raw.extend_from_slice(header.as_bytes());
        for &(index, name, value) in entries {
            let raw_entry = RawXattrEntry {
                name_index: index as u8,
                name_len: name.len().try_into().unwrap(),
                value_size: value.len().try_into().unwrap(),
            };
            raw.extend_from_slice(raw_entry.as_bytes());
            raw.extend_from_slice(name);
            raw.extend_from_slice(value);
            raw.resize(raw.len().next_multiple_of(4), 0);
        }
        // End-of-entries marker (`name_index == 0`).
        raw.extend_from_slice(&[0u8; std::mem::size_of::<RawXattrEntry>()]);
        raw
    }

    #[test]
    fn test_decode_empty_and_invalid_magic() {
        assert_eq!(decode_xattr(&[]).unwrap(), vec![]);
        assert!(decode_xattr(&[0u8; 4]).is_err());

        let bad_header = XattrHeader { magic: 0xdeadbeef, ref_count: 1, _reserved: [0; 4] };
        assert_eq!(decode_xattr(bad_header.as_bytes()).unwrap(), vec![]);
    }

    #[test]
    fn test_decode_security_and_user_xattrs_with_padding() {
        let selinux_label = b"u:object_r:system_data_file:s0\0";
        let sehash = [0xabu8; 20];
        let large_value = vec![b'x'; 300];
        let entries: &[(Index, &[u8], &[u8])] = &[
            (Index::Security, b"selinux", selinux_label),
            (Index::Security, b"sehash", &sehash),
            (Index::User, b"p1", b"a"),
            (Index::User, b"p2", b"ab"),
            (Index::User, b"p3", b"abc"),
            (Index::User, b"p4", b"abcd"),
            (Index::User, b"large", &large_value),
        ];

        let decoded = decode_xattr(&encode_xattrs(entries)).expect("decode_xattr");
        let expected: Vec<XattrEntry> = entries
            .iter()
            .map(|&(index, name, value)| XattrEntry {
                index,
                name: name.into(),
                value: value.into(),
            })
            .collect();
        assert_eq!(decoded, expected);
    }

    #[test]
    fn test_decode_truncated_padding_returns_error() {
        let mut raw = Vec::new();
        let header = XattrHeader { magic: XATTR_MAGIC, ref_count: 1, _reserved: [0; 4] };
        raw.extend_from_slice(header.as_bytes());
        // name_len(1) + value_size(1) = 2 bytes, requiring 2 bytes of padding; omit the padding.
        let entry = RawXattrEntry { name_index: Index::User as u8, name_len: 1, value_size: 1 };
        raw.extend_from_slice(entry.as_bytes());
        raw.extend_from_slice(b"av");
        assert!(decode_xattr(&raw).is_err());
    }
}
