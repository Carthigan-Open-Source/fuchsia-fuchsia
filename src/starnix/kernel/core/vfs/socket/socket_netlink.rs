// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::security::{self, AuditLogger, AuditMessage, AuditRequest};
use crate::vfs::socket::{SockOptValue, SocketDomain};
use futures::channel::mpsc::{
    UnboundedReceiver, UnboundedSender, {self},
};
use linux_uapi::{AUDIT_GET, NETLINK_GET_STRICT_CHK, audit_status};
use netlink::messaging::{
    AccessControl, MessageWithPermission, NetlinkContext, NetlinkMessageWithCreds, Permission,
    Sender, UnparsedNetlinkMessage,
};
use netlink::multicast_groups::{
    InvalidLegacyGroupsError, InvalidModernGroupError, LegacyGroups, ModernGroup,
    NoMappingFromModernToLegacyGroupError, SingleLegacyGroup,
};
use netlink::protocol_family::NetlinkClient;
use netlink::protocol_family::route::NetlinkRouteClient;
use netlink::protocol_family::sock_diag::NetlinkSockDiagClient;
use netlink::{NETLINK_LOG_TAG, NewClientError};
use netlink_packet_core::{
    ErrorMessage, NETLINK_HEADER_LEN, NLM_F_ACK, NLMSG_ERROR, NetlinkBuffer, NetlinkDeserializable,
    NetlinkHeader, NetlinkMessage, NetlinkPayload, NetlinkSerializable,
};
use netlink_packet_generic::message::EmptyDeserializeOptions as EmptyDeserializeGenlOptions;
use netlink_packet_route::{RouteNetlinkMessage, RouteNetlinkMessageParseMode};
use netlink_packet_sock_diag::SockDiagRequest;
use netlink_packet_sock_diag::message::EmptyDeserializeOptions as EmptyDeserializeSockDiagOptions;
use netlink_packet_utils::{DecodeError, Emitable as _};
use starnix_sync::{
    AuditNetlinkClientAuditResponseLock, CustomNetlinkListenersLock, LockDepGuard, LockDepMutex,
    NetlinkProtocolRegistryLock, NetlinkSocketInnerLock, NflogListenersLock,
    UEventNetlinkSocketDeviceListenerKeyLock,
};
use std::io::Write;
use std::marker::PhantomData;
use std::num::{NonZeroI32, NonZeroU32};
use std::sync::{Arc, Weak};
use zerocopy::{FromBytes, IntoBytes};

use crate::device::kobject::{Device, UEventAction, UEventContext, flatten_uevent_properties};
use crate::device::{DeviceListener, DeviceListenerKey};
use crate::task::{CurrentTask, EventHandler, Kernel, WaitCanceler, WaitQueue, Waiter};
use crate::vfs::buffers::{
    AncillaryData, InputBuffer, Message, MessageQueue, MessageReadInfo, OutputBuffer,
    UnixControlData, VecInputBuffer,
};
use crate::vfs::socket::{
    GenericMessage, GenericNetlinkClientHandle, Socket, SocketAddress, SocketHandle,
    SocketMessageFlags, SocketOps, SocketPeer, SocketProtocol, SocketShutdownFlags, SocketType,
};
use starnix_logging::{log_debug, log_error, log_warn, track_stub};
use starnix_uapi::auth::{CAP_AUDIT_CONTROL, CAP_AUDIT_WRITE, CAP_NET_ADMIN, Credentials};
use starnix_uapi::errors::Errno;
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    AF_NETLINK, MAX_LINKS, NETLINK_ADD_MEMBERSHIP, NETLINK_AUDIT, NETLINK_CONNECTOR,
    NETLINK_CRYPTO, NETLINK_DNRTMSG, NETLINK_DROP_MEMBERSHIP, NETLINK_ECRYPTFS, NETLINK_FIB_LOOKUP,
    NETLINK_FIREWALL, NETLINK_GENERIC, NETLINK_IP6_FW, NETLINK_ISCSI, NETLINK_KOBJECT_UEVENT,
    NETLINK_NETFILTER, NETLINK_NFLOG, NETLINK_RDMA, NETLINK_ROUTE, NETLINK_SCSITRANSPORT,
    NETLINK_SELINUX, NETLINK_SMC, NETLINK_SOCK_DIAG, NETLINK_UNUSED, NETLINK_USERSOCK,
    NETLINK_XFRM, NLM_F_MULTI, NLMSG_DONE, SO_PASSCRED, SO_PROTOCOL, SO_RCVBUF, SO_RCVBUFFORCE,
    SO_SNDBUF, SO_SNDBUFFORCE, SO_TIMESTAMP, SOL_SOCKET, errno, error, nlmsghdr, sockaddr_nl,
    socklen_t, ucred,
};

// From netlink/socket.go in gVisor.
pub const SOCKET_MIN_SIZE: usize = 4 << 10;
pub const SOCKET_DEFAULT_SIZE: usize = 16 * 1024;
pub const SOCKET_MAX_SIZE: usize = 4 << 20;

// From linux/socket.go in gVisor.
const SOL_NETLINK: u32 = 270;

