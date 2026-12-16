// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![allow(non_upper_case_globals)]
// Expects are used for programming errors.
#![allow(clippy::unwrap_in_result)]

use bitflags::bitflags;
use kernel_mapped_vmo::KernelMappedVmo;
use starnix_core::mm::memory::MemoryObject;
use starnix_core::mm::{
    DesiredAddress, IOVecPtr, MappingName, MappingOptions, MemoryAccessor, MemoryAccessorExt,
    PAGE_SIZE, ProtectionFlags,
};
use starnix_core::task::CurrentTask;
use starnix_core::vfs::socket::syscalls::{
    MsgHdr, MsgHdrPtr, MsgHdrRef, WithAlternateBuffer, recvmsg_impl, sys_recvfrom, sys_sendmsg,
    sys_sendto,
};
use starnix_core::vfs::syscalls::{
    do_pread, do_pwrite, do_read as vfs_do_read, do_readv, do_write as vfs_do_write, do_writev,
};
use starnix_core::vfs::{
    Anon, FdNumber, FileHandle, FileObject, FileOps, fileops_impl_dataless,
    fileops_impl_nonseekable, fileops_impl_noop_sync,
};
use starnix_logging::track_stub;
use starnix_sync::{IoUringStateLock, LockDepMutex};
use starnix_syscalls::{SUCCESS, SyscallResult};
use starnix_types::user_buffer::{UserBuffer, UserBuffers};
use starnix_uapi::errors::Errno;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::user_value::UserValue;
use starnix_uapi::{
    IORING_FEAT_SINGLE_MMAP, IORING_OFF_CQ_RING, IORING_OFF_SQ_RING, IORING_OFF_SQES, errno, error,
    io_cqring_offsets, io_sqring_offsets, io_uring_cqe, io_uring_op, io_uring_op_IORING_OP_LAST,
    io_uring_op_IORING_OP_NOP, io_uring_op_IORING_OP_READ, io_uring_op_IORING_OP_READ_FIXED,
    io_uring_op_IORING_OP_READV, io_uring_op_IORING_OP_RECV, io_uring_op_IORING_OP_RECVMSG,
    io_uring_op_IORING_OP_SEND, io_uring_op_IORING_OP_SENDMSG, io_uring_op_IORING_OP_WRITE,
    io_uring_op_IORING_OP_WRITE_FIXED, io_uring_op_IORING_OP_WRITEV, io_uring_params, io_uring_sqe,
    io_uring_sqe_flags_bit_IOSQE_ASYNC_BIT, io_uring_sqe_flags_bit_IOSQE_BUFFER_SELECT_BIT,
    io_uring_sqe_flags_bit_IOSQE_CQE_SKIP_SUCCESS_BIT, io_uring_sqe_flags_bit_IOSQE_FIXED_FILE_BIT,
    io_uring_sqe_flags_bit_IOSQE_IO_DRAIN_BIT, io_uring_sqe_flags_bit_IOSQE_IO_HARDLINK_BIT,
    io_uring_sqe_flags_bit_IOSQE_IO_LINK_BIT, off_t, socklen_t, uapi,
};
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::Arc;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

// See https://github.com/google/gvisor/blob/master/pkg/abi/linux/iouring.go#L47
pub const IORING_MAX_ENTRIES: u32 = 1 << 15; // 32768
const IORING_MAX_CQ_ENTRIES: u32 = 2 * IORING_MAX_ENTRIES;

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct IoRingSetupFlags: u32 {
        const IoPoll = starnix_uapi::IORING_SETUP_IOPOLL;
        const SqPoll = starnix_uapi::IORING_SETUP_SQPOLL;
        const SqAff = starnix_uapi::IORING_SETUP_SQ_AFF;
        const CqSize = starnix_uapi::IORING_SETUP_CQSIZE;
        const Clamp = starnix_uapi::IORING_SETUP_CLAMP;
        const AttachWq = starnix_uapi::IORING_SETUP_ATTACH_WQ;
        const RDisabled = starnix_uapi::IORING_SETUP_R_DISABLED;
        const SubmitAll = starnix_uapi::IORING_SETUP_SUBMIT_ALL;
        const CoopTaskRun = starnix_uapi::IORING_SETUP_COOP_TASKRUN;
        const TaskRunFlag = starnix_uapi::IORING_SETUP_TASKRUN_FLAG;
        const SqE128 = starnix_uapi::IORING_SETUP_SQE128;
        const CqE32 = starnix_uapi::IORING_SETUP_CQE32;
        const SingleIssuer = starnix_uapi::IORING_SETUP_SINGLE_ISSUER;
        const DeferTaskRun = starnix_uapi::IORING_SETUP_DEFER_TASKRUN;
        const NoMmap = starnix_uapi::IORING_SETUP_NO_MMAP;
        const RegisteredFdOnly = starnix_uapi::IORING_SETUP_REGISTERED_FD_ONLY;
        const NoSqArray = starnix_uapi::IORING_SETUP_NO_SQARRAY;

        /// The flags that we support. Specifying a flag outside of this set will generate an
        /// error.
        const SupportedFlags = starnix_uapi::IORING_SETUP_CQSIZE |
                               starnix_uapi::IORING_SETUP_COOP_TASKRUN |
                               starnix_uapi::IORING_SETUP_TASKRUN_FLAG |
                               starnix_uapi::IORING_SETUP_SINGLE_ISSUER |
                               starnix_uapi::IORING_SETUP_DEFER_TASKRUN;

        /// The flags that we ignore. Specifying a flags in this set will not generate an
        /// error but will have no effect.
        // TODO(https://fxbug.dev/297431387): Implement these flags.
        const IgnoredFlags = starnix_uapi::IORING_SETUP_COOP_TASKRUN |
                             starnix_uapi::IORING_SETUP_TASKRUN_FLAG |
                             starnix_uapi::IORING_SETUP_SINGLE_ISSUER |
                             starnix_uapi::IORING_SETUP_DEFER_TASKRUN;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    struct SqEntryFlags: u8 {
        const FIXED_FILE = 1 << io_uring_sqe_flags_bit_IOSQE_FIXED_FILE_BIT;
        const IO_DRAIN = 1 << io_uring_sqe_flags_bit_IOSQE_IO_DRAIN_BIT;
        const IO_LINK = 1 << io_uring_sqe_flags_bit_IOSQE_IO_LINK_BIT;
        const IO_HARDLINK = 1 << io_uring_sqe_flags_bit_IOSQE_IO_HARDLINK_BIT;
        const ASYNC = 1 << io_uring_sqe_flags_bit_IOSQE_ASYNC_BIT;
        const BUFFER_SELECT = 1 << io_uring_sqe_flags_bit_IOSQE_BUFFER_SELECT_BIT;
        const CQE_SKIP_SUCCESS = 1 << io_uring_sqe_flags_bit_IOSQE_CQE_SKIP_SUCCESS_BIT;
    }
}

impl IoRingSetupFlags {
    fn build_and_validate_from(value: u32) -> Result<Self, Errno> {
        let Some(flags) = IoRingSetupFlags::from_bits(value) else {
            track_stub!(
                TODO("https://fxbug.dev/297431387"),
                "io_uring_setup undefined flag(s)",
                value
            );
            return error!(EINVAL);
        };

        let unsupported_flags = flags.difference(IoRingSetupFlags::SupportedFlags);
        if !unsupported_flags.is_empty() {
            track_stub!(
                TODO("https://fxbug.dev/297431387"),
                "io_uring_setup unsupported flags",
                unsupported_flags.bits()
            );
            return error!(EINVAL);
        }
        let ignored_flags = flags.intersection(IoRingSetupFlags::IgnoredFlags);
        if !ignored_flags.is_empty() {
            track_stub!(
                TODO("https://fxbug.dev/297431387"),
                "io_uring_setup ignored flags",
                ignored_flags.bits()
            );
        }

        // IORING_SETUP_COOP_TASKRUN requires IORING_SETUP_SINGLE_ISSUER
        if flags.contains(IoRingSetupFlags::DeferTaskRun)
            && !flags.contains(IoRingSetupFlags::SingleIssuer)
        {
            return error!(EINVAL);
        }

        return Ok(flags);
    }
}

type RingIndex = u32;

type UserRingBufferHeader = uapi::io_uring_buf_ring__bindgen_ty_1__bindgen_ty_1;
type UserRingBufferEntry = uapi::io_uring_buf;

