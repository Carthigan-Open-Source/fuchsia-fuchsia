// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "256"]

use anyhow::{Context, Error, anyhow, bail, ensure};
use f2fs_reader::{
    AdviseFlags, BLOCK_SIZE as F2FS_BLOCK_SIZE, F2fsReader, FileType, Flags, FsVerityDescriptor,
    InlineFlags, Inode, InodeExtraAttr, NEW_ADDR, NULL_ADDR, XattrEntry, XattrIndex,
};
use fxfs::filesystem::{FxFilesystemBuilder, OpenFxFilesystem};
use fxfs::object_handle::{ObjectHandle, ObjectProperties};
use fxfs::object_store::journal::BLOCK_SIZE as FXFS_BLOCK_SIZE;
use fxfs::object_store::journal::super_block::SuperBlockInstance;
use fxfs::object_store::transaction::{LockKey, Mutation, Options, Transaction, lock_keys};
use fxfs::object_store::volume::root_volume;
use fxfs::object_store::{
    AttributeId, AttributeKey, DataObjectHandle, DirType, Directory, ExtendedAttributeValue,
    ExtentValue, FSCRYPT_KEY_ID, FscryptDirInfo, FscryptPolicyFlags, FsverityMetadata,
    HandleOptions, MAX_INLINE_SYMLINK_SIZE, MAX_INLINE_XATTR_SIZE, MAX_XATTR_NAME_SIZE,
    NewChildStoreOptions, ObjectAttributes, ObjectDescriptor, ObjectKey, ObjectKind, ObjectStore,
    ObjectStoreTrait, ObjectValue, PosixAttributes, ProjectId, SetExtendedAttributeMode,
    StoreObjectHandle, StoreOptions, Timestamp, VOLUME_DATA_KEY_ID,
};
use fxfs_crypto::{Crypt, EncryptionKey, MAX_SYMLINK_LEN};
use std::collections::HashSet;
use std::num::NonZero;
use std::ops::Range;
use std::sync::Arc;
use storage_device::DeviceHolder;
use storage_device::ranged_device::RangedDevice;

#[cfg(test)]
mod integration_test;

/// F2FS supports negative timestamp values. Fxfs doesn't. Clamp these to 0.
fn clamp_timestamp(secs: i64, nsecs: u32) -> Timestamp {
    if secs < 0 {
        Timestamp::from_secs_and_nanos(0, 0)
    } else {
        Timestamp::from_secs_and_nanos(secs.try_into().unwrap(), nsecs)
    }
}

/// Extracts a non-zero Fxfs `ProjectId` from an F2FS inode's extra attributes if covered by
/// `extra_size`.
fn extract_project_id(extra: &InodeExtraAttr) -> Option<ProjectId> {
    let min_size = std::mem::offset_of!(InodeExtraAttr, project_id) + std::mem::size_of::<u32>();
    (extra.extra_size as usize >= min_size)
        .then(|| ProjectId::new(extra.project_id as u64))
        .flatten()
}

fn inode_to_object_attributes(inode: &Inode) -> ObjectAttributes {
    let mode = inode.header.mode;
    ObjectAttributes {
        creation_time: clamp_timestamp(inode.header.ctime, inode.header.ctime_nanos),
        modification_time: clamp_timestamp(inode.header.mtime, inode.header.mtime_nanos),
        project_id: if mode.is_symlink() {
            None
        } else {
            inode.extra.as_ref().and_then(extract_project_id)
        },
        posix_attributes: Some(PosixAttributes {
            mode: mode.bits() as u32,
            uid: inode.header.uid,
            gid: inode.header.gid,
            rdev: 0,
        }),
        access_time: clamp_timestamp(inode.header.atime, inode.header.atime_nanos),
        change_time: clamp_timestamp(inode.header.ctime, inode.header.ctime_nanos),
    }
}

/// Identifies an F2FS inode and its migrated Fxfs object that have one or more extended attributes
/// larger than `MAX_INLINE_XATTR_SIZE` to be copied by [`copy_large_xattrs`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LargeXattrObject {
    pub ino: u32,
    pub object_id: u64,
}

#[derive(Debug, Eq, PartialEq)]
enum ClassifiedXattr {
    Migrated(Vec<u8>),
    Verity,
    Ignored,
}

/// Classifies an F2FS xattr into its migrated Fxfs extended attribute name, an fs-verity
/// descriptor xattr, or an F2FS-internal xattr ignored during migration.
fn classify_xattr(xattr: &XattrEntry) -> Result<ClassifiedXattr, Error> {
    match xattr.index {
        XattrIndex::User => {
            let name = [b"user.".as_slice(), &*xattr.name].concat();
            ensure!(
                name.len() <= MAX_XATTR_NAME_SIZE,
                "xattr name too long ({} > {MAX_XATTR_NAME_SIZE})",
                name.len()
            );
            Ok(ClassifiedXattr::Migrated(name))
        }
        XattrIndex::Encryption => {
            // This is interpreted via inode.context. We can ignore this xattr.
            ensure!(&*xattr.name == b"c", "unexpected encryption xattr {:?}", xattr.name);
            Ok(ClassifiedXattr::Ignored)
        }
        XattrIndex::Security => {
            ensure!(
                &*xattr.name == b"selinux" || &*xattr.name == b"sehash",
                "unexpected security xattr {:?}",
                xattr.name
            );
            Ok(ClassifiedXattr::Migrated([b"security.".as_slice(), &*xattr.name].concat()))
        }
        XattrIndex::PosixAclDefault | XattrIndex::PosixAclAccess => {
            // TODO(https://fxbug.dev/450498061): Support this.
            Ok(ClassifiedXattr::Ignored)
        }
        XattrIndex::Verity => Ok(ClassifiedXattr::Verity),
        _ => bail!("Unexpected xattr {xattr:?}"),
    }
}

/// Inserts an object record into `store` and updates quota usage for its attributes.
fn insert_object(
    store: &ObjectStore,
    transaction: &mut Transaction<'_>,
    object_id: u64,
    kind: ObjectKind,
    attributes: ObjectAttributes,
    allocated_size: u64,
) -> Result<(), Error> {
    store.update_quota_usage(transaction, None, Some((&attributes, allocated_size)))?;
    transaction.add(
        store.store_object_id(),
        Mutation::insert_object(
            ObjectKey::object(object_id),
            ObjectValue::Object { kind, attributes, legacy_allocated_size: 0 },
        ),
    );
    if allocated_size > 0 {
        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::allocated_size(object_id),
                ObjectValue::AllocatedSize(allocated_size),
            ),
        );
    }
    Ok(())
}

/// Helper to move inline xattrs (`<= MAX_INLINE_XATTR_SIZE`) from `xattrs` to `object_id`,
/// handling special cases. Objects with larger xattrs are recorded once in `xattrs_to_copy` so
/// they can be written via [`copy_large_xattrs`] once allocations are enabled. Returns the verity
/// descriptor range if present, as this will not be migrated into an Fxfs xattr.
fn migrate_xattr(
    ino: u32,
    xattrs: &[XattrEntry],
    file_size: u64,
    object_id: u64,
    store: &ObjectStore,
    transaction: &mut Transaction<'_>,
    xattrs_to_copy: &mut Vec<LargeXattrObject>,
) -> Result<Option<Range<u64>>, Error> {
    let mut verity_descriptor_range = None;
    let mut has_large_xattrs = false;
    let mut seen_names = HashSet::new();
    for xattr in xattrs {
        match classify_xattr(xattr)? {
            ClassifiedXattr::Migrated(name) => {
                ensure!(
                    seen_names.insert(name.clone()),
                    "duplicate xattr {} on ino {ino}",
                    String::from_utf8_lossy(&name)
                );
                if xattr.value.len() <= MAX_INLINE_XATTR_SIZE {
                    transaction.add(
                        store.store_object_id(),
                        Mutation::replace_or_insert_object(
                            ObjectKey::extended_attribute(object_id, name),
                            ObjectValue::inline_extended_attribute(xattr.value.to_vec()),
                        ),
                    );
                } else {
                    has_large_xattrs = true;
                }
            }
            ClassifiedXattr::Verity => {
                ensure!(verity_descriptor_range.is_none(), "duplicate verity xattr on ino {ino}");
                ensure!(&*xattr.name == b"v", "unexpected verity xattr {:?}", xattr.name);
                ensure!(xattr.value.len() == 16, "Verity xattr size");
                ensure!(
                    u32::from_le_bytes(xattr.value[0..4].try_into().unwrap()) == 1,
                    "Unknown verity xattr version"
                );
                let size = u32::from_le_bytes(xattr.value[4..8].try_into().unwrap());
                ensure!(size == 256, "Expected 256 byte descriptor size.");
                // Offset of the descriptor. It should be past the start of the verity data.
                let offset = u64::from_le_bytes(xattr.value[8..16].try_into().unwrap());
                ensure!(offset >= file_size, "Unexpected offset for verity descriptor");
                let end =
                    offset.checked_add(size as u64).context("Verity descriptor range overflow")?;
                verity_descriptor_range = Some(offset..end);
            }
            ClassifiedXattr::Ignored => {}
        }
    }
    if has_large_xattrs {
        xattrs_to_copy.push(LargeXattrObject { ino, object_id });
    }
    Ok(verity_descriptor_range)
}

