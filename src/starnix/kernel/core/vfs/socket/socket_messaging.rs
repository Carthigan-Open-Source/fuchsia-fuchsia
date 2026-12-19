// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::{IOVecPtr, MemoryAccessor, MemoryAccessorExt};
use crate::task::{CurrentTask, Task};
use crate::vfs::buffers::{
    AncillaryData, ControlMsg, UserBuffersInputBuffer, UserBuffersOutputBuffer,
};
use crate::vfs::socket::{
    SA_FAMILY_SIZE, SA_STORAGE_SIZE, SocketAddress, SocketDomain, SocketFile, SocketMessageFlags,
    SocketType,
};
use crate::vfs::{FdNumber, FileHandle};
use starnix_types::augmented::Augmented;
use starnix_types::user_buffer::{UserBuffer, UserBuffers};
use starnix_uapi::errors::Errno;
use starnix_uapi::math::round_up_to_increment;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::user_value::UserValue;
use starnix_uapi::{MSG_CTRUNC, MSG_TRUNC, UIO_MAXIOV, errno, error, socklen_t, uapi};
use std::ops::DerefMut;

/// A `msghdr` can be augmented with a `UserBuffer`. In that case, the `UserBuffer` is used for
/// the I/O, instead of the `iovec` fields from the `msghdr`.
pub type WithAlternateBuffer<T> = Augmented<T, UserBuffer>;
pub type MsgHdrPtr = UserRef<uapi::msghdr>;

#[derive(Debug, Clone)]
pub struct MsgHdr {
    pub name: UserAddress,
    pub name_len: socklen_t,
    pub iov: IOVecPtr,
    pub iovlen: UserValue<usize>,
    pub control: UserAddress,
    pub control_len: usize,
    pub flags: u32,
}

/// A reference to a `msghdr`.
///
/// This enum is used to abstract over whether the `msghdr` is in user memory (and needs to be
/// read) or has been constructed in the kernel. This is used by `io_uring` to provide a buffer
/// for `recvmsg`.
#[derive(Debug, Clone)]
pub enum MsgHdrRef {
    Ptr(MsgHdrPtr),
    Value(WithAlternateBuffer<MsgHdr>),
}

impl From<MsgHdrPtr> for MsgHdrRef {
    fn from(ptr: MsgHdrPtr) -> Self {
        Self::Ptr(ptr)
    }
}

impl From<WithAlternateBuffer<MsgHdr>> for MsgHdrRef {
    fn from(value: WithAlternateBuffer<MsgHdr>) -> Self {
        Self::Value(value)
    }
}

uapi::translate_data! {
    BidiTryFrom<MsgHdr, uapi::msghdr> {
        name = msg_name;
        name_len = msg_namelen;
        iov = msg_iov;
        iovlen = msg_iovlen;
        control = msg_control;
        control_len = msg_controllen;
        flags = msg_flags;
        .., Default::default()
    }
}

type CMsgHdrPtr = UserRef<uapi::cmsghdr>;

pub fn parse_socket_address(
    task: &Task,
    user_socket_address: UserAddress,
    user_address_length: usize,
) -> Result<SocketAddress, Errno> {
    if user_address_length < SA_FAMILY_SIZE || user_address_length > SA_STORAGE_SIZE {
        return error!(EINVAL);
    }

    let address = task.read_memory_to_vec(user_socket_address, user_address_length)?;

    SocketAddress::from_bytes(address)
}

fn maybe_parse_socket_address(
    task: &Task,
    user_socket_address: UserAddress,
    user_address_length: usize,
) -> Result<Option<SocketAddress>, Errno> {
    if user_address_length > i32::MAX as usize {
        return error!(EINVAL);
    }
    Ok(if user_socket_address.is_null() {
        None
    } else {
        Some(parse_socket_address(task, user_socket_address, user_address_length)?)
    })
}

pub fn write_socket_address(
    current_task: &CurrentTask,
    user_socket_address: UserAddress,
    user_address_length: UserRef<socklen_t>,
    address_bytes: &[u8],
) -> Result<(), Errno> {
    let capacity = current_task.read_object(user_address_length)?;
    if capacity > i32::MAX as socklen_t {
        return error!(EINVAL);
    }
    let length = address_bytes.len() as socklen_t;
    if length > 0 {
        let actual = std::cmp::min(length, capacity) as usize;
        current_task.write_memory(user_socket_address, &address_bytes[..actual])?;
    }
    current_task.write_object(user_address_length, &length)?;
    Ok(())
}