pub fn new_netlink_socket(
    kernel: &Arc<Kernel>,
    socket_type: SocketType,
    protocol: SocketProtocol,
) -> Result<Box<dyn SocketOps>, Errno> {
    let protocol = protocol.as_raw();
    log_debug!(tag = NETLINK_LOG_TAG; "Creating Netlink Socket for protocol {}", protocol);
    if socket_type != SocketType::Datagram && socket_type != SocketType::Raw {
        return error!(ESOCKTNOSUPPORT);
    }

    let Some(entry) = kernel.netlink_protocols().get_entry(protocol) else {
        return error!(EPROTONOSUPPORT);
    };
    match entry {
        NetlinkProtocolEntry::Builtin(factory) => factory(kernel, protocol),
        NetlinkProtocolEntry::Custom(custom_protocol) => {
            Ok(Box::new(CustomNetlinkSocket::new(custom_protocol)))
        }
    }
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
#[repr(C)]
pub struct NetlinkAddress {
    pid: u32,
    groups: u32,
}

impl NetlinkAddress {
    pub fn new(pid: u32, groups: u32) -> Self {
        NetlinkAddress { pid, groups }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn groups(&self) -> u32 {
        self.groups
    }

    pub fn set_pid_if_zero(&mut self, pid: i32) {
        if self.pid == 0 {
            self.pid = pid as u32;
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        sockaddr_nl { nl_family: AF_NETLINK, nl_pid: self.pid, nl_pad: 0, nl_groups: self.groups }
            .as_bytes()
            .to_vec()
    }
}

struct NetlinkSocketInner {
    /// The specific Netlink protocol number (`NETLINK_*`).
    protocol: u32,

    /// The [`MessageQueue`] that contains messages from netlink to the client.
    receive_buffer: MessageQueue,

    /// The socket's send buffer size. Note, This value is only used
    /// to serve getsockopt calls for `SO_SNDBUF`. It does not yet enforce a
    /// limit on the number of messages netlink will buffer from the client.
    /// TODO(https://fxbug.dev/285880057): Limit the size of the send buffer.
    send_buf_size: usize,

    /// This queue will be notified on reads, writes, disconnects etc.
    waiters: WaitQueue,

    /// The address of this socket.
    address: Option<NetlinkAddress>,

    /// See SO_PASSCRED.
    pub passcred: bool,

    /// See SO_TIMESTAMP.
    pub timestamp: bool,

    /// See NETLINK_GET_STRICT_CHK.
    pub strict_chk: bool,
}

impl NetlinkSocketInner {
    fn new(protocol: u32) -> Self {
        Self {
            protocol,
            receive_buffer: MessageQueue::new(SOCKET_DEFAULT_SIZE),
            send_buf_size: SOCKET_DEFAULT_SIZE,
            waiters: WaitQueue::default(),
            address: None,
            passcred: false,
            timestamp: false,
            strict_chk: false,
        }
    }

    fn bind(
        &mut self,
        current_task: &CurrentTask,
        socket_address: SocketAddress,
    ) -> Result<(), Errno> {
        if self.address.is_some() {
            return error!(EINVAL);
        }

        let netlink_address = match socket_address {
            SocketAddress::Netlink(mut netlink_address) => {
                // TODO: Support distinct IDs for processes with multiple netlink sockets.
                netlink_address.set_pid_if_zero(current_task.get_pid());
                netlink_address
            }
            _ => return error!(EINVAL),
        };

        self.address = Some(netlink_address);
        Ok(())
    }

    fn connect(&mut self, current_task: &CurrentTask, peer: SocketPeer) -> Result<(), Errno> {
        let address = match peer {
            SocketPeer::Address(address) => address,
            _ => return error!(EINVAL),
        };
        // Connect is equivalent to bind, but error are ignored.
        let _ = self.bind(current_task, address);
        Ok(())
    }

    fn read_message(&mut self) -> Option<Message> {
        let message = self.receive_buffer.read_message();
        if message.is_some() {
            self.waiters.notify_fd_events(FdEvents::POLLOUT);
        }
        message
    }

    fn read_datagram(
        &mut self,
        data: &mut dyn OutputBuffer,
        flags: SocketMessageFlags,
    ) -> Result<MessageReadInfo, Errno> {
        let (mut info, has_message) = if flags.contains(SocketMessageFlags::PEEK) {
            self.receive_buffer.peek_datagram(data)
        } else {
            self.receive_buffer.read_datagram(data)
        }?;
        if !has_message {
            return error!(EAGAIN);
        }

        if let Some(creds) = info.credentials {
            info.ancillary_data.insert(0, AncillaryData::Unix(UnixControlData::Credentials(creds)));
        }
        if self.passcred {
            track_stub!(TODO("https://fxbug.dev/297373991"), "SCM_CREDENTIALS/SO_PASSCRED");
            info.ancillary_data.push(AncillaryData::Unix(UnixControlData::unknown_creds()));
        }

        Ok(info)
    }

    fn write_to_queue(
        &mut self,
        data: &mut dyn InputBuffer,
        address: Option<NetlinkAddress>,
        credentials: Option<ucred>,
        ancillary_data: &mut Vec<AncillaryData>,
    ) -> Result<usize, Errno> {
        let socket_address = match address {
            Some(addr) => Some(SocketAddress::Netlink(addr)),
            None => self.address.as_ref().map(|addr| SocketAddress::Netlink(addr.clone())),
        };
        let bytes_written = self.receive_buffer.write_datagram(
            data,
            socket_address,
            credentials,
            ancillary_data,
        )?;
        if bytes_written > 0 {
            self.waiters.notify_fd_events(FdEvents::POLLIN);
        }
        Ok(bytes_written)
    }

    fn wait_async(
        &mut self,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> WaitCanceler {
        self.waiters.wait_async_fd_events(waiter, events, handler)
    }

    fn query_events(&self) -> FdEvents {
        self.receive_buffer.query_events()
    }

    fn getsockname(&self) -> Result<SocketAddress, Errno> {
        match &self.address {
            Some(addr) => Ok(SocketAddress::Netlink(addr.clone())),
            _ => Ok(SocketAddress::default_for_domain(SocketDomain::Netlink)),
        }
    }

    fn getpeername(&self) -> Result<SocketAddress, Errno> {
        match &self.address {
            Some(addr) => Ok(SocketAddress::Netlink(addr.clone())),
            _ => Ok(SocketAddress::default_for_domain(SocketDomain::Netlink)),
        }
    }

    fn getsockopt(&self, level: u32, optname: u32) -> Result<Vec<u8>, Errno> {
        let opt_value = match level {
            SOL_SOCKET => match optname {
                SO_PASSCRED => (self.passcred as u32).as_bytes().to_vec(),
                SO_TIMESTAMP => (self.timestamp as u32).as_bytes().to_vec(),
                SO_SNDBUF => (self.send_buf_size as socklen_t).to_ne_bytes().to_vec(),
                SO_RCVBUF => (self.receive_buffer.capacity() as socklen_t).to_ne_bytes().to_vec(),
                SO_SNDBUFFORCE => (self.send_buf_size as socklen_t).to_ne_bytes().to_vec(),
                SO_RCVBUFFORCE => {
                    (self.receive_buffer.capacity() as socklen_t).to_ne_bytes().to_vec()
                }
                SO_PROTOCOL => self.protocol.as_bytes().to_vec(),
                _ => return error!(ENOSYS),
            },
            SOL_NETLINK => match optname {
                NETLINK_GET_STRICT_CHK => (self.strict_chk as u32).as_bytes().to_vec(),
                _ => return error!(ENOSYS),
            },
            _ => vec![],
        };

        Ok(opt_value)
    }

    fn setsockopt(
        &mut self,
        current_task: &CurrentTask,
        level: u32,
        optname: u32,
        optval: SockOptValue,
    ) -> Result<(), Errno> {
        match level {
            SOL_SOCKET => match optname {
                SO_SNDBUF => {
                    let requested_capacity: socklen_t = optval.read(current_task)?;
                    // SO_SNDBUF doubles the requested capacity to leave space for bookkeeping.
                    // See https://man7.org/linux/man-pages/man7/socket.7.html
                    let capacity = (requested_capacity as usize).saturating_mul(2);
                    // TODO(https://fxbug.dev/322907334): Clamp to `wmem_max`.
                    let capacity = capacity.clamp(SOCKET_MIN_SIZE, SOCKET_MAX_SIZE);
                    self.send_buf_size = capacity;
                }
                SO_SNDBUFFORCE => {
                    security::check_task_capable(current_task, CAP_NET_ADMIN)?;
                    let requested_capacity: socklen_t = optval.read(current_task)?;
                    // SO_SNDBUFFORCE doubles the requested capacity to leave space for bookkeeping,
                    // capped to fit in a signed 32-bit int as in Linux's __sock_set_sndbuf.
                    // See https://man7.org/linux/man-pages/man7/socket.7.html
                    let capacity = (requested_capacity as usize)
                        .saturating_mul(2)
                        .clamp(SOCKET_MIN_SIZE, i32::MAX as usize);
                    self.send_buf_size = capacity;
                }
                SO_RCVBUF => {
                    let requested_capacity: socklen_t = optval.read(current_task)?;
                    // SO_RCVBUF doubles the requested capacity to leave space for bookkeeping.
                    // See https://man7.org/linux/man-pages/man7/socket.7.html
                    let capacity = (requested_capacity as usize).saturating_mul(2);
                    // TODO(https://fxbug.dev/322906968): Clamp to `rmem_max`.
                    let capacity = capacity.clamp(SOCKET_MIN_SIZE, SOCKET_MAX_SIZE);
                    self.receive_buffer.set_capacity(capacity)?;
                }
                SO_RCVBUFFORCE => {
                    security::check_task_capable(current_task, CAP_NET_ADMIN)?;
                    let requested_capacity: socklen_t = optval.read(current_task)?;
                    // SO_RCVBUFFORCE doubles the requested capacity to leave space for bookkeeping,
                    // capped to fit in a signed 32-bit int as in Linux's __sock_set_rcvbuf.
                    // See https://man7.org/linux/man-pages/man7/socket.7.html
                    let capacity = (requested_capacity as usize)
                        .saturating_mul(2)
                        .clamp(SOCKET_MIN_SIZE, i32::MAX as usize);
                    self.receive_buffer.set_capacity(capacity)?;
                }
                SO_PASSCRED => {
                    let passcred: u32 = optval.read(current_task)?;
                    self.passcred = passcred != 0;
                }
                SO_TIMESTAMP => {
                    let timestamp: u32 = optval.read(current_task)?;
                    self.timestamp = timestamp != 0;
                }
                _ => return error!(ENOSYS),
            },
            SOL_NETLINK => match optname {
                NETLINK_GET_STRICT_CHK => {
                    let strict_chk: u32 = optval.read(current_task)?;
                    self.strict_chk = strict_chk != 0;
                }
                _ => return error!(ENOSYS),
            },
            _ => return error!(ENOSYS),
        }

        Ok(())
    }
}

struct NflogListener {
    inner: std::sync::Weak<LockDepMutex<NetlinkSocketInner, NetlinkSocketInnerLock>>,
}

static NFLOG_LISTENERS: std::sync::LazyLock<LockDepMutex<Vec<NflogListener>, NflogListenersLock>> =
    std::sync::LazyLock::new(|| LockDepMutex::new(Vec::new()));

struct NflogNetlinkSocket {
    inner: Arc<LockDepMutex<NetlinkSocketInner, NetlinkSocketInnerLock>>,
}

impl NflogNetlinkSocket {
    fn new(inner: Arc<LockDepMutex<NetlinkSocketInner, NetlinkSocketInnerLock>>) -> Self {
        NFLOG_LISTENERS.lock().push(NflogListener { inner: Arc::downgrade(&inner) });
        Self { inner }
    }

    fn lock(&self) -> LockDepGuard<'_, NetlinkSocketInner> {
        self.inner.lock()
    }
}

impl Drop for NflogNetlinkSocket {
    fn drop(&mut self) {
        let mut listeners = NFLOG_LISTENERS.lock();
        listeners.retain(|l| {
            if let Some(arc) = l.inner.upgrade() { !Arc::ptr_eq(&arc, &self.inner) } else { false }
        });
    }
}

impl SocketOps for NflogNetlinkSocket {
    fn connect(
        &self,
        _socket: &SocketHandle,
        current_task: &CurrentTask,
        peer: SocketPeer,
    ) -> Result<(), Errno> {
        self.lock().connect(current_task, peer)
    }

    fn listen(&self, _socket: &Socket, _backlog: i32, _credentials: ucred) -> Result<(), Errno> {
        error!(EOPNOTSUPP)
    }

    fn accept(&self, _socket: &Socket, _current_task: &CurrentTask) -> Result<SocketHandle, Errno> {
        error!(EOPNOTSUPP)
    }

    fn bind(
        &self,
        _socket: &Socket,
        current_task: &CurrentTask,
        socket_address: SocketAddress,
    ) -> Result<(), Errno> {
        self.lock().bind(current_task, socket_address)
    }

    fn read(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        data: &mut dyn OutputBuffer,
        flags: SocketMessageFlags,
    ) -> Result<MessageReadInfo, Errno> {
        self.lock().read_datagram(data, flags)
    }

    fn write(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        _data: &mut dyn InputBuffer,
        _dest_address: &mut Option<SocketAddress>,
        _ancillary_data: &mut Vec<AncillaryData>,
    ) -> Result<usize, Errno> {
        error!(EOPNOTSUPP)
    }

    fn wait_async(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> WaitCanceler {
        self.lock().wait_async(waiter, events, handler)
    }

    fn query_events(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        Ok(self.lock().query_events() & FdEvents::POLLIN)
    }

    fn shutdown(&self, _socket: &Socket, _how: SocketShutdownFlags) -> Result<(), Errno> {
        Ok(())
    }

    fn close(&self, _current_task: &CurrentTask, _socket: &Socket) {}

    fn getsockname(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        self.lock().getsockname()
    }

    fn getpeername(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        self.lock().getpeername()
    }

    fn getsockopt(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        level: u32,
        optname: u32,
        _optlen: u32,
    ) -> Result<Vec<u8>, Errno> {
        self.lock().getsockopt(level, optname)
    }

    fn setsockopt(
        &self,
        _socket: &Socket,
        current_task: &CurrentTask,
        level: u32,
        optname: u32,
        optval: SockOptValue,
    ) -> Result<(), Errno> {
        self.lock().setsockopt(current_task, level, optname, optval)
    }
}

fn write_attr(buf: &mut Vec<u8>, attr_type: u16, data: &[u8]) {
    let len = 4 + data.len();
    buf.extend_from_slice(&(len as u16).to_ne_bytes());
    buf.extend_from_slice(&attr_type.to_ne_bytes());
    buf.extend_from_slice(data);
    let pad = (4 - (data.len() % 4)) % 4;
    for _ in 0..pad {
        buf.push(0);
    }
}

pub fn send_fake_nflog_message(uid: u32) {
    const NFNL_SUBSYS_ULOG: u16 = 4;
    const NFULNL_MSG_PACKET: u8 = 0;
    const LOCAL_NFLOG_PACKET: u16 = (NFNL_SUBSYS_ULOG << 8) | (NFULNL_MSG_PACKET as u16);
    const NFULA_PAYLOAD: u16 = 9;
    const NFULA_UID: u16 = 11;

    let mut msg_body = vec![0u8; 4]; // 4 bytes of nfgenmsg header

    // Write UID attribute
    let uid_bytes = uid.to_be_bytes();
    write_attr(&mut msg_body, NFULA_UID, &uid_bytes);

    // Write PAYLOAD attribute (placeholder IPv4 header)
    let mut ip_hdr = [0u8; 20];
    ip_hdr[0] = 0x45; // Version 4, IHL 5
    ip_hdr[12..16].copy_from_slice(&[127, 0, 0, 1]);
    ip_hdr[16..20].copy_from_slice(&[8, 8, 8, 8]);
    write_attr(&mut msg_body, NFULA_PAYLOAD, &ip_hdr);

    // Construct nlmsghdr
    let total_len = 16 + msg_body.len();
    let mut packet = vec![];
    packet.extend_from_slice(&(total_len as u32).to_ne_bytes());
    packet.extend_from_slice(&LOCAL_NFLOG_PACKET.to_ne_bytes());
    packet.extend_from_slice(&0u16.to_ne_bytes()); // flags
    packet.extend_from_slice(&0u32.to_ne_bytes()); // seq
    packet.extend_from_slice(&0u32.to_ne_bytes()); // pid
    packet.extend_from_slice(&msg_body);

    // Broadcast to all listeners
    let listeners = NFLOG_LISTENERS.lock();

    for listener in listeners.iter() {
        if let Some(socket) = listener.inner.upgrade() {
            let _ = socket.lock().write_to_queue(
                &mut VecInputBuffer::new(&packet),
                Some(NetlinkAddress { pid: 0, groups: 1 }),
                Some(Default::default()),
                &mut Vec::new(),
            );
        }
    }
}

/// A fake Netlink socket that loops messages back to the client.
///
/// Used as a placeholder implementation for protocol families that lack a real
/// implementation.
struct StubbedNetlinkSocket {
    inner: LockDepMutex<NetlinkSocketInner, NetlinkSocketInnerLock>,
}

impl StubbedNetlinkSocket {
    pub fn new(protocol: u32) -> Self {
        track_stub!(TODO("https://fxbug.dev/278565021"), "Creating StubbedNetlinkSocket", protocol);
        StubbedNetlinkSocket { inner: NetlinkSocketInner::new(protocol).into() }
    }

    /// Locks and returns the inner state of the Socket.
    fn lock(&self) -> LockDepGuard<'_, NetlinkSocketInner> {
        self.inner.lock()
    }
}

impl SocketOps for StubbedNetlinkSocket {
    fn connect(
        &self,
        _socket: &SocketHandle,
        current_task: &CurrentTask,
        peer: SocketPeer,
    ) -> Result<(), Errno> {
        self.lock().connect(current_task, peer)
    }

    fn listen(&self, _socket: &Socket, _backlog: i32, _credentials: ucred) -> Result<(), Errno> {
        error!(EOPNOTSUPP)
    }

    fn accept(&self, _socket: &Socket, _current_task: &CurrentTask) -> Result<SocketHandle, Errno> {
        error!(EOPNOTSUPP)
    }

    fn bind(
        &self,
        _socket: &Socket,
        current_task: &CurrentTask,
        socket_address: SocketAddress,
    ) -> Result<(), Errno> {
        self.lock().bind(current_task, socket_address)
    }

    fn read(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        data: &mut dyn OutputBuffer,
        _flags: SocketMessageFlags,
    ) -> Result<MessageReadInfo, Errno> {
        let msg = self.lock().read_message();
        match msg {
            Some(message) => {
                // Mark the message as complete and return it.
                let (mut nl_msg, _) =
                    nlmsghdr::read_from_prefix(&message.data).map_err(|_| errno!(EINVAL))?;
                nl_msg.nlmsg_type = NLMSG_DONE as u16;
                nl_msg.nlmsg_flags &= NLM_F_MULTI as u16;
                let msg_bytes = nl_msg.as_bytes();
                let bytes_read = data.write(msg_bytes)?;

                let info = MessageReadInfo {
                    bytes_read,
                    message_length: msg_bytes.len(),
                    address: Some(SocketAddress::Netlink(NetlinkAddress::default())),
                    credentials: None,
                    security_state: None,
                    ancillary_data: vec![],
                };
                Ok(info)
            }
            None => Ok(MessageReadInfo::default()),
        }
    }

    fn write(
        &self,
        socket: &Socket,
        current_task: &CurrentTask,
        data: &mut dyn InputBuffer,
        dest_address: &mut Option<SocketAddress>,
        ancillary_data: &mut Vec<AncillaryData>,
    ) -> Result<usize, Errno> {
        let bytes = data.peek_all()?;
        if let Ok((nl_msg, _)) = nlmsghdr::read_from_prefix(&bytes) {
            security::check_netlink_send_access(current_task, socket, nl_msg.nlmsg_type)?;
        }

        let mut local_address = self.lock().address.clone();

        let destination = match dest_address {
            Some(SocketAddress::Netlink(addr)) => addr,
            _ => match &mut local_address {
                Some(addr) => addr,
                _ => return Ok(data.drain()),
            },
        };

        if destination.groups != 0 {
            track_stub!(TODO("https://fxbug.dev/322874956"), "StubbedNetlinkSockets multicasting");
            return Ok(data.drain());
        }

        self.lock().write_to_queue(data, Some(NetlinkAddress::default()), None, ancillary_data)
    }

    fn wait_async(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> WaitCanceler {
        self.lock().wait_async(waiter, events, handler)
    }

    fn query_events(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        Ok(self.lock().query_events() & FdEvents::POLLIN)
    }

    fn shutdown(&self, _socket: &Socket, _how: SocketShutdownFlags) -> Result<(), Errno> {
        track_stub!(TODO("https://fxbug.dev/322875507"), "StubbedNetlinkSocket::shutdown");
        Ok(())
    }

    fn close(&self, _current_task: &CurrentTask, _socket: &Socket) {}

    fn getsockname(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        self.lock().getsockname()
    }

    fn getpeername(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        self.lock().getpeername()
    }

    fn getsockopt(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        level: u32,
        optname: u32,
        _optlen: u32,
    ) -> Result<Vec<u8>, Errno> {
        self.lock().getsockopt(level, optname)
    }

    fn setsockopt(
        &self,
        _socket: &Socket,
        current_task: &CurrentTask,
        level: u32,
        optname: u32,
        optval: SockOptValue,
    ) -> Result<(), Errno> {
        self.lock().setsockopt(current_task, level, optname, optval)
    }
}

/// Socket implementation for the NETLINK_KOBJECT_UEVENT family of netlink sockets.
struct UEventNetlinkSocket {
    inner: Arc<LockDepMutex<NetlinkSocketInner, NetlinkSocketInnerLock>>,
    device_listener_key:
        LockDepMutex<Option<DeviceListenerKey>, UEventNetlinkSocketDeviceListenerKeyLock>,
}

impl Default for UEventNetlinkSocket {
    #[allow(clippy::let_and_return)]
    fn default() -> Self {
        let result = Self {
            inner: Arc::new(NetlinkSocketInner::new(NETLINK_KOBJECT_UEVENT).into()),
            device_listener_key: Default::default(),
        };
        #[cfg(any(test, debug_assertions))]
        {
            let _l1 = result.device_listener_key.lock();
            let _l2 = result.lock();
        }
        result
    }
}

impl UEventNetlinkSocket {
    /// Locks and returns the inner state of the Socket.
    fn lock(&self) -> LockDepGuard<'_, NetlinkSocketInner> {
        self.inner.lock()
    }

    fn register_listener(
        &self,
        current_task: &CurrentTask,
        state: LockDepGuard<'_, NetlinkSocketInner>,
    ) {
        if state.address.is_none() {
            return;
        }
        std::mem::drop(state);
        let mut key_state = self.device_listener_key.lock();
        if key_state.is_none() {
            *key_state =
                Some(current_task.kernel().device_registry.register_listener(self.inner.clone()));
        }
    }
}

impl SocketOps for UEventNetlinkSocket {
    fn connect(
        &self,
        _socket: &SocketHandle,
        current_task: &CurrentTask,
        peer: SocketPeer,
    ) -> Result<(), Errno> {
        let mut state = self.lock();
        state.connect(current_task, peer)?;
        self.register_listener(current_task, state);
        Ok(())
    }

    fn listen(&self, _socket: &Socket, _backlog: i32, _credentials: ucred) -> Result<(), Errno> {
        error!(EOPNOTSUPP)
    }

    fn accept(&self, _socket: &Socket, _current_task: &CurrentTask) -> Result<SocketHandle, Errno> {
        error!(EOPNOTSUPP)
    }

    fn bind(
        &self,
        _socket: &Socket,
        current_task: &CurrentTask,
        socket_address: SocketAddress,
    ) -> Result<(), Errno> {
        let mut state = self.lock();
        state.bind(current_task, socket_address)?;
        self.register_listener(current_task, state);
        Ok(())
    }

    fn read(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        data: &mut dyn OutputBuffer,
        flags: SocketMessageFlags,
    ) -> Result<MessageReadInfo, Errno> {
        self.lock().read_datagram(data, flags)
    }

    fn write(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        _data: &mut dyn InputBuffer,
        _dest_address: &mut Option<SocketAddress>,
        _ancillary_data: &mut Vec<AncillaryData>,
    ) -> Result<usize, Errno> {
        error!(EOPNOTSUPP)
    }

    fn wait_async(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> WaitCanceler {
        self.lock().wait_async(waiter, events, handler)
    }

    fn query_events(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        Ok(self.lock().query_events() & FdEvents::POLLIN)
    }

    fn shutdown(&self, _socket: &Socket, _how: SocketShutdownFlags) -> Result<(), Errno> {
        track_stub!(TODO("https://fxbug.dev/322875507"), "UEventNetlinkSocket::shutdown");
        Ok(())
    }

    fn close(&self, current_task: &CurrentTask, _socket: &Socket) {
        let id = self.device_listener_key.lock().take();
        if let Some(id) = id {
            current_task.kernel().device_registry.unregister_listener(&id);
        }
    }

    fn getsockname(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        self.lock().getsockname()
    }

    fn getpeername(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        self.lock().getpeername()
    }

    fn getsockopt(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        level: u32,
        optname: u32,
        _optlen: u32,
    ) -> Result<Vec<u8>, Errno> {
        self.lock().getsockopt(level, optname)
    }

    fn setsockopt(
        &self,
        _socket: &Socket,
        current_task: &CurrentTask,
        level: u32,
        optname: u32,
        optval: SockOptValue,
    ) -> Result<(), Errno> {
        self.lock().setsockopt(current_task, level, optname, optval)
    }
}

impl DeviceListener for Arc<LockDepMutex<NetlinkSocketInner, NetlinkSocketInnerLock>> {
    fn on_device_event(&self, action: UEventAction, device: Device, context: UEventContext) {
        let path = device.path_from_depth(0);

        let mut props = device.get_netlink_uevent_properties_list();

        // Prepend ACTION and SEQNUM to maintain existing order
        props.insert(0, (b"ACTION".into(), action.to_string().into()));
        props.insert(1, (b"SEQNUM".into(), context.seqnum.to_string().into()));

        let flattened = flatten_uevent_properties(props, '\0');

        let mut message = vec![];
        write!(&mut message, "{action}@/{path}\0", action = action, path = path).unwrap();
        message.extend_from_slice(flattened.as_ref());

        // Ignore write errors
        let _ = self.lock().write_to_queue(
            &mut VecInputBuffer::new(&message),
            Some(NetlinkAddress { pid: 0, groups: 1 }),
            Some(Default::default()),
            &mut Vec::new(),
        );
    }
}

/// Type for sending messages from [`netlink::Netlink`] to an individual socket.
#[derive(Clone)]
pub struct NetlinkToClientSender<M> {
    /// The inner socket implementation, which holds a message queue.
    inner: Arc<LockDepMutex<NetlinkSocketInner, NetlinkSocketInnerLock>>,

    /// `PhantomData<fn(M) -> M>` is used instead of `PhantomData<M>` in order
    /// to ensure that the type is invariant over `M` and that it implements
    /// `Sync` even if `M` is not `Sync`.
    _message_type: PhantomData<fn(M) -> M>,
}

impl<M> NetlinkToClientSender<M> {
    fn new(inner: Arc<LockDepMutex<NetlinkSocketInner, NetlinkSocketInnerLock>>) -> Self {
        NetlinkToClientSender { _message_type: Default::default(), inner }
    }
}

impl<M: Clone + NetlinkSerializable + Send> Sender<M> for NetlinkToClientSender<M> {
    fn send(&mut self, message: NetlinkMessage<M>, group: Option<ModernGroup>) {
        // Serialize the message
        let mut buf = vec![0; message.buffer_len()];
        message.emit(&mut buf);
        let mut buf: VecInputBuffer = buf.into();
        // Write the message into the inner socket buffer.
        let NetlinkToClientSender { _message_type: _, inner } = self;
        let mut guard = inner.lock();

        // To avoid dropping messages when the receive buffer is
        // full, grow the buffer on behalf of the client.
        // This is a stop gap measure to avoid dropping messages
        // when netlink produces a large response to a
        // NLM_F_DUMP request.
        //
        // TODO(https://fxbug.dev/459883760): The memory
        // implications of this may be problematic. It should be
        // replaced with a proper mechanism to handle a backlog
        // of NLM_F_DUMP responses.
        let available = guard.receive_buffer.available_capacity();
        let required = buf.available();
        if available < required {
            let delta = required - available;
            let current_capacity = guard.receive_buffer.capacity();
            let new_capacity = (current_capacity + delta).min(SOCKET_MAX_SIZE);
            match guard.receive_buffer.set_capacity(new_capacity) {
                Ok(()) => {}
                Err(e) => {
                    log_error!(
                        tag = NETLINK_LOG_TAG;
                        "Failed to increase receive buffer size: {:?}",
                        e
                    );
                }
            }
        }

        let _bytes_written: usize = guard
            .write_to_queue(
                &mut buf,
                Some(NetlinkAddress {
                    // All messages come from the "kernel" which has PID of 0.
                    pid: 0,
                    // If this is a multicast message, set the group the multicast
                    // message is from.
                    groups: group
                        .map(SingleLegacyGroup::try_from)
                        .and_then(Result::<_, NoMappingFromModernToLegacyGroupError>::ok)
                        .map_or(0, |g| g.inner()),
                }),
                None,
                &mut Vec::new(),
            )
            .unwrap_or_else(|e| {
                log_error!(
                    tag = NETLINK_LOG_TAG;
                    "Failed to write message into buffer for socket. Errno: {:?}",
                    e
                );
                0
            });
    }
}

#[derive(Clone)]
pub struct NetlinkAccessControl<'a> {
    current_task: &'a CurrentTask,
}

impl<'a> NetlinkAccessControl<'a> {
    pub fn new(current_task: &'a CurrentTask) -> Self {
        Self { current_task }
    }
}

impl<'a> AccessControl<Arc<Credentials>> for NetlinkAccessControl<'a> {
    fn grant_assess(
        &self,
        creds: &Arc<Credentials>,
        permission: Permission,
    ) -> Result<(), netlink::Errno> {
        let need_cap_net_admin = match permission {
            Permission::NetlinkRouteRead => false,
            Permission::NetlinkRouteWrite => true,
            Permission::NetlinkSockDiagRead => false,
            Permission::NetlinkSockDiagDestroy => true,
        };
        if !need_cap_net_admin {
            return Ok(());
        }

        self.current_task.override_creds(creds.clone(), || {
            security::check_task_capable(self.current_task, CAP_NET_ADMIN).map_err(|error| {
                netlink::Errno::new(error.code.error_code() as i32)
                    .expect("Errno::error_code() is expected to be in range [1..max_i32]")
            })
        })
    }
}
pub struct NetlinkContextImpl;

impl NetlinkContext for NetlinkContextImpl {
    type Creds = Arc<Credentials>;
    type Sender<M: Clone + NetlinkSerializable + Send> = NetlinkToClientSender<M>;
    type Receiver<
        M: Send + MessageWithPermission + NetlinkDeserializable<Error: Into<DecodeError>>,
    > = UnboundedReceiver<NetlinkMessageWithCreds<UnparsedNetlinkMessage<Vec<u8>, M>, Self::Creds>>;
    type AccessControl<'a> = NetlinkAccessControl<'a>;
}

fn new_route_socket(kernel: &Arc<Kernel>) -> Result<NetlinkSocket<NetlinkRouteClient>, Errno> {
    let inner = Arc::new(LockDepMutex::new(NetlinkSocketInner::new(NETLINK_ROUTE)));
    let (message_sender, message_receiver) = mpsc::unbounded();
    let client = match kernel
        .network_netlink()
        .new_route_client(NetlinkToClientSender::new(inner.clone()), message_receiver)
    {
        Ok(client) => client,
        Err(NewClientError::Disconnected) => {
            log_error!(
                tag = NETLINK_LOG_TAG;
                "Netlink async worker is unexpectedly disconnected"
            );
            return error!(EPIPE);
        }
    };
    Ok(NetlinkSocket { inner, client, message_sender })
}

fn new_sock_diag_socket(
    kernel: &Arc<Kernel>,
) -> Result<NetlinkSocket<NetlinkSockDiagClient>, Errno> {
    let inner = Arc::new(LockDepMutex::new(NetlinkSocketInner::new(NETLINK_SOCK_DIAG)));
    let (message_sender, message_receiver) = mpsc::unbounded();
    let client = match kernel
        .network_netlink()
        .new_sock_diag_client(NetlinkToClientSender::new(inner.clone()), message_receiver)
    {
        Ok(client) => client,
        Err(NewClientError::Disconnected) => {
            log_error!(
                tag = NETLINK_LOG_TAG;
                "Netlink async worker is unexpectedly disconnected"
            );
            return error!(EPIPE);
        }
    };
    Ok(NetlinkSocket { inner, client, message_sender })
}

/// An abstraction over common networking-specific netlink sockets.
struct NetlinkSocket<C: NetlinkClient> {
    /// The inner Netlink socket implementation
    inner: Arc<LockDepMutex<NetlinkSocketInner, NetlinkSocketInnerLock>>,
    /// The implementation of a client (socket connection) to a netlink protocol
    /// family.
    client: C,
    /// The sender of messages from this socket to Netlink.
    // TODO(https://issuetracker.google.com/285880057): Bound the capacity of
    // the "send buffer".
    message_sender: UnboundedSender<
        NetlinkMessageWithCreds<UnparsedNetlinkMessage<Vec<u8>, C::Request>, Arc<Credentials>>,
    >,
}

/// A type that provides Netlink message deserialization options.
trait DeserializeOptionsProvider {
    /// The type of the message to deserialize.
    type Message: NetlinkDeserializable;
    /// The options to use when deserializing a `Message`.
    fn options(&self) -> <Self::Message as NetlinkDeserializable>::DeserializeOptions;
}

impl DeserializeOptionsProvider for NetlinkSocket<NetlinkRouteClient> {
    type Message = RouteNetlinkMessage;
    fn options(&self) -> RouteNetlinkMessageParseMode {
        let strict = self.inner.lock().strict_chk;
        if strict {
            RouteNetlinkMessageParseMode::Strict
        } else {
            RouteNetlinkMessageParseMode::Relaxed
        }
    }
}

impl DeserializeOptionsProvider for NetlinkSocket<NetlinkSockDiagClient> {
    type Message = SockDiagRequest;
    fn options(&self) -> EmptyDeserializeSockDiagOptions {
        EmptyDeserializeSockDiagOptions
    }
}

impl<C: NetlinkClient + 'static> SocketOps for NetlinkSocket<C>
where
    Self: DeserializeOptionsProvider<Message = C::Request>,
{
    fn connect(
        &self,
        _socket: &SocketHandle,
        current_task: &CurrentTask,
        peer: SocketPeer,
    ) -> Result<(), Errno> {
        let NetlinkSocket { inner, client: _, message_sender: _ } = self;
        inner.lock().connect(current_task, peer)
    }

    fn listen(&self, _socket: &Socket, _backlog: i32, _credentials: ucred) -> Result<(), Errno> {
        error!(EOPNOTSUPP)
    }

    fn accept(&self, _socket: &Socket, _current_task: &CurrentTask) -> Result<SocketHandle, Errno> {
        error!(EOPNOTSUPP)
    }

    fn bind(
        &self,
        _socket: &Socket,
        current_task: &CurrentTask,
        socket_address: SocketAddress,
    ) -> Result<(), Errno> {
        let NetlinkSocket { inner, client, message_sender: _ } = self;

        let multicast_groups = match &socket_address {
            SocketAddress::Netlink(NetlinkAddress { pid: _, groups }) => *groups,
            _ => return error!(EINVAL),
        };
        let pid = {
            let mut inner = inner.lock();
            inner.bind(current_task, socket_address)?;
            inner
                .address
                .as_ref()
                .and_then(|NetlinkAddress { pid, groups: _ }| NonZeroU32::new(*pid))
        };
        if let Some(pid) = pid {
            client.set_pid(pid);
        }
        // This "blocks" in order to synchronize with the internal
        // state of the netlink worker, but we're not blocking on
        // the completion of any i/o or any expensive computation,
        // so there's no need to support interrupts here.
        client
            .set_legacy_memberships(LegacyGroups(multicast_groups))
            .map_err(|InvalidLegacyGroupsError {}| errno!(EPERM))?
            .wait_until_complete();
        Ok(())
    }

    fn read(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        data: &mut dyn OutputBuffer,
        flags: SocketMessageFlags,
    ) -> Result<MessageReadInfo, Errno> {
        let NetlinkSocket { inner, client: _, message_sender: _ } = self;
        inner.lock().read_datagram(data, flags)
    }

    fn write(
        &self,
        socket: &Socket,
        current_task: &CurrentTask,
        data: &mut dyn InputBuffer,
        _dest_address: &mut Option<SocketAddress>,
        _ancillary_data: &mut Vec<AncillaryData>,
    ) -> Result<usize, Errno> {
        let NetlinkSocket { inner: _, client: _, message_sender } = self;

        let bytes = data.peek_all()?;
        let bytes_len = bytes.len();

        // Parse only the netlink header to send it through security check.
        match NetlinkBuffer::new(&bytes) {
            Ok(buffer) => {
                security::check_netlink_send_access(current_task, socket, buffer.message_type())?;
            }
            Err(e) => {
                // If we can't even decode the header of the netlink message,
                // then return early here as a stronger statement that we're not
                // going to accidentally operate on it and violate the security
                // check. The netlink crate would end up dropping this with no
                // response as well.
                log_warn!(tag = NETLINK_LOG_TAG;
                    "Failed to parse netlink header {e:?}"
                );
                data.drain();
                return Ok(bytes_len);
            }
        }

        let msg = NetlinkMessageWithCreds::new(
            UnparsedNetlinkMessage::new(bytes, self.options()),
            current_task.current_creds().clone(),
        );
        message_sender.unbounded_send(msg).map_err(|e| {
            log_warn!(
                tag = NETLINK_LOG_TAG;
                "Netlink receiver unexpectedly disconnected for socket: {:?}",
                e
            );
            errno!(EPIPE)
        })?;
        data.drain();
        Ok(bytes_len)
    }

    fn wait_async(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> WaitCanceler {
        let NetlinkSocket { inner, client: _, message_sender: _ } = self;
        inner.lock().wait_async(waiter, events, handler)
    }

    fn query_events(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        let NetlinkSocket { inner, client: _, message_sender: _ } = self;
        Ok(inner.lock().query_events() & FdEvents::POLLIN)
    }

    fn shutdown(&self, _socket: &Socket, _how: SocketShutdownFlags) -> Result<(), Errno> {
        error!(EOPNOTSUPP)
    }

    fn close(&self, _current_task: &CurrentTask, _socket: &Socket) {
        // Close the underlying channel to the Netlink worker.
        self.message_sender.close_channel();
    }

    fn getsockname(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        let NetlinkSocket { inner, client: _, message_sender: _ } = self;
        inner.lock().getsockname()
    }

    fn getpeername(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        self.inner.lock().getpeername()
    }

    fn getsockopt(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        level: u32,
        optname: u32,
        _optlen: u32,
    ) -> Result<Vec<u8>, Errno> {
        self.inner.lock().getsockopt(level, optname)
    }

    fn setsockopt(
        &self,
        _socket: &Socket,
        current_task: &CurrentTask,
        level: u32,
        optname: u32,
        optval: SockOptValue,
    ) -> Result<(), Errno> {
        match (level, optname) {
            (SOL_NETLINK, NETLINK_ADD_MEMBERSHIP) => {
                let NetlinkSocket { inner: _, client, message_sender: _ } = self;
                let group: u32 = optval.read(current_task)?;
                let async_work = client
                    .add_membership(ModernGroup(group))
                    .map_err(|InvalidModernGroupError| errno!(EINVAL))?;
                // This "blocks" in order to synchronize with the internal
                // state of the rtnetlink worker, but we're not blocking on
                // the completion of any i/o or any expensive computation,
                // so there's no need to support interrupts here.
                async_work.wait_until_complete();
                Ok(())
            }
            (SOL_NETLINK, NETLINK_DROP_MEMBERSHIP) => {
                let NetlinkSocket { inner: _, client, message_sender: _ } = self;
                let group: u32 = optval.read(current_task)?;
                client
                    .del_membership(ModernGroup(group))
                    .map_err(|InvalidModernGroupError| errno!(EINVAL))?;
                Ok(())
            }
            _ => self.inner.lock().setsockopt(current_task, level, optname, optval),
        }
    }
}

/// Socket implementation for the NETLINK_GENERIC family of netlink sockets.
struct GenericNetlinkSocket {
    inner: Arc<LockDepMutex<NetlinkSocketInner, NetlinkSocketInnerLock>>,
    client: GenericNetlinkClientHandle<NetlinkToClientSender<GenericMessage>>,
    message_sender: mpsc::UnboundedSender<NetlinkMessage<GenericMessage>>,
}

impl GenericNetlinkSocket {
    pub fn new(kernel: &Kernel) -> Result<Self, Errno> {
        let inner = Arc::new(LockDepMutex::new(NetlinkSocketInner::new(NETLINK_GENERIC)));
        let (message_sender, message_receiver) = mpsc::unbounded();
        match kernel
            .generic_netlink()
            .new_generic_client(NetlinkToClientSender::new(inner.clone()), message_receiver)
        {
            Ok(client) => Ok(Self { inner, client, message_sender }),
            Err(e) => {
                log_warn!(
                    tag = NETLINK_LOG_TAG;
                    "Failed to connect to generic netlink server. Errno: {:?}",
                    e
                );
                error!(EPIPE)
            }
        }
    }

    /// Locks and returns the inner state of the Socket.
    fn lock(&self) -> LockDepGuard<'_, NetlinkSocketInner> {
        self.inner.lock()
    }
}

impl SocketOps for GenericNetlinkSocket {
    fn connect(
        &self,
        _socket: &SocketHandle,
        current_task: &CurrentTask,
        peer: SocketPeer,
    ) -> Result<(), Errno> {
        let mut state = self.lock();
        state.connect(current_task, peer)
    }

    fn listen(&self, _socket: &Socket, _backlog: i32, _credentials: ucred) -> Result<(), Errno> {
        error!(EOPNOTSUPP)
    }

    fn accept(&self, _socket: &Socket, _current_task: &CurrentTask) -> Result<SocketHandle, Errno> {
        error!(EOPNOTSUPP)
    }

    fn bind(
        &self,
        _socket: &Socket,
        current_task: &CurrentTask,
        socket_address: SocketAddress,
    ) -> Result<(), Errno> {
        let mut state = self.lock();
        state.bind(current_task, socket_address)
    }

    fn read(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        data: &mut dyn OutputBuffer,
        flags: SocketMessageFlags,
    ) -> Result<MessageReadInfo, Errno> {
        self.lock().read_datagram(data, flags)
    }

    fn write(
        &self,
        socket: &Socket,
        current_task: &CurrentTask,
        data: &mut dyn InputBuffer,
        _dest_address: &mut Option<SocketAddress>,
        _ancillary_data: &mut Vec<AncillaryData>,
    ) -> Result<usize, Errno> {
        let bytes = data.read_all()?;
        match NetlinkMessage::<GenericMessage>::deserialize(&bytes, EmptyDeserializeGenlOptions) {
            Err(e) => {
                log_warn!("Failed to process write; data could not be deserialized: {:?}", e);
                error!(EINVAL)
            }
            Ok(msg) => {
                security::check_netlink_send_access(current_task, socket, msg.header.message_type)?;
                match self.message_sender.unbounded_send(msg) {
                    Ok(()) => Ok(bytes.len()),
                    Err(e) => {
                        log_warn!("Netlink receiver unexpectedly disconnected for socket: {:?}", e);
                        error!(EPIPE)
                    }
                }
            }
        }
    }

    fn wait_async(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> WaitCanceler {
        self.lock().wait_async(waiter, events, handler)
    }

    fn query_events(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        Ok(self.lock().query_events() & FdEvents::POLLIN)
    }

    fn shutdown(&self, _socket: &Socket, _how: SocketShutdownFlags) -> Result<(), Errno> {
        track_stub!(TODO("https://fxbug.dev/322875507"), "GenericNetlinkSocket::shutdown");
        Ok(())
    }

    fn close(&self, _current_task: &CurrentTask, _socket: &Socket) {}

    fn getsockname(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        self.lock().getsockname()
    }

    fn getpeername(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        self.lock().getpeername()
    }

    fn getsockopt(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        level: u32,
        optname: u32,
        _optlen: u32,
    ) -> Result<Vec<u8>, Errno> {
        self.lock().getsockopt(level, optname)
    }

    fn setsockopt(
        &self,
        _socket: &Socket,
        current_task: &CurrentTask,
        level: u32,
        optname: u32,
        optval: SockOptValue,
    ) -> Result<(), Errno> {
        match (level, optname) {
            (SOL_NETLINK, NETLINK_ADD_MEMBERSHIP) => {
                let group_id: u32 = optval.read(current_task)?;
                self.client.add_membership(ModernGroup(group_id))
            }
            (SOL_NETLINK, NETLINK_DROP_MEMBERSHIP) => {
                let group_id: u32 = optval.read(current_task)?;
                self.client.drop_membership(ModernGroup(group_id))
            }
            _ => self.lock().setsockopt(current_task, level, optname, optval),
        }
    }
}

/// Audit client that can be attached to the `AuditLogger`.
pub struct AuditNetlinkClient {
    /// Reference to the `AuditLogger`.
    audit_logger: Arc<AuditLogger>,
    /// The waiters queue present in `AuditNetlinkSocket`.
    waiters: WaitQueue,
    /// Optional response from the `AuditLogger`.
    audit_response:
        LockDepMutex<Option<NetlinkMessage<GenericMessage>>, AuditNetlinkClientAuditResponseLock>,
}

impl AuditNetlinkClient {
    pub(crate) fn new(audit_logger: Arc<AuditLogger>) -> Self {
        Self { audit_logger, waiters: Default::default(), audit_response: Default::default() }
    }

    pub fn notify(&self) {
        self.waiters.notify_fd_events(FdEvents::POLLIN);
    }

    /// Function to check the capabilities of the current task against CAP_AUDIT_*
    fn check_audit_access(
        &self,
        current_task: &CurrentTask,
        request_type: &AuditRequest,
    ) -> Result<(), Errno> {
        match request_type {
            AuditRequest::AuditGet | AuditRequest::AuditSet => {
                security::check_task_capable(current_task, CAP_AUDIT_CONTROL)
            }
            AuditRequest::AuditUser => security::check_task_capable(current_task, CAP_AUDIT_WRITE),
        }
    }

    /// Processes a userspace audit request and returns any response or requested ACK.
    fn process_request(
        self: &Arc<Self>,
        current_task: &CurrentTask,
        nl_message: NetlinkMessage<GenericMessage>,
    ) -> Result<Option<NetlinkMessage<GenericMessage>>, Errno> {
        let (nl_header, nl_payload) = nl_message.into_parts();
        let audit_request_type = AuditRequest::try_from(nl_header.message_type as u32)?;
        self.check_audit_access(current_task, &audit_request_type)?;

        // If there is no GenericMessage, return an ErrorMessage.
        let NetlinkPayload::InnerMessage(GenericMessage::Other { payload, .. }) = nl_payload else {
            return error!(EINVAL);
        };
        match audit_request_type {
            AuditRequest::AuditGet => Ok(Some(self.process_get_status(nl_header.sequence_number))),
            AuditRequest::AuditSet => self.process_set_status(current_task, nl_header, payload),
            AuditRequest::AuditUser => self.process_user_audit(nl_header, payload),
        }
    }

    fn get_nl_response(&self, flags: SocketMessageFlags) -> Option<Vec<u8>> {
        if flags.contains(SocketMessageFlags::PEEK) {
            if let Some(message) = self.audit_response.lock().as_ref() {
                return Some(AuditNetlinkClient::serialize_nlmsg(message.clone()));
            }
        } else if let Some(message) = self.audit_response.lock().take() {
            return Some(AuditNetlinkClient::serialize_nlmsg(message));
        }
        None
    }

    /// Function to read an audit message from `AuditLogger`.
    fn read_audit_log(self: &Arc<Self>) -> Option<Vec<u8>> {
        if let Some(AuditMessage { audit_type, message }) = self.audit_logger.read_audit_log(self) {
            return Some(AuditNetlinkClient::serialize_nlmsg(
                AuditNetlinkClient::build_audit_nlmsg(0, audit_type, message),
            ));
        }
        None
    }

    /// Function to read the optional response if present or an audit message.
    fn read_nlmsg(self: &Arc<Self>, flags: SocketMessageFlags) -> Result<Vec<u8>, Errno> {
        // First check if there is a response and send it if present.
        // Send an audit message otherwise or return EAGAIN.
        self.get_nl_response(flags).or_else(|| self.read_audit_log()).ok_or_else(|| errno!(EAGAIN))
    }

    fn process_get_status(&self, sequence_number: u32) -> NetlinkMessage<GenericMessage> {
        AuditNetlinkClient::build_audit_nlmsg(
            sequence_number,
            AUDIT_GET as u16,
            self.audit_logger.get_status().as_bytes().to_vec(),
        )
    }

    fn process_set_status(
        self: &Arc<Self>,
        current_task: &CurrentTask,
        nl_hdr: NetlinkHeader,
        nl_payload: Vec<u8>,
    ) -> Result<Option<NetlinkMessage<GenericMessage>>, Errno> {
        let Some(status) = audit_status::read_from_bytes(nl_payload.as_bytes()).ok() else {
            return error!(EINVAL);
        };
        self.audit_logger.set_status(current_task.get_pid(), status, self)?;
        Ok((nl_hdr.flags & NLM_F_ACK != 0)
            .then(|| AuditNetlinkClient::build_audit_ack(Ok(()), nl_hdr)))
    }

    fn process_user_audit(
        &self,
        nl_hdr: NetlinkHeader,
        nl_payload: Vec<u8>,
    ) -> Result<Option<NetlinkMessage<GenericMessage>>, Errno> {
        let audit_msg = String::from_utf8_lossy(nl_payload.as_bytes());
        self.audit_logger.audit_log(nl_hdr.message_type, move || audit_msg);
        Ok((nl_hdr.flags & NLM_F_ACK != 0)
            .then(|| AuditNetlinkClient::build_audit_ack(Ok(()), nl_hdr)))
    }

    fn query_events(self: &Arc<Self>) -> FdEvents {
        if self.audit_response.lock().is_some() || self.audit_logger.get_backlog_count(self) != 0 {
            return FdEvents::POLLIN;
        }
        FdEvents::empty()
    }

    fn detach(self: &Arc<Self>) {
        self.audit_logger.detach_client(self);
    }

    fn build_audit_nlmsg(
        seq_number: u32,
        msg_type: u16,
        payload: Vec<u8>,
    ) -> NetlinkMessage<GenericMessage> {
        // The family in GenericMessage can be used for message type, not only for the Netlink Family,
        // because after finalizing the message, the message type is equal to family.
        let nl_payload =
            NetlinkPayload::InnerMessage(GenericMessage::Other { family: msg_type, payload });
        let mut nl_header = NetlinkHeader::default();
        nl_header.sequence_number = seq_number;
        let mut message = NetlinkMessage::new(nl_header, nl_payload);
        message.finalize();
        message
    }

    fn build_audit_ack(
        error: Result<(), Errno>,
        req_header: NetlinkHeader,
    ) -> NetlinkMessage<GenericMessage> {
        let error = {
            assert_eq!(req_header.buffer_len(), NETLINK_HEADER_LEN);
            let mut buffer = vec![0; NETLINK_HEADER_LEN];
            req_header.emit(&mut buffer);

            let code = match error {
                Ok(()) => None,
                Err(e) => Some(
                    // Audit netlink errors are negative.
                    NonZeroI32::new(-(e.code.error_code() as i32))
                        .expect("Errno's code must be non-zero"),
                ),
            };

            let mut error = ErrorMessage::default();
            error.code = code;
            error.header = buffer;
            error
        };

        let payload = NetlinkPayload::<GenericMessage>::Error(error);
        let mut resp_header = NetlinkHeader::default();
        resp_header.message_type = NLMSG_ERROR;
        resp_header.sequence_number = req_header.sequence_number;
        let mut message = NetlinkMessage::new(resp_header, payload);
        message.finalize();
        message
    }

    fn serialize_nlmsg(message: NetlinkMessage<GenericMessage>) -> Vec<u8> {
        let mut buf = vec![0; message.buffer_len()];
        message.serialize(&mut buf);
        buf
    }
}

/// Audit Netlink Socket structure.
pub struct AuditNetlinkSocket {
    /// Reference to the `AuditNetlinkClient` associated with self.
    audit_client: Arc<AuditNetlinkClient>,
}

impl AuditNetlinkSocket {
    pub fn new(kernel: &Kernel) -> Result<Self, Errno> {
        if kernel.audit_logger().is_disabled() {
            return error!(EPROTONOSUPPORT);
        }
        Ok(Self { audit_client: Arc::new(AuditNetlinkClient::new(kernel.audit_logger())) })
    }
}

impl SocketOps for AuditNetlinkSocket {
    fn read(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        data: &mut dyn OutputBuffer,
        flags: SocketMessageFlags,
    ) -> Result<MessageReadInfo, Errno> {
        let buf = self.audit_client.read_nlmsg(flags)?;

        let size = data.write_all(buf.as_bytes())?;
        Ok(MessageReadInfo {
            bytes_read: size,
            message_length: size,
            address: Some(SocketAddress::Netlink(NetlinkAddress::default())),
            credentials: None,
            security_state: None,
            ancillary_data: vec![],
        })
    }

    fn write(
        &self,
        socket: &Socket,
        current_task: &CurrentTask,
        data: &mut dyn InputBuffer,
        _dest_address: &mut Option<SocketAddress>,
        _ancillary_data: &mut Vec<AncillaryData>,
    ) -> Result<usize, Errno> {
        match NetlinkMessage::<GenericMessage>::deserialize(
            &(data.peek_all()?),
            EmptyDeserializeGenlOptions,
        ) {
            Ok(nl_message) => {
                let header = nl_message.header;
                security::check_netlink_send_access(current_task, socket, header.message_type)?;

                // Send request to the `AuditNetlinkClient`.
                let audit_response = self
                    .audit_client
                    .process_request(current_task, nl_message)
                    .unwrap_or_else(|e| Some(AuditNetlinkClient::build_audit_ack(Err(e), header)));
                if let Some(audit_response) = audit_response {
                    *self.audit_client.audit_response.lock() = Some(audit_response);
                    // Wake readers waiting for the queued response or ACK.
                    self.audit_client.notify();
                }
                data.drain();
                Ok(header.length as usize)
            }
            Err(e) => {
                log_warn!("Failed to process write; data could not be deserialized: {:?}", e);
                error!(EINVAL)
            }
        }
    }

    fn wait_async(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> WaitCanceler {
        self.audit_client.waiters.wait_async_fd_events(waiter, events, handler)
    }

    fn query_events(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        Ok(self.audit_client.query_events() & FdEvents::POLLIN)
    }

    fn close(&self, _current_task: &CurrentTask, _socket: &Socket) {
        // If the `AuditNetlinkClient` disconnects, detach it.
        self.audit_client.detach();
    }

    fn shutdown(&self, _socket: &Socket, _how: SocketShutdownFlags) -> Result<(), Errno> {
        error!(EOPNOTSUPP)
    }

    fn connect(
        &self,
        _socket: &SocketHandle,
        _current_task: &CurrentTask,
        _peer: SocketPeer,
    ) -> Result<(), Errno> {
        error!(EOPNOTSUPP)
    }

    fn listen(&self, _socket: &Socket, _backlog: i32, _credentials: ucred) -> Result<(), Errno> {
        error!(EOPNOTSUPP)
    }

    fn accept(&self, _socket: &Socket, _current_task: &CurrentTask) -> Result<SocketHandle, Errno> {
        error!(EOPNOTSUPP)
    }

    fn bind(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        _socket_address: SocketAddress,
    ) -> Result<(), Errno> {
        error!(EOPNOTSUPP)
    }

    fn getsockname(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        error!(EOPNOTSUPP)
    }

    fn getpeername(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        error!(EOPNOTSUPP)
    }

    fn getsockopt(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        _level: u32,
        _optname: u32,
        _optlen: u32,
    ) -> Result<Vec<u8>, Errno> {
        error!(EOPNOTSUPP)
    }

    fn setsockopt(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        _level: u32,
        _optname: u32,
        _optval: SockOptValue,
    ) -> Result<(), Errno> {
        error!(EOPNOTSUPP)
    }
}

/// Optional callback invoked when userspace writes a message to a custom Netlink socket.
pub trait CustomNetlinkHandler: Send + Sync + 'static {
    /// Handles a message written by userspace to a custom Netlink socket.
    ///
    /// # Caller contract
    /// - Invoked with no Netlink registry, listener, or socket locks held, so implementations
    ///   may acquire their own locks or call [`CustomNetlinkProtocol::broadcast`] without
    ///   lock-ordering cycles.
    /// - Returning `Err(errno)` leaves the caller's [`InputBuffer`] undrained and propagates
    ///   `errno` to userspace.
    /// - Implementations must not return `EAGAIN` to request blocking backpressure:
    ///   `CustomNetlinkSocket::query_events` only reports [`FdEvents::POLLIN`] (never `POLLOUT`),
    ///   so returning `EAGAIN` on a blocking write would stall indefinitely.
    /// - Delivery is broadcast-only via [`CustomNetlinkProtocol::broadcast`] and
    ///   [`CustomNetlinkProtocol::broadcast_with_address`]; no per-socket unicast reply handle
    ///   is provided.
    fn on_message(
        &self,
        current_task: &CurrentTask,
        data: &[u8],
        dest_address: Option<&NetlinkAddress>,
    ) -> Result<(), Errno>;
}

/// State for a registered custom Netlink protocol, tracking bound socket listeners
/// and supporting kernel-to-userspace broadcast delivery.
pub struct CustomNetlinkProtocol {
    protocol: u32,
    handler: Option<Arc<dyn CustomNetlinkHandler>>,
    listeners: LockDepMutex<
        Vec<Weak<LockDepMutex<NetlinkSocketInner, NetlinkSocketInnerLock>>>,
        CustomNetlinkListenersLock,
    >,
}

impl std::fmt::Debug for CustomNetlinkProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CustomNetlinkProtocol")
            .field("protocol", &self.protocol)
            .field("has_handler", &self.handler.is_some())
            .finish()
    }
}

impl CustomNetlinkProtocol {
    fn new(protocol: u32, handler: Option<Arc<dyn CustomNetlinkHandler>>) -> Self {
        Self { protocol, handler, listeners: Default::default() }
    }

    /// Returns the Netlink protocol number for this custom protocol.
    pub fn protocol(&self) -> u32 {
        self.protocol
    }

    /// Returns the number of currently bound listeners on this protocol.
    pub fn listener_count(&self) -> usize {
        self.listeners.lock().iter().filter(|l| l.strong_count() > 0).count()
    }

    /// Broadcasts `message` to all bound listeners on this protocol with a default
    /// kernel source address (`pid = 0, groups = 0`).
    pub fn broadcast(&self, message: &[u8]) {
        self.broadcast_with_address(message, NetlinkAddress::default());
    }

    /// Broadcasts `message` to bound listeners on this protocol using `source_address`
    /// as the sender [`NetlinkAddress`].
    ///
    /// When `source_address.groups()` is non-zero, delivery is filtered to listeners whose
    /// bound `nl_groups` mask intersects `source_address.groups()`. When
    /// `source_address.groups()` is zero, the message is delivered to all bound listeners.
    pub fn broadcast_with_address(&self, message: &[u8], source_address: NetlinkAddress) {
        // Snapshot live listeners and release `CustomNetlinkListenersLock` before acquiring
        // `NetlinkSocketInnerLock` so the terminal listeners lock is never nested.
        let sockets: Vec<_> = {
            let mut listeners = self.listeners.lock();
            let mut sockets = Vec::with_capacity(listeners.len());
            listeners.retain(|l| {
                if let Some(socket) = l.upgrade() {
                    sockets.push(socket);
                    true
                } else {
                    false
                }
            });
            sockets
        };

        let target_groups = source_address.groups();
        for socket in sockets {
            let mut inner = socket.lock();
            if target_groups != 0
                && inner.address.as_ref().is_none_or(|addr| addr.groups() & target_groups == 0)
            {
                continue;
            }
            if let Err(e) = inner.write_to_queue(
                &mut VecInputBuffer::new(message),
                Some(source_address.clone()),
                None,
                &mut Vec::new(),
            ) {
                log_debug!(
                    tag = NETLINK_LOG_TAG;
                    "Failed to deliver broadcast on custom Netlink protocol {}: {:?}",
                    self.protocol,
                    e
                );
            }
        }
    }

    fn register_listener(
        &self,
        inner: &Arc<LockDepMutex<NetlinkSocketInner, NetlinkSocketInnerLock>>,
    ) {
        let weak = Arc::downgrade(inner);
        let mut listeners = self.listeners.lock();
        let mut already_registered = false;
        listeners.retain(|l| {
            if l.strong_count() == 0 {
                return false;
            }
            if Weak::ptr_eq(l, &weak) {
                already_registered = true;
            }
            true
        });
        if !already_registered {
            listeners.push(weak);
        }
    }

    fn unregister_listener(
        &self,
        inner: &Arc<LockDepMutex<NetlinkSocketInner, NetlinkSocketInnerLock>>,
    ) {
        let weak = Arc::downgrade(inner);
        let mut listeners = self.listeners.lock();
        listeners.retain(|l| l.strong_count() > 0 && !Weak::ptr_eq(l, &weak));
    }
}

type BuiltinNetlinkFactory = fn(&Arc<Kernel>, u32) -> Result<Box<dyn SocketOps>, Errno>;

#[derive(Clone)]
enum NetlinkProtocolEntry {
    Builtin(BuiltinNetlinkFactory),
    Custom(Arc<CustomNetlinkProtocol>),
}

impl std::fmt::Debug for NetlinkProtocolEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Builtin(_) => f.write_str("Builtin"),
            Self::Custom(protocol) => f.debug_tuple("Custom").field(protocol).finish(),
        }
    }
}