/// Helper to set the appropriate key type based on fscrypt context.
/// Returns (fscrypt_info, key_id, keys)
async fn keys_from_context(
    object_id: u64,
    context: &Option<fscrypt::Context>,
    owner: &Directory<ObjectStore>,
    parent_is_fscrypt: bool,
    is_file: bool,
) -> Result<(Option<FscryptDirInfo>, u64, Vec<(u64, EncryptionKey)>), Error> {
    if let Some(context) = context {
        ensure!(context.flags & fscrypt::POLICY_FLAGS_PAD_16 != 0, "require 16 byte padding");
        Ok((
            Some(FscryptDirInfo::new(
                context.main_key_identifier,
                FscryptPolicyFlags::try_from(context.flags)?,
            )),
            FSCRYPT_KEY_ID, // fscrypt always uses key_id = 1
            if context.flags & fscrypt::POLICY_FLAGS_INO_LBLK_32 != 0 {
                if is_file {
                    vec![(
                        FSCRYPT_KEY_ID,
                        EncryptionKey::FscryptInoLblk32File {
                            key_identifier: context.main_key_identifier,
                        },
                    )]
                } else {
                    vec![(
                        FSCRYPT_KEY_ID,
                        EncryptionKey::FscryptInoLblk32Dir {
                            key_identifier: context.main_key_identifier,
                            nonce: context.nonce,
                        },
                    )]
                }
            } else {
                bail!("Unsupported fscrypt encryption policy.");
            },
        ))
    } else {
        let store = owner.store();
        let crypt = store.crypt().unwrap();
        let (key, _unwrapped_key) =
            crypt.create_key(object_id, fxfs_crypto::KeyPurpose::Data).await.unwrap();
        Ok((
            if parent_is_fscrypt { owner.fscrypt_info() } else { None },
            VOLUME_DATA_KEY_ID,
            vec![(VOLUME_DATA_KEY_ID, EncryptionKey::Fxfs(key))],
        ))
    }
}

