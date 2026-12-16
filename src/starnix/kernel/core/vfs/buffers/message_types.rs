// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::{PAGE_SIZE, VmsplicePayload};
use crate::security;
use crate::task::CurrentTask;
use crate::vfs::buffers::{InputBuffer, InputBufferExt as _, OutputBuffer};
use crate::vfs::socket::{SocketAddress, SocketDomain, SocketMessageFlags};
use crate::vfs::{FdFlags, FdNumber, FileHandle, FsString};
use byteorder::{ByteOrder, NativeEndian};
use starnix_uapi::auth::{CAP_SETGID, CAP_SETUID, CAP_SYS_ADMIN};
use starnix_uapi::errors::Errno;
use starnix_uapi::{
    IP_PKTINFO, IP_RECVORIGDSTADDR, IP_TOS, IP_TTL, IPV6_HOPLIMIT, IPV6_PKTINFO, IPV6_TCLASS,
    SCM_CREDENTIALS, SCM_RIGHTS, SCM_SECURITY, SO_TIMESTAMP, SO_TIMESTAMPNS, SOL_IP, SOL_IPV6,
    SOL_SOCKET, c_int, errno, error, uapi,
};
use std::fmt::Debug;
use std::sync::Arc;
use zerocopy::{FromBytes, IntoBytes};

/// A `Message` represents a typed segment of bytes within a `MessageQueue`.
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub struct Message<D: MessageData = OwnedMessageData> {
    /// The data contained in the message.
    pub data: D,

    /// The address from which the message was sent.
    pub address: Option<SocketAddress>,

    /// The Unix credentials associated with the message.
    pub credentials: Option<uapi::ucred>,

    /// The opaque security token associated with a datagram message, resolved to a security
    /// context string only if `SO_PASSSEC` is enabled when receiving.
    pub security_state: Option<security::SecurityContextToken>,

    /// The ancillary data that is associated with this message.
    pub ancillary_data: Vec<AncillaryData>,
}

impl<D: MessageData> Message<D> {
    /// Creates a a new message with the provided message and ancillary data.
    pub fn new(
        data: D,
        address: Option<SocketAddress>,
        credentials: Option<uapi::ucred>,
        ancillary_data: Vec<AncillaryData>,
    ) -> Self {
        debug_assert!(!ancillary_data.iter().any(AncillaryData::is_credentials));
        Message { data, address, credentials, security_state: None, ancillary_data }
    }

    /// Returns the length of the message in bytes.
    ///
    /// Note that ancillary data does not contribute to the length of the message.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn clone_at_most(&self, limit: usize) -> Self {
        Message {
            data: self.data.clone_at_most(limit),
            address: self.address.clone(),
            credentials: self.credentials,
            security_state: self.security_state,
            ancillary_data: self.ancillary_data.clone(),
        }
    }

    /// Shortens the message data, keeping the first `limit` elements and dropping the rest.
    ///
    /// If `limit` is greater or equal to the current data length, this has no effect.
    pub fn truncate(&mut self, limit: usize) {
        self.data.truncate(limit);
    }

    /// Splits the message at `index`, returning the remaining message if `index < self.len()`.
    ///
    /// The message's `address` and `credentials` metadata are preserved on the remaining message,
    /// while one-shot ancillary data such as `SCM_RIGHTS` is only kept on `self`.
    pub fn split_off(&mut self, index: usize) -> Option<Self> {
        self.data.split_off(index).map(|remaining_data| {
            Message::new(remaining_data, self.address.clone(), self.credentials, Vec::new())
        })
    }
}

impl<D: MessageData> From<D> for Message<D> {
    fn from(data: D) -> Self {
        Message {
            data,
            address: None,
            credentials: None,
            security_state: None,
            ancillary_data: Vec::new(),
        }
    }
}