/// Per-[`Kernel`] registry mapping Netlink protocol numbers (`< MAX_LINKS`) to their
/// socket factories.
///
/// Pre-populated with all built-in Netlink protocols; Starnix modules may dynamically
/// register custom protocols in unassigned slots.
#[derive(Debug)]
pub struct NetlinkProtocolRegistry {
    protocols: LockDepMutex<
        [Option<NetlinkProtocolEntry>; MAX_LINKS as usize],
        NetlinkProtocolRegistryLock,
    >,
}

impl Default for NetlinkProtocolRegistry {
    fn default() -> Self {
        let mut protocols: [Option<NetlinkProtocolEntry>; MAX_LINKS as usize] =
            std::array::from_fn(|_| None);
        let register_builtin = |protocols: &mut [Option<NetlinkProtocolEntry>;
                                         MAX_LINKS as usize],
                                protocol: u32,
                                factory: BuiltinNetlinkFactory| {
            let slot = &mut protocols[protocol as usize];
            assert!(slot.is_none(), "Duplicate built-in Netlink protocol {protocol}");
            *slot = Some(NetlinkProtocolEntry::Builtin(factory));
        };

        register_builtin(&mut protocols, NETLINK_ROUTE, |kernel, _| {
            Ok(Box::new(new_route_socket(kernel)?))
        });
        register_builtin(&mut protocols, NETLINK_SOCK_DIAG, |kernel, _| {
            Ok(Box::new(new_sock_diag_socket(kernel)?))
        });
        register_builtin(&mut protocols, NETLINK_NFLOG, |_, protocol| {
            let inner = Arc::new(NetlinkSocketInner::new(protocol).into());
            Ok(Box::new(NflogNetlinkSocket::new(inner)))
        });
        register_builtin(&mut protocols, NETLINK_AUDIT, |kernel, _| {
            Ok(Box::new(AuditNetlinkSocket::new(kernel)?))
        });
        register_builtin(&mut protocols, NETLINK_KOBJECT_UEVENT, |_, _| {
            Ok(Box::new(UEventNetlinkSocket::default()))
        });
        register_builtin(&mut protocols, NETLINK_GENERIC, |kernel, _| {
            Ok(Box::new(GenericNetlinkSocket::new(kernel)?))
        });

        for protocol in [
            NETLINK_USERSOCK,
            NETLINK_FIREWALL,
            NETLINK_XFRM,
            NETLINK_SELINUX,
            NETLINK_ISCSI,
            NETLINK_FIB_LOOKUP,
            NETLINK_CONNECTOR,
            NETLINK_NETFILTER,
            NETLINK_IP6_FW,
            NETLINK_DNRTMSG,
            NETLINK_SCSITRANSPORT,
            NETLINK_ECRYPTFS,
            NETLINK_RDMA,
            NETLINK_CRYPTO,
            NETLINK_SMC,
        ] {
            register_builtin(&mut protocols, protocol, |_, protocol| {
                Ok(Box::new(StubbedNetlinkSocket::new(protocol)))
            });
        }

        Self { protocols: LockDepMutex::new(protocols) }
    }
}