/// Migrates f2fs nodes to fxfs.
///
/// We preserve inode mappings (to object_id), attributes, xattr -- basically everything we can.
/// Some of these things are not easily achievable with standard fxfs interfaces like 'add_child'
/// so much of this work has to be done at the raw transaction/mutation level.
///
/// `offset` specifies where the f2fs file system starts - typically 0 but may differ
///   if migrating across partition boundaries.
/// `files_to_copy` records objects whose data must be copied by [`deep_copy_files`].
/// `xattrs_to_copy` records objects with extended attributes larger than `MAX_INLINE_XATTR_SIZE`
///   that must be copied by [`copy_large_xattrs`] once allocations are enabled.
/// `f2fs_metadata_blocks` must be preserved to ensure that the resulting image is still parsable
/// as a valid f2fs image.
pub async fn migrate(
    offset: u64,
    f2fs: &F2fsReader,
    fxfs: &mut OpenFxFilesystem,
    ino: u32,
    dir: Directory<ObjectStore>,
    files_to_copy: &mut HashSet<u64>,
    xattrs_to_copy: &mut Vec<LargeXattrObject>,
    f2fs_metadata_blocks: &mut HashSet<u32>,
    peek_inode_counts: impl Fn(usize),
) -> Result<(), Error> {
    assert_eq!(
        F2FS_BLOCK_SIZE as u64, FXFS_BLOCK_SIZE,
        "We currently assume block sizes are the same."
    );
    let root_ino = ino;
    let root_dir_object_id = dir.object_id();
    let graveyard_object_id = dir.store().graveyard_directory_object_id();
    let mut existing_inodes = HashSet::new();

    // Migrate xattrs on the root directory itself (child directories are handled when visited
    // through their parent's readdir).
    let root_inode = f2fs.read_inode(ino).await?;
    if !root_inode.xattr.is_empty() {
        let mut transaction = fxfs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(dir.owner().store_object_id(), dir.object_id())],
                Options::default(),
            )
            .await?;
        let verity_descriptor_range = migrate_xattr(
            ino,
            &root_inode.xattr,
            root_inode.header.size,
            dir.object_id(),
            dir.store(),
            &mut transaction,
            xattrs_to_copy,
        )?;
        ensure!(verity_descriptor_range.is_none(), "Unexpected verity xattr on root directory");
        if !transaction.is_empty() {
            transaction.commit().await?;
        }
    }

    let mut pending_root_inode = Some(root_inode);
    let mut stack = vec![(ino, dir)];
    let mut inode_count = 0;
    let mut last_inode_count = 0;
    while let Some((ino, dir)) = stack.pop() {
        // Any dentry blocks for this directory are f2fs metadata.
        let inode = match pending_root_inode.take() {
            Some(inode) => inode,
            None => f2fs.read_inode(ino).await?,
        };
        for addr in &inode.block_addrs {
            f2fs_metadata_blocks.insert(*addr);
        }
        for extent in inode.data_blocks() {
            for i in 0..extent.length {
                f2fs_metadata_blocks.insert(extent.physical_block_num + i);
            }
        }

        inode_count += 1;
        for entry in f2fs.readdir(ino).await? {
            if entry.file_type == FileType::Socket {
                // We just ignore sockets. They don't really make sense across reboots.
                continue;
            }
            let object_id = entry.ino as u64;
            ensure!(
                entry.ino != root_ino && object_id != root_dir_object_id,
                "Directory entry {} collides with root directory (ino {}, root object ID {})",
                entry.filename,
                entry.ino,
                root_dir_object_id
            );
            ensure!(
                object_id != dir.object_id(),
                "Directory entry {} references its parent directory (ino {})",
                entry.filename,
                entry.ino
            );
            ensure!(
                object_id != graveyard_object_id,
                "Directory entry {} collides with graveyard object ID {}",
                entry.filename,
                graveyard_object_id
            );
            let inode = f2fs.read_inode(entry.ino).await?;

            let (fscrypt_info, key_id, keys) = keys_from_context(
                object_id,
                &inode.context,
                &dir,
                dir.wrapping_key_id().is_some(),
                entry.file_type == FileType::RegularFile,
            )
            .await?;

            let flags = inode.header.flags;
            let casefold = flags.contains(Flags::Casefold);
            let dir_type = match (casefold, fscrypt_info) {
                (true, Some(info)) => DirType::EncryptedCasefold(info),
                (true, None) => DirType::Casefold,
                (false, Some(info)) => DirType::Encrypted(info),
                (false, None) => DirType::Normal,
            };

            let mut transaction = fxfs
                .root_store()
                .new_transaction(
                    lock_keys![
                        LockKey::object(dir.owner().store_object_id(), dir.object_id()),
                        LockKey::object(dir.owner().store_object_id(), object_id)
                    ],
                    Options::default(),
                )
                .await?;

            transaction.add(
                dir.owner().store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::keys(object_id),
                    ObjectValue::Keys(keys.into()),
                ),
            );

            if !existing_inodes.insert(entry.ino) {
                // Hard link to an existing inode.
                ensure!(entry.file_type == FileType::RegularFile, "Hard link to non-file");
                if dir.dir_type().is_encrypted() {
                    transaction.add(
                        dir.store().store_object_id(),
                        Mutation::replace_or_insert_object(
                            ObjectKey::encrypted_child(
                                dir.object_id(),
                                entry.raw_filename,
                                if dir.dir_type().is_casefold() {
                                    Some(entry.hash_code)
                                } else {
                                    None
                                },
                            ),
                            ObjectValue::child(object_id, ObjectDescriptor::File),
                        ),
                    );
                } else {
                    transaction.add(
                        dir.store().store_object_id(),
                        Mutation::replace_or_insert_object(
                            ObjectKey::child(dir.object_id(), &entry.filename, dir.dir_type()),
                            ObjectValue::child(object_id, ObjectDescriptor::File),
                        ),
                    );
                }
                dir.store().adjust_refs(&mut transaction, object_id, 1).await?;
                transaction.commit().await?;
                continue;
            }

            // Directories, files, and symlinks can all have xattrs.
            let mut verity_descriptor_range = migrate_xattr(
                entry.ino,
                &inode.xattr,
                inode.header.size,
                object_id,
                dir.store(),
                &mut transaction,
                xattrs_to_copy,
            )?;

            match entry.file_type {
                FileType::Directory => {
                    ensure!(
                        verity_descriptor_range.is_none(),
                        "Unexpected verity xattr on directory"
                    );
                    insert_object(
                        dir.owner(),
                        &mut transaction,
                        object_id,
                        ObjectKind::Directory { sub_dirs: 0, dir_type },
                        inode_to_object_attributes(&inode),
                        0,
                    )?;
                    if dir.dir_type().is_encrypted() {
                        transaction.add(
                            dir.store().store_object_id(),
                            Mutation::replace_or_insert_object(
                                ObjectKey::encrypted_child(
                                    dir.object_id(),
                                    entry.raw_filename,
                                    if dir.dir_type().is_casefold() {
                                        Some(entry.hash_code)
                                    } else {
                                        None
                                    },
                                ),
                                ObjectValue::child(object_id, ObjectDescriptor::Directory),
                            ),
                        );
                    } else {
                        transaction.add(
                            dir.store().store_object_id(),
                            Mutation::replace_or_insert_object(
                                ObjectKey::child(dir.object_id(), &entry.filename, dir.dir_type()),
                                ObjectValue::child(object_id, ObjectDescriptor::Directory),
                            ),
                        );
                    }

                    // Bump sub_dirs count in parent.
                    let mut mutation =
                        dir.store().get_object_mutation(&transaction, dir.object_id()).await?;
                    if let ObjectValue::Object {
                        kind: ObjectKind::Directory { sub_dirs, .. },
                        ..
                    } = &mut mutation.item.value
                    {
                        *sub_dirs = sub_dirs.saturating_add_signed(1);
                    } else {
                        bail!("Parent is not a directory");
                    };
                    transaction.add(dir.store().store_object_id(), Mutation::ObjectStore(mutation));

                    transaction.commit().await?;
                    let new_dir =
                        Directory::open_unchecked(dir.owner().clone(), object_id, dir_type);
                    stack.push((entry.ino, new_dir));
                }
                FileType::RegularFile => {
                    inode_count += 1;
                    // Add inode block and related blocks to set of f2fs metadata blocks.
                    for addr in &inode.block_addrs {
                        f2fs_metadata_blocks.insert(*addr);
                    }

                    let mut allocated_size = 0;
                    let inline_flags = inode.header.inline_flags;
                    //let mut mutation_count = 4;
                    if inline_flags.contains(InlineFlags::Data) {
                        // Marking a file for verity moves the data out of inline.
                        assert!(verity_descriptor_range.is_none());
                        if inode.header.size > 0 {
                            // We have to allocate inline files.
                            // Encrypted inline files are not possible, so this is relatively uncommon.
                            files_to_copy.insert(object_id);
                            allocated_size = F2FS_BLOCK_SIZE as u64;
                        }
                    } else if inode.context.is_some() {
                        // Fscrypt file, extents are remapped.
                        for extent in inode.data_blocks() {
                            let device_range = offset
                                + extent.physical_block_num as u64 * F2FS_BLOCK_SIZE as u64
                                ..offset
                                    + (extent.physical_block_num + extent.length) as u64
                                        * F2FS_BLOCK_SIZE as u64;
                            let logical_range = extent.logical_block_num as u64
                                * F2FS_BLOCK_SIZE as u64
                                ..(extent.logical_block_num + extent.length) as u64
                                    * F2FS_BLOCK_SIZE as u64;
                            let attr_id = if logical_range.start >= inode.header.size {
                                if let Some(range) = &mut verity_descriptor_range {
                                    range.start = std::cmp::min(logical_range.start, range.start);
                                } else {
                                    bail!("Extent past end of file");
                                }
                                AttributeId::FSVERITY_MERKLE
                            } else {
                                AttributeId::DATA
                            };
                            dir.store().mark_allocated(
                                &mut transaction,
                                dir.store().store_object_id(),
                                device_range.clone(),
                            )?;
                            transaction.add(
                                dir.store().store_object_id(),
                                Mutation::merge_object(
                                    ObjectKey::extent(object_id, attr_id, logical_range),
                                    ObjectValue::Extent(ExtentValue::new_raw(
                                        device_range.start,
                                        key_id,
                                    )),
                                ),
                            );
                            allocated_size += extent.length as u64 * F2FS_BLOCK_SIZE as u64;
                        }

                        if inode.header.advise_flags.contains(AdviseFlags::Verity) {
                            if let Some(verity_descriptor_range) = &verity_descriptor_range {
                                transaction.add(
                                    dir.owner().store_object_id(),
                                    Mutation::insert_object(
                                        ObjectKey::attribute(
                                            object_id,
                                            AttributeId::FSVERITY_MERKLE,
                                            AttributeKey::Attribute,
                                        ),
                                        ObjectValue::attribute(verity_descriptor_range.end, false),
                                    ),
                                );
                            } else {
                                bail!("Verity flag set, but missing xattr");
                            }
                        };
                    } else {
                        // Default encrypted file, data will be copied later.
                        files_to_copy.insert(object_id);
                        allocated_size = if verity_descriptor_range.is_some() {
                            // Don't count the data blocks after EOF. Those are for verity.
                            let limit = inode.header.size.div_ceil(F2FS_BLOCK_SIZE as u64);
                            inode
                                .data_blocks()
                                .map(|extent| {
                                    let end =
                                        extent.logical_block_num as u64 + extent.length as u64;
                                    if end > limit {
                                        limit.saturating_sub(extent.logical_block_num as u64)
                                    } else if (extent.logical_block_num as u64) < limit {
                                        extent.length as u64
                                    } else {
                                        0
                                    }
                                })
                                .sum::<u64>()
                                * F2FS_BLOCK_SIZE as u64
                        } else {
                            // Max blocks per file is ~1B and block count is stored in a u32 so
                            // there is basically no chance of this overflowing.
                            inode.data_blocks().map(|extent| extent.length as u64).sum::<u64>()
                                * F2FS_BLOCK_SIZE as u64
                        };
                    }

                    insert_object(
                        dir.owner(),
                        &mut transaction,
                        object_id,
                        ObjectKind::File { refs: 1 },
                        inode_to_object_attributes(&inode),
                        allocated_size,
                    )?;
                    transaction.add(
                        dir.owner().store_object_id(),
                        Mutation::insert_object(
                            ObjectKey::attribute(
                                object_id,
                                AttributeId::DATA,
                                AttributeKey::Attribute,
                            ),
                            if verity_descriptor_range.is_some() && inode.context.is_some() {
                                ObjectValue::verified_attribute(
                                    inode.header.size,
                                    FsverityMetadata::F2fs(verity_descriptor_range.unwrap()),
                                )
                            } else {
                                ObjectValue::attribute(inode.header.size, false)
                            },
                        ),
                    );
                    if dir.dir_type().is_encrypted() {
                        transaction.add(
                            dir.owner().store_object_id(),
                            Mutation::replace_or_insert_object(
                                ObjectKey::encrypted_child(
                                    dir.object_id(),
                                    entry.raw_filename,
                                    if dir.dir_type().is_casefold() {
                                        Some(entry.hash_code)
                                    } else {
                                        None
                                    },
                                ),
                                ObjectValue::child(object_id, ObjectDescriptor::File),
                            ),
                        );
                    } else {
                        transaction.add(
                            dir.owner().store_object_id(),
                            Mutation::replace_or_insert_object(
                                ObjectKey::child(dir.object_id(), &entry.filename, dir.dir_type()),
                                ObjectValue::child(object_id, ObjectDescriptor::File),
                            ),
                        );
                    }
                    transaction.commit().await?;
                }
                FileType::Symlink => {
                    ensure!(
                        verity_descriptor_range.is_none(),
                        "Unexpected verity xattr on symlink"
                    );
                    inode_count += 1;
                    // Add inode block and related blocks to set of f2fs metadata blocks.
                    for addr in &inode.block_addrs {
                        f2fs_metadata_blocks.insert(*addr);
                    }

                    // Key selection here and in deep_copy_files relies on these agreeing.
                    let encrypted = inode.header.advise_flags.contains(AdviseFlags::Encrypted);
                    ensure!(
                        encrypted == inode.context.is_some()
                            && encrypted == dir.dir_type().is_encrypted(),
                        "Inconsistent symlink encryption state"
                    );
                    let filename = f2fs.read_raw_symlink(&inode).await?;
                    ensure!(filename.len() <= MAX_SYMLINK_LEN, "Symlink too long");

                    if dir.dir_type().is_encrypted() {
                        transaction.add(
                            dir.owner().store_object_id(),
                            Mutation::replace_or_insert_object(
                                ObjectKey::encrypted_child(
                                    dir.object_id(),
                                    entry.raw_filename.clone(),
                                    if dir.dir_type().is_casefold() {
                                        Some(entry.hash_code)
                                    } else {
                                        None
                                    },
                                ),
                                ObjectValue::child(object_id, ObjectDescriptor::Symlink),
                            ),
                        );
                    } else {
                        transaction.add(
                            dir.owner().store_object_id(),
                            Mutation::replace_or_insert_object(
                                ObjectKey::child(dir.object_id(), &entry.filename, dir.dir_type()),
                                ObjectValue::child(object_id, ObjectDescriptor::Symlink),
                            ),
                        );
                    }

                    if filename.len() <= MAX_INLINE_SYMLINK_SIZE {
                        // Fxfs stores the target inline, so any F2FS data block holding it isn't
                        // copied. Preserve it along with the other F2FS metadata.
                        for extent in inode.data_blocks() {
                            f2fs_metadata_blocks.extend(
                                extent.physical_block_num
                                    ..extent.physical_block_num + extent.length,
                            );
                        }
                        let kind = if dir.dir_type().is_encrypted() {
                            ObjectKind::EncryptedSymlink {
                                refs: 1,
                                link: filename.into_boxed_slice(),
                            }
                        } else {
                            ObjectKind::Symlink { refs: 1, link: filename.into_boxed_slice() }
                        };
                        insert_object(
                            dir.owner(),
                            &mut transaction,
                            object_id,
                            kind,
                            inode_to_object_attributes(&inode),
                            0,
                        )?;
                    } else {
                        files_to_copy.insert(object_id);
                        let object_attributes = inode_to_object_attributes(&inode);
                        insert_object(
                            dir.owner(),
                            &mut transaction,
                            object_id,
                            ObjectKind::NonInlineSymlink { refs: 1 },
                            object_attributes,
                            F2FS_BLOCK_SIZE as u64,
                        )?;
                        transaction.add(
                            dir.owner().store_object_id(),
                            Mutation::insert_object(
                                ObjectKey::attribute(
                                    object_id,
                                    AttributeId::DATA,
                                    AttributeKey::Attribute,
                                ),
                                ObjectValue::attribute(filename.len() as u64, false),
                            ),
                        );
                    }
                    transaction.commit().await?;
                }
                _ => unimplemented!(),
            }
            if inode_count - last_inode_count >= 1000 {
                peek_inode_counts(inode_count);
                last_inode_count = inode_count;
            }
        }
    }

    if inode_count - last_inode_count > 0 {
        peek_inode_counts(inode_count);
    }

    Ok(())
}