impl From<Vec<u8>> for Message<OwnedMessageData> {
    fn from(data: Vec<u8>) -> Self {
        Message::from(OwnedMessageData::from(data))
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ControlMsg {
    pub level: u32,
    pub r#type: u32,
    pub data: Vec<u8>,
}

impl ControlMsg {
    pub fn new(level: u32, r#type: u32, data: Vec<u8>) -> Self {
        Self { level, r#type, data }
    }

    fn truncate(&mut self, len: usize) {
        self.data.truncate(len)
    }

    fn into_bytes(self) -> Vec<u8> {
        let ControlMsg { level, r#type, mut data } = self;
        let header_size = std::mem::size_of::<uapi::cmsghdr>();
        let cmsg_len = (header_size + data.len()) as u64;
        let mut bytes =
            uapi::cmsghdr { cmsg_len, cmsg_level: level, cmsg_type: r#type }.as_bytes().to_vec();
        bytes.append(&mut data);
        bytes
    }
}

/// `AncillaryData` converts a `cmsghdr` into a representation suitable for passing around
/// inside of starnix. In AF_UNIX/SCM_RIGHTS, for example, the file descrpitors will be turned
/// into `FileHandle`s that can be sent to other tasks.
///
/// An `AncillaryData` instance can be converted back into a `cmsghdr`. At that point the contained
/// objects will be converted back to what can be stored in a `cmsghdr`. File handles, for example,
/// will be added to the reading task's files and the associated file descriptors will be stored in
///  the `cmsghdr`.
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub enum AncillaryData {
    Unix(UnixControlData),

    // SOL_IP and SOL_IPV6.
    Ip(syncio::ControlMessage),
}

// Reads int `cmsg` value and tries to convert it to u8.
fn read_u8_value_from_int_cmsg(data: &[u8]) -> Option<u8> {
    u8::try_from(c_int::read_from_prefix(data).ok()?.0).ok()
}

pub struct AncillaryDataConvertedToBytes {
    pub bytes: Vec<u8>,
    /// Indicates the message was shortened due to insufficient buffer space,
    /// not due to permission checks
    pub truncated: bool,
}

impl AncillaryData {
    /// Returns true if this ancillary data item represents `SCM_CREDENTIALS`.
    pub fn is_credentials(&self) -> bool {
        self.credentials().is_some()
    }

    /// Returns the `ucred` if this ancillary data item represents `SCM_CREDENTIALS`.
    pub fn credentials(&self) -> Option<uapi::ucred> {
        match self {
            AncillaryData::Unix(UnixControlData::Credentials(creds)) => Some(*creds),
            _ => None,
        }
    }

    /// Parses `message` into an `AncillaryData` item for `domain`, returning `Ok(None)` when the
    /// control message is ignored for that socket domain.
    pub fn from_cmsg(
        current_task: &CurrentTask,
        domain: SocketDomain,
        message: ControlMsg,
    ) -> Result<Option<Self>, Errno> {
        let data = match (domain, message.level, message.r#type) {
            (SocketDomain::Unix, SOL_SOCKET, SCM_RIGHTS | SCM_CREDENTIALS)
            | (SocketDomain::Netlink, SOL_SOCKET, SCM_CREDENTIALS) => {
                AncillaryData::Unix(UnixControlData::new(current_task, message)?)
            }
            (SocketDomain::Netlink, SOL_SOCKET, SCM_RIGHTS) => return error!(EINVAL),
            // `SCM_RIGHTS` and `SCM_CREDENTIALS` use `cmsg_level` `SOL_SOCKET` for historical
            // reasons, even though they only apply to `AF_UNIX` (and `SCM_CREDENTIALS` to
            // `AF_NETLINK`). Other socket domains silently ignore them without inspecting their
            // payload.
            (_, SOL_SOCKET, SCM_RIGHTS | SCM_CREDENTIALS) => return Ok(None),
            (_, SOL_IP, IP_TOS) => AncillaryData::Ip(syncio::ControlMessage::IpTos(
                u8::read_from_prefix(&message.data[..]).map_err(|_| errno!(EINVAL))?.0,
            )),
            (_, SOL_IP, IP_TTL) => AncillaryData::Ip(syncio::ControlMessage::IpTtl(
                read_u8_value_from_int_cmsg(&message.data).ok_or_else(|| errno!(EINVAL))?,
            )),
            (_, SOL_IP, IP_RECVORIGDSTADDR) => {
                AncillaryData::Ip(syncio::ControlMessage::IpRecvOrigDstAddr(
                    <[u8; size_of::<uapi::sockaddr_in>()]>::read_from_prefix(&message.data[..])
                        .map_err(|_| errno!(EINVAL))?
                        .0,
                ))
            }
            (_, SOL_IP, IP_PKTINFO) => {
                let (pktinfo, _) = uapi::in_pktinfo::read_from_prefix(&message.data[..])
                    .map_err(|_| errno!(EINVAL))?;
                AncillaryData::Ip(syncio::ControlMessage::IpPacketInfo {
                    iface: pktinfo.ipi_ifindex,
                    local_addr: pktinfo.ipi_spec_dst.s_addr.to_ne_bytes(),
                    header_destination_addr: pktinfo.ipi_addr.s_addr.to_ne_bytes(),
                })
            }
            (_, SOL_IPV6, IPV6_TCLASS) => AncillaryData::Ip(syncio::ControlMessage::Ipv6Tclass(
                read_u8_value_from_int_cmsg(&message.data).ok_or_else(|| errno!(EINVAL))?,
            )),
            (_, SOL_IPV6, IPV6_HOPLIMIT) => {
                AncillaryData::Ip(syncio::ControlMessage::Ipv6HopLimit(
                    read_u8_value_from_int_cmsg(&message.data).ok_or_else(|| errno!(EINVAL))?,
                ))
            }
            (_, SOL_IPV6, IPV6_PKTINFO) => {
                let (pktinfo, _) = uapi::in6_pktinfo::read_from_prefix(&message.data[..])
                    .map_err(|_| errno!(EINVAL))?;
                AncillaryData::Ip(syncio::ControlMessage::Ipv6PacketInfo {
                    local_addr: pktinfo
                        .ipi6_addr
                        .as_bytes()
                        .try_into()
                        .ok()
                        .ok_or_else(|| errno!(EINVAL))?,
                    iface: pktinfo.ipi6_ifindex as u32,
                })
            }
            (_, level, type_) => {
                return error!(
                    EINVAL,
                    format!("invalid cmsg_level/type: 0x{:x}/0x{:x}", level, type_)
                );
            }
        };
        Ok(Some(data))
    }

    pub fn into_controlmsg(
        self,
        current_task: &CurrentTask,
        flags: SocketMessageFlags,
    ) -> Result<Option<ControlMsg>, Errno> {
        match self {
            AncillaryData::Unix(control) => control.into_controlmsg(current_task, flags),
            AncillaryData::Ip(syncio::ControlMessage::IpTos(value)) => {
                Ok(Some(ControlMsg::new(SOL_IP, IP_TOS, value.as_bytes().to_vec())))
            }
            AncillaryData::Ip(syncio::ControlMessage::IpTtl(value)) => {
                Ok(Some(ControlMsg::new(SOL_IP, IP_TTL, (value as c_int).as_bytes().to_vec())))
            }
            AncillaryData::Ip(syncio::ControlMessage::IpRecvOrigDstAddr(value)) => {
                Ok(Some(ControlMsg::new(SOL_IP, IP_RECVORIGDSTADDR, value.as_bytes().to_vec())))
            }
            AncillaryData::Ip(syncio::ControlMessage::Ipv6Tclass(value)) => Ok(Some(
                ControlMsg::new(SOL_IPV6, IPV6_TCLASS, (value as c_int).as_bytes().to_vec()),
            )),
            AncillaryData::Ip(syncio::ControlMessage::Ipv6HopLimit(value)) => Ok(Some(
                ControlMsg::new(SOL_IPV6, IPV6_HOPLIMIT, (value as c_int).as_bytes().to_vec()),
            )),
            AncillaryData::Ip(syncio::ControlMessage::IpPacketInfo {
                iface,
                local_addr,
                header_destination_addr,
            }) => {
                let pktinfo = uapi::in_pktinfo {
                    ipi_ifindex: iface,
                    ipi_spec_dst: uapi::in_addr { s_addr: u32::from_ne_bytes(local_addr) },
                    ipi_addr: uapi::in_addr { s_addr: u32::from_ne_bytes(header_destination_addr) },
                };
                Ok(Some(ControlMsg::new(SOL_IP, IP_PKTINFO, pktinfo.as_bytes().to_vec())))
            }
            AncillaryData::Ip(syncio::ControlMessage::Ipv6PacketInfo { iface, local_addr }) => {
                let pktinfo = uapi::in6_pktinfo {
                    ipi6_addr: uapi::in6_addr {
                        in6_u: uapi::in6_addr__bindgen_ty_1 { u6_addr8: local_addr },
                    },
                    ipi6_ifindex: iface as i32,
                };
                Ok(Some(ControlMsg::new(SOL_IPV6, IPV6_PKTINFO, pktinfo.as_bytes().to_vec())))
            }
            AncillaryData::Ip(syncio::ControlMessage::Timestamp { sec, usec }) => {
                let time = uapi::timeval { tv_sec: sec, tv_usec: usec };
                Ok(Some(ControlMsg::new(SOL_SOCKET, SO_TIMESTAMP, time.as_bytes().to_vec())))
            }
            AncillaryData::Ip(syncio::ControlMessage::TimestampNs { sec, nsec }) => {
                let time = uapi::timespec { tv_sec: sec, tv_nsec: nsec };
                Ok(Some(ControlMsg::new(SOL_SOCKET, SO_TIMESTAMPNS, time.as_bytes().to_vec())))
            }
        }
    }

    /// Returns the total size of all data in this message.
    pub fn total_size(&self) -> usize {
        match self {
            AncillaryData::Unix(control) => control.total_size(),
            AncillaryData::Ip(msg) => msg.get_data_size(),
        }
    }

    /// Returns the minimum size that can fit some amount of this message's data.
    pub fn minimum_size(&self) -> usize {
        match self {
            AncillaryData::Unix(control) => control.minimum_size(),
            AncillaryData::Ip(msg) => msg.get_data_size(),
        }
    }

    /// Convert the message into bytes, truncating it if it exceeds the available space.
    pub fn into_bytes(
        self,
        current_task: &CurrentTask,
        flags: SocketMessageFlags,
        space_available: usize,
    ) -> Result<AncillaryDataConvertedToBytes, Errno> {
        let header_size = std::mem::size_of::<uapi::cmsghdr>();
        let minimum_data_size = self.minimum_size();

        // If there is not enough space available to fit the header, return an empty vector
        // instead of a partial header.
        if space_available < header_size + minimum_data_size {
            return Ok(AncillaryDataConvertedToBytes { bytes: vec![], truncated: true });
        }

        let max_data_bytes = space_available - header_size;
        // Truncate file descriptors to the number that fit in the remaining buffer space
        // so that into_controlmsg() only installs fds the receiver can actually see
        let (limited, space_truncated) = match self {
            AncillaryData::Unix(UnixControlData::Rights(mut files)) => {
                let max_fds = max_data_bytes / std::mem::size_of::<FdNumber>();
                let truncated = files.len() > max_fds;
                files.truncate(max_fds);
                (AncillaryData::Unix(UnixControlData::Rights(files)), truncated)
            }
            other => (other, false),
        };
        let cmsg = limited.into_controlmsg(current_task, flags)?;
        if let Some(mut cmsg) = cmsg {
            let data_truncated = cmsg.data.len() > max_data_bytes;
            cmsg.truncate(max_data_bytes);
            let bytes = cmsg.into_bytes();
            Ok(AncillaryDataConvertedToBytes {
                bytes,
                truncated: space_truncated || data_truncated,
            })
        } else {
            Ok(AncillaryDataConvertedToBytes { bytes: vec![], truncated: space_truncated })
        }
    }
}

/// A control message for a Unix domain socket.
#[derive(Clone, Debug)]
pub enum UnixControlData {
    /// "Send or receive a set of open file descriptors from another process. The data portion
    /// contains an integer array of the file descriptors."
    ///
    /// See https://man7.org/linux/man-pages/man7/unix.7.html.
    Rights(Vec<FileHandle>),

    /// "Send or receive UNIX credentials.  This can be used for authentication. The credentials are
    /// passed as a struct ucred ancillary message."
    ///
    /// See https://man7.org/linux/man-pages/man7/unix.7.html.
    Credentials(uapi::ucred),

    /// "Receive the SELinux security context (the security label) of the peer socket. The received
    /// ancillary data is a null-terminated string containing the security context."
    ///
    /// See https://man7.org/linux/man-pages/man7/unix.7.html.
    Security(FsString),
}

/// `UnixControlData` cannot derive `PartialEq` due to `Rights` containing file handles.
///
/// This implementation only compares the number of files, not the actual files. The equality
/// should only be used for testing.
#[cfg(test)]
impl PartialEq for UnixControlData {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (UnixControlData::Rights(self_files), UnixControlData::Rights(other_files)) => {
                self_files.len() == other_files.len()
            }
            (
                UnixControlData::Credentials(self_credentials),
                UnixControlData::Credentials(other_credentials),
            ) => self_credentials == other_credentials,
            (
                UnixControlData::Security(self_security),
                UnixControlData::Security(other_security),
            ) => self_security == other_security,
            _ => false,
        }
    }
}

impl UnixControlData {
    /// Creates a new `UnixControlData` instance for the provided `message_header`. This includes
    /// reading the associated data from the `task` (e.g., files from file descriptors).
    pub fn new(current_task: &CurrentTask, message: ControlMsg) -> Result<Self, Errno> {
        match message.r#type {
            SCM_RIGHTS => {
                // Compute the number of file descriptors that fit in the provided bytes.
                let bytes_per_file_descriptor = std::mem::size_of::<FdNumber>();
                let num_file_descriptors = message.data.len() / bytes_per_file_descriptor;

                // Get the files associated with the provided file descriptors.
                let files = (0..num_file_descriptors * bytes_per_file_descriptor)
                    .step_by(bytes_per_file_descriptor)
                    .map(|index| NativeEndian::read_i32(&message.data[index..]))
                    // O_PATH allowed for:
                    //
                    //   Passing the file descriptor to another process via a
                    //   UNIX domain socket (see SCM_RIGHTS in unix(7)).
                    //
                    // See https://man7.org/linux/man-pages/man2/open.2.html
                    .map(|fd| current_task.files().get_allowing_opath(FdNumber::from_raw(fd)))
                    .collect::<Result<Vec<FileHandle>, Errno>>()?;

                Ok(UnixControlData::Rights(files))
            }
            SCM_CREDENTIALS => {
                // A privileged process is allowed to specify
                // values that do not match its own. The sender must specify
                // its own process ID (unless it has the capability
                // CAP_SYS_ADMIN, in which case the PID of any existing
                // process may be specified), its real user ID, effective user
                // ID, or saved set-user-ID (unless it has CAP_SETUID), and
                // its real group ID, effective group ID, or saved set-group-
                // ID (unless it has CAP_SETGID).
                //
                // See https://man7.org/linux/man-pages/man7/unix.7.html

                if message.data.len() < std::mem::size_of::<uapi::ucred>() {
                    return error!(EINVAL);
                }

                let (credentials, _) =
                    uapi::ucred::read_from_prefix(&message.data).map_err(|_| errno!(EINVAL))?;

                let task_creds = current_task.current_creds();
                let actual_pid = current_task.get_pid();

                // Validate pid: must match sender's PID, or sender has CAP_SYS_ADMIN
                if credentials.pid != actual_pid {
                    security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
                    current_task.get_task(credentials.pid)?.running_state()?;
                }
                // Validate uid: must match sender's uid/euid/suid, or sender has CAP_SETUID
                if credentials.uid != task_creds.uid
                    && credentials.uid != task_creds.euid
                    && credentials.uid != task_creds.saved_uid
                {
                    security::check_task_capable(current_task, CAP_SETUID)?;
                }
                // Validate gid: must match sender's gid/egid/sgid, or sender has CAP_SETGID
                if credentials.gid != task_creds.gid
                    && credentials.gid != task_creds.egid
                    && credentials.gid != task_creds.saved_gid
                {
                    security::check_task_capable(current_task, CAP_SETGID)?;
                }

                Ok(UnixControlData::Credentials(credentials))
            }
            SCM_SECURITY => Ok(UnixControlData::Security(message.data.into())),
            _ => error!(EINVAL),
        }
    }

    /// Returns the default `ucred` used when `SO_PASSCRED` is enabled but no credentials were
    /// captured when the message was sent.
    pub fn unknown_ucred() -> uapi::ucred {
        const NOBODY: u32 = 65534;
        uapi::ucred { pid: 0, uid: NOBODY, gid: NOBODY }
    }

    /// Returns a `UnixControlData` message that can be used when passcred is enabled but no
    /// credentials were sent.
    pub fn unknown_creds() -> Self {
        UnixControlData::Credentials(Self::unknown_ucred())
    }

    /// Constructs a ControlMsg for this control data, with a destination of `task`.
    ///
    /// The provided `task` is used to create any required file descriptors, etc.
    pub fn into_controlmsg(
        self,
        current_task: &CurrentTask,
        flags: SocketMessageFlags,
    ) -> Result<Option<ControlMsg>, Errno> {
        let (msg_type, data) = match self {
            UnixControlData::Rights(files) => {
                let flags = if flags.contains(SocketMessageFlags::CMSG_CLOEXEC) {
                    FdFlags::CLOEXEC
                } else {
                    FdFlags::empty()
                };
                let mut fds = Vec::with_capacity(files.len());
                for file in files {
                    // Truncate the message as soon as a file descriptor is not allowed to be
                    // received.
                    if security::file_receive(current_task, &file).is_err() {
                        break;
                    }
                    let fd = current_task.add_file(file, flags)?;
                    fds.push(fd);
                }
                // If no file descriptors are left, the entirety of the control message should be
                // dropped.
                if fds.is_empty() {
                    return Ok(None);
                }
                (SCM_RIGHTS, fds.as_bytes().to_owned())
            }
            UnixControlData::Credentials(credentials) => {
                (SCM_CREDENTIALS, credentials.as_bytes().to_owned())
            }
            UnixControlData::Security(string) => (SCM_SECURITY, string.as_bytes().to_owned()),
        };
        Ok(Some(ControlMsg::new(SOL_SOCKET, msg_type, data)))
    }

    /// Returns the total size of all data in this message.
    pub fn total_size(&self) -> usize {
        match self {
            UnixControlData::Rights(files) => files.len() * std::mem::size_of::<FdNumber>(),
            UnixControlData::Credentials(_credentials) => std::mem::size_of::<uapi::ucred>(),
            UnixControlData::Security(string) => string.len(),
        }
    }

    /// Returns the minimum size that can fit some amount of this message's data. For example, the
    /// minimum size for an SCM_RIGHTS message is the size of a single FD. If the buffer is large
    /// enough for the minimum size but too small for the total size, the message is truncated and
    /// the MSG_CTRUNC flag is set.
    pub fn minimum_size(&self) -> usize {
        match self {
            UnixControlData::Rights(_files) => std::mem::size_of::<FdNumber>(),
            UnixControlData::Credentials(_credentials) => 0,
            UnixControlData::Security(string) => string.len(),
        }
    }
}

/// Stores an arbitrary sequence of bytes.
pub trait MessageData: Sized + Debug {
    /// Copies data from user memory into a new MessageData object.
    fn copy_from_user(data: &mut dyn InputBuffer, limit: usize) -> Result<Self, Errno>;

    /// Returns a pointer to this data.
    fn ptr(&self) -> Result<*const u8, Errno>;

    /// Calls the provided function with this data's bytes.
    fn with_bytes<O, F: FnMut(&[u8]) -> Result<O, Errno>>(&self, f: F) -> Result<O, Errno>;

    /// Returns the number of bytes in the message.
    fn len(&self) -> usize;

    /// Splits the message data at `index`.
    ///
    /// After this call returns, at most `at` bytes will be stored in this `MessageData`, and any
    /// remaining bytes will be moved to the returned `MessageData`.
    fn split_off(&mut self, index: usize) -> Option<Self>;

    /// Advances past the first `count` bytes in the message, returning `true` if unconsumed bytes
    /// remain in `self`.
    fn consume(&mut self, count: usize) -> bool {
        if let Some(remaining) = self.split_off(count) {
            *self = remaining;
            true
        } else {
            self.truncate(0);
            false
        }
    }

    /// Copies the message out to the output buffer.
    ///
    /// Returns the number of bytes that were read into the buffer.
    fn copy_to_user(&self, data: &mut dyn OutputBuffer) -> Result<usize, Errno>;

    /// Clones this data up to a limit.
    fn clone_at_most(&self, limit: usize) -> Self;

    /// Truncates this data to the specified limit.
    ///
    /// Does nothing if the limit is larger than the data's size.
    fn truncate(&mut self, limit: usize);
}

/// An owned byte buffer with a read cursor offset for amortized O(1) prefix consumption.
#[derive(Default)]
pub struct OwnedMessageData {
    data: Vec<u8>,
    offset: usize,
}

impl OwnedMessageData {
    pub fn new(data: Vec<u8>) -> Self {
        Self { data, offset: 0 }
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.data[self.offset..]
    }
}

impl Clone for OwnedMessageData {
    fn clone(&self) -> Self {
        Self { data: self.as_slice().to_vec(), offset: 0 }
    }
}

impl Debug for OwnedMessageData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Debug::fmt(self.as_slice(), f)
    }
}