impl NetlinkProtocolRegistry {
    /// Registers a broadcast-only custom Netlink `protocol` number.
    ///
    /// Returns `EINVAL` if `protocol` is `NETLINK_UNUSED` or outside the valid Netlink
    /// protocol range (`< MAX_LINKS`), or `EEXIST` if `protocol` is already registered
    /// (including built-in protocols).
    pub fn register(&self, protocol: u32) -> Result<Arc<CustomNetlinkProtocol>, Errno> {
        self.register_inner(protocol, None)
    }

    /// Registers a custom Netlink `protocol` number with a [`CustomNetlinkHandler`] to
    /// handle userspace-to-kernel messages written to sockets of this protocol.
    ///
    /// Returns `EINVAL` if `protocol` is `NETLINK_UNUSED` or outside the valid Netlink
    /// protocol range (`< MAX_LINKS`), or `EEXIST` if `protocol` is already registered
    /// (including built-in protocols).
    pub fn register_with_handler(
        &self,
        protocol: u32,
        handler: Arc<dyn CustomNetlinkHandler>,
    ) -> Result<Arc<CustomNetlinkProtocol>, Errno> {
        self.register_inner(protocol, Some(handler))
    }

    fn register_inner(
        &self,
        protocol: u32,
        handler: Option<Arc<dyn CustomNetlinkHandler>>,
    ) -> Result<Arc<CustomNetlinkProtocol>, Errno> {
        if protocol == NETLINK_UNUSED || protocol >= MAX_LINKS {
            return error!(EINVAL);
        }
        let mut protocols = self.protocols.lock();
        let slot = &mut protocols[protocol as usize];
        if slot.is_some() {
            return error!(EEXIST);
        }
        let entry = Arc::new(CustomNetlinkProtocol::new(protocol, handler));
        *slot = Some(NetlinkProtocolEntry::Custom(Arc::clone(&entry)));
        Ok(entry)
    }