/// Helper to verify migrated xattrs on `object_id` match `inode`.
/// Returns the expected Fxfs allocated bytes for out-of-line (`> MAX_INLINE_XATTR_SIZE`)
/// migrated extended attributes on `inode`.
async fn verify_xattrs(
    inode: &Inode,
    object_id: u64,
    store: &Arc<ObjectStore>,
    filename: &str,
) -> Result<u64, Error> {
    let handle = StoreObjectHandle::new(store.clone(), object_id, HandleOptions::default(), false);
    let mut expected_allocated_size = 0u64;
    let mut expected_names = HashSet::new();
    for xattr in &inode.xattr {
        let ClassifiedXattr::Migrated(name) = classify_xattr(xattr)? else {
            continue;
        };
        let name_str = String::from_utf8_lossy(&name).into_owned();
        ensure!(expected_names.insert(name.clone()), "duplicate xattr {name_str} for {filename}");
        let fxfs_xattr = handle
            .lookup_extended_attribute(name)
            .await
            .context("xattr lookup")?
            .with_context(|| format!("missing xattr {name_str} for {filename}"))?;
        let fxfs_xattr_value = match fxfs_xattr {
            ExtendedAttributeValue::Inline(value) => {
                ensure!(
                    xattr.value.len() <= MAX_INLINE_XATTR_SIZE,
                    "expected out-of-line xattr {name_str} for {filename}"
                );
                value
            }
            ExtendedAttributeValue::AttributeId(id) => {
                ensure!(
                    xattr.value.len() > MAX_INLINE_XATTR_SIZE,
                    "expected inline xattr {name_str} for {filename}"
                );
                expected_allocated_size +=
                    FXFS_BLOCK_SIZE.align_up(xattr.value.len() as u64).unwrap();
                handle
                    .read_attr(id)
                    .await
                    .context("xattr read")?
                    .context("missing xattr attr")?
                    .into_vec()
            }
        };
        ensure!(
            &fxfs_xattr_value == xattr.value.as_ref(),
            "xattr {name_str} mismatch for {filename}"
        );
    }
    let actual_names: HashSet<Vec<u8>> =
        handle.list_extended_attributes().await.context("list xattrs")?.into_iter().collect();
    ensure!(
        actual_names == expected_names,
        "unexpected xattr set for {filename}: fxfs {actual_names:?}, f2fs {expected_names:?}"
    );
    Ok(expected_allocated_size)
}

