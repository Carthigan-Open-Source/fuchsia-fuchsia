// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! POSIX.1e Access Control Lists (`system.posix_acl_access` and `system.posix_acl_default`).
//!
//! Implements the Linux v2 binary extended attribute format (`posix_acl_xattr_header` /
//! `posix_acl_xattr_entry` from `<linux/posix_acl_xattr.h>`) and POSIX.1e ACL operations
//! (see `acl(5)`).

use linux_uapi::{
    ACL_EXECUTE, ACL_GROUP, ACL_GROUP_OBJ, ACL_MASK, ACL_OTHER, ACL_READ, ACL_UNDEFINED_ID,
    ACL_USER, ACL_USER_OBJ, ACL_WRITE, POSIX_ACL_XATTR_VERSION, posix_acl_xattr_entry,
    posix_acl_xattr_header,
};
use starnix_uapi::auth::{Credentials, FsCred};
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::{Access, FileMode};
use starnix_uapi::{errno, error, gid_t, uid_t};
use zerocopy::{FromBytes, IntoBytes};

const UNDEFINED_ID: u32 = ACL_UNDEFINED_ID as u32;

// Assert that `Access` bit positions match Linux `ACL_*` wire bits for direct conversion.
const _: () = {
    assert!(Access::READ.bits() as u32 == ACL_READ);
    assert!(Access::WRITE.bits() as u32 == ACL_WRITE);
    assert!(Access::EXEC.bits() as u32 == ACL_EXECUTE);
    assert!(Access::ACCESS_MASK.bits() as u32 == ACL_READ | ACL_WRITE | ACL_EXECUTE);
};

/// Tag identifying the subject class of a POSIX.1e ACL entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PosixAclTag {
    /// Owning user (`ACL_USER_OBJ`), mapped to the mode user bits (unmasked).
    UserObj,
    /// Named user (`ACL_USER`), restricted by `Mask`.
    User(uid_t),
    /// Owning group (`ACL_GROUP_OBJ`), mapped to the mode group bits when no `Mask` is present,
    /// otherwise restricted by `Mask`.
    GroupObj,
    /// Named group (`ACL_GROUP`), restricted by `Mask`.
    Group(gid_t),
    /// Upper bound (`ACL_MASK`) on permissions granted by any `User`, `GroupObj`, or `Group`
    /// entry; mapped to the mode group bits when present.
    Mask,
    /// All other callers (`ACL_OTHER`), mapped to the mode other bits (unmasked).
    Other,
}

/// A single POSIX.1e ACL entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PosixAclEntry {
    pub tag: PosixAclTag,
    pub perm: Access,
}

/// Validated POSIX.1e Access Control List in canonical tag order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PosixAcl {
    entries: Box<[PosixAclEntry]>,
}

/// Decoded Linux v2 POSIX ACL wire payload that has passed framing, version, and tag decoding
/// ([`PosixAcl::decode_xattr`]) but has not yet undergone semantic POSIX.1e validation
/// ([`UnvalidatedPosixAcl::validate`]).
///
/// Separating wire decoding from semantic validation lets `setxattr(2)` match Linux's error
/// precedence: wire errors (`EINVAL` for malformed framing, unknown tags, or `ACL_UNDEFINED_ID`
/// on named entries; `ENOTSUP` for unsupported versions) precede filesystem support (`ENOTSUP`),
/// non-directory default checks (`EACCES`), and ownership checks (`EPERM`), while semantic ACL
/// validation (`EINVAL` for invalid permission bits, missing/duplicate/out-of-order tags, or
/// missing `Mask`) runs after ownership checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct UnvalidatedPosixAcl<'a> {
    raw_entries: &'a [u8],
}

fn decode_xattr_tag(raw: &posix_acl_xattr_entry) -> Result<PosixAclTag, Errno> {
    let id = u32::from_le(raw.e_id);
    match u32::from(u16::from_le(raw.e_tag)) {
        ACL_USER_OBJ => Ok(PosixAclTag::UserObj),
        ACL_USER if id != UNDEFINED_ID => Ok(PosixAclTag::User(id)),
        ACL_GROUP_OBJ => Ok(PosixAclTag::GroupObj),
        ACL_GROUP if id != UNDEFINED_ID => Ok(PosixAclTag::Group(id)),
        ACL_MASK => Ok(PosixAclTag::Mask),
        ACL_OTHER => Ok(PosixAclTag::Other),
        _ => error!(EINVAL),
    }
}