    fn get_entry(&self, protocol: u32) -> Option<NetlinkProtocolEntry> {
        if protocol >= MAX_LINKS {
            return None;
        }
        self.protocols.lock()[protocol as usize].clone()
    }

    /// Looks up a dynamically registered custom Netlink `protocol`.
    pub fn get(&self, protocol: u32) -> Option<Arc<CustomNetlinkProtocol>> {
        match self.get_entry(protocol) {
            Some(NetlinkProtocolEntry::Custom(custom)) => Some(custom),
            _ => None,
        }
    }

    /// Unregisters a dynamically registered custom `protocol` so new sockets can no longer
    /// be created for it.
    ///
    /// Built-in protocols cannot be unregistered and return `None`. Returns the previously
    /// registered [`CustomNetlinkProtocol`], if any.
    pub fn unregister(&self, protocol: u32) -> Option<Arc<CustomNetlinkProtocol>> {
        if protocol >= MAX_LINKS {
            return None;
        }
        let mut protocols = self.protocols.lock();
        let slot = &mut protocols[protocol as usize];
        if matches!(slot, Some(NetlinkProtocolEntry::Custom(_))) {
            match slot.take() {
                Some(NetlinkProtocolEntry::Custom(custom)) => Some(custom),
                _ => unreachable!(),
            }
        } else {
            None
        }
    }