/// Verifies that the fxfs tree rooted at `dir` matches the f2fs tree rooted at `ino`.
///
/// Any mismatch between the two filesystems is reported as an error rather than a panic so that
/// callers can decide how to handle a failed verification.
pub async fn verify(
    f2fs: &F2fsReader,
    fxfs: &OpenFxFilesystem,
    ino: u32,
    dir: Directory<ObjectStore>,
    check_file_contents: bool,
) -> Result<(), Error> {
    let root_inode = f2fs.read_inode(ino).await.context("read f2fs root inode")?;
    let root_xattr_allocated_size =
        verify_xattrs(&root_inode, dir.object_id(), dir.owner(), "/").await?;
    let root_allocated_size = dir
        .store()
        .get_allocated_size(dir.object_id(), 0)
        .await
        .context("read fxfs root dir allocated_size")?;
    ensure!(
        root_allocated_size == root_xattr_allocated_size,
        "allocated_size mismatch for /: fxfs {root_allocated_size}, f2fs \
         {root_xattr_allocated_size}"
    );

    let mut stack = vec![(ino, dir)];
    while let Some((ino, dir)) = stack.pop() {
        for entry in f2fs.readdir(ino).await? {
            if entry.file_type == FileType::Socket {
                // Sockets are ignored during migration.
                continue;
            }
            let object_id = entry.ino as u64;
            let inode = f2fs.read_inode(entry.ino).await.context("read f2fs inode")?;
            let mut fscrypt_info = dir.fscrypt_info();

            // If f2fs inode has a context, we have an fscrypt file. In fxfs this is marked by the
            // presence of a wrapping_key_id.
            if let Some(context) = &inode.context {
                fscrypt_info = Some(FscryptDirInfo::new(
                    context.main_key_identifier,
                    FscryptPolicyFlags::try_from(context.flags)?,
                ));
            }

            let flags = inode.header.flags;
            let casefold = flags.contains(Flags::Casefold);
            let dir_type = match (casefold, fscrypt_info) {
                (true, Some(info)) => DirType::EncryptedCasefold(info),
                (true, None) => DirType::Casefold,
                (false, Some(info)) => DirType::Encrypted(info),
                (false, None) => DirType::Normal,
            };

            let (lookup_object_id, lookup_descriptor, locked) = dir
                .lookup(&entry.filename)
                .await
                .context("lookup fxfs filename")?
                .ok_or_else(|| {
                    anyhow!("Entry {} not found in fxfs dir {}", entry.filename, dir.object_id())
                })?;
            ensure!(
                lookup_object_id == object_id,
                "object_id mismatch for {}: fxfs {lookup_object_id}, f2fs {object_id}",
                entry.filename
            );
            let expected_descriptor = match entry.file_type {
                FileType::Directory => ObjectDescriptor::Directory,
                FileType::RegularFile => ObjectDescriptor::File,
                FileType::Symlink => ObjectDescriptor::Symlink,
                file_type => bail!("Unsupported file type {file_type:?} for {}", entry.filename),
            };
            ensure!(
                lookup_descriptor == expected_descriptor,
                "descriptor mismatch for {}: fxfs {lookup_descriptor:?}, f2fs \
                 {expected_descriptor:?}",
                entry.filename
            );

            if dir.dir_type().is_casefold() && !locked {
                let flipped_case_name: String = entry
                    .filename
                    .chars()
                    .map(|c| {
                        if c.is_ascii_lowercase() {
                            c.to_ascii_uppercase()
                        } else if c.is_ascii_uppercase() {
                            c.to_ascii_lowercase()
                        } else {
                            c
                        }
                    })
                    .collect();
                if flipped_case_name != entry.filename {
                    let (cf_object_id, cf_descriptor, _) = dir
                        .lookup(&flipped_case_name)
                        .await
                        .context("lookup casefolded filename")?
                        .ok_or_else(|| {
                            anyhow!(
                                "Casefolded entry {} not found in fxfs dir {}",
                                flipped_case_name,
                                dir.object_id()
                            )
                        })?;
                    ensure!(
                        cf_object_id == object_id,
                        "object_id mismatch for casefolded {flipped_case_name}: fxfs \
                         {cf_object_id}, f2fs {object_id}"
                    );
                    ensure!(
                        cf_descriptor == expected_descriptor,
                        "descriptor mismatch for casefolded {flipped_case_name}: fxfs \
                         {cf_descriptor:?}, f2fs {expected_descriptor:?}"
                    );
                }
            }

            let xattr_allocated_size =
                verify_xattrs(&inode, object_id, dir.owner(), &entry.filename).await?;

            match entry.file_type {
                FileType::Directory => {
                    let dir = Directory::open_unchecked(dir.owner().clone(), object_id, dir_type);

                    let fxfs_properties = dir.get_properties().await.context("get_properties")?;
                    let object_attributes = inode_to_object_attributes(&inode);
                    // `Directory::get_properties()` always reports `allocated_size: 0`, so verify
                    // out-of-line xattr blocks separately via `get_allocated_size()`.
                    let f2fs_properties = ObjectProperties {
                        refs: 1,
                        allocated_size: 0,
                        data_attribute_size: 0,
                        creation_time: object_attributes.creation_time,
                        modification_time: object_attributes.modification_time,
                        access_time: object_attributes.access_time,
                        change_time: object_attributes.change_time,
                        sub_dirs: inode.header.links as u64 - 2,
                        posix_attributes: object_attributes.posix_attributes,
                        dir_type,
                    };
                    let h = inode.header;
                    ensure!(
                        fxfs_properties == f2fs_properties,
                        "properties mismatch for entry {entry:?}, inode header: {h:?}: fxfs \
                         {fxfs_properties:?}, f2fs {f2fs_properties:?}"
                    );
                    let fxfs_allocated_size = dir
                        .store()
                        .get_allocated_size(object_id, 0)
                        .await
                        .context("read fxfs dir allocated_size")?;
                    ensure!(
                        fxfs_allocated_size == xattr_allocated_size,
                        "allocated_size mismatch for {}: fxfs {fxfs_allocated_size}, f2fs \
                         {xattr_allocated_size}",
                        entry.filename
                    );
                    let fxfs_project_id = dir
                        .owner()
                        .get_project_for_node(object_id)
                        .await
                        .context("get_project_for_node")?;
                    ensure!(
                        fxfs_project_id == object_attributes.project_id,
                        "project_id mismatch for {}: fxfs {fxfs_project_id:?}, f2fs {:?}",
                        entry.filename,
                        object_attributes.project_id
                    );

                    stack.push((entry.ino, dir));
                }
                FileType::RegularFile => {
                    let handle =
                        ObjectStore::open_object(&dir.owner(), object_id, HandleOptions::default())
                            .await
                            .context("open object")?;

                    let fxfs_properties =
                        handle.get_properties().await.context("get properties")?;
                    let f2fs_allocated_size = if let Some(data) = inode.inline_data.as_ref() {
                        if data.len() > 0 { F2FS_BLOCK_SIZE as u64 } else { 0 }
                    } else {
                        inode.data_blocks().map(|extent| extent.length as u64).sum::<u64>()
                            * F2FS_BLOCK_SIZE as u64
                    } + xattr_allocated_size;
                    let object_attributes = inode_to_object_attributes(&inode);
                    let f2fs_properties = ObjectProperties {
                        refs: inode.header.links as u64,
                        allocated_size: f2fs_allocated_size,
                        data_attribute_size: inode.header.size,
                        creation_time: object_attributes.creation_time,
                        modification_time: object_attributes.modification_time,
                        access_time: object_attributes.access_time,
                        change_time: object_attributes.change_time,
                        sub_dirs: 0,
                        posix_attributes: object_attributes.posix_attributes,
                        dir_type: DirType::Normal,
                    };
                    ensure!(
                        fxfs_properties == f2fs_properties,
                        "properties mismatch for {}: fxfs {fxfs_properties:?}, f2fs \
                         {f2fs_properties:?}",
                        entry.filename
                    );
                    let fxfs_project_id = dir
                        .owner()
                        .get_project_for_node(object_id)
                        .await
                        .context("get_project_for_node")?;
                    ensure!(
                        fxfs_project_id == object_attributes.project_id,
                        "project_id mismatch for {}: fxfs {fxfs_project_id:?}, f2fs {:?}",
                        entry.filename,
                        object_attributes.project_id
                    );

                    if check_file_contents {
                        let inline_flags = inode.header.inline_flags;
                        if inline_flags.contains(InlineFlags::Data) {
                            let mut buffer =
                                handle.allocate_buffer(FXFS_BLOCK_SIZE.get() as usize).await;
                            let len =
                                handle.read_aligned(0, buffer.as_mut()).await.context("read")?;
                            let f2fs_block =
                                inode.inline_data.as_ref().context("Missing inline data")?;
                            ensure!(
                                &buffer.to_vec()[..len] == f2fs_block.as_ref(),
                                "Inline data mismatch for ino {object_id}"
                            );
                        } else {
                            let device = fxfs.device();
                            let mut fxfs_buffer =
                                device.allocate_buffer(FXFS_BLOCK_SIZE.get() as usize).await;
                            for i in 0..inode.header.block_size as u32 {
                                if let Some(f2fs_block) =
                                    f2fs.read_data(&inode, i).await.context("read f2fs data")?
                                {
                                    let len = handle
                                        .read_aligned(
                                            i as u64 * FXFS_BLOCK_SIZE,
                                            fxfs_buffer.as_mut(),
                                        )
                                        .await
                                        .context("read fxfs data")?;
                                    ensure!(
                                        &fxfs_buffer.to_vec()[..len] == &f2fs_block[..len],
                                        "File content mismatch for ino {object_id} block {i}"
                                    );
                                }
                            }
                        }

                        // Verify that the root digest matches when the verity bit is set. Can only
                        // be done with encryption keys, so only include when checking file
                        // contents.
                        if inode.header.advise_flags.contains(AdviseFlags::Verity) {
                            let (fxfs_descriptor, fxfs_root) = handle
                                .get_descriptor()
                                .await
                                .context("read fxfs verity descriptor")?
                                .with_context(|| {
                                    format!("fsverity on f2fs but not fxfs for ino {object_id}")
                                })?;
                            let extent = inode
                                .data_blocks()
                                .last()
                                .context("Must have a data block for verity")?;
                            let descriptor_block = extent.logical_block_num + extent.length - 1;
                            let descriptor_data = f2fs
                                .read_data(&inode, descriptor_block)
                                .await
                                .context("read f2fs verity descriptor")?
                                .context("Missing f2fs verity descriptor block")?;
                            let f2fs_descriptor = FsVerityDescriptor::from_bytes(&descriptor_data)
                                .context("Validating descriptor")?;
                            ensure!(
                                fxfs_root.as_slice() == f2fs_descriptor.root(),
                                "Verity root mismatch for ino {object_id}"
                            );
                            ensure!(
                                fxfs_descriptor.salt.unwrap_or_default().as_slice()
                                    == f2fs_descriptor.salt(),
                                "Verity salt mismatch for ino {object_id}"
                            );
                        }
                    }
                }
                FileType::Symlink => {
                    let raw_link = f2fs.read_raw_symlink(&inode).await?;
                    let is_inline = raw_link.len() <= MAX_INLINE_SYMLINK_SIZE;
                    let f2fs_allocated_size =
                        (if is_inline { 0 } else { F2FS_BLOCK_SIZE as u64 }) + xattr_allocated_size;
                    let expected_attributes = inode_to_object_attributes(&inode);

                    let fxfs_value = dir
                        .store()
                        .tree()
                        .find_value(&ObjectKey::object(object_id))
                        .await
                        .context("read fxfs symlink object")?;
                    let (fxfs_refs, fxfs_attributes, legacy_allocated_size) = match fxfs_value {
                        Some(ObjectValue::Object { kind, attributes, legacy_allocated_size }) => {
                            let refs = match kind {
                                ObjectKind::EncryptedSymlink { refs, link }
                                    if is_inline && dir.dir_type().is_encrypted() =>
                                {
                                    ensure!(
                                        link.as_ref() == raw_link.as_slice(),
                                        "inline encrypted symlink target mismatch for {}",
                                        entry.filename
                                    );
                                    refs
                                }
                                ObjectKind::Symlink { refs, link }
                                    if is_inline && !dir.dir_type().is_encrypted() =>
                                {
                                    ensure!(
                                        link.as_ref() == raw_link.as_slice(),
                                        "inline symlink target mismatch for {}",
                                        entry.filename
                                    );
                                    refs
                                }
                                ObjectKind::NonInlineSymlink { refs } if !is_inline => refs,
                                other => bail!(
                                    "unexpected fxfs symlink kind for {}: {other:?}",
                                    entry.filename
                                ),
                            };
                            (refs, attributes, legacy_allocated_size)
                        }
                        other => bail!(
                            "unexpected fxfs object value for symlink {}: {other:?}",
                            entry.filename
                        ),
                    };
                    let expected_refs = inode.header.links as u64;
                    ensure!(
                        fxfs_refs == expected_refs,
                        "refs mismatch for {}: fxfs {fxfs_refs}, f2fs {expected_refs}",
                        entry.filename
                    );
                    ensure!(
                        fxfs_attributes == expected_attributes,
                        "attributes mismatch for {}: fxfs {fxfs_attributes:?}, f2fs \
                         {expected_attributes:?}",
                        entry.filename
                    );
                    let fxfs_allocated_size = dir
                        .store()
                        .get_allocated_size(object_id, legacy_allocated_size)
                        .await
                        .context("read fxfs symlink allocated_size")?;
                    ensure!(
                        fxfs_allocated_size == f2fs_allocated_size,
                        "allocated_size mismatch for {}: fxfs {fxfs_allocated_size}, f2fs {f2fs_allocated_size}",
                        entry.filename
                    );

                    if check_file_contents {
                        let f2fs_link = f2fs.read_symlink(&inode).await?;
                        let fxfs_link = dir
                            .store()
                            .read_symlink(object_id)
                            .await
                            .context("failed to read fxfs symlink")?;
                        ensure!(
                            f2fs_link.as_ref() == fxfs_link.as_slice(),
                            "Symlink differs for inode {:?}",
                            inode.context
                        );
                    }
                }
                file_type => bail!("Unsupported file type {file_type:?} for {}", entry.filename),
            }
        }
    }
    Ok(())
}