static_assertions::const_assert_eq!(
    std::mem::size_of::<u16>(),
    uapi::size_of_field!(UserRingBufferHeader, tail)
);
static_assertions::const_assert_eq!(
    std::mem::size_of::<UserRingBufferHeader>(),
    std::mem::size_of::<UserRingBufferEntry>()
);

/// The control header at the start of the shared buffer.
///
/// This structure is not declared in the Linux UAPI. Instead, userspace learns about its structure
/// from the SQ and CQ offsets returned by `io_uring_setup()`.
///
/// We determined this structure by running `io_uring_setup()` and observing the placement of each
/// field. The total size of the structure is 64 bytes, which we determined by looking at the
/// offset of the cqes offset. It's likely that many of the bytes at the end of this structure are
/// just padding for alignment.
#[repr(C)]
#[derive(Debug, Default, Copy, Clone, IntoBytes, FromBytes, KnownLayout, Immutable)]
struct ControlHeader {
    /// The index of the first element in the submission queue.
    ///
    /// These values use the full range of u32, wrapping around on overflow. To find the entry in
    /// the ring buffer, you need to take this index modulo `sq_ring_entries` or, equivalently,
    /// mask this value with `sq_ring_mask`.
    sq_head: u32,

    /// The index of the first element beyond the end of the submission queue.
    ///
    /// The number of items in the queue is defined to be `sq_tail` - `sq_head`, which means the
    /// queue is empty if the head and tail are equal.
    sq_tail: u32,

    /// The index of the first element in the completion queue.
    ///
    /// These values use the full range of u32, wrapping around on overflow. To find the entry in
    /// the ring buffer, you need to take this index modulo `cq_ring_entries` or, equivalently,
    /// mask this value with `cq_ring_mask`.
    cq_head: u32,

    /// The index of the first element beyond the end of the completion queue.
    ///
    /// The number of items in the queue is defined to be `cq_tail` - `cq_head`, which means the
    /// queue is empty if the head and tail are equal.
    cq_tail: u32,

    /// The mask to apply to map `sq_head` and `sq_tail` into the ring buffer.
    sq_ring_mask: u32,

    /// The mask to apply to map `cq_head` and `cq_tail` into the ring buffer.
    cq_ring_mask: u32,

    /// The number of entries in the submission queue.
    sq_ring_entries: u32,

    /// The number of entries in the completion queue.
    cq_ring_entries: u32,

    /// The number of submission queue entries that were dropped for being malformed.
    sq_dropped: u32,

    sq_flags: u32,
    cq_flags: u32,

    /// The number of completion queue entries that were not placed in the completion queue because
    /// there were no slots available in the ring buffer.
    cq_overflow: u32,

    _padding: [u8; 16],
}

const RING_ALIGNMENT: usize = 64;

// From params.cq_off.cqes reported by sys_io_uring_setup.
static_assertions::const_assert_eq!(std::mem::size_of::<ControlHeader>(), RING_ALIGNMENT);

/// An entry in the submission queue.
///
/// We cannot use the bindgen type generated for `io_uring_sqe` directly because that type contains
/// unions. Instead, we redefine the type here and assert that the layout matches the one that
/// defined by bindgen.
#[repr(C)]
#[derive(Debug, Default, Copy, Clone, IntoBytes, FromBytes, KnownLayout, Immutable)]
struct SqEntry {
    opcode: u8,
    flags: u8,
    ioprio: u16,
    raw_fd: i32,
    field0: u64,
    field1: u64,
    len: u32,
    op_flags: u32,
    user_data: u64,
    buf_index_or_group: u16,
    personality: u16,
    field2: u32,
    field3: [u64; 2usize],
}

uapi::check_same_layout! {
    SqEntry = io_uring_sqe {
        opcode => opcode,
        flags => flags,
        ioprio => ioprio,
        raw_fd => fd,
        field0 => __bindgen_anon_1,
        field1 => __bindgen_anon_2,
        len => len,
        op_flags => __bindgen_anon_3,
        user_data => user_data,
        buf_index_or_group => __bindgen_anon_4,
        personality => personality,
        field2 => __bindgen_anon_5,
        field3 => __bindgen_anon_6,
    }
}

impl SqEntry {
    fn complete(&self, result: Result<SyscallResult, Errno>, flags: u32) -> CqEntry {
        let res = match result {
            Ok(return_value) => return_value.value() as i32,
            Err(errno) => errno.return_value() as i32,
        };
        CqEntry { user_data: self.user_data, res, flags }
    }

    fn fd(&self) -> FdNumber {
        FdNumber::from_raw(self.raw_fd)
    }

    fn iovec_addr(&self) -> IOVecPtr {
        IOVecPtr::new(self.field1.into())
    }

    fn iovec_count(&self) -> UserValue<i32> {
        (self.len as i32).into()
    }

    fn address(&self) -> UserAddress {
        self.field1.into()
    }

    fn length(&self) -> usize {
        self.len as usize
    }

    fn offset(&self) -> off_t {
        self.field0 as off_t
    }

    fn buf_index(&self) -> usize {
        self.buf_index_or_group as usize
    }

    fn group(&self) -> u16 {
        self.buf_index_or_group
    }
}

/// An entry in the completion queue.
///
/// We cannot use the bindgen type generated for `io_uring_cqe` directly because that type contains
/// a variable length array. Instead, we redefine the type here and assert that the layout matches
/// the one that defined by bindgen.
#[repr(C)]
#[derive(Debug, Default, Copy, Clone, IntoBytes, FromBytes, KnownLayout, Immutable)]
struct CqEntry {
    pub user_data: u64,
    pub res: i32,
    pub flags: u32,
}

static_assertions::assert_eq_size!(CqEntry, io_uring_cqe);
static_assertions::const_assert_eq!(
    std::mem::offset_of!(CqEntry, user_data),
    std::mem::offset_of!(io_uring_cqe, user_data)
);
static_assertions::const_assert_eq!(
    std::mem::offset_of!(CqEntry, res),
    std::mem::offset_of!(io_uring_cqe, res)
);
static_assertions::const_assert_eq!(
    std::mem::offset_of!(CqEntry, flags),
    std::mem::offset_of!(io_uring_cqe, flags)
);

const CQES_OFFSET: usize = std::mem::size_of::<ControlHeader>();

#[inline]
fn align_ring_field(offset: usize) -> usize {
    offset.next_multiple_of(RING_ALIGNMENT)
}
#[derive(Debug)]
struct IoUringMetadata {
    /// The number of entries in the submission queue.
    sq_entries: u32,

    /// The number of entries in the completion queue.
    cq_entries: u32,
}

impl IoUringMetadata {
    /// The offset of the completion queue entry with the given index.
    ///
    /// The offset is from the start of the `ring_buffer` VMO.
    fn cq_entry_offset(&self, index: u32) -> usize {
        let index = index % self.cq_entries;
        CQES_OFFSET + index as usize * std::mem::size_of::<io_uring_cqe>()
    }

    /// The offset of first completion queue entry in the `ring_buffer` VMO.
    fn cqes_offset(&self) -> usize {
        CQES_OFFSET
    }

    /// The offset of submission queue indirection array in the `ring_buffer` VMO.
    fn array_offset(&self) -> usize {
        CQES_OFFSET
            + align_ring_field(self.cq_entries as usize * std::mem::size_of::<io_uring_cqe>())
    }

    /// The offset of submission queue indirection array entry with the given index in the
    /// `ring_buffer` VMO.
    fn array_entry_offset(&self, index: u32) -> usize {
        let index = index % self.sq_entries;
        self.array_offset() + index as usize * std::mem::size_of::<RingIndex>()
    }

    /// The number of bytes in the `ring_buffer` VMO.
    fn ring_buffer_size(&self) -> usize {
        self.array_offset() + self.sq_entries as usize * std::mem::size_of::<RingIndex>()
    }

    /// The offset of the submission queue entry with the given index in the `sq_entries` VMO.
    ///
    /// This index is the actual index of the submission queue entry, after indirecting through the
    /// indirection array.
    fn sq_entry_offset(&self, index: u32) -> usize {
        let index = index % self.sq_entries;
        index as usize * std::mem::size_of::<io_uring_sqe>()
    }

    /// The number of bytes in the `sq_entries` VMO.
    fn sq_entries_size(&self) -> usize {
        self.sq_entries as usize * std::mem::size_of::<io_uring_sqe>()
    }
}