impl PartialEq for OwnedMessageData {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for OwnedMessageData {}

impl From<Vec<u8>> for OwnedMessageData {
    fn from(data: Vec<u8>) -> Self {
        Self::new(data)
    }
}

impl AsRef<[u8]> for OwnedMessageData {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl std::ops::Deref for OwnedMessageData {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl MessageData for OwnedMessageData {
    fn copy_from_user(data: &mut dyn InputBuffer, limit: usize) -> Result<Self, Errno> {
        data.read_to_vec_exact(limit).map(Self::new)
    }

    fn ptr(&self) -> Result<*const u8, Errno> {
        Ok(self.as_slice().as_ptr())
    }

    fn with_bytes<O, F: FnMut(&[u8]) -> Result<O, Errno>>(&self, mut f: F) -> Result<O, Errno> {
        f(self.as_slice())
    }

    fn len(&self) -> usize {
        self.data.len() - self.offset
    }

    fn split_off(&mut self, index: usize) -> Option<Self> {
        if index < self.len() {
            Some(Self::new(self.data.split_off(self.offset + index)))
        } else {
            None
        }
    }

    fn consume(&mut self, count: usize) -> bool {
        if count < self.len() {
            self.offset += count;
            let capacity = self.data.capacity();
            if count > 0 && capacity > *PAGE_SIZE as usize && self.len() <= capacity / 2 {
                self.data = self.data[self.offset..].to_vec();
                self.offset = 0;
            }
            true
        } else {
            self.data = Vec::new();
            self.offset = 0;
            false
        }
    }