/// Reserves disk regions in fxfs to ensure that we don't overwrite critical f2fs metadata.
/// `offset` specifies where the f2fs file system starts - typically 0 but may differ
///   if migrating across partition boundaries.
pub async fn reserve_f2fs_metadata<'a>(
    offset: u64,
    f2fs: &F2fsReader,
    f2fs_main_blkaddr: u32, // Start of the 'data' region.
    blocks: &HashSet<u32>,
    files_to_copy: &HashSet<u64>,
    transaction: &mut Transaction<'a>,
    handle: &'a DataObjectHandle<ObjectStore>,
) -> Result<(), Error> {
    let sb_a = SuperBlockInstance::A.first_extent();
    let sb_b = SuperBlockInstance::B.first_extent();
    let f2fs_metadata_end = offset + f2fs_main_blkaddr as u64 * F2FS_BLOCK_SIZE as u64;

    // F2FS metadata is at the start of the partition. Fxfs superblocks are also at the start.
    // We assume f2fs_main_blkaddr is large enough that f2fs metadata covers both Fxfs superblocks.
    // We reserve the f2fs metadata region, excluding Fxfs superblocks.

    // 1. Region before SB A.
    if offset < sb_a.start {
        let range = fxfs::round::round_down(offset, F2FS_BLOCK_SIZE as u64)..sb_a.start;
        if range.end > range.start {
            handle.extend(transaction, range).await.context("extend before sb_a")?;
        }
    }

    // 2. Region between SB A and SB B.
    let start = std::cmp::max(offset, sb_a.end);
    if start < sb_b.start {
        let range = fxfs::round::round_down(start, F2FS_BLOCK_SIZE as u64)..sb_b.start;
        if range.end > range.start {
            handle.extend(transaction, range).await.context("extend between sb_a and sb_b")?;
        }
    }

    // 3. Region after SB B.
    let start = std::cmp::max(offset, sb_b.end);
    // Assumption: f2fs_metadata_end > sb_b.end
    if start < f2fs_metadata_end {
        let range = fxfs::round::round_down(start, F2FS_BLOCK_SIZE as u64)
            ..fxfs::round::round_up(f2fs_metadata_end, F2FS_BLOCK_SIZE as u64).unwrap();
        if range.end > range.start {
            handle.extend(transaction, range).await.context("extend after sb_b")?;
        }
    }

    for &block in blocks {
        let start = offset + block as u64 * F2FS_BLOCK_SIZE as u64;
        let end = offset + (block as u64 + 1) * F2FS_BLOCK_SIZE as u64;
        let byte_range = fxfs::round::round_down(start, F2FS_BLOCK_SIZE as u64)
            ..fxfs::round::round_up(end, F2FS_BLOCK_SIZE as u64).unwrap();
        handle.extend(transaction, byte_range).await.context("extend c")?;
    }
    // TODO(https://fxbug.dev/394701234): We need to ensure that this works with a lot of files and very large
    // files.
    for ino in files_to_copy {
        let inode = f2fs.read_inode(*ino as u32).await?;
        for extent in inode.data_blocks() {
            let start = offset + extent.physical_block_num as u64 * F2FS_BLOCK_SIZE as u64;
            let end = offset
                + (extent.physical_block_num + extent.length) as u64 * F2FS_BLOCK_SIZE as u64;
            let byte_range = fxfs::round::round_down(start, F2FS_BLOCK_SIZE as u64)
                ..fxfs::round::round_up(end, F2FS_BLOCK_SIZE as u64).unwrap();
            ensure!(byte_range.start < byte_range.end, "invalid copy extent");
            handle.extend(transaction, byte_range).await.context("extend d")?;
        }
    }
    Ok(())
}