    /// Broadcasts `message` to all bound listeners on custom `protocol`, returning
    /// `EPROTONOSUPPORT` if `protocol` is not registered as a custom protocol.
    pub fn broadcast(&self, protocol: u32, message: &[u8]) -> Result<(), Errno> {
        let custom_protocol = self.get(protocol).ok_or_else(|| errno!(EPROTONOSUPPORT))?;
        custom_protocol.broadcast(message);
        Ok(())
    }
}

/// Socket implementation for dynamically registered custom Netlink protocols.
struct CustomNetlinkSocket {
    inner: Arc<LockDepMutex<NetlinkSocketInner, NetlinkSocketInnerLock>>,
    protocol: Arc<CustomNetlinkProtocol>,
}

impl CustomNetlinkSocket {
    fn new(protocol: Arc<CustomNetlinkProtocol>) -> Self {
        Self { inner: Arc::new(NetlinkSocketInner::new(protocol.protocol()).into()), protocol }
    }

    fn lock(&self) -> LockDepGuard<'_, NetlinkSocketInner> {
        self.inner.lock()
    }
}

impl Drop for CustomNetlinkSocket {
    fn drop(&mut self) {
        self.protocol.unregister_listener(&self.inner);
    }
}

impl SocketOps for CustomNetlinkSocket {
    fn connect(
        &self,
        _socket: &SocketHandle,
        current_task: &CurrentTask,
        peer: SocketPeer,
    ) -> Result<(), Errno> {
        let is_bound = {
            let mut state = self.lock();
            state.connect(current_task, peer)?;
            state.address.is_some()
        };
        if is_bound {
            self.protocol.register_listener(&self.inner);
        }
        Ok(())
    }

    fn listen(&self, _socket: &Socket, _backlog: i32, _credentials: ucred) -> Result<(), Errno> {
        error!(EOPNOTSUPP)
    }

    fn accept(&self, _socket: &Socket, _current_task: &CurrentTask) -> Result<SocketHandle, Errno> {
        error!(EOPNOTSUPP)
    }

    fn bind(
        &self,
        _socket: &Socket,
        current_task: &CurrentTask,
        socket_address: SocketAddress,
    ) -> Result<(), Errno> {
        {
            let mut state = self.lock();
            state.bind(current_task, socket_address)?;
        }
        self.protocol.register_listener(&self.inner);
        Ok(())
    }

    fn read(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        data: &mut dyn OutputBuffer,
        flags: SocketMessageFlags,
    ) -> Result<MessageReadInfo, Errno> {
        self.lock().read_datagram(data, flags)
    }

    fn write(
        &self,
        socket: &Socket,
        current_task: &CurrentTask,
        data: &mut dyn InputBuffer,
        dest_address: &mut Option<SocketAddress>,
        _ancillary_data: &mut Vec<AncillaryData>,
    ) -> Result<usize, Errno> {
        let Some(handler) = &self.protocol.handler else {
            return error!(EOPNOTSUPP);
        };
        let dest = match dest_address.as_ref() {
            Some(SocketAddress::Netlink(addr)) => Some(addr),
            Some(_) => return error!(EINVAL),
            None => None,
        };
        let bytes = data.peek_all()?;
        if let Ok((nl_msg, _)) = nlmsghdr::read_from_prefix(&bytes) {
            security::check_netlink_send_access(current_task, socket, nl_msg.nlmsg_type)?;
        }
        handler.on_message(current_task, &bytes, dest)?;
        data.drain();
        Ok(bytes.len())
    }