#[repr(u32)]
enum Op {
    NOP = io_uring_op_IORING_OP_NOP,
    Read = io_uring_op_IORING_OP_READ,
    ReadV = io_uring_op_IORING_OP_READV,
    ReadFixed = io_uring_op_IORING_OP_READ_FIXED,
    Recv = io_uring_op_IORING_OP_RECV,
    RecvMsg = io_uring_op_IORING_OP_RECVMSG,
    Send = io_uring_op_IORING_OP_SEND,
    SendMsg = io_uring_op_IORING_OP_SENDMSG,
    Write = io_uring_op_IORING_OP_WRITE,
    WriteV = io_uring_op_IORING_OP_WRITEV,
    WriteFixed = io_uring_op_IORING_OP_WRITE_FIXED,
}

impl Op {
    fn from_code(opcode: io_uring_op) -> Result<Op, Errno> {
        match opcode {
            io_uring_op_IORING_OP_NOP => Ok(Self::NOP),
            io_uring_op_IORING_OP_READ => Ok(Self::Read),
            io_uring_op_IORING_OP_READV => Ok(Self::ReadV),
            io_uring_op_IORING_OP_READ_FIXED => Ok(Self::ReadFixed),
            io_uring_op_IORING_OP_RECV => Ok(Self::Recv),
            io_uring_op_IORING_OP_RECVMSG => Ok(Self::RecvMsg),
            io_uring_op_IORING_OP_SEND => Ok(Self::Send),
            io_uring_op_IORING_OP_SENDMSG => Ok(Self::SendMsg),
            io_uring_op_IORING_OP_WRITE => Ok(Self::Write),
            io_uring_op_IORING_OP_WRITEV => Ok(Self::WriteV),
            io_uring_op_IORING_OP_WRITE_FIXED => Ok(Self::WriteFixed),
            0..io_uring_op_IORING_OP_LAST => {
                track_stub!(
                    TODO("https://fxbug.dev/297431387"),
                    "io_uring_enter unimplemented op",
                    opcode
                );
                error!(EOPNOTSUPP)
            }
            _ => error!(EINVAL),
        }
    }
}

/// Memory the IoUring shares with userspace, mapped into kernel memory for direct memory accesses.
#[derive(Debug)]
struct IoUringQueue {
    /// Metadata about the layout of this memory.
    metadata: IoUringMetadata,

    /// Kernel mapping of the primary ring buffer VMO for direct memory accesses.
    ///
    /// The ring buffer's memory layout is as follows:
    ///
    ///   ControlHeader
    ///   N completion queue entries
    ///   An array of u32 values used to indirect indices to the submission queue entries
    ///
    /// The ControlHeader is a fixed size, which means the completion queue entries always start
    /// at the same offset in this VMO.
    ring_buffer_mapping: KernelMappedVmo,

    /// Kernel mapping of the submission queue entries VMO for direct memory accesses.
    ///
    /// These entries are not necessarily populated in order. Instead, userspace uses the array of
    /// submission queue indices in the ring buffer in order. That array gives the indices of
    /// the actual submission queue entries.
    ///
    /// IoUring uses this index indirection scheme because submission queue entries do not always
    /// complete in the same order they were submitted.
    sq_entries_mapping: KernelMappedVmo,

    /// Kernel-owned submission queue consumer index, published to `ControlHeader.sq_head`.
    sq_head: u32,

    /// Kernel-owned completion queue producer index, published to `ControlHeader.cq_tail`.
    cq_tail: u32,

    /// Kernel-owned completion queue overflow count, published to `ControlHeader.cq_overflow`.
    cq_overflow: u32,
}

impl IoUringQueue {
    /// Creates the backing ring buffer and SQE VMOs and maps both into kernel memory.
    ///
    /// Returns the mapped queue alongside the backing ring buffer and SQE `MemoryObject`s for
    /// userspace `mmap(2)` requests.
    fn new(
        metadata: IoUringMetadata,
    ) -> Result<(Self, Arc<MemoryObject>, Arc<MemoryObject>), Errno> {
        let (ring_buffer_mapping, ring_buffer) =
            KernelMappedVmo::allocate(metadata.ring_buffer_size(), b"io_uring:ring")
                .map_err(|_| errno!(ENOMEM))?;
        let (sq_entries_mapping, sq_entries) =
            KernelMappedVmo::allocate(metadata.sq_entries_size(), b"io_uring:sqes")
                .map_err(|_| errno!(ENOMEM))?;

        Ok((
            Self {
                metadata,
                ring_buffer_mapping,
                sq_entries_mapping,
                sq_head: 0,
                cq_tail: 0,
                cq_overflow: 0,
            },
            Arc::new(ring_buffer.into()),
            Arc::new(sq_entries.into()),
        ))
    }

    fn write_header(&mut self, header: ControlHeader) {
        self.ring_buffer_mapping
            .write_object_at(0, &header)
            .expect("ControlHeader fits in ring buffer mapping");
        self.sq_head = header.sq_head;
        self.cq_tail = header.cq_tail;
        self.cq_overflow = header.cq_overflow;
    }

    fn write_sq_head(&mut self, value: u32) {
        self.ring_buffer_mapping
            .store_u32_release(std::mem::offset_of!(ControlHeader, sq_head), value)
            .expect("sq_head offset is valid and aligned in ring buffer mapping");
        self.sq_head = value;
    }

    fn read_sq_tail(&self) -> u32 {
        self.ring_buffer_mapping
            .load_u32_acquire(std::mem::offset_of!(ControlHeader, sq_tail))
            .expect("sq_tail offset is valid and aligned in ring buffer mapping")
    }

    fn read_cq_head(&self) -> u32 {
        self.ring_buffer_mapping
            .load_u32_acquire(std::mem::offset_of!(ControlHeader, cq_head))
            .expect("cq_head offset is valid and aligned in ring buffer mapping")
    }

    fn write_cq_tail(&mut self, value: u32) {
        self.ring_buffer_mapping
            .store_u32_release(std::mem::offset_of!(ControlHeader, cq_tail), value)
            .expect("cq_tail offset is valid and aligned in ring buffer mapping");
        self.cq_tail = value;
    }

    fn read_array_entry(&self, index: u32) -> u32 {
        let offset = self.metadata.array_entry_offset(index);
        self.ring_buffer_mapping
            .load_u32_relaxed(offset)
            .expect("array entry offset is valid and aligned in ring buffer mapping")
    }

    fn read_sq_entry(&self, index: u32) -> SqEntry {
        let sqe_index = self.read_array_entry(index);
        let offset = self.metadata.sq_entry_offset(sqe_index);
        self.sq_entries_mapping
            .read_object_at(offset)
            .expect("SQ entry offset is valid in sq_entries mapping")
    }

    fn write_cq_entry(&mut self, index: u32, entry: &CqEntry) {
        let offset = self.metadata.cq_entry_offset(index);
        self.ring_buffer_mapping
            .write_object_at(offset, entry)
            .expect("CQ entry offset is valid in ring buffer mapping");
    }

    fn increment_overflow(&mut self) {
        let next = self.cq_overflow.saturating_add(1);
        self.ring_buffer_mapping
            .store_u32_release(std::mem::offset_of!(ControlHeader, cq_overflow), next)
            .expect("cq_overflow offset is valid and aligned in ring buffer mapping");
        self.cq_overflow = next;
    }

    /// Returns the number of submission queue entries currently available, clamped to the ring
    /// capacity so an untrusted `sq_tail` cannot force more than `sq_entries` iterations.
    fn pending_sq_entries(&self) -> u32 {
        self.read_sq_tail().wrapping_sub(self.sq_head).min(self.metadata.sq_entries)
    }

    /// Pop an entry off the submission queue and update the head to let userspace queue more
    /// entries.
    ///
    /// Returns `None` if the submission queue is empty.
    fn pop_sq_entry(&mut self) -> Option<SqEntry> {
        let tail = self.read_sq_tail();
        let head = self.sq_head;
        if head != tail {
            let sq_entry = self.read_sq_entry(head);
            self.write_sq_head(head.wrapping_add(1));
            Some(sq_entry)
        } else {
            None
        }
    }

    /// Push an entry onto the completion queue and update the tail to let userspace know a new
    /// entry is available.
    ///
    /// If there is no room in the completion queue, this function will increment the overflow
    /// counter.
    fn push_cq_entry(&mut self, entry: &CqEntry) {
        let head = self.read_cq_head();
        let tail = self.cq_tail;
        if tail.wrapping_sub(head) >= self.metadata.cq_entries {
            self.increment_overflow();
        } else {
            self.write_cq_entry(tail, entry);
            self.write_cq_tail(tail.wrapping_add(1));
        }
    }
}