    fn copy_to_user(&self, data: &mut dyn OutputBuffer) -> Result<usize, Errno> {
        data.write(self.as_slice())
    }

    fn clone_at_most(&self, limit: usize) -> Self {
        let slice = self.as_slice();
        Self::new(slice[0..std::cmp::min(slice.len(), limit)].to_vec())
    }

    fn truncate(&mut self, limit: usize) {
        if limit == 0 {
            self.data = Vec::new();
            self.offset = 0;
        } else if limit < self.len() {
            self.data.truncate(self.offset + limit);
        }
    }
}

#[derive(Debug)]
pub enum PipeMessageData {
    Owned(OwnedMessageData),
    Vmspliced(Arc<VmsplicePayload>),
}

impl From<Vec<u8>> for PipeMessageData {
    fn from(v: Vec<u8>) -> Self {
        Self::Owned(OwnedMessageData::from(v))
    }
}

impl MessageData for PipeMessageData {
    fn copy_from_user(data: &mut dyn InputBuffer, limit: usize) -> Result<Self, Errno> {
        MessageData::copy_from_user(data, limit).map(Self::Owned)
    }

    fn ptr(&self) -> Result<*const u8, Errno> {
        match self {
            Self::Owned(d) => MessageData::ptr(d),
            Self::Vmspliced(d) => MessageData::ptr(d),
        }
    }