fn read_iovec_from_msghdr(
    current_task: &CurrentTask,
    message_header: WithAlternateBuffer<&MsgHdr>,
) -> Result<UserBuffers, Errno> {
    if let WithAlternateBuffer::WithAux(_, b) = message_header {
        return Ok(UserBuffers::from_buf([b]));
    }
    let iovec_count = message_header.iovlen;

    // In `CurrentTask::read_iovec()` the same check fails with `EINVAL`. This works for all
    // syscalls that use `iovec`, except `sendmsg()` and `recvmsg()`, which need to fail with
    // EMSGSIZE.
    if iovec_count.raw() > UIO_MAXIOV as usize {
        return error!(EMSGSIZE);
    }

    current_task.read_iovec(message_header.iov, iovec_count)
}

fn recvmsg_internal(
    current_task: &CurrentTask,
    file: &FileHandle,
    user_message_header: &mut MsgHdrRef,
    flags: u32,
    deadline: Option<zx::MonotonicInstant>,
) -> Result<usize, Errno> {
    let mut message_header = match *user_message_header {
        MsgHdrRef::Ptr(ptr) => {
            MsgHdr::try_from(current_task.read_object(ptr)?).map_err(|_| errno!(EINVAL))?.into()
        }
        MsgHdrRef::Value(ref value) => value.clone(),
    };
    let result = recvmsg_with_header(current_task, file, message_header.as_mut(), flags, deadline)?;
    match *user_message_header {
        MsgHdrRef::Ptr(ptr) => {
            let message_header =
                uapi::msghdr::try_from(message_header.extract()).map_err(|_| errno!(EINVAL))?;
            current_task.write_object(ptr, &message_header)?;
        }
        MsgHdrRef::Value(ref mut value) => {
            *value.deref_mut() = message_header.extract();
        }
    }
    Ok(result)
}

pub fn recvmsg_with_header(
    current_task: &CurrentTask,
    file: &FileHandle,
    mut message_header: WithAlternateBuffer<&mut MsgHdr>,
    flags: u32,
    deadline: Option<zx::MonotonicInstant>,
) -> Result<usize, Errno> {
    let socket_ops = SocketFile::get_from_file(file)?;
    let msg_name = message_header.name;
    if !msg_name.is_null() && message_header.name_len > i32::MAX as u32 {
        return error!(EINVAL);
    }
    let iovec = read_iovec_from_msghdr(current_task, message_header.as_unmut())?;

    let flags = SocketMessageFlags::from_bits(flags).ok_or_else(|| errno!(EINVAL))?;
    let info = socket_ops.recvmsg(
        current_task,
        file,
        &mut UserBuffersOutputBuffer::unified_new(current_task, iovec)?,
        flags,
        deadline,
    )?;

    message_header.flags = 0;

    let cmsg_buffer_size =
        if message_header.control.is_null() { 0 } else { message_header.control_len };

    let mut cmsg_bytes_written = 0;
    let header_size = std::mem::size_of::<uapi::cmsghdr>();

    for ancillary_data in info.ancillary_data {
        if ancillary_data.total_size() == 0 {
            // Skip zero-byte ancillary data on the receiving end. Not doing this trips this
            // assert:
            // https://cs.android.com/android/platform/superproject/+/master:system/libbase/cmsg.cpp;l=144;drc=15ec2c7a23cda814351a064a345a8270ed8c83ab
            continue;
        }

        // Calculate the offset where the current message will be written, after alignment.
        let aligned_offset = cmsg_align(cmsg_bytes_written)?;
        let space_available = cmsg_buffer_size.saturating_sub(aligned_offset);

        if space_available < header_size {
            // Can't fit the header, so stop trying to write.
            message_header.flags |= MSG_CTRUNC;
            break;
        }

        let conversion = ancillary_data.into_bytes(current_task, flags, space_available)?;

        if conversion.truncated {
            message_header.flags |= MSG_CTRUNC;
        }

        assert!(aligned_offset + conversion.bytes.len() <= cmsg_buffer_size);
        // Write the message at the aligned offset.
        current_task.write_memory((message_header.control + aligned_offset)?, &conversion.bytes)?;
        // Update the total bytes written to the end of this message.
        cmsg_bytes_written =
            std::cmp::min(cmsg_align(aligned_offset + conversion.bytes.len())?, cmsg_buffer_size);
    }

    message_header.control_len = cmsg_bytes_written;

    if !msg_name.is_null() {
        let bytes = info.address.map(|a| a.to_bytes()).unwrap_or_else(|| vec![]);
        let num_bytes = std::cmp::min(message_header.name_len as usize, bytes.len());
        message_header.name_len = bytes.len() as u32;
        if num_bytes > 0 {
            current_task.write_memory(msg_name, &bytes[..num_bytes])?;
        }
    }

    if socket_ops.socket.socket_type != SocketType::Stream && info.bytes_read != info.message_length
    {
        message_header.flags |= MSG_TRUNC;
    }

    if flags.contains(SocketMessageFlags::TRUNC)
        && socket_ops.socket.socket_type != SocketType::Stream
    {
        Ok(info.message_length)
    } else {
        Ok(info.bytes_read)
    }
}