pub struct IoUringFileObject {
    ring_buffer: Arc<MemoryObject>,
    ring_buffer_size: usize,
    sq_entries: Arc<MemoryObject>,
    sq_entries_size: usize,
    state: LockDepMutex<IoUringFileMutableState, IoUringStateLock>,
    _flags: IoRingSetupFlags,
}

#[derive(Debug)]
struct IoUringFileMutableState {
    queue: IoUringQueue,
    registered_buffers: UserBuffers,
    registered_iobuffers: BTreeMap<u16, IoUringProviderRingBuffer>,
}

impl IoUringFileObject {
    pub fn new_file(
        current_task: &CurrentTask,
        entries: u32,
        params: &mut io_uring_params,
    ) -> Result<FileHandle, Errno> {
        let flags = IoRingSetupFlags::build_and_validate_from(params.flags)?;

        let sq_entries = entries.next_power_of_two();
        let cq_entries = if flags.contains(IoRingSetupFlags::CqSize) {
            UserValue::from_raw(params.cq_entries)
                .validate(sq_entries..IORING_MAX_CQ_ENTRIES)
                .ok_or_else(|| errno!(EINVAL))?
                .next_power_of_two()
        } else {
            // This operation cannot overflow because sq_entries is capped at IORING_MAX_ENTRIES,
            // which is only 15 bits.
            sq_entries * 2
        };

        let (mut queue, ring_buffer, sq_entries_memory) =
            IoUringQueue::new(IoUringMetadata { sq_entries, cq_entries })?;

        queue.write_header(ControlHeader {
            sq_ring_mask: sq_entries - 1,
            cq_ring_mask: cq_entries - 1,
            sq_ring_entries: sq_entries,
            cq_ring_entries: cq_entries,
            ..Default::default()
        });

        params.sq_entries = sq_entries;
        params.cq_entries = cq_entries;
        params.features = IORING_FEAT_SINGLE_MMAP;
        params.sq_off = io_sqring_offsets {
            head: std::mem::offset_of!(ControlHeader, sq_head) as u32,
            tail: std::mem::offset_of!(ControlHeader, sq_tail) as u32,
            ring_mask: std::mem::offset_of!(ControlHeader, sq_ring_mask) as u32,
            ring_entries: std::mem::offset_of!(ControlHeader, sq_ring_entries) as u32,
            flags: std::mem::offset_of!(ControlHeader, sq_flags) as u32,
            dropped: std::mem::offset_of!(ControlHeader, sq_dropped) as u32,
            array: queue.metadata.array_offset() as u32,
            ..Default::default()
        };
        params.cq_off = io_cqring_offsets {
            head: std::mem::offset_of!(ControlHeader, cq_head) as u32,
            tail: std::mem::offset_of!(ControlHeader, cq_tail) as u32,
            ring_mask: std::mem::offset_of!(ControlHeader, cq_ring_mask) as u32,
            ring_entries: std::mem::offset_of!(ControlHeader, cq_ring_entries) as u32,
            overflow: std::mem::offset_of!(ControlHeader, cq_overflow) as u32,
            cqes: queue.metadata.cqes_offset() as u32,
            flags: std::mem::offset_of!(ControlHeader, cq_flags) as u32,
            ..Default::default()
        };

        let ring_buffer_size = queue.metadata.ring_buffer_size();
        let sq_entries_size = queue.metadata.sq_entries_size();
        let object = Box::new(IoUringFileObject {
            ring_buffer,
            ring_buffer_size,
            sq_entries: sq_entries_memory,
            sq_entries_size,
            state: LockDepMutex::new(IoUringFileMutableState {
                queue,
                registered_buffers: Default::default(),
                registered_iobuffers: Default::default(),
            }),
            _flags: flags,
        });
        Anon::new_file(current_task, object, OpenFlags::RDWR, "[io_uring]")
    }

    pub fn register_buffers(&self, buffers: UserBuffers) {
        // The docs for io_uring_register imply that the kernel should actually map this memory
        // into its own address space when these buffers are registered. That's probably observable
        // if the client changes the mappings for these addresses between the time they are
        // registered and they are used. For now, we just store the addresses.
        self.state.lock().registered_buffers = buffers;
    }

    pub fn unregister_buffers(&self) {
        self.state.lock().registered_buffers.clear();
    }

    pub fn register_ring_buffers(
        &self,
        current_task: &CurrentTask,
        buffer_definition: uapi::io_uring_buf_reg,
    ) -> Result<(), Errno> {
        track_stub!(
            TODO("https://fxbug.dev/297431387"),
            "IoUringFileObject::register_ring_buffers"
        );
        let (buffer, mapped_size) = IoUringProviderRingBuffer::new(buffer_definition)?;
        if self.state.lock().registered_iobuffers.contains_key(&buffer_definition.bgid) {
            return error!(EEXIST);
        }
        current_task
            .mm()?
            .ensure_mapped(
                UserAddress::from(buffer_definition.ring_addr),
                mapped_size,
                ProtectionFlags::READ | ProtectionFlags::WRITE,
            )
            .map_err(|_| errno!(EFAULT))?;
        match self.state.lock().registered_iobuffers.entry(buffer_definition.bgid) {
            Entry::Vacant(entry) => {
                entry.insert(buffer);
                Ok(())
            }
            Entry::Occupied(_) => error!(EEXIST),
        }
    }

    pub fn unregister_ring_buffers(
        &self,
        buffer_definition: uapi::io_uring_buf_reg,
    ) -> Result<(), Errno> {
        if buffer_definition.resv != [0; 3] || buffer_definition.flags != 0 {
            return error!(EINVAL);
        }
        if self.state.lock().registered_iobuffers.remove(&buffer_definition.bgid).is_none() {
            return error!(ENOENT);
        }
        Ok(())
    }

    pub fn ring_buffer_status(
        &self,
        buffer_status: &mut uapi::io_uring_buf_status,
    ) -> Result<(), Errno> {
        if buffer_status.resv != [0; 8] {
            return error!(EINVAL);
        }
        let Ok(bgid) = u16::try_from(buffer_status.buf_group) else {
            return error!(ENOENT);
        };
        let state = self.state.lock();
        let Some(buffer) = state.registered_iobuffers.get(&bgid) else {
            return error!(ENOENT);
        };
        buffer_status.head = buffer.head as u32;
        Ok(())
    }

    fn should_interrupt_enter(current_task: &CurrentTask) -> bool {
        current_task.is_exitted()
            || current_task.is_work_cancelled()
            || current_task.has_pending_kernel_signal()
            || current_task.is_interrupt_pending()
    }

    pub fn enter(
        &self,
        current_task: &CurrentTask,
        to_submit: u32,
        _min_complete: u32,
        _flags: u32,
    ) -> Result<u32, Errno> {
        if to_submit == 0 || current_task.is_exitted() || current_task.is_work_cancelled() {
            return Ok(0);
        }
        // Serialize ring pops and pushes under `IoUringStateLock`, releasing the lock across
        // `self.execute(...)` because I/O syscalls acquire `FileObjectOffset` and
        // `UninterruptibleLock` (which precede `IoUringStateLock` in LockDep) and re-enter
        // `self.state` for registered buffers.
        let (limit, mut next_entry) = {
            let mut state = self.state.lock();
            let limit = to_submit.min(state.queue.pending_sq_entries());
            let next_entry = if limit > 0 { state.queue.pop_sq_entry() } else { None };
            (limit, next_entry)
        };
        let mut submitted = 0;
        while let Some(sq_entry) = next_entry {
            submitted += 1;
            // Entries execute sequentially within a single `enter()` call while
            // `IoUringStateLock` is released; concurrent `io_uring_enter(2)` calls can still
            // execute popped entries concurrently and push CQEs in completion order.
            let mut complete_flags: u32 = 0;
            let result = self.execute(current_task, &sq_entry, &mut complete_flags);
            let cq_entry = sq_entry.complete(result, complete_flags);
            // Evaluate interruption outside `IoUringStateLock` to avoid nesting task locks inside
            // `IoUringStateLock`.
            let keep_going = submitted < limit && !Self::should_interrupt_enter(current_task);
            next_entry = {
                let mut state = self.state.lock();
                state.queue.push_cq_entry(&cq_entry);
                if keep_going { state.queue.pop_sq_entry() } else { None }
            };
        }
        Ok(submitted)
    }

    fn has_registered_buffers(&self) -> bool {
        !self.state.lock().registered_buffers.is_empty()
    }