    fn with_bytes<O, F: FnMut(&[u8]) -> Result<O, Errno>>(&self, f: F) -> Result<O, Errno> {
        match self {
            Self::Owned(d) => MessageData::with_bytes(d, f),
            Self::Vmspliced(d) => MessageData::with_bytes(d, f),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Owned(d) => MessageData::len(d),
            Self::Vmspliced(d) => MessageData::len(d),
        }
    }

    fn split_off(&mut self, index: usize) -> Option<Self> {
        match self {
            Self::Owned(d) => MessageData::split_off(d, index).map(Self::Owned),
            Self::Vmspliced(d) => MessageData::split_off(d, index).map(Self::Vmspliced),
        }
    }

    fn consume(&mut self, count: usize) -> bool {
        match self {
            Self::Owned(d) => MessageData::consume(d, count),
            Self::Vmspliced(d) => MessageData::consume(d, count),
        }
    }

    fn copy_to_user(&self, data: &mut dyn OutputBuffer) -> Result<usize, Errno> {
        match self {
            Self::Owned(d) => MessageData::copy_to_user(d, data),
            Self::Vmspliced(d) => MessageData::copy_to_user(d, data),
        }
    }

    fn clone_at_most(&self, limit: usize) -> Self {
        match self {
            Self::Owned(d) => Self::Owned(MessageData::clone_at_most(d, limit)),
            Self::Vmspliced(d) => Self::Vmspliced(MessageData::clone_at_most(d, limit)),
        }
    }