/// Implementation of `recvmsg`.
///
/// This function is used by `sys_recvmsg`, but can also be called from other parts of the kernel
/// that need to override the `iovec` from the `msghdr`. For example, when using `io_uring` with
/// ring buffers.
pub fn recvmsg_impl(
    current_task: &CurrentTask,
    fd: FdNumber,
    user_message_header: &mut MsgHdrRef,
    flags: u32,
) -> Result<usize, Errno> {
    let file = current_task.get_file(fd)?;
    if !file.node().is_sock() {
        return error!(ENOTSOCK);
    }
    recvmsg_internal(current_task, &file, user_message_header, flags, None)
}

pub fn recvfrom_impl(
    current_task: &CurrentTask,
    fd: FdNumber,
    user_buffer: UserAddress,
    buffer_length: usize,
    flags: u32,
    user_src_address: UserAddress,
    user_src_address_length: UserRef<socklen_t>,
) -> Result<usize, Errno> {
    let file = current_task.get_file(fd)?;
    if !file.node().is_sock() {
        return error!(ENOTSOCK);
    }

    let flags = SocketMessageFlags::from_bits(flags).ok_or_else(|| errno!(EINVAL))?;
    let socket_ops = file.downcast_file::<SocketFile>().unwrap();
    let mut output_buffer =
        UserBuffersOutputBuffer::unified_new_at(current_task, user_buffer, buffer_length)?;
    let (bytes_read, message_length) = if user_src_address.is_null() {
        let info = socket_ops.recv_data(current_task, &file, &mut output_buffer, flags)?;
        (info.bytes_read, info.message_length)
    } else {
        let info = socket_ops.recvmsg(current_task, &file, &mut output_buffer, flags, None)?;
        let bytes = info.address.map(|a| a.to_bytes()).unwrap_or_else(|| vec![]);
        write_socket_address(current_task, user_src_address, user_src_address_length, &bytes)?;
        (info.bytes_read, info.message_length)
    };

    if flags.contains(SocketMessageFlags::TRUNC)
        && socket_ops.socket.socket_type != SocketType::Stream
    {
        Ok(message_length)
    } else {
        Ok(bytes_read)
    }
}

fn sendmsg_internal(
    current_task: &CurrentTask,
    file: &FileHandle,
    user_message_header: MsgHdrPtr,
    flags: u32,
) -> Result<usize, Errno> {
    let message_header = MsgHdr::try_from(current_task.read_object(user_message_header)?)
        .map_err(|_| errno!(EINVAL))?;
    sendmsg_with_header(current_task, file, &message_header, flags)
}