    fn check_buffer(&self, entry: &SqEntry) -> Result<(), Errno> {
        let index = entry.buf_index();
        let state = self.state.lock();
        let buffers = &state.registered_buffers;
        if buffers.is_empty() {
            return error!(EFAULT);
        }
        let buffer = buffers.get(index).ok_or_else(|| errno!(EINVAL))?;
        if !buffer.contains(entry.address(), entry.length()) { error!(EFAULT) } else { Ok(()) }
    }

    fn execute(
        &self,
        current_task: &CurrentTask,
        entry: &SqEntry,
        complete_flags: &mut u32,
    ) -> Result<SyscallResult, Errno> {
        assert_eq!(*complete_flags, 0);

        let flags = SqEntryFlags::from_bits(entry.flags).ok_or_else(|| errno!(EINVAL))?;
        match Op::from_code(entry.opcode as io_uring_op)? {
            Op::NOP => Ok(SUCCESS),
            Op::ReadV => {
                if !flags.is_empty() {
                    return error!(EINVAL);
                }
                if entry.ioprio != 0 || entry.buf_index() != 0 {
                    return error!(EINVAL);
                }
                let offset = entry.offset();
                let offset = if offset == -1 { None } else { Some(offset) };
                do_readv(
                    current_task,
                    entry.fd(),
                    entry.iovec_addr(),
                    entry.iovec_count(),
                    offset,
                    entry.op_flags,
                )
                .map(Into::into)
            }
            Op::WriteV => {
                if !flags.is_empty() {
                    return error!(EINVAL);
                }
                if entry.ioprio != 0 || entry.buf_index() != 0 {
                    return error!(EINVAL);
                }
                let offset = entry.offset();
                let offset = if offset == -1 { None } else { Some(offset) };
                do_writev(
                    current_task,
                    entry.fd(),
                    entry.iovec_addr(),
                    entry.iovec_count(),
                    offset,
                    entry.op_flags,
                )
                .map(Into::into)
            }
            Op::ReadFixed => {
                if !flags.is_empty() {
                    return error!(EINVAL);
                }
                if entry.ioprio != 0 {
                    return error!(EINVAL);
                }
                // TODO(https://fxbug.dev/297431387): We're supposed to make a kernel mapping
                // when the buffers are registered and we should be performing this operation using
                // those kernel mappings rather than using the userspace mappings.
                self.check_buffer(entry)?;
                do_read(current_task, entry)
            }
            Op::WriteFixed => {
                if !flags.is_empty() {
                    return error!(EINVAL);
                }
                if entry.ioprio != 0 {
                    return error!(EINVAL);
                }
                // TODO(https://fxbug.dev/297431387): We're supposed to make a kernel mapping
                // when the buffers are registered and we should be performing this operation using
                // those kernel mappings rather than using the userspace mappings.
                self.check_buffer(entry)?;
                do_write(current_task, entry)
            }
            Op::Read => {
                if !flags.is_empty() {
                    return error!(EINVAL);
                }
                if self.has_registered_buffers() {
                    return error!(EINVAL);
                }
                do_read(current_task, entry)
            }
            Op::Write => {
                if !flags.is_empty() {
                    return error!(EINVAL);
                }
                if self.has_registered_buffers() {
                    return error!(EINVAL);
                }
                do_write(current_task, entry)
            }
            Op::SendMsg => {
                if !flags.is_empty() {
                    return error!(EINVAL);
                }
                if entry.ioprio != 0 {
                    return error!(EINVAL);
                }
                sys_sendmsg(
                    current_task,
                    entry.fd(),
                    MsgHdrPtr::new(entry.address()),
                    entry.op_flags,
                )
                .map(Into::into)
            }
            Op::RecvMsg => {
                // A struct to hold the information about the provided buffer.
                // This is needed because the buffer is claimed before the call to `recvmsg_impl`
                // but the result is adjusted after.
                struct RecvMsgBufferInfo {
                    buffer: UserBuffer,
                    header: uapi::io_uring_recvmsg_out,
                    buffer_adjustment: usize,
                }
                let mut flags = flags;
                let mut ioprio = entry.ioprio as u32;
                let msg_hdr_ptr = MsgHdrPtr::new(entry.address());
                let (mut msg_hdr_ref, recv_msg_buffer_info): (
                    MsgHdrRef,
                    Option<RecvMsgBufferInfo>,
                ) = if flags.contains(SqEntryFlags::BUFFER_SELECT) {
                    flags -= SqEntryFlags::BUFFER_SELECT;
                    // If BUFFER_SELECT is set, the application is providing a buffer for the
                    // recvmsg operation.
                    let buffer =
                        self.claim_next_buffer(current_task, entry.group(), complete_flags)?;
                    let mut msg_hdr: MsgHdr = current_task
                        .read_object(msg_hdr_ptr)?
                        .try_into()
                        .map_err(|_| errno!(EINVAL))?;
                    // The buffer is laid out as follows:
                    // - io_uring_recvmsg_out
                    // - sockaddr (name)
                    // - msghdr.msg_control
                    // - payload
                    let headerlen: u32 = std::mem::size_of::<uapi::io_uring_recvmsg_out>() as u32;
                    let namelen: u32 = msg_hdr.name_len.try_into().map_err(|_| errno!(EINVAL))?;
                    let controllen: u32 =
                        msg_hdr.control_len.try_into().map_err(|_| errno!(EINVAL))?;
                    let buffer_adjustment: u32 = headerlen
                        .checked_add(namelen)
                        .and_then(|v| v.checked_add(controllen))
                        .ok_or_else(|| errno!(EINVAL))?;
                    let payloadlen: u32 = (buffer.length as u32)
                        .checked_sub(buffer_adjustment)
                        .ok_or_else(|| errno!(EINVAL))?;
                    let io_uring_hdr = uapi::io_uring_recvmsg_out {
                        namelen,
                        controllen,
                        payloadlen,
                        flags: msg_hdr.flags,
                    };

                    let name_addr = (buffer.address + headerlen as usize)?;
                    let control_addr = (name_addr + namelen as usize)?;
                    let payload_addr = (control_addr + controllen as usize)?;
                    msg_hdr.name = name_addr;
                    msg_hdr.control = control_addr;

                    // Zero out the prefix of the buffer that will contain the header, name and
                    // control bytes.
                    let prefix_len = buffer_adjustment as usize;
                    if current_task.zero(buffer.address, prefix_len)? != prefix_len {
                        return error!(EFAULT);
                    }

                    let msg_hdr = WithAlternateBuffer::WithAux(
                        msg_hdr,
                        UserBuffer { address: payload_addr, length: payloadlen as usize },
                    );
                    (
                        msg_hdr.into(),
                        Some(RecvMsgBufferInfo {
                            buffer,
                            header: io_uring_hdr,
                            buffer_adjustment: buffer_adjustment as usize,
                        }),
                    )
                } else {
                    (msg_hdr_ptr.into(), None)
                };
                if ioprio & uapi::IORING_RECV_MULTISHOT > 0 {
                    // Ignoring IORING_RECV_MULTISHOT
                    // Because the IORING_CQE_F_BUFFER flags will never be set, the client will
                    // always have to call the syscall again.
                    ioprio &= !uapi::IORING_RECV_MULTISHOT;
                }
                if !flags.is_empty() {
                    return error!(EINVAL);
                }
                if ioprio != 0 {
                    return error!(EINVAL);
                }
                let mut count =
                    recvmsg_impl(current_task, entry.fd(), &mut msg_hdr_ref, entry.op_flags)?;
                if let Some(recv_msg_buffer_info) = recv_msg_buffer_info {
                    // The result from `recvmsg_impl` is the number of bytes written to the
                    // payload. The result of the io_uring operation is the number of bytes
                    // written to the provided buffer.
                    // 1. Write the io_uring buffer header.
                    current_task.write_object(
                        recv_msg_buffer_info.buffer.address.into(),
                        &recv_msg_buffer_info.header,
                    )?;
                    // 2. Adjust the written count.
                    count += recv_msg_buffer_info.buffer_adjustment;
                }
                Ok(count.into())
            }
            Op::Send => {
                if !flags.is_empty() {
                    return error!(EINVAL);
                }
                if entry.ioprio != 0 {
                    return error!(EINVAL);
                }
                sys_sendto(
                    current_task,
                    entry.fd(),
                    entry.address(),
                    entry.length(),
                    entry.op_flags,
                    UserAddress::default(),
                    socklen_t::default(),
                )
                .map(Into::into)
            }
            Op::Recv => {
                if !flags.is_empty() {
                    return error!(EINVAL);
                }
                if entry.ioprio != 0 {
                    return error!(EINVAL);
                }
                sys_recvfrom(
                    current_task,
                    entry.fd(),
                    entry.address(),
                    entry.length(),
                    entry.op_flags,
                    UserAddress::default(),
                    UserRef::default(),
                )
                .map(Into::into)
            }
        }
    }