impl UnvalidatedPosixAcl<'_> {
    /// Validates permission bits and canonical POSIX.1e tag grammar, returning a [`PosixAcl`].
    pub(super) fn validate(self) -> Result<PosixAcl, Errno> {
        let entry_size = std::mem::size_of::<posix_acl_xattr_entry>();
        let mut entries = Vec::with_capacity(self.raw_entries.len() / entry_size);
        for chunk in self.raw_entries.chunks_exact(entry_size) {
            let raw = posix_acl_xattr_entry::read_from_bytes(chunk).map_err(|_| errno!(EINVAL))?;
            let perm = Access::try_from(u32::from(u16::from_le(raw.e_perm)))?;
            let tag = decode_xattr_tag(&raw)?;
            entries.push(PosixAclEntry { tag, perm });
        }
        PosixAcl::new(entries)
    }
}

/// Result of inheriting a parent directory's default ACL onto a newly created child node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InheritedAcl {
    /// Creation `mode` with its `0o777` permission bits intersected with the inherited ACL's
    /// `UserObj`, `Mask` (or `GroupObj` when no `Mask` is present), and `Other` bits (preserving
    /// file type and special bits).
    pub mode: FileMode,
    /// Access ACL to store on the child node, or `None` when the derived access ACL is minimal
    /// and fully represented by `mode`.
    pub access: Option<PosixAcl>,
    /// Default ACL to store on the child node (`Some` for directories, `None` for
    /// non-directories).
    pub default: Option<PosixAcl>,
}

impl PosixAcl {
    /// Constructs a validated `PosixAcl` from entries in canonical tag order
    /// (`UserObj -> User* -> GroupObj -> Group* -> Mask? -> Other`).
    ///
    /// Returns `EINVAL` for permissions outside `0o7`, named `User`/`Group` entries with
    /// `ACL_UNDEFINED_ID`, out-of-order or duplicate singleton tags, missing required entries
    /// (`UserObj`, `GroupObj`, `Other`), or an omitted `Mask` when any named `User` or `Group`
    /// entry is present.
    pub fn new(entries: Vec<PosixAclEntry>) -> Result<Self, Errno> {
        validate_entries(&entries)?;
        Ok(Self { entries: entries.into_boxed_slice() })
    }

    /// Constructs a minimal 3-entry ACL (`UserObj`, `GroupObj`, `Other`) from `mode`'s `0o777`
    /// permission bits.
    pub fn from_mode(mode: FileMode) -> Self {
        Self {
            entries: Box::from([
                PosixAclEntry { tag: PosixAclTag::UserObj, perm: mode.user_access() },
                PosixAclEntry { tag: PosixAclTag::GroupObj, perm: mode.group_access() },
                PosixAclEntry { tag: PosixAclTag::Other, perm: mode.other_access() },
            ]),
        }
    }