pub async fn deep_copy_files(
    offset: u64,
    f2fs: &F2fsReader,
    fxfs: &mut OpenFxFilesystem,
    vol: Arc<ObjectStore>,
    files_to_copy: HashSet<u64>,
) -> Result<(), Error> {
    for object_id in files_to_copy {
        let inode = f2fs.read_inode(object_id as u32).await?;
        let object = ObjectStore::open_object(&vol, object_id, HandleOptions::default()).await?;
        let inline_data = if inode.header.mode.is_symlink() {
            Some(f2fs.read_raw_symlink(&inode).await?)
        } else {
            inode.inline_data.as_deref().map(<[u8]>::to_vec)
        };
        if let Some(data) = inline_data {
            let (key_id, encrypt) = if inode.header.advise_flags.contains(AdviseFlags::Encrypted) {
                (FSCRYPT_KEY_ID, false)
            } else {
                (VOLUME_DATA_KEY_ID, true)
            };
            let mut buffer = object.allocate_buffer(FXFS_BLOCK_SIZE.get() as usize).await;
            let mut transaction = fxfs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(vol.store_object_id(), object_id)],
                    Options::default(),
                )
                .await
                .expect("new default encrypted file transaction");
            buffer.subslice_mut(..data.len()).copy_from_slice(&data);
            buffer.subslice_mut(data.len()..).fill(0);
            object
                .raw_multi_write(
                    &mut transaction,
                    AttributeId::DATA,
                    Some(key_id),
                    encrypt,
                    &[0..FXFS_BLOCK_SIZE.get()],
                    buffer.as_mut(),
                )
                .await
                .expect("write inline data");
            transaction.commit().await.expect("commit default encrypted file");
        } else {
            let verity_flag = inode.header.advise_flags.contains(AdviseFlags::Verity);
            let mut buffer = object.allocate_buffer(1024 * 1024).await;
            let mut blocks_iter = inode.data_blocks().peekable();
            let file_size_in_blocks = (inode.header.size.next_multiple_of(F2FS_BLOCK_SIZE as u64)
                / F2FS_BLOCK_SIZE as u64) as u32;
            while let Some(extent) = blocks_iter.next() {
                if extent.physical_block_num == NULL_ADDR || extent.physical_block_num == NEW_ADDR {
                    // Sparse block, skip. Fxfs handles sparse files.
                    continue;
                }
                let mut remaining = extent.length;
                let mut current_block_offset = extent.logical_block_num;
                let mut current_block_addr = extent.physical_block_num;

                while remaining > 0 {
                    if current_block_offset >= file_size_in_blocks {
                        ensure!(verity_flag, "Extents past eof on non-verity file");
                        // Verity extent without descriptor can be discarded.
                        if blocks_iter.peek().is_none() {
                            // At the end of extents. Skip to the last block for the descriptor.
                            let last_block_addr = current_block_addr + remaining - 1;
                            fxfs.device()
                                .read(
                                    offset + last_block_addr as u64 * F2FS_BLOCK_SIZE as u64,
                                    buffer.subslice_mut(..F2FS_BLOCK_SIZE as usize),
                                )
                                .await
                                .expect("read f2fs data block");
                            let data = buffer.to_vec();
                            let descriptor =
                                FsVerityDescriptor::from_bytes(&data[..F2FS_BLOCK_SIZE as usize])?;
                            ensure!(
                                descriptor.file_size == inode.header.size,
                                "Verity file size mismatch"
                            );
                            // The whole data section should be finished. We can set verity here.
                            object.enable_verity(descriptor.fio_verification_options()).await?;
                        }
                        break;
                    }
                    let chunk_len =
                        std::cmp::min(remaining, (buffer.len() / F2FS_BLOCK_SIZE as usize) as u32);
                    let byte_len = chunk_len as usize * F2FS_BLOCK_SIZE as usize;

                    fxfs.device()
                        .read(
                            offset + current_block_addr as u64 * F2FS_BLOCK_SIZE as u64,
                            buffer.subslice_mut(0..byte_len),
                        )
                        .await
                        .expect("read f2fs data block");

                    let mut transaction = fxfs
                        .root_store()
                        .new_transaction(
                            lock_keys![LockKey::object(vol.store_object_id(), object_id)],
                            Options::default(),
                        )
                        .await
                        .expect("new default encrypted file transaction");
                    object
                        .raw_multi_write(
                            &mut transaction,
                            AttributeId::DATA,
                            Some(VOLUME_DATA_KEY_ID),
                            /* encrypt: */ true,
                            &[current_block_offset as u64 * FXFS_BLOCK_SIZE
                                ..(current_block_offset + chunk_len) as u64 * FXFS_BLOCK_SIZE],
                            buffer.subslice_mut(0..byte_len),
                        )
                        .await
                        .expect("write data block");
                    transaction.commit().await.expect("commit default encrypted file");

                    remaining -= chunk_len;
                    current_block_offset += chunk_len;
                    current_block_addr += chunk_len;
                }
            }
        }
    }
    Ok(())
}

/// Copies extended attributes larger than `MAX_INLINE_XATTR_SIZE` that could not be stored inline
/// during [`migrate`]. Must be called after allocations are enabled on the Fxfs filesystem.
///
/// Note: Writing an out-of-line xattr on an fscrypt object loads its existing key set to add
/// `VOLUME_DATA_KEY_ID` on demand. If fscrypt wrapping keys are already loaded in `vol`'s `Crypt`
/// service, the `Crypt` implementation must be able to unwrap/register those keys (for example,
/// `RemoteCrypt::new_with_device` when inline encryption key tokens are returned); otherwise
/// wrapping keys should be added only after migration completes.
pub async fn copy_large_xattrs(
    f2fs: &F2fsReader,
    vol: &Arc<ObjectStore>,
    xattrs_to_copy: &[LargeXattrObject],
) -> Result<(), Error> {
    for &LargeXattrObject { ino, object_id } in xattrs_to_copy {
        let inode = f2fs.read_inode(ino).await?;
        let handle =
            StoreObjectHandle::new(vol.clone(), object_id, HandleOptions::default(), false);
        for xattr in &inode.xattr {
            let ClassifiedXattr::Migrated(name) = classify_xattr(xattr)? else {
                continue;
            };
            if xattr.value.len() > MAX_INLINE_XATTR_SIZE {
                handle
                    .set_extended_attribute(
                        name,
                        xattr.value.to_vec(),
                        SetExtendedAttributeMode::Create,
                    )
                    .await?;
            }
        }
    }
    Ok(())
}