    fn claim_next_buffer(
        &self,
        current_task: &CurrentTask,
        bgid: u16,
        complete_flags: &mut u32,
    ) -> Result<UserBuffer, Errno> {
        let mut state = self.state.lock();
        let Some(buffer) = state.registered_iobuffers.get_mut(&bgid) else {
            return error!(ENOBUFS);
        };
        buffer.claim_next(current_task, complete_flags)
    }
}

const KNOWN_PBUF_RING_FLAGS: u16 = (uapi::io_uring_register_pbuf_ring_flags_IOU_PBUF_RING_MMAP
    | uapi::io_uring_register_pbuf_ring_flags_IOU_PBUF_RING_INC)
    as u16;

#[derive(Debug)]
struct IoUringProviderRingBuffer {
    tail_ptr: UserRef<u16>,
    entries_ptr: UserRef<UserRingBufferEntry>,
    ring_mask: u16,
    head: u16,
}

impl IoUringProviderRingBuffer {
    /// Validates `config` and returns the ring buffer descriptor along with its page-rounded byte
    /// size.
    fn new(config: uapi::io_uring_buf_reg) -> Result<(Self, usize), Errno> {
        if config.resv != [0; 3] {
            return error!(EINVAL);
        }
        if config.flags != 0 {
            if (config.flags & !KNOWN_PBUF_RING_FLAGS) == 0 {
                track_stub!(
                    TODO("https://fxbug.dev/297431387"),
                    "io_uring_register IORING_REGISTER_PBUF_RING flags",
                    config.flags
                );
            }
            return error!(EINVAL);
        }
        if !config.ring_entries.is_power_of_two() || config.ring_entries > IORING_MAX_ENTRIES {
            return error!(EINVAL);
        }
        if config.ring_addr == 0 {
            return error!(EFAULT);
        }
        if !config.ring_addr.is_multiple_of(*PAGE_SIZE) {
            return error!(EINVAL);
        }
        let ring_size = (config.ring_entries as usize)
            .checked_mul(std::mem::size_of::<UserRingBufferEntry>())
            .ok_or_else(|| errno!(EOVERFLOW))?;
        let mapped_size = ring_size
            .checked_next_multiple_of(*PAGE_SIZE as usize)
            .ok_or_else(|| errno!(EOVERFLOW))?;
        let ring_addr = UserAddress::from(config.ring_addr);
        ring_addr.checked_add(mapped_size).ok_or_else(|| errno!(EOVERFLOW))?;
        let tail_ptr =
            UserRef::<u16>::from((ring_addr + std::mem::offset_of!(UserRingBufferHeader, tail))?);
        let entries_ptr = UserRef::<UserRingBufferEntry>::from(ring_addr);
        // `ring_entries` is a power of two in `1..=IORING_MAX_ENTRIES` (`1 << 15`), so
        // `ring_entries - 1` always fits in `u16`.
        let ring_mask = (config.ring_entries - 1) as u16;
        Ok((Self { tail_ptr, entries_ptr, ring_mask, head: 0 }, mapped_size))
    }

    fn claim_next(
        &mut self,
        current_task: &CurrentTask,
        complete_flags: &mut u32,
    ) -> Result<UserBuffer, Errno> {
        // TODO(https://fxbug.dev/297431387): Reading the tail field should be atomic with ordering
        // acquire.
        let tail = current_task.read_object(self.tail_ptr)?;
        if self.head == tail {
            return error!(ENOBUFS);
        }
        let buffer_info = current_task
            .read_object(self.entries_ptr.at((self.head & self.ring_mask) as usize)?)?;
        self.head = self.head.wrapping_add(1);
        *complete_flags |=
            uapi::IORING_CQE_F_BUFFER | ((buffer_info.bid as u32) << uapi::IORING_CQE_BUFFER_SHIFT);
        Ok(UserBuffer { address: buffer_info.addr.into(), length: buffer_info.len as usize })
    }
}

fn do_read(current_task: &CurrentTask, entry: &SqEntry) -> Result<SyscallResult, Errno> {
    let offset = entry.offset();
    if offset == -1 {
        vfs_do_read(current_task, entry.fd(), entry.address(), entry.length()).map(Into::into)
    } else {
        do_pread(current_task, entry.fd(), entry.address(), entry.length(), offset).map(Into::into)
    }
}

fn do_write(current_task: &CurrentTask, entry: &SqEntry) -> Result<SyscallResult, Errno> {
    let offset = entry.offset();
    if offset == -1 {
        vfs_do_write(current_task, entry.fd(), entry.address(), entry.length()).map(Into::into)
    } else {
        do_pwrite(current_task, entry.fd(), entry.address(), entry.length(), offset).map(Into::into)
    }
}

impl FileOps for IoUringFileObject {
    fileops_impl_nonseekable!();
    fileops_impl_noop_sync!();
    fileops_impl_dataless!();

    // The rings are mapped through memory shared with Starnix, which isn't executable.
    fn can_map_executable(&self) -> bool {
        false
    }