    /// Decodes a Linux v2 POSIX ACL extended attribute wire payload without performing semantic
    /// validation (permission bit range, canonical tag ordering, duplicate tags, or required
    /// `UserObj`/`GroupObj`/`Mask`/`Other` entries).
    ///
    /// - Returns `Ok(None)` for an empty payload (`bytes.is_empty()`) or a header-only v2 payload
    ///   (0 entries, representing an empty ACL).
    /// - Returns `ENOTSUP` for unsupported versions.
    /// - Returns `EINVAL` for truncated headers, non-multiple-of-8 entry sections, unknown entry
    ///   tags, or `ACL_UNDEFINED_ID` on named `ACL_USER`/`ACL_GROUP` entries.
    pub(super) fn decode_xattr<'a>(
        bytes: &'a [u8],
    ) -> Result<Option<UnvalidatedPosixAcl<'a>>, Errno> {
        if bytes.is_empty() {
            return Ok(None);
        }
        let (header, rest) =
            posix_acl_xattr_header::read_from_prefix(bytes).map_err(|_| errno!(EINVAL))?;
        if u32::from_le(header.a_version) != POSIX_ACL_XATTR_VERSION {
            return error!(ENOTSUP);
        }
        if rest.is_empty() {
            return Ok(None);
        }
        let entry_size = std::mem::size_of::<posix_acl_xattr_entry>();
        if rest.len() % entry_size != 0 {
            return error!(EINVAL);
        }

        for chunk in rest.chunks_exact(entry_size) {
            let raw = posix_acl_xattr_entry::read_from_bytes(chunk).map_err(|_| errno!(EINVAL))?;
            let _ = decode_xattr_tag(&raw)?;
        }

        Ok(Some(UnvalidatedPosixAcl { raw_entries: rest }))
    }

    /// Parses and validates a Linux v2 POSIX ACL extended attribute payload.
    ///
    /// - Returns `Ok(None)` for an empty payload (`bytes.is_empty()`) or a header-only v2 payload
    ///   (0 entries, representing an empty ACL).
    /// - Returns `ENOTSUP` for unsupported versions.
    /// - Returns `EINVAL` for malformed buffer lengths, invalid tags/permissions/IDs, out-of-order
    ///   tags, or missing required entries (`UserObj`, `GroupObj`, `Mask`, `Other`).
    pub fn from_xattr(bytes: &[u8]) -> Result<Option<Self>, Errno> {
        Self::decode_xattr(bytes)?.map(UnvalidatedPosixAcl::validate).transpose()
    }

    /// Returns the serialized byte length of this ACL in the Linux v2 binary xattr format.
    pub fn xattr_size(&self) -> usize {
        std::mem::size_of::<posix_acl_xattr_header>()
            + self.entries.len() * std::mem::size_of::<posix_acl_xattr_entry>()
    }

    /// Serializes this ACL to the Linux v2 little-endian binary xattr format.
    pub fn to_xattr(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.xattr_size());
        let header = posix_acl_xattr_header { a_version: POSIX_ACL_XATTR_VERSION.to_le() };
        out.extend_from_slice(header.as_bytes());
        for entry in &*self.entries {
            let (tag, id) = match entry.tag {
                PosixAclTag::UserObj => (ACL_USER_OBJ, UNDEFINED_ID),
                PosixAclTag::User(uid) => (ACL_USER, uid),
                PosixAclTag::GroupObj => (ACL_GROUP_OBJ, UNDEFINED_ID),
                PosixAclTag::Group(gid) => (ACL_GROUP, gid),
                PosixAclTag::Mask => (ACL_MASK, UNDEFINED_ID),
                PosixAclTag::Other => (ACL_OTHER, UNDEFINED_ID),
            };
            let raw = posix_acl_xattr_entry {
                e_tag: (tag as u16).to_le(),
                e_perm: u16::from(entry.perm.bits()).to_le(),
                e_id: id.to_le(),
            };
            out.extend_from_slice(raw.as_bytes());
        }
        out
    }

    /// Returns the validated entries in canonical tag order.
    pub fn entries(&self) -> &[PosixAclEntry] {
        &self.entries
    }

    /// Returns `true` if this ACL is equivalent to base Unix mode bits (`UserObj`, `GroupObj`,
    /// `Other` only, with no `User`, `Group`, or `Mask` entries).
    pub fn is_minimal(&self) -> bool {
        // Validation guarantees `len >= 3` with `len == 3` iff `[UserObj, GroupObj, Other]`.
        self.entries.len() == 3
    }

    /// Computes the file mode corresponding to applying this ACL onto `current_mode`.
    ///
    /// Replaces only `0o777` permission bits of `current_mode` (preserving file type and
    /// `ISUID`/`ISGID`/`ISVTX`): user bits from `UserObj`, group bits from `Mask` if present else
    /// `GroupObj`, and other bits from `Other`. Callers remain responsible for clearing `ISGID`
    /// when the task cannot retain setgid.
    pub fn apply_to_mode(&self, current_mode: FileMode) -> FileMode {
        (current_mode & !FileMode::ALLOW_ALL)
            | self.user_obj().user_mode()
            | self.group_mode_perm().group_mode()
            | self.other().other_mode()
    }

    /// Updates this access ACL in place to reflect `chmod(new_mode)`.
    ///
    /// Updates `UserObj` from user bits, `Mask` (if present, leaving `GroupObj` intact) or
    /// `GroupObj` (if no `Mask`) from group bits, and `Other` from other bits.
    pub fn chmod(&mut self, new_mode: FileMode) {
        let len = self.entries.len();
        debug_assert_eq!(self.entries[0].tag, PosixAclTag::UserObj);
        debug_assert_eq!(
            self.entries[len - 2].tag,
            if len == 3 { PosixAclTag::GroupObj } else { PosixAclTag::Mask }
        );
        debug_assert_eq!(self.entries[len - 1].tag, PosixAclTag::Other);
        self.entries[0].perm = new_mode.user_access();
        self.entries[len - 2].perm = new_mode.group_access();
        self.entries[len - 1].perm = new_mode.other_access();
    }

    /// Computes child creation permissions and inherited ACLs from this parent directory's default
    /// ACL and the caller's unmasked creation `mode` (which must carry a valid non-symlink file
    /// type `IFMT`). See [`InheritedAcl`] for the semantics of each returned field.
    pub fn inherit_for_child(&self, mode: FileMode) -> InheritedAcl {
        debug_assert!(!matches!(mode.fmt(), FileMode::EMPTY | FileMode::IFLNK));
        let child_mode = mode & self.apply_to_mode(mode);

        let access = (!self.is_minimal()).then(|| {
            let mut access_acl = self.clone();
            access_acl.chmod(child_mode);
            access_acl
        });
        let default = mode.is_dir().then(|| self.clone());

        InheritedAcl { mode: child_mode, access, default }
    }

    /// Evaluates discretionary access for `creds` against a node owned by `node_owner` using this
    /// access ACL per POSIX.1e `acl(5)`:
    /// 1. If `creds.fsuid == node_owner.uid`, check `UserObj` (unmasked); result is terminal.
    /// 2. If a named `User(uid)` matches `creds.fsuid`, check `perm & Mask`; result is terminal.
    /// 3. Check `GroupObj` (if `creds.is_in_fs_group(node_owner.gid)`) and every matching named
    ///    `Group(gid)` masked by `Mask` (if present). Access is granted if any single matching
    ///    group entry satisfies all requested bits; if at least one group matched but none granted
    ///    access, access is denied without consulting `Other`.
    /// 4. Otherwise check `Other` (unmasked).
    pub fn check_access(&self, node_owner: FsCred, creds: &Credentials, access: Access) -> bool {
        let want = access & Access::ACCESS_MASK;
        if want.is_empty() {
            return true;
        }

        if creds.fsuid == node_owner.uid {
            return self.user_obj().contains(want);
        }

        let mask_allows = self.mask().is_none_or(|mask| mask.contains(want));
        let other_allows = self.other().contains(want);
        // Every non-owner entry except `Other` is capped by `Mask`. If neither `Mask` nor `Other`
        // contains all requested bits, no remaining entry can grant access.
        if !mask_allows && !other_allows {
            return false;
        }

        let mut matched_group = false;
        // Canonical order places `UserObj` at index 0 (checked above) and `[Mask,] Other` at the
        // tail (`len - 1` when minimal, `len - 2..len` with `Mask`), so `&self.entries[1..end]`
        // contains only `User*`, `GroupObj`, and `Group*`.
        let end = self.entries.len() - if self.is_minimal() { 1 } else { 2 };
        for entry in &self.entries[1..end] {
            match entry.tag {
                PosixAclTag::User(uid) => {
                    if uid == creds.fsuid {
                        return mask_allows && entry.perm.contains(want);
                    }
                }
                PosixAclTag::GroupObj | PosixAclTag::Group(_) => {
                    // An entry lacking `want` cannot grant access. Checking membership on it only
                    // matters to record `matched_group` and block a later fallthrough to `Other`;
                    // if a group already matched or `Other` would deny anyway, skip the check.
                    if !entry.perm.contains(want) && (matched_group || !other_allows) {
                        continue;
                    }
                    let gid = match entry.tag {
                        PosixAclTag::Group(gid) => gid,
                        _ => node_owner.gid,
                    };
                    if creds.is_in_fs_group(gid) {
                        if !mask_allows {
                            return false;
                        }
                        matched_group = true;
                        if entry.perm.contains(want) {
                            return true;
                        }
                    }
                }
                PosixAclTag::UserObj | PosixAclTag::Mask | PosixAclTag::Other => {
                    debug_assert!(false, "unexpected {:?} in middle entries", entry.tag);
                }
            }
        }
        !matched_group && other_allows
    }

    fn user_obj(&self) -> Access {
        // Validated ACLs always have `UserObj` at index 0.
        debug_assert_eq!(self.entries[0].tag, PosixAclTag::UserObj);
        self.entries[0].perm
    }

    fn group_mode_perm(&self) -> Access {
        // Validated ACLs always have the mode-group entry at `len - 2`: `GroupObj` when `len == 3`
        // and `Mask` when `len >= 4`.
        let entry = &self.entries[self.entries.len() - 2];
        debug_assert_eq!(
            entry.tag,
            if self.is_minimal() { PosixAclTag::GroupObj } else { PosixAclTag::Mask }
        );
        entry.perm
    }

    fn mask(&self) -> Option<Access> {
        (!self.is_minimal()).then(|| self.group_mode_perm())
    }

    fn other(&self) -> Access {
        // Validated ACLs always have `Other` at `len - 1`.
        let last = &self.entries[self.entries.len() - 1];
        debug_assert_eq!(last.tag, PosixAclTag::Other);
        last.perm
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ValidationState {
    ExpectUserObj,
    AfterUserObj,
    AfterGroupObj,
    AfterMask,
    Done,
}

/// Validates canonical POSIX.1e tag grammar:
/// `UserObj -> User* -> GroupObj -> Group* -> Mask? -> Other`,
/// requiring `Mask` whenever any named `User` or `Group` entry is present.
fn validate_entries(entries: &[PosixAclEntry]) -> Result<(), Errno> {
    let mut state = ValidationState::ExpectUserObj;
    let mut needs_mask = false;

    for entry in entries {
        if !Access::ACCESS_MASK.contains(entry.perm) {
            return error!(EINVAL);
        }
        match (state, entry.tag) {
            (ValidationState::ExpectUserObj, PosixAclTag::UserObj) => {
                state = ValidationState::AfterUserObj;
            }
            (ValidationState::AfterUserObj, PosixAclTag::User(uid)) => {
                if uid == UNDEFINED_ID {
                    return error!(EINVAL);
                }
                needs_mask = true;
            }
            (ValidationState::AfterUserObj, PosixAclTag::GroupObj) => {
                state = ValidationState::AfterGroupObj;
            }
            (ValidationState::AfterGroupObj, PosixAclTag::Group(gid)) => {
                if gid == UNDEFINED_ID {
                    return error!(EINVAL);
                }
                needs_mask = true;
            }
            (ValidationState::AfterGroupObj, PosixAclTag::Mask) => {
                state = ValidationState::AfterMask;
            }
            (ValidationState::AfterGroupObj, PosixAclTag::Other) => {
                if needs_mask {
                    return error!(EINVAL);
                }
                state = ValidationState::Done;
            }
            (ValidationState::AfterMask, PosixAclTag::Other) => {
                state = ValidationState::Done;
            }
            _ => return error!(EINVAL),
        }
    }

    if state != ValidationState::Done {
        return error!(EINVAL);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use starnix_uapi::file_mode::mode;

    const RWX: Access = Access::ACCESS_MASK;
    const RW: Access = Access::READ.union(Access::WRITE);
    const RX: Access = Access::READ.union(Access::EXEC);
    const R: Access = Access::READ;
    const W: Access = Access::WRITE;
    const X: Access = Access::EXEC;
    const NONE: Access = Access::EXIST;

    fn make_raw_xattr(version: u32, entries: &[(u32, u16, u32)]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&version.to_le_bytes());
        for &(tag, perm, id) in entries {
            buf.extend_from_slice(&(tag as u16).to_le_bytes());
            buf.extend_from_slice(&perm.to_le_bytes());
            buf.extend_from_slice(&id.to_le_bytes());
        }
        buf
    }

    fn entry(tag: PosixAclTag, perm: Access) -> PosixAclEntry {
        PosixAclEntry { tag, perm }
    }

    #[::fuchsia::test]
    fn xattr_codec_wire_format_and_empty_inputs() {
        // Empty and header-only v2 payloads decode as None.
        assert_eq!(PosixAcl::from_xattr(&[]), Ok(None));
        let header_only = make_raw_xattr(POSIX_ACL_XATTR_VERSION, &[]);
        assert_eq!(header_only.len(), 4);
        assert_eq!(PosixAcl::from_xattr(&header_only), Ok(None));

        // Minimal ACL roundtrip and size invariant.
        let minimal = PosixAcl::from_mode(mode!(IFREG, 0o640));
        assert!(minimal.is_minimal());
        let bytes = minimal.to_xattr();
        assert_eq!(minimal.xattr_size(), 4 + 3 * 8);
        assert_eq!(bytes.len(), minimal.xattr_size());
        assert_eq!(PosixAcl::from_xattr(&bytes), Ok(Some(minimal)));

        // Extended ACL exact little-endian wire layout and roundtrip (including unsorted/duplicate
        // named IDs).
        let extended = PosixAcl::new(vec![
            entry(PosixAclTag::UserObj, RWX),
            entry(PosixAclTag::User(2000), RX),
            entry(PosixAclTag::User(1000), RW),
            entry(PosixAclTag::GroupObj, R),
            entry(PosixAclTag::Group(1078), RWX),
            entry(PosixAclTag::Group(1078), R),
            entry(PosixAclTag::Mask, RWX),
            entry(PosixAclTag::Other, NONE),
        ])
        .expect("valid extended ACL");
        assert!(!extended.is_minimal());
        let expected_bytes = make_raw_xattr(
            POSIX_ACL_XATTR_VERSION,
            &[
                (ACL_USER_OBJ, 7, UNDEFINED_ID),
                (ACL_USER, 5, 2000),
                (ACL_USER, 6, 1000),
                (ACL_GROUP_OBJ, 4, UNDEFINED_ID),
                (ACL_GROUP, 7, 1078),
                (ACL_GROUP, 4, 1078),
                (ACL_MASK, 7, UNDEFINED_ID),
                (ACL_OTHER, 0, UNDEFINED_ID),
            ],
        );
        assert_eq!(extended.xattr_size(), expected_bytes.len());
        assert_eq!(extended.to_xattr(), expected_bytes);
        assert_eq!(PosixAcl::from_xattr(&expected_bytes), Ok(Some(extended)));

        // Non-named e_id values are ignored on decode and normalized to UNDEFINED_ID on encode.
        let non_canonical = make_raw_xattr(
            POSIX_ACL_XATTR_VERSION,
            &[
                (ACL_USER_OBJ, 7, 0),
                (ACL_GROUP_OBJ, 4, 100),
                (ACL_MASK, 6, 42),
                (ACL_OTHER, 4, 999),
            ],
        );
        let parsed = PosixAcl::from_xattr(&non_canonical)
            .expect("non-named e_id ignored")
            .expect("non-empty");
        assert_eq!(
            parsed.to_xattr(),
            make_raw_xattr(
                POSIX_ACL_XATTR_VERSION,
                &[
                    (ACL_USER_OBJ, 7, UNDEFINED_ID),
                    (ACL_GROUP_OBJ, 4, UNDEFINED_ID),
                    (ACL_MASK, 6, UNDEFINED_ID),
                    (ACL_OTHER, 4, UNDEFINED_ID),
                ],
            )
        );
    }

    #[::fuchsia::test]
    fn xattr_and_entry_validation_boundaries() {
        // Wire-level boundaries fail directly in `decode_xattr`: truncated header, unsupported
        // version, unaligned entries, unknown tags, and `ACL_UNDEFINED_ID` on named entries.
        assert_eq!(PosixAcl::decode_xattr(&[]), Ok(None));
        assert_eq!(PosixAcl::decode_xattr(&make_raw_xattr(POSIX_ACL_XATTR_VERSION, &[])), Ok(None));
        assert_eq!(PosixAcl::decode_xattr(&[2, 0, 0]), error!(EINVAL));
        assert_eq!(PosixAcl::decode_xattr(&make_raw_xattr(1, &[])), error!(ENOTSUP));
        assert_eq!(PosixAcl::decode_xattr(&make_raw_xattr(3, &[])), error!(ENOTSUP));

        let mut unaligned = make_raw_xattr(POSIX_ACL_XATTR_VERSION, &[]);
        unaligned.extend_from_slice(&[0u8; 4]);
        assert_eq!(PosixAcl::decode_xattr(&unaligned), error!(EINVAL));

        let wire_invalid_cases = [
            make_raw_xattr(
                POSIX_ACL_XATTR_VERSION,
                &[
                    (ACL_USER_OBJ, 7, UNDEFINED_ID),
                    (0x40, 4, UNDEFINED_ID),
                    (ACL_GROUP_OBJ, 4, UNDEFINED_ID),
                    (ACL_OTHER, 4, UNDEFINED_ID),
                ],
            ),
            make_raw_xattr(
                POSIX_ACL_XATTR_VERSION,
                &[
                    (ACL_USER_OBJ, 7, UNDEFINED_ID),
                    (ACL_USER, 7, UNDEFINED_ID),
                    (ACL_GROUP_OBJ, 4, UNDEFINED_ID),
                    (ACL_MASK, 7, UNDEFINED_ID),
                    (ACL_OTHER, 4, UNDEFINED_ID),
                ],
            ),
            make_raw_xattr(
                POSIX_ACL_XATTR_VERSION,
                &[
                    (ACL_USER_OBJ, 7, UNDEFINED_ID),
                    (ACL_GROUP_OBJ, 4, UNDEFINED_ID),
                    (ACL_GROUP, 4, UNDEFINED_ID),
                    (ACL_MASK, 7, UNDEFINED_ID),
                    (ACL_OTHER, 4, UNDEFINED_ID),
                ],
            ),
        ];
        for raw in wire_invalid_cases {
            assert_eq!(PosixAcl::decode_xattr(&raw), error!(EINVAL));
            assert_eq!(PosixAcl::from_xattr(&raw), error!(EINVAL));
        }

        // Semantic boundaries pass wire decoding (`decode_xattr` returns `Ok(Some(_))`) and fail
        // with `EINVAL` in `UnvalidatedPosixAcl::validate` / `PosixAcl::from_xattr`:
        // high/out-of-range perm bits, missing Mask, out-of-order entries.
        for bad_perm in [8u16, 0x0100] {
            let raw = make_raw_xattr(
                POSIX_ACL_XATTR_VERSION,
                &[
                    (ACL_USER_OBJ, bad_perm, UNDEFINED_ID),
                    (ACL_GROUP_OBJ, 4, UNDEFINED_ID),
                    (ACL_OTHER, 4, UNDEFINED_ID),
                ],
            );
            let decoded = PosixAcl::decode_xattr(&raw).expect("wire-valid").expect("non-empty");
            assert_eq!(decoded.validate(), error!(EINVAL));
            assert_eq!(PosixAcl::from_xattr(&raw), error!(EINVAL));
        }
        let semantic_wire_cases = [
            make_raw_xattr(
                POSIX_ACL_XATTR_VERSION,
                &[
                    (ACL_USER_OBJ, 7, UNDEFINED_ID),
                    (ACL_USER, 4, 2000),
                    (ACL_GROUP_OBJ, 5, UNDEFINED_ID),
                    (ACL_OTHER, 0, UNDEFINED_ID),
                ],
            ),
            make_raw_xattr(
                POSIX_ACL_XATTR_VERSION,
                &[
                    (ACL_GROUP_OBJ, 4, UNDEFINED_ID),
                    (ACL_USER_OBJ, 7, UNDEFINED_ID),
                    (ACL_OTHER, 4, UNDEFINED_ID),
                ],
            ),
        ];
        for raw in semantic_wire_cases {
            let decoded = PosixAcl::decode_xattr(&raw).expect("wire-valid").expect("non-empty");
            assert_eq!(decoded.validate(), error!(EINVAL));
            assert_eq!(PosixAcl::from_xattr(&raw), error!(EINVAL));
        }

        // Internal constructor and tag-order state machine boundaries.
        let invalid_cases = [
            vec![
                entry(PosixAclTag::UserObj, Access::from_bits_retain(8)),
                entry(PosixAclTag::GroupObj, R),
                entry(PosixAclTag::Other, R),
            ],
            vec![],
            vec![entry(PosixAclTag::UserObj, RWX), entry(PosixAclTag::Other, R)],
            vec![
                entry(PosixAclTag::GroupObj, R),
                entry(PosixAclTag::UserObj, RWX),
                entry(PosixAclTag::Other, R),
            ],
            vec![
                entry(PosixAclTag::UserObj, RWX),
                entry(PosixAclTag::GroupObj, R),
                entry(PosixAclTag::Other, R),
                entry(PosixAclTag::Mask, R),
            ],
            vec![
                entry(PosixAclTag::UserObj, RWX),
                entry(PosixAclTag::User(1000), RW),
                entry(PosixAclTag::GroupObj, R),
                entry(PosixAclTag::Other, R),
            ],
            vec![
                entry(PosixAclTag::UserObj, RWX),
                entry(PosixAclTag::GroupObj, R),
                entry(PosixAclTag::Group(1000), RW),
                entry(PosixAclTag::Other, R),
            ],
            vec![
                entry(PosixAclTag::UserObj, RWX),
                entry(PosixAclTag::GroupObj, R),
                entry(PosixAclTag::Group(UNDEFINED_ID), R),
                entry(PosixAclTag::Mask, R),
                entry(PosixAclTag::Other, R),
            ],
            vec![
                entry(PosixAclTag::UserObj, RWX),
                entry(PosixAclTag::GroupObj, R),
                entry(PosixAclTag::GroupObj, W),
                entry(PosixAclTag::Other, R),
            ],
            vec![
                entry(PosixAclTag::UserObj, RWX),
                entry(PosixAclTag::GroupObj, R),
                entry(PosixAclTag::Mask, R),
                entry(PosixAclTag::Mask, W),
                entry(PosixAclTag::Other, R),
            ],
        ];
        for entries in invalid_cases {
            assert_eq!(PosixAcl::new(entries), error!(EINVAL));
        }

        // 4-entry Mask-only ACL is valid and non-minimal.
        let mask_only = PosixAcl::new(vec![
            entry(PosixAclTag::UserObj, RWX),
            entry(PosixAclTag::GroupObj, RWX),
            entry(PosixAclTag::Mask, RX),
            entry(PosixAclTag::Other, NONE),
        ])
        .expect("mask-only ACL is valid");
        assert!(!mask_only.is_minimal());
    }

    #[::fuchsia::test]
    fn minimal_invariant_mode_sync_and_inherit() {
        // Minimal default ACL skips access ACL allocation (`access == None`) while preserving
        // default inheritance only for directories.
        let minimal_default = PosixAcl::from_mode(mode!(IFDIR, 0o750));
        assert!(minimal_default.is_minimal());
        assert_eq!(minimal_default.apply_to_mode(mode!(IFDIR, 0o2777)), mode!(IFDIR, 0o2750));

        let min_dir = minimal_default.inherit_for_child(mode!(IFDIR, 0o777));
        assert_eq!(min_dir.mode, mode!(IFDIR, 0o750));
        assert_eq!(min_dir.access, None);
        assert_eq!(min_dir.default, Some(minimal_default.clone()));

        let min_file = minimal_default.inherit_for_child(mode!(IFREG, 0o666));
        assert_eq!(min_file.mode, mode!(IFREG, 0o640));
        assert_eq!(min_file.access, None);
        assert_eq!(min_file.default, None);

        // Non-minimal default ACL updates Mask (not GroupObj) on access ACL while leaving the
        // inherited directory default ACL intact.
        let mut extended = PosixAcl::new(vec![
            entry(PosixAclTag::UserObj, RWX),
            entry(PosixAclTag::GroupObj, RWX),
            entry(PosixAclTag::Group(1078), RWX),
            entry(PosixAclTag::Mask, RX),
            entry(PosixAclTag::Other, R),
        ])
        .unwrap();
        assert_eq!(extended.apply_to_mode(mode!(IFREG, 0o6000)), mode!(IFREG, 0o6754));

        let child_dir = extended.inherit_for_child(mode!(IFDIR, 0o700));
        assert_eq!(child_dir.mode, mode!(IFDIR, 0o700));
        assert_eq!(child_dir.default, Some(extended.clone()));
        let child_access = child_dir.access.expect("extended access ACL");
        assert_eq!(child_access.entries()[1], entry(PosixAclTag::GroupObj, RWX));
        assert_eq!(child_access.entries()[3], entry(PosixAclTag::Mask, NONE));

        extended.chmod(mode!(IFREG, 0o640));
        assert_eq!(extended.entries()[0], entry(PosixAclTag::UserObj, RW));
        assert_eq!(extended.entries()[1], entry(PosixAclTag::GroupObj, RWX));
        assert_eq!(extended.entries()[3], entry(PosixAclTag::Mask, R));
        assert_eq!(extended.entries()[4], entry(PosixAclTag::Other, NONE));
    }

    fn creds_with_groups(fsuid: uid_t, fsgid: gid_t, groups: &[gid_t]) -> Credentials {
        let mut creds = Credentials::with_ids(fsuid, fsgid);
        creds.groups = groups.to_vec();
        creds
    }

    #[::fuchsia::test]
    fn check_access_smoke() {
        let owner = FsCred { uid: 1000, gid: 1023 };
        let acl = PosixAcl::new(vec![
            entry(PosixAclTag::UserObj, RX),
            entry(PosixAclTag::User(1000), RWX),
            entry(PosixAclTag::User(2000), RWX),
            entry(PosixAclTag::GroupObj, R),
            entry(PosixAclTag::Group(1078), RWX),
            entry(PosixAclTag::Group(3000), W),
            entry(PosixAclTag::Mask, RW),
            entry(PosixAclTag::Other, RWX),
        ])
        .unwrap();

        let owner_creds = Credentials::with_ids(1000, 9999);
        let named_user_creds = Credentials::with_ids(2000, 9999);
        let other_creds = Credentials::with_ids(9999, 9999);

        // EXIST is always granted; owner uses UserObj unmasked and ignores User(owner).
        assert!(acl.check_access(owner, &named_user_creds, NONE));
        assert!(acl.check_access(owner, &owner_creds, RX));
        assert!(!acl.check_access(owner, &owner_creds, W));

        // Named user and groups are restricted by Mask and do not fall through to Other.
        assert!(acl.check_access(owner, &named_user_creds, RW));
        assert!(!acl.check_access(owner, &named_user_creds, X));
        assert!(acl.check_access(owner, &creds_with_groups(9999, 9999, &[1078]), RW));
        assert!(!acl.check_access(owner, &creds_with_groups(9999, 1023, &[3000]), RW));
        assert!(acl.check_access(owner, &other_creds, RWX));

        // 4-entry Mask-only ACL (`&entries[1..2]`) and minimal 3-entry ACL (`0o607`) both deny
        // matching group callers without falling through to Other.
        let mask_only = PosixAcl::new(vec![
            entry(PosixAclTag::UserObj, RWX),
            entry(PosixAclTag::GroupObj, RWX),
            entry(PosixAclTag::Mask, R),
            entry(PosixAclTag::Other, RWX),
        ])
        .unwrap();
        let owner_group_creds = Credentials::with_ids(9999, 1023);
        assert!(mask_only.check_access(owner, &owner_group_creds, R));
        assert!(!mask_only.check_access(owner, &owner_group_creds, W));
        assert!(mask_only.check_access(owner, &other_creds, RWX));

        let minimal = PosixAcl::from_mode(mode!(IFREG, 0o607));
        let min_owner = FsCred { uid: 100, gid: 200 };
        assert!(!minimal.check_access(min_owner, &Credentials::with_ids(999, 200), R));
        assert!(minimal.check_access(min_owner, &Credentials::with_ids(999, 999), RWX));
    }
}