    fn truncate(&mut self, limit: usize) {
        match self {
            Self::Owned(d) => MessageData::truncate(d, limit),
            Self::Vmspliced(d) => MessageData::truncate(d, limit),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::spawn_kernel_with_selinux_and_run;
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::file_mode::FileMode;
    use starnix_uapi::open_flags::OpenFlags;

    fn open_file(current_task: &CurrentTask, name: &str) -> FileHandle {
        current_task
            .fs()
            .root()
            .create_node(&current_task, name.into(), FileMode::IFREG, DeviceId::NONE)
            .expect("create_node")
            .open(current_task, OpenFlags::RDWR)
            .expect("open")
    }

    fn make_rights(current_task: &CurrentTask, n: usize) -> AncillaryData {
        let files: Vec<_> = (0..n).map(|i| open_file(current_task, &format!("file{i}"))).collect();
        AncillaryData::Unix(UnixControlData::Rights(files))
    }

    // AncillaryData to bytes conversion does not reflect permission denials in the
    // `truncated` member.
    #[::fuchsia::test]
    async fn into_bytes_permission_denial_no_truncation() {
        spawn_kernel_with_selinux_and_run(async |current_task, security_server| {
            // Create and open the files before loading the policy: the test policy
            // does not allow `kernel_t` to `open` `unlabeled_file_t` files, so they
            // must already be open before enforcement begins. The `file_receive`
            // check in `into_bytes()` below then runs against the enforcing policy
            // and denies the transfer.
            let data = make_rights(current_task, 2);

            let policy_bytes = include_bytes!(
                "../../../../lib/selinux/testdata/micro_policies/hooks_tests_policy"
            )
            .to_vec();
            security_server.set_enforcing(true);
            security::selinuxfs_load_policy(current_task, policy_bytes).expect("load policy");

            let data_size = data.total_size();
            let header_size = std::mem::size_of::<uapi::cmsghdr>();
            let space_available = header_size + data_size;
            let result = data
                .into_bytes(current_task, SocketMessageFlags::empty(), space_available)
                .expect("into_bytes");
            assert!(!result.truncated);
            assert!(result.bytes.is_empty());
        })
        .await;
    }

    #[::fuchsia::test]
    fn owned_message_data_operations_with_nonzero_offset() {
        let mut buf = OwnedMessageData::from(vec![10, 20, 30, 40, 50, 60]);
        assert!(buf.consume(0));
        assert_eq!(buf.as_slice(), &[10, 20, 30, 40, 50, 60]);

        assert!(buf.consume(1));
        assert_eq!(buf.as_slice(), &[20, 30, 40, 50, 60]);
        assert_eq!(&*buf, &[20, 30, 40, 50, 60]);
        assert_eq!(buf.as_ref(), &[20, 30, 40, 50, 60]);
        assert_eq!(MessageData::len(&buf), 5);
        assert_eq!(buf, OwnedMessageData::from(vec![20, 30, 40, 50, 60]));
        assert_eq!(format!("{buf:?}"), format!("{:?}", &[20u8, 30, 40, 50, 60]));
        assert_eq!(buf.with_bytes(|b| Ok(b.to_vec())).unwrap(), vec![20, 30, 40, 50, 60]);

        let cloned = buf.clone();
        assert_eq!(cloned.as_slice(), &[20, 30, 40, 50, 60]);
        assert_eq!(buf.clone_at_most(3).as_slice(), &[20, 30, 40]);
        assert_eq!(buf.clone_at_most(99).as_slice(), &[20, 30, 40, 50, 60]);

        // `split_off` retains the prefix and returns the tail, preserving offset invariants.
        let tail = buf.split_off(3).expect("split_off");
        assert_eq!(buf.as_slice(), &[20, 30, 40]);
        assert_eq!(tail.as_slice(), &[50, 60]);
        assert!(buf.split_off(3).is_none());
        assert!(buf.split_off(10).is_none());

        // `truncate` shrinks relative to the active cursor offset.
        buf.truncate(10);
        assert_eq!(buf.as_slice(), &[20, 30, 40]);
        buf.truncate(2);
        assert_eq!(buf.as_slice(), &[20, 30]);

        // Exact and over-length consumption empties the buffer.
        assert!(!buf.consume(2));
        assert!(buf.as_slice().is_empty());
        assert!(!buf.consume(0));

        let mut over = OwnedMessageData::from(vec![1, 2, 3]);
        assert!(over.consume(1));
        assert!(!over.consume(10));
        assert!(over.as_slice().is_empty());
        assert_eq!(over.data.capacity(), 0);
    }

    #[::fuchsia::test]
    fn owned_message_data_consume_compacts_large_buffers_and_frees_on_empty() {
        let page_size = *PAGE_SIZE as usize;

        // Buffers at or below one page advance in-place without reallocating.
        let mut small = OwnedMessageData::from(vec![0xAB; page_size]);
        let small_ptr = small.data.as_ptr();
        let small_cap = small.data.capacity();
        assert!(small.consume(page_size - 1));
        assert_eq!(small.offset, page_size - 1);
        assert_eq!(small.data.as_ptr(), small_ptr);
        assert_eq!(small.data.capacity(), small_cap);
        assert_eq!(small.as_slice(), &[0xAB]);

        // Consuming past half of a multi-page buffer compacts and releases excess capacity.
        let total = 4 * page_size;
        let mut payload = vec![0u8; total];
        payload[total - 1] = 0x5A;
        let mut large = OwnedMessageData::from(payload);
        let initial_cap = large.data.capacity();
        let initial_ptr = large.data.as_ptr();

        // Consuming under half keeps the existing allocation without copying.
        assert!(large.consume(page_size));
        assert_eq!(large.offset, page_size);
        assert_eq!(large.data.as_ptr(), initial_ptr);
        assert_eq!(large.data.capacity(), initial_cap);

        // Consuming nearly the whole buffer compacts to the remaining tail.
        assert!(large.consume(total - page_size - 1));
        assert_eq!(large.offset, 0);
        assert_eq!(large.as_slice(), &[0x5A]);
        assert!(large.data.capacity() < initial_cap);

        // Full consumption drops the backing allocation completely.
        assert!(!large.consume(1));
        assert_eq!(large.offset, 0);
        assert_eq!(large.data.capacity(), 0);
        assert!(large.as_slice().is_empty());
    }

    #[::fuchsia::test]
    fn owned_message_data_consume_compacts_after_truncate_and_split_off() {
        let page_size = *PAGE_SIZE as usize;
        let total = 4 * page_size;

        // Truncating a multi-page buffer below half capacity reclaims excess capacity on the next
        // non-zero consume.
        let mut truncated =
            OwnedMessageData::from((0..total).map(|i| (i % 251) as u8).collect::<Vec<_>>());
        let initial_cap = truncated.data.capacity();
        truncated.truncate(page_size);
        assert!(truncated.consume(0));
        assert_eq!(truncated.data.capacity(), initial_cap);
        assert!(truncated.consume(1));
        assert_eq!(truncated.offset, 0);
        assert!(truncated.data.capacity() < initial_cap);
        assert_eq!(truncated.len(), page_size - 1);
        assert_eq!(truncated.as_slice()[0], 1);

        // Shortening via `split_off` also reclaims excess capacity on the next non-zero consume.
        let mut split =
            OwnedMessageData::from((0..total).map(|i| (i % 251) as u8).collect::<Vec<_>>());
        let split_cap = split.data.capacity();
        let tail = split.split_off(page_size).expect("split tail");
        assert_eq!(tail.len(), 3 * page_size);
        assert!(split.consume(1));
        assert_eq!(split.offset, 0);
        assert!(split.data.capacity() < split_cap);
        assert_eq!(split.len(), page_size - 1);
        assert_eq!(split.as_slice()[0], 1);

        // `consume(0)` stays non-allocating even when `offset > 0` and `len <= capacity / 2`
        // after a subsequent `truncate` or `split_off`.
        let mut truncated_with_offset =
            OwnedMessageData::from((0..total).map(|i| (i % 251) as u8).collect::<Vec<_>>());
        let cap_before = truncated_with_offset.data.capacity();
        let ptr_before = truncated_with_offset.data.as_ptr();
        assert!(truncated_with_offset.consume(page_size));
        assert_eq!(truncated_with_offset.offset, page_size);
        truncated_with_offset.truncate(page_size);
        assert!(truncated_with_offset.consume(0));
        assert_eq!(truncated_with_offset.offset, page_size);
        assert_eq!(truncated_with_offset.data.as_ptr(), ptr_before);
        assert_eq!(truncated_with_offset.data.capacity(), cap_before);
        assert!(truncated_with_offset.consume(1));
        assert_eq!(truncated_with_offset.offset, 0);
        assert!(truncated_with_offset.data.capacity() < cap_before);
        assert_eq!(truncated_with_offset.len(), page_size - 1);
        assert_eq!(truncated_with_offset.as_slice()[0], ((page_size + 1) % 251) as u8);

        let mut split_with_offset =
            OwnedMessageData::from((0..total).map(|i| (i % 251) as u8).collect::<Vec<_>>());
        let split_cap_before = split_with_offset.data.capacity();
        let split_ptr_before = split_with_offset.data.as_ptr();
        assert!(split_with_offset.consume(page_size));
        assert_eq!(split_with_offset.offset, page_size);
        let tail = split_with_offset.split_off(page_size).expect("split tail");
        assert_eq!(tail.len(), 2 * page_size);
        assert!(split_with_offset.consume(0));
        assert_eq!(split_with_offset.offset, page_size);
        assert_eq!(split_with_offset.data.as_ptr(), split_ptr_before);
        assert_eq!(split_with_offset.data.capacity(), split_cap_before);
        assert!(split_with_offset.consume(1));
        assert_eq!(split_with_offset.offset, 0);
        assert!(split_with_offset.data.capacity() < split_cap_before);
        assert_eq!(split_with_offset.len(), page_size - 1);
        assert_eq!(split_with_offset.as_slice()[0], ((page_size + 1) % 251) as u8);
    }

    #[::fuchsia::test]
    fn owned_message_data_truncate_zero_releases_capacity() {
        let page_size = *PAGE_SIZE as usize;

        // Non-zero offset and retained capacity are both dropped on `truncate(0)`.
        let mut with_offset = OwnedMessageData::from(vec![0x5Au8; 4 * page_size]);
        assert!(with_offset.consume(page_size));
        assert_eq!(with_offset.offset, page_size);
        assert!(with_offset.data.capacity() >= 4 * page_size);
        with_offset.truncate(0);
        assert_eq!(with_offset.offset, 0);
        assert_eq!(with_offset.data.capacity(), 0);
        assert!(with_offset.as_slice().is_empty());

        // Zero-offset non-empty buffer drops capacity on `truncate(0)`.
        let mut zero_offset = OwnedMessageData::from(vec![1u8, 2, 3]);
        zero_offset.truncate(0);
        assert_eq!(zero_offset.offset, 0);
        assert_eq!(zero_offset.data.capacity(), 0);
        assert!(zero_offset.as_slice().is_empty());

        // Empty buffer with pre-allocated capacity also releases it on `truncate(0)`.
        let mut empty_with_cap = OwnedMessageData::from(Vec::with_capacity(page_size));
        assert!(empty_with_cap.data.capacity() >= page_size);
        empty_with_cap.truncate(0);
        assert_eq!(empty_with_cap.offset, 0);
        assert_eq!(empty_with_cap.data.capacity(), 0);
        assert!(empty_with_cap.as_slice().is_empty());
    }
}