pub fn sendmsg_with_header(
    current_task: &CurrentTask,
    file: &FileHandle,
    message_header: &MsgHdr,
    flags: u32,
) -> Result<usize, Errno> {
    let socket_ops = SocketFile::get_from_file(file)?;
    if message_header.name_len > i32::MAX as u32 {
        return error!(EINVAL);
    }
    if message_header.control_len > 20480 {
        return error!(ENOBUFS);
    }
    let dest_address = maybe_parse_socket_address(
        current_task,
        message_header.name,
        message_header.name_len as usize,
    )?;
    let iovec = read_iovec_from_msghdr(current_task, message_header.into())?;

    let mut next_message_offset: usize = 0;
    let mut ancillary_data = Vec::new();
    let header_size = std::mem::size_of::<uapi::cmsghdr>();
    loop {
        let space = message_header.control_len.saturating_sub(next_message_offset);
        if space < header_size {
            break;
        }
        let cmsg_ref = CMsgHdrPtr::new((message_header.control + next_message_offset)?);
        let cmsg = current_task.read_object(cmsg_ref)?;
        // If the message header is not long enough to fit the required fields of the
        // control data, or exceeds the remaining control buffer, return EINVAL.
        let cmsg_len = cmsg.cmsg_len as usize;
        if cmsg_len < header_size || cmsg_len > space {
            return error!(EINVAL);
        }

        let data_size = cmsg_len - header_size;
        let next_data_offset = next_message_offset + header_size;
        let data = current_task
            .read_memory_to_vec((message_header.control + next_data_offset)?, data_size)?;
        next_message_offset += cmsg_align(header_size + data.len())?;

        let Some(data) = AncillaryData::from_cmsg(
            current_task,
            socket_ops.socket.domain,
            ControlMsg::new(cmsg.cmsg_level, cmsg.cmsg_type, data),
        )?
        else {
            continue;
        };
        if data.total_size() == 0 {
            continue;
        }
        ancillary_data.push(data);
    }

    let flags = SocketMessageFlags::from_bits(flags).ok_or_else(|| errno!(EOPNOTSUPP))?;
    if dest_address.is_some()
        && socket_ops.socket.domain == SocketDomain::Inet
        && socket_ops.socket.socket_type != SocketType::Stream
        && (message_header.name_len as usize) < std::mem::size_of::<uapi::sockaddr_in>()
    {
        return error!(EINVAL);
    }
    socket_ops.sendmsg(
        current_task,
        file,
        &mut UserBuffersInputBuffer::unified_new(current_task, iovec)?,
        dest_address,
        ancillary_data,
        flags,
    )
}

pub fn sendmsg_impl(
    current_task: &CurrentTask,
    fd: FdNumber,
    user_message_header: MsgHdrPtr,
    flags: u32,
) -> Result<usize, Errno> {
    let file = current_task.get_file(fd)?;
    if !file.node().is_sock() {
        return error!(ENOTSOCK);
    }
    sendmsg_internal(current_task, &file, user_message_header, flags)
}

pub fn sendto_impl(
    current_task: &CurrentTask,
    fd: FdNumber,
    user_buffer: UserAddress,
    user_buffer_length: usize,
    flags: u32,
    user_dest_address: UserAddress,
    user_dest_address_length: socklen_t,
) -> Result<usize, Errno> {
    let file = current_task.get_file(fd)?;
    if !file.node().is_sock() {
        return error!(ENOTSOCK);
    }

    let dest_address = maybe_parse_socket_address(
        current_task,
        user_dest_address,
        user_dest_address_length as usize,
    )?;
    let mut data =
        UserBuffersInputBuffer::unified_new_at(current_task, user_buffer, user_buffer_length)?;

    let flags = SocketMessageFlags::from_bits(flags).ok_or_else(|| errno!(EOPNOTSUPP))?;
    let socket_file = file.downcast_file::<SocketFile>().unwrap();
    if dest_address.is_some()
        && socket_file.socket.domain == SocketDomain::Inet
        && socket_file.socket.socket_type != SocketType::Stream
        && (user_dest_address_length as usize) < std::mem::size_of::<uapi::sockaddr_in>()
    {
        return error!(EINVAL);
    }
    socket_file.sendmsg(current_task, &file, &mut data, dest_address, vec![], flags)
}