    fn mmap(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        addr: DesiredAddress,
        memory_offset: u64,
        length: usize,
        prot_flags: ProtectionFlags,
        options: MappingOptions,
    ) -> Result<UserAddress, Errno> {
        if !options.contains(MappingOptions::SHARED) {
            return error!(EINVAL);
        }
        let magic_offset: u32 = memory_offset.try_into().map_err(|_| errno!(EINVAL))?;
        let (memory, region_size) = match magic_offset {
            IORING_OFF_SQ_RING | IORING_OFF_CQ_RING => (&self.ring_buffer, self.ring_buffer_size),
            IORING_OFF_SQES => (&self.sq_entries, self.sq_entries_size),
            _ => return error!(EINVAL),
        };
        if length > region_size.next_multiple_of(*PAGE_SIZE as usize) {
            return error!(ENOMEM);
        }
        current_task.mm()?.map_memory(
            addr,
            memory.clone(),
            0,
            length,
            prot_flags,
            options | MappingOptions::DONT_EXPAND,
            MappingName::File(file.to_mapping(None)?),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starnix_core::ptrace::StopState;
    use starnix_core::signals::{KernelSignal, SignalInfo};
    use starnix_core::task::{ExitStatus, TaskFlags, Waiter};
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_core::vfs::{FdFlags, InputBuffer, OutputBuffer, fileops_impl_seekless};
    use starnix_uapi::signals::{SIGUSR1, SigSet};

    #[::fuchsia::test]
    fn test_uring_cmd_not_supported() {
        // Implement the `uring_cmd` security hook (https://fxbug.dev/505326826) if Starnix
        // supports `IORING_OP_URING_CMD` (https://fxbug.dev/297431387).
        assert_eq!(
            Op::from_code(starnix_uapi::io_uring_op_IORING_OP_URING_CMD).err(),
            Some(errno!(EOPNOTSUPP))
        );
    }

    #[::fuchsia::test]
    fn test_queue_u32_wraparound_indirection_and_cq_overflow() {
        let (mut queue, ring_buffer, sq_entries) =
            IoUringQueue::new(IoUringMetadata { sq_entries: 4, cq_entries: 4 })
                .expect("create IoUringQueue");
        let write_ring_u32 = |offset: usize, value: u32| {
            ring_buffer.write(value.as_bytes(), offset as u64).expect("write ring u32");
        };
        let read_ring_u32 = |offset: usize| -> u32 {
            ring_buffer.read_to_array::<u32, 1>(offset as u64).expect("read ring u32")[0]
        };
        let read_ring_cqe = |offset: usize| -> CqEntry {
            ring_buffer.read_to_array::<CqEntry, 1>(offset as u64).expect("read ring cqe")[0]
        };

        let start_idx = u32::MAX - 1;
        queue.write_header(ControlHeader {
            sq_head: start_idx,
            sq_tail: start_idx,
            cq_head: start_idx,
            cq_tail: start_idx,
            sq_ring_mask: 3,
            cq_ring_mask: 3,
            sq_ring_entries: 4,
            cq_ring_entries: 4,
            ..Default::default()
        });

        // Populate 3 SQEs using permutated `sq_array` indirection slots across `u32::MAX` -> `0`.
        let sqe_slots = [3u32, 1, 2];
        for (step, &sqe_slot) in sqe_slots.iter().enumerate() {
            let ring_idx = start_idx.wrapping_add(step as u32);
            let array_offset = queue.metadata.array_entry_offset(ring_idx);
            write_ring_u32(array_offset, sqe_slot);
            let sqe_offset = queue.metadata.sq_entry_offset(sqe_slot);
            let sqe = SqEntry { user_data: 100 + step as u64, ..Default::default() };
            sq_entries.write(sqe.as_bytes(), sqe_offset as u64).expect("write sqe");
        }
        write_ring_u32(std::mem::offset_of!(ControlHeader, sq_tail), start_idx.wrapping_add(3));

        // Scribble untrusted values into the shared `ControlHeader` kernel-written fields to verify
        // the kernel tracks its own `sq_head`, `cq_tail`, and `cq_overflow` counters.
        write_ring_u32(std::mem::offset_of!(ControlHeader, sq_head), 0xdead_beef);
        write_ring_u32(std::mem::offset_of!(ControlHeader, cq_tail), 0xdead_beef);
        write_ring_u32(std::mem::offset_of!(ControlHeader, cq_overflow), 0xdead_beef);

        for expected_step in 0..3u64 {
            let popped = queue.pop_sq_entry().expect("entry available");
            assert_eq!(popped.user_data, 100 + expected_step);
        }
        assert!(queue.pop_sq_entry().is_none());
        assert_eq!(
            read_ring_u32(std::mem::offset_of!(ControlHeader, sq_head)),
            start_idx.wrapping_add(3)
        );

        // Push 5 CQEs without advancing `cq_head`: 4 fit across `u32::MAX` wraparound, and the
        // 5th increments `cq_overflow`.
        for i in 0..5u64 {
            queue.push_cq_entry(&CqEntry { user_data: 200 + i, res: i as i32, flags: 0 });
        }
        assert_eq!(
            read_ring_u32(std::mem::offset_of!(ControlHeader, cq_tail)),
            start_idx.wrapping_add(4)
        );
        assert_eq!(read_ring_u32(std::mem::offset_of!(ControlHeader, cq_overflow)), 1);
        for i in 0..4u64 {
            let cq_idx = start_idx.wrapping_add(i as u32);
            let cqe = read_ring_cqe(queue.metadata.cq_entry_offset(cq_idx));
            assert_eq!(cqe.user_data, 200 + i);
            assert_eq!(cqe.res, i as i32);
        }

        // Tampering with shared `cq_head` to move it backwards beyond `cq_entries` must still be
        // treated as full rather than overwriting slots.
        write_ring_u32(std::mem::offset_of!(ControlHeader, cq_head), 0xdead_beef);
        queue.push_cq_entry(&CqEntry { user_data: 999, res: -1, flags: 0 });
        assert_eq!(
            read_ring_u32(std::mem::offset_of!(ControlHeader, cq_tail)),
            start_idx.wrapping_add(4)
        );
        assert_eq!(read_ring_u32(std::mem::offset_of!(ControlHeader, cq_overflow)), 2);
        let first_cqe = read_ring_cqe(queue.metadata.cq_entry_offset(start_idx));
        assert_eq!(first_cqe.user_data, 200);
    }

    #[::fuchsia::test]
    async fn test_enter_interruption_and_forward_progress() {
        spawn_kernel_and_run(async |current_task| {
            let mut params = io_uring_params::default();
            let file = IoUringFileObject::new_file(current_task, 8, &mut params).expect("new_file");
            let iouring = file.downcast_file::<IoUringFileObject>().expect("downcast IoUring");

            let queue_sqes = |sqes: &[SqEntry]| {
                let mut state = iouring.state.lock();
                let queue = &mut state.queue;
                let mut tail = queue.read_sq_tail();
                let mask = queue.metadata.sq_entries - 1;
                for sqe in sqes {
                    let slot = tail & mask;
                    let array_off = queue.metadata.array_entry_offset(tail);
                    queue.ring_buffer_mapping.store_u32_release(array_off, slot).unwrap();
                    let sqe_off = queue.metadata.sq_entry_offset(slot);
                    queue.sq_entries_mapping.write_object_at(sqe_off, sqe).unwrap();
                    tail = tail.wrapping_add(1);
                }
                queue
                    .ring_buffer_mapping
                    .store_u32_release(std::mem::offset_of!(ControlHeader, sq_tail), tail)
                    .unwrap();
            };
            let queue_nops = |count: u32| {
                let nops = vec![SqEntry::default(); count as usize];
                queue_sqes(&nops);
            };

            let advance_cq = || {
                let mut state = iouring.state.lock();
                let queue = &mut state.queue;
                let cq_tail = queue
                    .ring_buffer_mapping
                    .load_u32_acquire(std::mem::offset_of!(ControlHeader, cq_tail))
                    .unwrap();
                queue
                    .ring_buffer_mapping
                    .store_u32_release(std::mem::offset_of!(ControlHeader, cq_head), cq_tail)
                    .unwrap();
            };

            // 1. Unmasked pending signal: executes 1 SQE for forward progress, then breaks.
            queue_nops(4);
            current_task.write().enqueue_signal(SignalInfo::kernel(SIGUSR1));
            assert_eq!(iouring.enter(current_task, 4, 0, 0), Ok(1));
            let taken = current_task.write().take_signal_with_mask(SigSet::default());
            assert!(taken.is_some());
            assert_eq!(iouring.enter(current_task, 3, 0, 0), Ok(3));
            advance_cq();

            // 2. Masked pending signals (task-directed and thread-group-directed): do not interrupt
            // the submission loop.
            queue_nops(4);
            current_task.write().set_signal_mask(SigSet::from(SIGUSR1));
            current_task.write().enqueue_signal(SignalInfo::kernel(SIGUSR1));
            assert_eq!(iouring.enter(current_task, 4, 0, 0), Ok(4));
            let taken = current_task.write().take_signal_with_mask(SigSet::default());
            assert!(taken.is_some());
            advance_cq();

            queue_nops(4);
            current_task.thread_group().write().send_signal(SignalInfo::kernel(SIGUSR1));
            assert!(current_task.should_check_for_pending_signals());
            assert!(!current_task.read().is_any_signal_pending());
            assert_eq!(iouring.enter(current_task, 4, 0, 0), Ok(4));
            let taken = current_task.write().take_signal_with_mask(SigSet::default());
            assert!(taken.is_some());
            current_task.write().set_signal_mask(SigSet::default());
            advance_cq();

            // 3. Pending kernel signal (e.g., cgroup freeze): breaks after forward progress.
            queue_nops(4);
            current_task.write().enqueue_kernel_signal(KernelSignal::Freeze(Waiter::new()));
            assert_eq!(iouring.enter(current_task, 4, 0, 0), Ok(1));
            assert!(current_task.write().take_kernel_signal().is_some());
            assert_eq!(iouring.enter(current_task, 3, 0, 0), Ok(3));
            advance_cq();

            // 4. Stopped task and stopped thread group: each breaks after 1 SQE.
            queue_nops(3);
            current_task.write().set_stopped(StopState::GroupStopping, None, None, None);
            assert_eq!(iouring.enter(current_task, 3, 0, 0), Ok(1));
            current_task.write().set_stopped(StopState::Awake, None, None, None);
            assert_eq!(iouring.enter(current_task, 2, 0, 0), Ok(2));
            advance_cq();

            queue_nops(3);
            current_task.thread_group().set_stopped(StopState::GroupStopping, None);
            assert_eq!(iouring.enter(current_task, 3, 0, 0), Ok(1));
            current_task.thread_group().set_stopped(StopState::Awake, None);
            assert_eq!(iouring.enter(current_task, 2, 0, 0), Ok(2));
            advance_cq();

            // 5. `WORK_CANCELLED` and `EXITED` terminate before executing when set at entry, and
            // also halt a batch cleanly between SQEs when triggered mid-batch.
            struct MidBatchInterruptFile {
                cancel_work: bool,
                exit_task: bool,
            }
            impl FileOps for MidBatchInterruptFile {
                fileops_impl_seekless!();
                fileops_impl_noop_sync!();

                fn read(
                    &self,
                    _file: &FileObject,
                    _current_task: &CurrentTask,
                    _offset: usize,
                    _data: &mut dyn OutputBuffer,
                ) -> Result<usize, Errno> {
                    Ok(0)
                }

                fn write(
                    &self,
                    _file: &FileObject,
                    current_task: &CurrentTask,
                    _offset: usize,
                    _data: &mut dyn InputBuffer,
                ) -> Result<usize, Errno> {
                    if self.cancel_work {
                        current_task.write().set_flags(TaskFlags::WORK_CANCELLED, true);
                    }
                    if self.exit_task {
                        current_task.write().set_exiting(ExitStatus::Exit(0));
                    }
                    Ok(0)
                }
            }

            queue_nops(2);
            current_task.write().set_flags(TaskFlags::WORK_CANCELLED, true);
            assert_eq!(iouring.enter(current_task, 2, 0, 0), Ok(0));
            current_task.write().set_flags(TaskFlags::WORK_CANCELLED, false);
            assert_eq!(iouring.enter(current_task, 2, 0, 0), Ok(2));
            advance_cq();

            let cancel_file = Anon::new_private_file(
                current_task,
                Box::new(MidBatchInterruptFile { cancel_work: true, exit_task: false }),
                OpenFlags::WRONLY,
                "[mid_batch_cancel]",
            );
            let cancel_fd =
                current_task.add_file(cancel_file, FdFlags::empty()).expect("add cancel fd");
            let write_sqe = |fd: FdNumber| SqEntry {
                opcode: starnix_uapi::io_uring_op_IORING_OP_WRITE as u8,
                raw_fd: fd.raw(),
                field0: u64::MAX,
                ..Default::default()
            };
            queue_sqes(&[write_sqe(cancel_fd), SqEntry::default(), SqEntry::default()]);
            assert_eq!(iouring.enter(current_task, 3, 0, 0), Ok(1));
            assert!(current_task.is_work_cancelled());
            current_task.write().set_flags(TaskFlags::WORK_CANCELLED, false);
            assert_eq!(iouring.enter(current_task, 2, 0, 0), Ok(2));
            advance_cq();

            let exiting_task = current_task.clone_task_for_test(0, None);
            let exit_file = Anon::new_private_file(
                &exiting_task,
                Box::new(MidBatchInterruptFile { cancel_work: false, exit_task: true }),
                OpenFlags::WRONLY,
                "[mid_batch_exit]",
            );
            let exit_fd = exiting_task.add_file(exit_file, FdFlags::empty()).expect("add exit fd");
            queue_sqes(&[write_sqe(exit_fd), SqEntry::default(), SqEntry::default()]);
            assert_eq!(iouring.enter(&exiting_task, 3, 0, 0), Ok(1));
            assert!(exiting_task.is_exitted());
            assert_eq!(iouring.enter(&exiting_task, 2, 0, 0), Ok(0));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_provider_ring_buffer_u16_wraparound() {
        let valid = uapi::io_uring_buf_reg {
            ring_addr: *PAGE_SIZE,
            ring_entries: 4,
            bgid: 1,
            flags: 0,
            resv: [0; 3],
        };

        let (min_ring, min_mapped_size) =
            IoUringProviderRingBuffer::new(uapi::io_uring_buf_reg { ring_entries: 1, ..valid })
                .expect("minimum provider ring");
        assert_eq!(min_mapped_size, *PAGE_SIZE as usize);
        assert_eq!(min_ring.ring_mask, 0);

        let (max_ring, max_mapped_size) = IoUringProviderRingBuffer::new(uapi::io_uring_buf_reg {
            ring_entries: IORING_MAX_ENTRIES,
            ..valid
        })
        .expect("maximum provider ring");
        assert_eq!(max_mapped_size, 512 * 1024);
        assert_eq!(max_ring.ring_mask, 32767);

        spawn_kernel_and_run(async move |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let base = current_task
                .mm()
                .unwrap()
                .map_anonymous(
                    DesiredAddress::Any,
                    page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::ANONYMOUS,
                    MappingName::None,
                )
                .expect("map provider ring page");
            let (mut ring, mapped_size) = IoUringProviderRingBuffer::new(uapi::io_uring_buf_reg {
                ring_addr: base.ptr() as u64,
                ..valid
            })
            .expect("valid provider ring");
            assert_eq!(mapped_size, page_size);
            assert_eq!(ring.ring_mask, 3);
            assert_eq!(ring.head, 0);

            for slot in 0..4u16 {
                let entry = UserRingBufferEntry {
                    addr: 0x1000 + u64::from(slot) * 0x100,
                    len: 64 + u32::from(slot),
                    bid: 10 + slot,
                    resv: 0,
                };
                current_task
                    .write_object(ring.entries_ptr.at(usize::from(slot)).unwrap(), &entry)
                    .expect("write ring entry");
            }
            // Write `tail` after slot 0 because `tail_ptr` overlaps `entries[0].resv`.
            current_task.write_object(ring.tail_ptr, &1u16).expect("write ring tail");

            // Claim slots across `u16::MAX` -> `0` (`head`: `u16::MAX - 1`, `u16::MAX`, `0`).
            ring.head = u16::MAX - 1;
            for (expected_slot, expected_head) in [(2u16, u16::MAX), (3, 0), (0, 1)] {
                let mut complete_flags = 0;
                let buffer =
                    ring.claim_next(current_task, &mut complete_flags).expect("claim next buffer");
                assert_eq!(
                    buffer,
                    UserBuffer {
                        address: UserAddress::from(0x1000 + u64::from(expected_slot) * 0x100),
                        length: 64 + usize::from(expected_slot),
                    }
                );
                assert_eq!(
                    complete_flags,
                    uapi::IORING_CQE_F_BUFFER
                        | (u32::from(10 + expected_slot) << uapi::IORING_CQE_BUFFER_SHIFT)
                );
                assert_eq!(ring.head, expected_head);
            }

            let mut complete_flags = 0;
            assert_eq!(ring.claim_next(current_task, &mut complete_flags), error!(ENOBUFS));
            assert_eq!(complete_flags, 0);
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_provider_ring_buffer_validation_errors() {
        let page_size = *PAGE_SIZE;
        let valid = uapi::io_uring_buf_reg {
            ring_addr: page_size,
            ring_entries: 4,
            bgid: 1,
            flags: 0,
            resv: [0; 3],
        };
        // Reserved fields must be zero.
        assert_eq!(
            IoUringProviderRingBuffer::new(uapi::io_uring_buf_reg { resv: [1, 0, 0], ..valid })
                .unwrap_err(),
            errno!(EINVAL)
        );
        // Known-but-unsupported and mixed flag masks are rejected.
        assert_eq!(
            IoUringProviderRingBuffer::new(uapi::io_uring_buf_reg {
                flags: uapi::io_uring_register_pbuf_ring_flags_IOU_PBUF_RING_INC as u16,
                ..valid
            })
            .unwrap_err(),
            errno!(EINVAL)
        );
        assert_eq!(
            IoUringProviderRingBuffer::new(uapi::io_uring_buf_reg {
                flags: uapi::io_uring_register_pbuf_ring_flags_IOU_PBUF_RING_MMAP as u16 | 0x8000,
                ..valid
            })
            .unwrap_err(),
            errno!(EINVAL)
        );
        // Entry count must be a power of two in `1..=IORING_MAX_ENTRIES`.
        assert_eq!(
            IoUringProviderRingBuffer::new(uapi::io_uring_buf_reg { ring_entries: 0, ..valid })
                .unwrap_err(),
            errno!(EINVAL)
        );
        assert_eq!(
            IoUringProviderRingBuffer::new(uapi::io_uring_buf_reg { ring_entries: 3, ..valid })
                .unwrap_err(),
            errno!(EINVAL)
        );
        assert_eq!(
            IoUringProviderRingBuffer::new(uapi::io_uring_buf_reg {
                ring_entries: IORING_MAX_ENTRIES << 1,
                ..valid
            })
            .unwrap_err(),
            errno!(EINVAL)
        );
        // Null, unaligned, and overflowing ring addresses.
        assert_eq!(
            IoUringProviderRingBuffer::new(uapi::io_uring_buf_reg { ring_addr: 0, ..valid })
                .unwrap_err(),
            errno!(EFAULT)
        );
        assert_eq!(
            IoUringProviderRingBuffer::new(uapi::io_uring_buf_reg {
                ring_addr: page_size + 1,
                ..valid
            })
            .unwrap_err(),
            errno!(EINVAL)
        );
        assert_eq!(
            IoUringProviderRingBuffer::new(uapi::io_uring_buf_reg {
                ring_addr: u64::MAX - page_size + 1,
                ..valid
            })
            .unwrap_err(),
            errno!(EOVERFLOW)
        );
    }
}