    fn wait_async(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> WaitCanceler {
        self.lock().wait_async(waiter, events, handler)
    }

    fn query_events(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        Ok(self.lock().query_events() & FdEvents::POLLIN)
    }

    fn shutdown(&self, _socket: &Socket, _how: SocketShutdownFlags) -> Result<(), Errno> {
        error!(EOPNOTSUPP)
    }

    fn close(&self, _current_task: &CurrentTask, _socket: &Socket) {
        self.protocol.unregister_listener(&self.inner);
    }

    fn getsockname(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        self.lock().getsockname()
    }

    fn getpeername(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        self.lock().getpeername()
    }

    fn getsockopt(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        level: u32,
        optname: u32,
        _optlen: u32,
    ) -> Result<Vec<u8>, Errno> {
        self.lock().getsockopt(level, optname)
    }

    fn setsockopt(
        &self,
        _socket: &Socket,
        current_task: &CurrentTask,
        level: u32,
        optname: u32,
        optval: SockOptValue,
    ) -> Result<(), Errno> {
        self.lock().setsockopt(current_task, level, optname, optval)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::vfs::buffers::VecOutputBuffer;
    use crate::vfs::socket::SocketFile;
    use netlink_packet_route::route::RouteMessage;
    use netlink_packet_route::{RouteNetlinkMessage, RouteNetlinkMessageParseMode};
    use starnix_uapi::errors::{EAGAIN, EEXIST, EINVAL, EOPNOTSUPP, EPERM, EPROTONOSUPPORT};
    use starnix_uapi::open_flags::OpenFlags;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use test_case::test_case;

    // Successfully send the message and observe it's stored in the queue.
    #[test_case(true; "sufficient_capacity")]
    // Attempting to send when the queue is full should succeed by increasing
    // the size of the queue.
    #[test_case(false; "insufficient_capacity")]
    fn test_netlink_to_client_sender(sufficient_capacity: bool) {
        const MODERN_GROUP: u32 = 5;

        let mut message: NetlinkMessage<RouteNetlinkMessage> =
            RouteNetlinkMessage::NewRoute(RouteMessage::default()).into();
        message.finalize();

        let (initial_queue_size, final_queue_size) = if sufficient_capacity {
            (SOCKET_DEFAULT_SIZE, SOCKET_DEFAULT_SIZE)
        } else {
            (0, message.buffer_len())
        };

        let socket_inner = Arc::new(LockDepMutex::new(NetlinkSocketInner {
            receive_buffer: MessageQueue::new(initial_queue_size),
            ..NetlinkSocketInner::new(NETLINK_ROUTE)
        }));

        let mut sender = NetlinkToClientSender::<RouteNetlinkMessage>::new(socket_inner.clone());
        sender.send(message.clone(), Some(ModernGroup(MODERN_GROUP)));
        let Message { data, address, credentials: _, security_state: _, ancillary_data: _ } =
            socket_inner.lock().read_message().expect("should read message");

        assert_eq!(
            address,
            Some(SocketAddress::Netlink(NetlinkAddress { pid: 0, groups: 1 << MODERN_GROUP }))
        );
        let actual_message = NetlinkMessage::<RouteNetlinkMessage>::deserialize(
            &data,
            RouteNetlinkMessageParseMode::Strict,
        )
        .expect("message should deserialize into RtnlMessage");
        assert_eq!(actual_message, message);
        assert_eq!(socket_inner.lock().receive_buffer.capacity(), final_queue_size);
    }

    fn getsockopt_u32(socket: &NetlinkSocketInner, level: u32, optname: u32) -> u32 {
        let byte_vec = socket.getsockopt(level, optname).expect("getsockopt should succeed");
        let bytes: [u8; 4] = byte_vec.as_slice().try_into().expect("expected 4 bytes");
        u32::from_ne_bytes(bytes)
    }

    fn sock_opt_value(val: u32) -> SockOptValue {
        SockOptValue::Value(val.to_ne_bytes().to_vec())
    }

    fn new_custom_socket(
        current_task: &CurrentTask,
        socket_type: SocketType,
        protocol: u32,
    ) -> Result<SocketHandle, Errno> {
        Socket::new(
            current_task,
            SocketDomain::Netlink,
            socket_type,
            SocketProtocol::from_raw(protocol),
            /* kernel_private = */ false,
        )
    }

    #[::fuchsia::test]
    async fn test_set_get_snd_rcv_buf() {
        crate::testing::spawn_kernel_and_run_sync(|current_task| {
            let mut socket = NetlinkSocketInner::new(NETLINK_ROUTE);

            // Verify initialization uses the default value.
            let expected_default = u32::try_from(SOCKET_DEFAULT_SIZE).unwrap();
            assert_eq!(getsockopt_u32(&socket, SOL_SOCKET, SO_SNDBUF), expected_default);
            assert_eq!(getsockopt_u32(&socket, SOL_SOCKET, SO_RCVBUF), expected_default);

            // Set new values and observe that they were applied.
            // Note that applied value is 2 times the requested value.
            const SNDBUF_SIZE: u32 = 12345;
            const RCVBUF_SIZE: u32 = 54321;
            socket
                .setsockopt(current_task, SOL_SOCKET, SO_SNDBUF, sock_opt_value(SNDBUF_SIZE))
                .expect("setsockopt should succeed");
            socket
                .setsockopt(current_task, SOL_SOCKET, SO_RCVBUF, sock_opt_value(RCVBUF_SIZE))
                .expect("setsockopt should succeed");
            assert_eq!(getsockopt_u32(&socket, SOL_SOCKET, SO_SNDBUF), SNDBUF_SIZE * 2);
            assert_eq!(getsockopt_u32(&socket, SOL_SOCKET, SO_RCVBUF), RCVBUF_SIZE * 2);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_snd_rcv_buf_limits() {
        crate::testing::spawn_kernel_and_run_sync(|current_task| {
            let mut socket = NetlinkSocketInner::new(NETLINK_ROUTE);
            let too_big = u32::try_from(SOCKET_MAX_SIZE).unwrap() + 1;

            // SO_SNDBUF and SO_RCVBUF clamp the size to the limit.
            socket
                .setsockopt(current_task, SOL_SOCKET, SO_SNDBUF, sock_opt_value(too_big))
                .expect("setsockopt should succeed");
            socket
                .setsockopt(current_task, SOL_SOCKET, SO_RCVBUF, sock_opt_value(too_big))
                .expect("setsockopt should succeed");
            let expected_max = u32::try_from(SOCKET_MAX_SIZE).unwrap();
            assert_eq!(getsockopt_u32(&socket, SOL_SOCKET, SO_SNDBUF), expected_max);
            assert_eq!(getsockopt_u32(&socket, SOL_SOCKET, SO_RCVBUF), expected_max);

            // SO_SNDBUFFORCE and SO_RCVBUFFORCE do not.
            // Note that the applied value is two times the requested value.
            socket
                .setsockopt(current_task, SOL_SOCKET, SO_SNDBUFFORCE, sock_opt_value(too_big))
                .expect("setsockopt should succeed");
            socket
                .setsockopt(current_task, SOL_SOCKET, SO_RCVBUFFORCE, sock_opt_value(too_big))
                .expect("setsockopt should succeed");
            assert_eq!(getsockopt_u32(&socket, SOL_SOCKET, SO_SNDBUF), too_big * 2);
            assert_eq!(getsockopt_u32(&socket, SOL_SOCKET, SO_RCVBUF), too_big * 2);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_custom_netlink_unregistered_and_invalid_protocols() {
        crate::testing::spawn_kernel_and_run_sync(|current_task| {
            const UNREGISTERED_PROTOCOL: u32 = 29;

            // Unregistered, unused, out-of-range, and negative protocols are rejected with
            // EPROTONOSUPPORT (matching Linux).
            assert_eq!(
                new_custom_socket(current_task, SocketType::Raw, UNREGISTERED_PROTOCOL)
                    .err()
                    .expect("unregistered custom protocol should fail"),
                EPROTONOSUPPORT
            );
            assert_eq!(
                new_custom_socket(current_task, SocketType::Raw, NETLINK_UNUSED)
                    .err()
                    .expect("NETLINK_UNUSED should fail"),
                EPROTONOSUPPORT
            );
            assert_eq!(
                new_custom_socket(current_task, SocketType::Raw, MAX_LINKS)
                    .err()
                    .expect("out-of-range netlink protocol should fail"),
                EPROTONOSUPPORT
            );
            assert_eq!(
                new_custom_socket(current_task, SocketType::Raw, (-1_i32).cast_unsigned())
                    .err()
                    .expect("negative netlink protocol should fail"),
                EPROTONOSUPPORT
            );

            let registry = current_task.kernel().netlink_protocols();
            assert!(!format!("{registry:?}").is_empty());

            // Conflicting built-in protocols fail with EEXIST; invalid numbers fail with EINVAL.
            assert_eq!(registry.register(NETLINK_ROUTE).unwrap_err(), EEXIST);
            assert_eq!(registry.register(NETLINK_GENERIC).unwrap_err(), EEXIST);
            assert_eq!(registry.register(NETLINK_UNUSED).unwrap_err(), EINVAL);
            assert_eq!(registry.register(MAX_LINKS).unwrap_err(), EINVAL);

            // Built-in protocols cannot be unregistered and remain usable.
            assert!(registry.unregister(NETLINK_KOBJECT_UEVENT).is_none());
            assert!(
                new_custom_socket(current_task, SocketType::Raw, NETLINK_KOBJECT_UEVENT).is_ok()
            );

            assert_eq!(
                registry.broadcast(UNREGISTERED_PROTOCOL, b"nope").unwrap_err(),
                EPROTONOSUPPORT
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_custom_netlink_registration_lifecycle() {
        crate::testing::spawn_kernel_and_run_sync(|current_task| {
            const CUSTOM_PROTOCOL: u32 = 29;
            const OTHER_UNREGISTERED: u32 = 30;

            let registry = current_task.kernel().netlink_protocols();
            let proto = registry.register(CUSTOM_PROTOCOL).expect("register should succeed");
            assert_eq!(proto.protocol(), CUSTOM_PROTOCOL);
            assert_eq!(proto.listener_count(), 0);

            // Duplicate registration fails with EEXIST.
            assert_eq!(registry.register(CUSTOM_PROTOCOL).unwrap_err(), EEXIST);

            // Other unregistered custom protocols are still rejected.
            assert_eq!(
                new_custom_socket(current_task, SocketType::Datagram, OTHER_UNREGISTERED)
                    .err()
                    .expect("unregistered protocol should fail"),
                EPROTONOSUPPORT
            );

            // Both SOCK_RAW and SOCK_DGRAM sockets can be created for a registered protocol.
            let raw_socket = new_custom_socket(current_task, SocketType::Raw, CUSTOM_PROTOCOL)
                .expect("creating raw custom netlink socket should succeed");
            let _dgram_socket =
                new_custom_socket(current_task, SocketType::Datagram, CUSTOM_PROTOCOL)
                    .expect("creating datagram custom netlink socket should succeed");

            let proto_bytes = raw_socket
                .getsockopt(current_task, SOL_SOCKET, SO_PROTOCOL, 4)
                .expect("getsockopt SO_PROTOCOL should succeed");
            assert_eq!(proto_bytes, CUSTOM_PROTOCOL.to_ne_bytes().to_vec());

            // AF_NETLINK shutdown(2) is unsupported and returns EOPNOTSUPP.
            assert_eq!(
                raw_socket
                    .shutdown(current_task, SocketShutdownFlags::READ | SocketShutdownFlags::WRITE)
                    .unwrap_err(),
                EOPNOTSUPP
            );

            // Broadcast-only protocol rejects writes with EOPNOTSUPP.
            let mut write_buf = VecInputBuffer::new(b"tx");
            assert_eq!(
                raw_socket
                    .write(current_task, &mut write_buf, &mut None, &mut Vec::new())
                    .unwrap_err(),
                EOPNOTSUPP
            );

            // Unregistering prevents creating new sockets and allows re-registration.
            assert!(registry.unregister(CUSTOM_PROTOCOL).is_some());
            assert_eq!(
                new_custom_socket(current_task, SocketType::Raw, CUSTOM_PROTOCOL)
                    .err()
                    .expect("unregistered protocol should fail"),
                EPROTONOSUPPORT
            );
            assert!(registry.register(CUSTOM_PROTOCOL).is_ok());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_custom_netlink_broadcast_delivery_and_group_filtering() {
        crate::testing::spawn_kernel_and_run_sync(|current_task| {
            const CUSTOM_PROTOCOL: u32 = 29;

            let registry = current_task.kernel().netlink_protocols();
            let proto = registry.register(CUSTOM_PROTOCOL).expect("register should succeed");

            let socket_all = new_custom_socket(current_task, SocketType::Raw, CUSTOM_PROTOCOL)
                .expect("creating socket_all should succeed");
            let socket_group1 =
                new_custom_socket(current_task, SocketType::Datagram, CUSTOM_PROTOCOL)
                    .expect("creating socket_group1 should succeed");
            let socket_group2 = new_custom_socket(current_task, SocketType::Raw, CUSTOM_PROTOCOL)
                .expect("creating socket_group2 should succeed");

            // Unbound sockets do not receive broadcasts.
            proto.broadcast(b"before-bind");
            assert_eq!(proto.listener_count(), 0);
            let mut buf = VecOutputBuffer::new(64);
            assert_eq!(
                socket_all.read(current_task, &mut buf, SocketMessageFlags::empty()).unwrap_err(),
                EAGAIN
            );

            // Bind all three sockets with distinct group masks and verify getsockname().
            socket_all
                .bind(current_task, SocketAddress::Netlink(NetlinkAddress::new(0, 0)))
                .expect("bind socket_all should succeed");
            socket_group1
                .bind(current_task, SocketAddress::Netlink(NetlinkAddress::new(42, 0b01)))
                .expect("bind socket_group1 should succeed");
            socket_group2
                .bind(current_task, SocketAddress::Netlink(NetlinkAddress::new(43, 0b10)))
                .expect("bind socket_group2 should succeed");
            assert_eq!(proto.listener_count(), 3);

            assert_eq!(
                socket_all.getsockname().expect("getsockname should succeed"),
                SocketAddress::Netlink(NetlinkAddress::new(current_task.get_pid() as u32, 0))
            );
            assert_eq!(
                socket_group1.getsockname().expect("getsockname should succeed"),
                SocketAddress::Netlink(NetlinkAddress::new(42, 0b01))
            );

            // Broadcast with groups == 0 reaches every bound listener.
            let payload_all = b"broadcast-all";
            registry.broadcast(CUSTOM_PROTOCOL, payload_all).expect("broadcast should succeed");
            for socket in [&socket_all, &socket_group1, &socket_group2] {
                assert!(
                    socket
                        .query_events(current_task)
                        .expect("query_events should succeed")
                        .contains(FdEvents::POLLIN)
                );
                let mut out = VecOutputBuffer::new(64);
                let info = socket
                    .read(current_task, &mut out, SocketMessageFlags::empty())
                    .expect("read should succeed");
                assert_eq!(info.bytes_read, payload_all.len());
                assert_eq!(out.data(), payload_all);
                assert_eq!(info.address, Some(SocketAddress::Netlink(NetlinkAddress::new(0, 0))));
            }

            // Broadcast with non-zero groups filters to listeners whose nl_groups intersects it.
            let payload_g1 = b"group-1-only";
            let addr_g1 = NetlinkAddress::new(0, 0b01);
            proto.broadcast_with_address(payload_g1, addr_g1.clone());

            let mut out = VecOutputBuffer::new(64);
            let info = socket_group1
                .read(current_task, &mut out, SocketMessageFlags::empty())
                .expect("matching group1 listener should receive broadcast");
            assert_eq!(out.data(), payload_g1);
            assert_eq!(info.address, Some(SocketAddress::Netlink(addr_g1)));

            let mut empty_out = VecOutputBuffer::new(64);
            assert_eq!(
                socket_all
                    .read(current_task, &mut empty_out, SocketMessageFlags::empty())
                    .unwrap_err(),
                EAGAIN
            );
            assert_eq!(
                socket_group2
                    .read(current_task, &mut empty_out, SocketMessageFlags::empty())
                    .unwrap_err(),
                EAGAIN
            );

            // Multi-bit group mask reaches all intersecting listeners.
            let payload_g12 = b"group-1-and-2";
            let addr_g12 = NetlinkAddress::new(0, 0b11);
            proto.broadcast_with_address(payload_g12, addr_g12.clone());
            for socket in [&socket_group1, &socket_group2] {
                let mut out = VecOutputBuffer::new(64);
                let info = socket
                    .read(current_task, &mut out, SocketMessageFlags::empty())
                    .expect("intersecting listener should receive broadcast");
                assert_eq!(out.data(), payload_g12);
                assert_eq!(info.address, Some(SocketAddress::Netlink(addr_g12.clone())));
            }
            assert_eq!(
                socket_all
                    .read(current_task, &mut empty_out, SocketMessageFlags::empty())
                    .unwrap_err(),
                EAGAIN
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_custom_netlink_listener_cleanup_on_close_and_drop() {
        crate::testing::spawn_kernel_and_run_sync(|current_task| {
            const CUSTOM_PROTOCOL: u32 = 29;

            let registry = current_task.kernel().netlink_protocols();
            let proto = registry.register(CUSTOM_PROTOCOL).expect("register should succeed");

            let socket1 = new_custom_socket(current_task, SocketType::Raw, CUSTOM_PROTOCOL)
                .expect("creating socket1 should succeed");
            let socket2 = new_custom_socket(current_task, SocketType::Raw, CUSTOM_PROTOCOL)
                .expect("creating socket2 should succeed");

            socket1
                .bind(current_task, SocketAddress::Netlink(NetlinkAddress::new(10, 0)))
                .expect("bind socket1 should succeed");
            socket2
                .bind(current_task, SocketAddress::Netlink(NetlinkAddress::new(20, 0)))
                .expect("bind socket2 should succeed");
            assert_eq!(proto.listener_count(), 2);

            // Dropping socket1 without calling close() cleanly unregisters its listener.
            drop(socket1);
            assert_eq!(proto.listener_count(), 1);

            let payload = b"after-drop";
            proto.broadcast(payload);
            let mut out = VecOutputBuffer::new(64);
            let info = socket2
                .read(current_task, &mut out, SocketMessageFlags::empty())
                .expect("socket2 should still receive broadcast after socket1 drops");
            assert_eq!(info.bytes_read, payload.len());
            assert_eq!(out.data(), payload);

            // Calling close() on socket2 unregisters it immediately; dropping afterwards is safe.
            socket2.close(current_task);
            assert_eq!(proto.listener_count(), 0);
            drop(socket2);
            assert_eq!(proto.listener_count(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_custom_netlink_connect_registers_listener() {
        crate::testing::spawn_kernel_and_run_sync(|current_task| {
            const CUSTOM_PROTOCOL: u32 = 29;

            let registry = current_task.kernel().netlink_protocols();
            let proto = registry.register(CUSTOM_PROTOCOL).expect("register should succeed");

            let file = SocketFile::new_socket(
                current_task,
                SocketDomain::Netlink,
                SocketType::Raw,
                OpenFlags::RDWR,
                SocketProtocol::from_raw(CUSTOM_PROTOCOL),
                /* kernel_private = */ false,
            )
            .expect("creating custom netlink socket file should succeed");
            let socket_file = SocketFile::get_from_file(&file).expect("should downcast SocketFile");

            let addr = NetlinkAddress::new(77, 1);
            socket_file
                .connect(current_task, SocketPeer::Address(SocketAddress::Netlink(addr.clone())))
                .expect("connect should succeed");
            assert_eq!(proto.listener_count(), 1);
            assert_eq!(
                socket_file.socket().getsockname().expect("getsockname should succeed"),
                SocketAddress::Netlink(addr)
            );

            let payload = b"via-connect";
            proto.broadcast_with_address(payload, NetlinkAddress::new(0, 1));
            let mut out = VecOutputBuffer::new(64);
            let info = socket_file
                .socket()
                .read(current_task, &mut out, SocketMessageFlags::empty())
                .expect("connected listener should receive broadcast");
            assert_eq!(info.bytes_read, payload.len());
            assert_eq!(out.data(), payload);

            // Connecting an unbound socket to a non-Netlink address leaves it unbound and does
            // not register it as a listener.
            let unbound_file = SocketFile::new_socket(
                current_task,
                SocketDomain::Netlink,
                SocketType::Raw,
                OpenFlags::RDWR,
                SocketProtocol::from_raw(CUSTOM_PROTOCOL),
                /* kernel_private = */ false,
            )
            .expect("creating second socket file should succeed");
            let unbound_socket_file =
                SocketFile::get_from_file(&unbound_file).expect("should downcast SocketFile");
            unbound_socket_file
                .connect(current_task, SocketPeer::Address(SocketAddress::Unix(b"bad".into())))
                .expect("netlink connect ignores bind errors");
            assert_eq!(proto.listener_count(), 1);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_custom_netlink_broadcast_isolation_when_listener_queue_full() {
        crate::testing::spawn_kernel_and_run_sync(|current_task| {
            const CUSTOM_PROTOCOL: u32 = 29;

            let registry = current_task.kernel().netlink_protocols();
            let proto = registry.register(CUSTOM_PROTOCOL).expect("register should succeed");

            let full_socket = new_custom_socket(current_task, SocketType::Raw, CUSTOM_PROTOCOL)
                .expect("creating full_socket should succeed");
            let healthy_socket = new_custom_socket(current_task, SocketType::Raw, CUSTOM_PROTOCOL)
                .expect("creating healthy_socket should succeed");

            full_socket
                .bind(current_task, SocketAddress::Netlink(NetlinkAddress::new(100, 0)))
                .expect("bind full_socket should succeed");
            healthy_socket
                .bind(current_task, SocketAddress::Netlink(NetlinkAddress::new(101, 0)))
                .expect("bind healthy_socket should succeed");

            // Shrink full_socket's receive buffer to SOCKET_MIN_SIZE while healthy_socket retains
            // SOCKET_DEFAULT_SIZE.
            full_socket
                .setsockopt(current_task, SOL_SOCKET, SO_RCVBUF, sock_opt_value(0))
                .expect("setsockopt SO_RCVBUF should succeed");

            // Fill full_socket completely with one SOCKET_MIN_SIZE datagram.
            let filler = vec![0xAA; SOCKET_MIN_SIZE];
            proto.broadcast(&filler);

            // A subsequent broadcast overflows full_socket (logged and dropped) without preventing
            // delivery to healthy_socket.
            let sentinel = b"still-delivered";
            proto.broadcast(sentinel);

            let mut filler_out = VecOutputBuffer::new(SOCKET_MIN_SIZE);
            let info = full_socket
                .read(current_task, &mut filler_out, SocketMessageFlags::empty())
                .expect("full_socket should read initial filler");
            assert_eq!(info.bytes_read, SOCKET_MIN_SIZE);
            let mut dropped_out = VecOutputBuffer::new(64);
            assert_eq!(
                full_socket
                    .read(current_task, &mut dropped_out, SocketMessageFlags::empty())
                    .unwrap_err(),
                EAGAIN
            );

            let mut healthy_filler = VecOutputBuffer::new(SOCKET_MIN_SIZE);
            let info1 = healthy_socket
                .read(current_task, &mut healthy_filler, SocketMessageFlags::empty())
                .expect("healthy_socket should read filler");
            assert_eq!(info1.bytes_read, SOCKET_MIN_SIZE);

            let mut healthy_sentinel = VecOutputBuffer::new(64);
            let info2 = healthy_socket
                .read(current_task, &mut healthy_sentinel, SocketMessageFlags::empty())
                .expect("healthy_socket should receive sentinel despite full_socket overflow");
            assert_eq!(info2.bytes_read, sentinel.len());
            assert_eq!(healthy_sentinel.data(), sentinel);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_custom_netlink_write_handler() {
        struct RecordingHandler {
            tx: UnboundedSender<(Vec<u8>, Option<NetlinkAddress>)>,
        }

        impl CustomNetlinkHandler for RecordingHandler {
            fn on_message(
                &self,
                _current_task: &CurrentTask,
                data: &[u8],
                dest_address: Option<&NetlinkAddress>,
            ) -> Result<(), Errno> {
                self.tx.unbounded_send((data.to_vec(), dest_address.cloned())).unwrap();
                Ok(())
            }
        }

        crate::testing::spawn_kernel_and_run_sync(|current_task| {
            const CUSTOM_PROTOCOL: u32 = 28;
            let (tx, mut rx) = mpsc::unbounded();
            let registry = current_task.kernel().netlink_protocols();
            let _proto = registry
                .register_with_handler(CUSTOM_PROTOCOL, Arc::new(RecordingHandler { tx }))
                .expect("register_with_handler should succeed");

            let socket = new_custom_socket(current_task, SocketType::Raw, CUSTOM_PROTOCOL)
                .expect("creating socket should succeed");

            let payload = b"hello-kernel";
            let mut input = VecInputBuffer::new(payload);
            let mut dest = Some(SocketAddress::Netlink(NetlinkAddress::new(0, 0)));
            let written = socket
                .write(current_task, &mut input, &mut dest, &mut Vec::new())
                .expect("write should succeed");
            assert_eq!(written, payload.len());
            assert_eq!(input.available(), 0);

            let (received_data, received_dest) =
                rx.try_recv().expect("handler should receive message");
            assert_eq!(received_data, payload);
            assert_eq!(received_dest, Some(NetlinkAddress::new(0, 0)));
            assert_eq!(received_dest.as_ref().unwrap().pid(), 0);
            assert_eq!(received_dest.as_ref().unwrap().groups(), 0);

            // Writes with no explicit dest_address pass None to the handler.
            let payload_no_dest = b"no-dest";
            let mut input_no_dest = VecInputBuffer::new(payload_no_dest);
            let written_no_dest = socket
                .write(current_task, &mut input_no_dest, &mut None, &mut Vec::new())
                .expect("write without dest_address should succeed");
            assert_eq!(written_no_dest, payload_no_dest.len());
            assert_eq!(input_no_dest.available(), 0);
            assert_eq!(rx.try_recv().unwrap(), (payload_no_dest.to_vec(), None));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_custom_netlink_write_error_paths() {
        struct FailingHandler {
            calls: Arc<AtomicUsize>,
        }

        impl CustomNetlinkHandler for FailingHandler {
            fn on_message(
                &self,
                _current_task: &CurrentTask,
                _data: &[u8],
                _dest_address: Option<&NetlinkAddress>,
            ) -> Result<(), Errno> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                error!(EPERM)
            }
        }

        crate::testing::spawn_kernel_and_run_sync(|current_task| {
            const CUSTOM_PROTOCOL: u32 = 28;
            let calls = Arc::new(AtomicUsize::new(0));
            let registry = current_task.kernel().netlink_protocols();
            let _proto = registry
                .register_with_handler(
                    CUSTOM_PROTOCOL,
                    Arc::new(FailingHandler { calls: Arc::clone(&calls) }),
                )
                .expect("register_with_handler should succeed");

            let socket = new_custom_socket(current_task, SocketType::Raw, CUSTOM_PROTOCOL)
                .expect("creating socket should succeed");

            // Non-Netlink dest_address fails with EINVAL before invoking the handler and leaves
            // the input buffer undrained.
            let payload = b"undrained-payload";
            let mut invalid_dest_input = VecInputBuffer::new(payload);
            let mut invalid_dest = Some(SocketAddress::Unix(b"not-netlink".into()));
            assert_eq!(
                socket
                    .write(
                        current_task,
                        &mut invalid_dest_input,
                        &mut invalid_dest,
                        &mut Vec::new()
                    )
                    .unwrap_err(),
                EINVAL
            );
            assert_eq!(calls.load(Ordering::Relaxed), 0);
            assert_eq!(invalid_dest_input.available(), payload.len());

            // Handler errors propagate to the caller and leave the input buffer undrained.
            let mut handler_err_input = VecInputBuffer::new(payload);
            assert_eq!(
                socket
                    .write(current_task, &mut handler_err_input, &mut None, &mut Vec::new())
                    .unwrap_err(),
                EPERM
            );
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            assert_eq!(handler_err_input.available(), payload.len());
        })
        .await;
    }
}