fn cmsg_align(value: usize) -> Result<usize, Errno> {
    round_up_to_increment(value, std::mem::align_of::<uapi::cmsghdr>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::mem::new_null_file;
    use crate::testing::{map_memory, spawn_kernel_and_run};
    use crate::vfs::FdFlags;
    use crate::vfs::buffers::{UnixControlData, VecInputBuffer};
    use crate::vfs::socket::{Socket, SocketProtocol, UnixSocket};
    use starnix_uapi::open_flags::OpenFlags;
    use std::sync::Arc;

    #[::fuchsia::test]
    async fn test_with_header_non_socket_returns_enotsock() {
        spawn_kernel_and_run(async |current_task| {
            let file = new_null_file(current_task, OpenFlags::RDWR);
            let mut msg_hdr = MsgHdr {
                name: UserAddress::NULL,
                name_len: 0,
                iov: IOVecPtr::default(),
                iovlen: 0usize.into(),
                control: UserAddress::NULL,
                control_len: 0,
                flags: 0,
            };
            assert_eq!(
                recvmsg_with_header(current_task, &file, (&mut msg_hdr).into(), 0, None),
                error!(ENOTSOCK)
            );
            assert_eq!(sendmsg_with_header(current_task, &file, &msg_hdr, 0), error!(ENOTSOCK));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_recvmsg_null_control_nonzero_controllen() {
        spawn_kernel_and_run(async |current_task| {
            let (tx_file, rx_file) = UnixSocket::new_pair(
                current_task,
                SocketDomain::Unix,
                SocketType::Stream,
                OpenFlags::RDWR,
            )
            .expect("new_pair");
            let tx_socket = Socket::get_from_file(&tx_file).expect("tx_socket");
            let rx_fd = current_task.add_file(rx_file, FdFlags::empty()).expect("add rx_fd");

            let buf_addr = map_memory(current_task, UserAddress::default(), 4096);

            // 1. Plain message without ancillary data: no MSG_CTRUNC, control_len reset to 0.
            tx_socket
                .write(current_task, &mut VecInputBuffer::new(b"abc"), &mut None, &mut Vec::new())
                .expect("write plain");
            let mut msg_ref = MsgHdrRef::Value(WithAlternateBuffer::WithAux(
                MsgHdr {
                    name: UserAddress::NULL,
                    name_len: 0,
                    iov: IOVecPtr::default(),
                    iovlen: 0usize.into(),
                    control: UserAddress::NULL,
                    control_len: 64,
                    flags: u32::MAX,
                },
                UserBuffer { address: buf_addr, length: 16 },
            ));
            assert_eq!(recvmsg_impl(current_task, rx_fd, &mut msg_ref, 0), Ok(3));
            let MsgHdrRef::Value(hdr) = msg_ref else { unreachable!() };
            assert_eq!(hdr.control_len, 0);
            assert_eq!(hdr.flags, 0);

            // 2. Message carrying SCM_RIGHTS: MSG_CTRUNC set, control_len reset to 0, file dropped.
            let passed_file = SocketFile::new_socket(
                current_task,
                SocketDomain::Unix,
                SocketType::Datagram,
                OpenFlags::RDWR,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("passed socket");
            let weak_passed =
                Arc::downgrade(Socket::get_from_file(&passed_file).expect("passed inner"));
            let mut ancillary =
                vec![AncillaryData::Unix(UnixControlData::Rights(vec![passed_file]))];
            tx_socket
                .write(current_task, &mut VecInputBuffer::new(b"xyz"), &mut None, &mut ancillary)
                .expect("write rights");
            assert!(weak_passed.upgrade().is_some());

            let mut msg_ref = MsgHdrRef::Value(WithAlternateBuffer::WithAux(
                MsgHdr {
                    name: UserAddress::NULL,
                    name_len: 0,
                    iov: IOVecPtr::default(),
                    iovlen: 0usize.into(),
                    control: UserAddress::NULL,
                    control_len: 64,
                    flags: 0,
                },
                UserBuffer { address: buf_addr, length: 16 },
            ));
            assert_eq!(recvmsg_impl(current_task, rx_fd, &mut msg_ref, 0), Ok(3));
            let MsgHdrRef::Value(hdr) = msg_ref else { unreachable!() };
            assert_eq!(hdr.control_len, 0);
            assert_eq!(hdr.flags, MSG_CTRUNC);

            current_task.trigger_delayed_releaser();
            assert!(weak_passed.upgrade().is_none());
        })
        .await;
    }
}