/// Creates an Fxfs filesystem inside a device containing an f2fs filesystem using
/// free space, then rebuilds Fxfs metadata for the f2fs files such that they can be
/// read from Fxfs without requiring two copies of the data.
/// Note that once mounted in either format, the other filesystem will become invalid
/// Migrates an f2fs image to fxfs.
pub async fn migrate_device(
    offset: u64,
    device: DeviceHolder,
    crypt: Arc<dyn Crypt>,
) -> Result<(), Error> {
    let image_builder_mode =
        if offset > FXFS_BLOCK_SIZE { SuperBlockInstance::A } else { SuperBlockInstance::B };
    let mut fxfs = FxFilesystemBuilder::new()
        .trim_config(None)
        .image_builder_mode(Some(image_builder_mode))
        .format(device)
        .await
        .context("Failed to format Fxfs")?;

    {
        let device = fxfs.device();
        let block_size = device.block_size() as u64;
        ensure!(offset % block_size == 0, "offset must be block aligned");
        let start_block = offset / block_size;
        let num_blocks = device.block_count() - start_block;

        let ranged_device = Arc::new(
            RangedDevice::new(
                device.clone(),
                start_block * block_size..(start_block + num_blocks) * block_size,
            )
            .expect("create ranged device"),
        );
        let f2fs =
            F2fsReader::open_device(ranged_device).await.context("Failed to open f2fs image")?;

        fxfs.journal().set_filesystem_uuid(&f2fs.superblock().uuid).expect("set uuid");

        let root_ino = f2fs.root_ino();
        let root_directory_object_id =
            NonZero::new(root_ino as u64).ok_or_else(|| anyhow!("Invalid f2fs root inode 0"))?;
        let graveyard_ino = f2fs.max_ino().checked_add(1).ok_or_else(|| {
            anyhow!("f2fs max_ino {} overflows u32 for graveyard object ID", f2fs.max_ino())
        })?;
        ensure!(
            graveyard_ino != root_ino,
            "f2fs graveyard object ID {graveyard_ino} collides with root inode {root_ino}"
        );
        let graveyard_directory_object_id =
            NonZero::new(graveyard_ino as u64).expect("graveyard_ino is non-zero after add(1)");

        // Create a "userdata" volume in fxfs with the same root directory object ID as f2fs,
        // low 32-bit object IDs (matching fresh Starnix volumes), and an explicit graveyard ID
        // above `f2fs.max_ino()` so it cannot collide with migrated f2fs inodes.
        let root_volume = root_volume(fxfs.clone()).await.expect("Opening root volume");
        let vol = root_volume
            .new_volume(
                "userdata",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt), ..StoreOptions::default() },
                    low_32_bit_object_ids: true,
                    root_directory_object_id: Some(root_directory_object_id),
                    graveyard_directory_object_id: Some(graveyard_directory_object_id),
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("Opening volume");
        let root_dir =
            Directory::open_unchecked(vol.clone(), vol.root_directory_object_id(), DirType::Normal);

        // Copy everything from f2fs to userdata, reusing existing extents.
        let mut files_to_copy = HashSet::new();
        let mut xattrs_to_copy = Vec::new();
        let mut f2fs_metadata_blocks = HashSet::new();
        migrate(
            offset,
            &f2fs,
            &mut fxfs,
            root_ino,
            root_dir,
            &mut files_to_copy,
            &mut xattrs_to_copy,
            &mut f2fs_metadata_blocks,
            |_| {},
        )
        .await?;

        let metadata_object_handle;
        let mut transaction = fxfs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new reserve f2fs metadata transaction");
        metadata_object_handle = ObjectStore::create_object(
            &fxfs.root_store(),
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("failed to create object");
        transaction.add(
            fxfs.root_store().store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_entry(
                    fxfs.root_store().graveyard_directory_object_id(),
                    metadata_object_handle.object_id(),
                ),
                ObjectValue::Some,
            ),
        );

        reserve_f2fs_metadata(
            offset,
            &f2fs,
            f2fs.superblock().main_blkaddr,
            &f2fs_metadata_blocks,
            &files_to_copy,
            &mut transaction,
            &metadata_object_handle,
        )
        .await?;
        transaction.commit().await.context("commit reserve txn")?;

        // All required reserved regions should have been marked allocated so it should be safe
        // from here on to perform allocations.
        fxfs.enable_allocations();
        deep_copy_files(offset, &f2fs, &mut fxfs, vol.clone(), files_to_copy).await?;
        copy_large_xattrs(&f2fs, &vol, &xattrs_to_copy).await?;
        fxfs.close().await.expect("close fxfs");
    }
    let actual_size = fxfs.allocator().maximum_offset();
    println!("Final filesystem size is {actual_size}.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_project_id() {
        let extra_too_small = InodeExtraAttr {
            extra_size: 4,
            inline_xattr_size: 0,
            project_id: 42,
            inode_checksum: 0,
            creation_time: 0,
            creation_time_nanos: 0,
            compressed_blocks: 0,
            compression_algorithm: 0,
            log_cluster_size: 0,
            compression_flags: 0,
        };
        assert_eq!(extract_project_id(&extra_too_small), None);

        let extra_zero = InodeExtraAttr { extra_size: 8, project_id: 0, ..extra_too_small };
        assert_eq!(extract_project_id(&extra_zero), None);

        let extra_valid = InodeExtraAttr { extra_size: 8, project_id: 42, ..extra_too_small };
        assert_eq!(extract_project_id(&extra_valid), ProjectId::new(42));
    }

    #[test]
    fn test_clamp_timestamp() {
        // Test negative seconds
        assert_eq!(clamp_timestamp(-1, 0), Timestamp::from_secs_and_nanos(0, 0));
        assert_eq!(clamp_timestamp(-100, 500), Timestamp::from_secs_and_nanos(0, 0));

        // Test zero seconds
        assert_eq!(clamp_timestamp(0, 0), Timestamp::from_secs_and_nanos(0, 0));
        assert_eq!(clamp_timestamp(0, 999_999_999), Timestamp::from_secs_and_nanos(0, 999_999_999));

        // Test positive seconds
        assert_eq!(clamp_timestamp(1, 0), Timestamp::from_secs_and_nanos(1, 0));
        assert_eq!(clamp_timestamp(100, 500), Timestamp::from_secs_and_nanos(100, 500));
        assert_eq!(
            clamp_timestamp(i64::MAX, 999_999_999),
            Timestamp::from_secs_and_nanos(i64::MAX as u64, 999_999_999)
        );
    }

    #[test]
    fn test_classify_xattr() {
        let mk = |index, name: &[u8]| XattrEntry {
            index,
            name: name.to_vec().into_boxed_slice(),
            value: Box::default(),
        };

        let max_user_suffix = vec![b'a'; MAX_XATTR_NAME_SIZE - b"user.".len()];
        let expected_max_name = [b"user.".as_slice(), &max_user_suffix].concat();
        assert_eq!(
            classify_xattr(&mk(XattrIndex::User, &max_user_suffix)).unwrap(),
            ClassifiedXattr::Migrated(expected_max_name)
        );

        let too_long_user_suffix = vec![b'a'; MAX_XATTR_NAME_SIZE - b"user.".len() + 1];
        assert!(classify_xattr(&mk(XattrIndex::User, &too_long_user_suffix)).is_err());

        assert_eq!(
            classify_xattr(&mk(XattrIndex::Security, b"selinux")).unwrap(),
            ClassifiedXattr::Migrated(b"security.selinux".to_vec())
        );
        assert_eq!(
            classify_xattr(&mk(XattrIndex::Security, b"sehash")).unwrap(),
            ClassifiedXattr::Migrated(b"security.sehash".to_vec())
        );
        assert!(classify_xattr(&mk(XattrIndex::Security, b"capability")).is_err());

        assert_eq!(
            classify_xattr(&mk(XattrIndex::Encryption, b"c")).unwrap(),
            ClassifiedXattr::Ignored
        );
        assert_eq!(
            classify_xattr(&mk(XattrIndex::PosixAclAccess, b"")).unwrap(),
            ClassifiedXattr::Ignored
        );
        assert_eq!(classify_xattr(&mk(XattrIndex::Verity, b"v")).unwrap(), ClassifiedXattr::Verity);
        assert!(classify_xattr(&mk(XattrIndex::Trusted, b"foo")).is_err());
    }
}
