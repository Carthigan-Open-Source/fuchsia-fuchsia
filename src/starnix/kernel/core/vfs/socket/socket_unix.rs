// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[path = "socket_unix_kernel.rs"]
mod kernel;
use kernel::KernelUnixSocket;
pub use kernel::{KernelUnixSocketHandler, new_kernel_unix_datagram_socket};

use crate::bpf::context::EbpfRunContextImpl;
use crate::bpf::fs::get_bpf_object;
use crate::bpf::map::LinkedBpfMap;
use crate::mm::MemoryAccessorExt;
use crate::security;
use crate::task::{CurrentTask, EventHandler, WaitCanceler, WaitQueue, Waiter, WeakWaitQueue};
use crate::vfs::buffers::{
    AncillaryData, InputBuffer, MessageQueue, MessageReadInfo, OutputBuffer, PasscredMode,
    UnixControlData,
};
use crate::vfs::socket::{
    AcceptQueue, DEFAULT_LISTEN_BACKLOG, SockOptValue, Socket, SocketAddress, SocketBpfState,
    SocketDomain, SocketFile, SocketHandle, SocketMessageFlags, SocketOps, SocketPeer,
    SocketProtocol, SocketShutdownFlags, SocketType,
};
use crate::vfs::{
    AccessCheck, BlockingOpWaiter, FdNumber, FileHandle, FileObject, FsNodeHandle, FsStr,
    LookupContext, Message,
};
use ebpf::{
    BpfProgramContext, BpfValue, CbpfConfig, DataWidth, EbpfProgram, Packet, ProgramArgument, Type,
};
use ebpf_api::{
    HasSocketCookie, LoadBytesBase, ProgramType, SOCKET_FILTER_CBPF_CONFIG,
    SOCKET_FILTER_SK_BUF_TYPE, SkBuff, SocketFilterProgramContext,
};
use rustc_hash::FxHashSet;
use starnix_logging::track_stub;
use starnix_sync::{LockDepGuard, LockDepMutex, UnixSocketInnerLock, ordered_lock};
use starnix_syscalls::{SUCCESS, SyscallArg, SyscallResult};
use starnix_uapi::errors::{
    EACCES, EAGAIN, ECONNREFUSED, ECONNRESET, EINTR, EPERM, EPIPE, Errno, ErrnoCode,
};
use starnix_uapi::file_mode::Access;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    __sk_buff, FIONREAD, SO_ACCEPTCONN, SO_ATTACH_BPF, SO_BROADCAST, SO_ERROR, SO_KEEPALIVE,
    SO_LINGER, SO_NO_CHECK, SO_PASSCRED, SO_PASSSEC, SO_PEERCRED, SO_PEERSEC, SO_RCVBUF,
    SO_REUSEADDR, SO_REUSEPORT, SO_SNDBUF, SOL_SOCKET, errno, error, gid_t, socklen_t, uapi, ucred,
    uid_t,
};
use std::mem::replace;
use std::sync::Arc;
use zerocopy::IntoBytes;

// Minimum socket buffer sizes from Linux `include/net/sock.h` (`TCP_SKB_MIN_TRUESIZE` =
// `2048 + SKB_DATA_ALIGN(sizeof(struct sk_buff))` = 2304).
const SOCK_MIN_RCVBUF: usize = 2304;
const SOCK_MIN_SNDBUF: usize = 2 * SOCK_MIN_RCVBUF;
const SOCKET_DEFAULT_SIZE: usize = 208 << 10;
const SOCKET_MAX_SIZE: usize = 4 << 20;

/// The data of a socket is stored in the "Inner" struct. Because both ends have separate locks,
/// care must be taken to avoid taking both locks since there is no way to tell what order to
/// take them in.
///
/// When writing, data is buffered in the "other" end of the socket's Inner.MessageQueue:
///
///            UnixSocket end #1          UnixSocket end #2
///            +---------------+          +---------------+
///            |               |          |   +-------+   |
///   Writes -------------------------------->| Inner |------> Reads
///            |               |          |   +-------+   |
///            |   +-------+   |          |               |
///   Reads <------| Inner |<-------------------------------- Writes
///            |   +-------+   |          |               |
///            +---------------+          +---------------+
///
pub struct UnixSocket {
    inner: LockDepMutex<UnixSocketInner, UnixSocketInnerLock>,
    waiters: WaitQueue,
    /// Wait queue for blocking datagram writers (`send`/`sendto`/`sendmsg`/`write`) waiting for
    /// space in this socket's `MessageQueue` or socket close, analogous to Linux's `peer_wait`.
    /// Kept separate from `waiters` (and `inner.write_waiters`) so unrelated `sendto()` targets
    /// never spuriously wake `poll`/`epoll` waiters on the sending socket, and `Waiter::drop`
    /// cleans up timed-out or interrupted senders automatically.
    ///
    /// Only allocated for non-connection-oriented sockets (`SOCK_DGRAM` / `SOCK_RAW`).
    peer_write_waiters: Option<WaitQueue>,
}

enum UnixPeer<'a> {
    Unix(&'a UnixSocket),
    Kernel(&'a KernelUnixSocket),
}

fn as_unix_peer(socket: &Socket) -> UnixPeer<'_> {
    if let Some(unix) = socket.downcast_socket::<UnixSocket>() {
        UnixPeer::Unix(unix)
    } else if let Some(kernel) = socket.downcast_socket::<KernelUnixSocket>() {
        UnixPeer::Kernel(kernel)
    } else {
        panic!("AF_UNIX peer has unexpected SocketOps type")
    }
}

/// Targets to notify when write space becomes available (or a datagram receiver closes).
enum WriteSpaceTargets {
    ConnectedPeer(SocketHandle),
    DatagramWaiters(FxHashSet<WeakWaitQueue>),
}

/// Peer reset policy when closing a connected `UnixSocket`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CloseMode {
    /// Reset the connected peer with `ECONNRESET` only if this socket has unread messages.
    Normal,
    /// Unconditionally reset the connected peer with `ECONNRESET` (used when aborting unaccepted
    /// sockets on listener close).
    ResetPeer,
}

fn downcast_socket_to_unix(socket: &Socket) -> &UnixSocket {
    // It is a programing error if we are downcasting
    // a different type of socket as sockets from different families
    // should not communicate, so unwrapping here
    // will let us know that.
    socket.downcast_socket::<UnixSocket>().unwrap()
}

enum UnixSocketState {
    /// The socket has not been connected.
    Disconnected,

    /// The socket has had `listen` called and can accept incoming connections.
    Listening(AcceptQueue),

    /// The socket is connected to a peer.
    Connected(SocketHandle),

    /// The socket is closed.
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UnixSocketAddressState {
    Unbound,
    Binding,
    Bound(SocketAddress),
}

impl UnixSocketAddressState {
    fn bound_address(&self) -> Option<&SocketAddress> {
        match self {
            Self::Bound(address) => Some(address),
            Self::Unbound | Self::Binding => None,
        }
    }

    fn is_bound(&self) -> bool {
        matches!(self, Self::Bound(_))
    }

    fn is_unbound(&self) -> bool {
        matches!(self, Self::Unbound)
    }
}

struct UnixSocketInner {
    /// The `MessageQueue` that contains messages sent to this socket.
    messages: MessageQueue,

    /// Receive buffer size reported by `SO_RCVBUF` (which has no effect on `AF_UNIX` queue
    /// capacity in Linux; see `unix(7)`).
    receive_capacity: usize,

    /// Wait queues of connected datagram senders polling for write space in `messages` (or socket
    /// close).
    ///
    /// Bound `SOCK_DGRAM` sockets stay `Disconnected` even when senders `connect()` to them, so
    /// `inner.peer()` is `None` (or points elsewhere). Tracking connected senders here lets
    /// `with_write_space_notify()` (via `read_and_append()`, `read_seqpacket_or_eof()`, and
    /// `set_messages_capacity()`) and `close()` wake them on `POLLOUT`.
    write_waiters: FxHashSet<WeakWaitQueue>,

    /// Bind state of this socket: `Unbound`, reserved for an in-progress filesystem `bind(2)`
    /// (`Binding`), or `Bound(SocketAddress)`.
    address: UnixSocketAddressState,

    /// The `FsNode` that this socket has been bound to in the filesystem, if any.
    ///
    /// Retaining a strong reference while the socket is open prevents the `FsNode` (and its
    /// `bound_socket` association) from being evicted from `FsNodeCache` when its `DirEntry` is
    /// purged from a bounded `DirEntryCache::Lru` (e.g. on `RemoteFs`). This forms a `Socket` <->
    /// `FsNode` cycle that only `close()` breaks, so callers must close bound sockets.
    fs_node: Option<FsNodeHandle>,

    /// Whether this end of the socket has been shut down and can no longer receive message. It is
    /// still possible to send messages to the peer, if it exists and hasn't also been shut down.
    is_read_shutdown: bool,

    /// Whether this end of the socket has been shut down and can no longer send messages.
    is_write_shutdown: bool,

    /// Whether the connected peer of a connection-oriented socket has closed.
    ///
    /// Updated atomically alongside `is_read_shutdown`, `is_write_shutdown`, and `pending_error`
    /// under `ordered_lock` in `close()` so concurrent `query_events` cannot observe peer closure
    /// before `POLLERR` or `SO_ERROR` is published.
    peer_closed: bool,

    /// Pending socket error reported by `SO_ERROR`, `POLLERR`, and I/O operations.
    ///
    /// Set to `ECONNRESET` when a connection-oriented peer closes with unread data in its receive
    /// queue, and cleared once retrieved via `getsockopt(SOL_SOCKET, SO_ERROR)` or consumed by an
    /// I/O operation.
    pending_error: Option<ErrnoCode>,

    /// See SO_LINGER.
    linger: uapi::linger,

    /// See SO_PASSCRED.
    passcred: PasscredMode,

    /// See SO_PASSSEC.
    passsec: bool,

    /// See SO_BROADCAST.
    broadcast: bool,

    /// See SO_NO_CHECK.
    no_check: bool,

    /// See SO_REUSEPORT.
    reuseport: bool,

    /// See SO_REUSEADDR.
    reuseaddr: bool,

    /// See SO_KEEPALIVE.
    keepalive: bool,

    /// See SO_ATTACH_BPF.
    bpf_program: Option<UnixSocketFilter>,

    /// Unix credentials of the peer of this socket, or of the listening socket itself, for
    /// SO_PEERCRED.
    credentials: Option<ucred>,

    /// Socket state: a queue if this is a listening socket, or a peer if this is a connected
    /// socket.
    state: UnixSocketState,
}

/// RAII guard reserving a [`UnixSocket`] for an in-progress filesystem `bind(2)`.
///
/// While held, `inner.address` is [`UnixSocketAddressState::Binding`], blocking concurrent
/// `bind(2)` attempts (filesystem, abstract, or autobind) on the same socket without holding
/// `UnixSocketInnerLock` across VFS node creation. Dropping the guard before
/// [`Self::bind_to_node`] completes releases the reservation back to
/// [`UnixSocketAddressState::Unbound`].
pub(in crate::vfs) struct UnixSocketBindReservation<'a> {
    unix_socket: &'a UnixSocket,
    socket: &'a SocketHandle,
    committed: bool,
}

impl Drop for UnixSocketBindReservation<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let mut inner = self.unix_socket.lock();
            if matches!(inner.address, UnixSocketAddressState::Binding) {
                inner.address = UnixSocketAddressState::Unbound;
            }
        }
    }
}

impl UnixSocketBindReservation<'_> {
    /// Atomically binds the reserved socket to `node` at `address`, consuming the reservation.
    ///
    /// Releases the reservation back to [`UnixSocketAddressState::Unbound`] even if registering
    /// `socket` on `node` fails (for example with `EADDRINUSE`) so the socket remains unbound
    /// and usable for subsequent binds.
    pub(in crate::vfs) fn bind_to_node(
        mut self,
        address: SocketAddress,
        node: &FsNodeHandle,
    ) -> Result<(), Errno> {
        let mut inner = self.unix_socket.lock();
        debug_assert!(matches!(inner.address, UnixSocketAddressState::Binding));
        let res = node.set_bound_socket(self.socket.clone());
        self.committed = true;
        match res {
            Ok(()) => {
                inner.address = UnixSocketAddressState::Bound(address);
                inner.fs_node = Some(node.clone());
                Ok(())
            }
            Err(err) => {
                inner.address = UnixSocketAddressState::Unbound;
                Err(err)
            }
        }
    }
}

/// Guards locking a pair of `UnixSocket`s in a consistent order without deadlocking on
/// self-connected sockets.
enum LockedUnixSocketPair<'a> {
    Same(LockDepGuard<'a, UnixSocketInner>),
    Distinct(LockDepGuard<'a, UnixSocketInner>, LockDepGuard<'a, UnixSocketInner>),
}

impl<'a> LockedUnixSocketPair<'a> {
    fn lock(first: &'a UnixSocket, second: &'a UnixSocket) -> Self {
        if std::ptr::eq(first, second) {
            Self::Same(first.lock())
        } else {
            let (first_guard, second_guard) = ordered_lock(&first.inner, &second.inner);
            Self::Distinct(first_guard, second_guard)
        }
    }

    fn first(&self) -> &UnixSocketInner {
        match self {
            Self::Same(guard) | Self::Distinct(guard, _) => guard,
        }
    }

    fn first_mut(&mut self) -> &mut UnixSocketInner {
        match self {
            Self::Same(guard) | Self::Distinct(guard, _) => guard,
        }
    }

    fn second_mut(&mut self) -> &mut UnixSocketInner {
        match self {
            Self::Same(guard) | Self::Distinct(_, guard) => guard,
        }
    }
}

impl UnixSocket {
    pub fn new(socket_type: SocketType) -> UnixSocket {
        UnixSocket {
            inner: UnixSocketInner {
                messages: MessageQueue::new(SOCKET_DEFAULT_SIZE),
                receive_capacity: SOCKET_DEFAULT_SIZE,
                write_waiters: FxHashSet::default(),
                address: UnixSocketAddressState::Unbound,
                fs_node: None,
                is_read_shutdown: false,
                is_write_shutdown: false,
                peer_closed: false,
                pending_error: None,
                linger: uapi::linger::default(),
                passcred: PasscredMode::Disabled,
                passsec: false,
                broadcast: false,
                no_check: false,
                reuseaddr: false,
                reuseport: false,
                keepalive: false,
                bpf_program: None,
                credentials: None,
                state: UnixSocketState::Disconnected,
            }
            .into(),
            waiters: WaitQueue::default(),
            peer_write_waiters: (!socket_type.is_connection_oriented()).then(WaitQueue::default),
        }
    }

    /// Creates a pair of connected sockets.
    ///
    /// # Parameters
    /// - `domain`: The domain of the socket (e.g., `AF_UNIX`).
    /// - `socket_type`: The type of the socket (e.g., `SOCK_STREAM`).
    pub fn new_pair(
        current_task: &CurrentTask,
        domain: SocketDomain,
        socket_type: SocketType,
        open_flags: OpenFlags,
    ) -> Result<(FileHandle, FileHandle), Errno> {
        let credentials = current_task.current_ucred();
        let left = Socket::new(
            current_task,
            domain,
            socket_type,
            SocketProtocol::default(),
            /* kernel_private = */ false,
        )?;
        let right = Socket::new(
            current_task,
            domain,
            socket_type,
            SocketProtocol::default(),
            /* kernel_private = */ false,
        )?;
        downcast_socket_to_unix(&left).lock().state = UnixSocketState::Connected(right.clone());
        downcast_socket_to_unix(&left).lock().credentials = Some(credentials.clone());
        downcast_socket_to_unix(&right).lock().state = UnixSocketState::Connected(left.clone());
        downcast_socket_to_unix(&right).lock().credentials = Some(credentials);
        left.set_bpf_state(SocketBpfState::Established);
        right.set_bpf_state(SocketBpfState::Established);
        let left = SocketFile::from_socket(
            current_task,
            left,
            open_flags,
            /* kernel_private= */ false,
        )?;
        let right = SocketFile::from_socket(
            current_task,
            right,
            open_flags,
            /* kernel_private= */ false,
        )?;
        let left_socket = SocketFile::get_from_file(&left)?;
        let right_socket = SocketFile::get_from_file(&right)?;

        security::socket_socketpair(current_task, left_socket, right_socket)?;
        Ok((left, right))
    }

    fn connect_stream(
        &self,
        socket: &SocketHandle,
        current_task: &CurrentTask,
        peer: &SocketHandle,
    ) -> Result<(), Errno> {
        let unix_socket_peer = match as_unix_peer(peer) {
            UnixPeer::Kernel(_) => {
                let peer_address = peer.getsockname().ok();
                self.check_type_for_connect(socket, peer, peer_address.as_ref())?;
                return error!(ECONNREFUSED);
            }
            UnixPeer::Unix(unix_socket_peer) => unix_socket_peer,
        };
        if std::ptr::eq(self, unix_socket_peer) {
            return match self.lock().state {
                UnixSocketState::Listening(_) => error!(EINVAL),
                _ => error!(ECONNREFUSED),
            };
        }

        {
            let (mut client, mut listener) = ordered_lock(&self.inner, &unix_socket_peer.inner);
            let queue = match &listener.state {
                UnixSocketState::Listening(queue) => queue,
                _ => return error!(ECONNREFUSED),
            };

            match client.state {
                UnixSocketState::Disconnected => {}
                UnixSocketState::Connected(_) => return error!(EISCONN),
                _ => return error!(EINVAL),
            }

            self.check_type_for_connect(socket, peer, listener.address.bound_address())?;

            if queue.sockets.len() > queue.backlog {
                return error!(EAGAIN);
            }

            // Configure the unshared `UnixSocket` via `get_mut()` before wrapping it in `Socket`
            // so we never acquire `server.inner` while holding `client` and `listener` (which
            // would record a non-address-ordered dependency edge against `ordered_lock` in
            // `close`).
            let mut server_ops = UnixSocket::new(peer.socket_type);
            {
                let server_inner = server_ops.inner.get_mut();
                server_inner.state = UnixSocketState::Connected(socket.clone());
                server_inner.address = listener.address.clone();
                server_inner.credentials = Some(current_task.current_ucred());
                server_inner.passcred = listener.passcred;
                server_inner.passsec = listener.passsec;
            }
            let server = Socket::new_with_ops_and_info(
                Box::new(server_ops),
                peer.domain,
                peer.socket_type,
                SocketProtocol::default(),
            );
            security::unix_stream_connect(current_task, socket, peer, &server)?;
            client.state = UnixSocketState::Connected(server.clone());
            client.credentials = listener.credentials.clone();

            // We already checked that the socket is in Listening state...but the borrow checker cannot
            // be convinced that it's ok to combine these checks
            let queue = match listener.state {
                UnixSocketState::Listening(ref mut queue) => queue,
                _ => panic!("something changed the server socket state while I held a lock on it"),
            };
            queue.sockets.push_back(server);
        }
        unix_socket_peer.waiters.notify_fd_events(FdEvents::POLLIN);
        Ok(())
    }

    fn connect_datagram(
        &self,
        socket: &SocketHandle,
        current_task: &CurrentTask,
        peer: &SocketHandle,
    ) -> Result<(), Errno> {
        if socket.domain != peer.domain || socket.socket_type != peer.socket_type {
            let peer_address = peer.getsockname().ok();
            self.check_type_for_connect(socket, peer, peer_address.as_ref())?;
        }
        security::unix_may_send(current_task, socket, peer)?;
        let peer_kind = as_unix_peer(peer);
        let replace_peer = |inner: &mut UnixSocketInner| match replace(
            &mut inner.state,
            UnixSocketState::Connected(peer.clone()),
        ) {
            UnixSocketState::Connected(old_peer) if !Arc::ptr_eq(&old_peer, peer) => Some(old_peer),
            _ => None,
        };
        let (old_peer, notify_pollout) = match peer_kind {
            UnixPeer::Kernel(_) => {
                let mut inner = self.lock();
                let old_peer = replace_peer(&mut inner);
                let notify_pollout = old_peer.is_some();
                (old_peer, notify_pollout)
            }
            UnixPeer::Unix(unix_peer) => {
                let mut locked = self.lock_with(unix_peer);
                let old_peer = replace_peer(locked.first_mut());
                let notify_pollout = Self::update_peer_write_waiter(
                    &self.waiters,
                    locked.second_mut(),
                    old_peer.is_some(),
                );
                (old_peer, notify_pollout)
            }
        };
        if let Some(old_peer) = old_peer {
            self.unregister_write_waiter_if_not_peer(&old_peer);
        }
        if notify_pollout {
            self.waiters.notify_fd_events(FdEvents::POLLOUT);
        }
        Ok(())
    }

    pub fn check_type_for_connect(
        &self,
        socket: &Socket,
        peer: &Socket,
        peer_address: Option<&SocketAddress>,
    ) -> Result<(), Errno> {
        if socket.domain != peer.domain || socket.socket_type != peer.socket_type {
            // According to ConnectWithWrongType in accept_bind_test, abstract
            // UNIX domain sockets return ECONNREFUSED rather than EPROTOTYPE.
            if let Some(address) = peer_address {
                if address.is_abstract_unix() {
                    return error!(ECONNREFUSED);
                }
            }
            return error!(EPROTOTYPE);
        }
        Ok(())
    }

    /// Locks and returns the inner state of the Socket.
    fn lock(&self) -> LockDepGuard<'_, UnixSocketInner> {
        self.inner.lock()
    }

    /// Locks `self` and `peer` in a consistent order, handling self-connected sockets.
    fn lock_with<'a>(&'a self, peer: &'a UnixSocket) -> LockedUnixSocketPair<'a> {
        LockedUnixSocketPair::lock(self, peer)
    }

    /// Returns whether this socket is currently listening for incoming connections.
    pub fn is_listening(&self) -> bool {
        matches!(self.lock().state, UnixSocketState::Listening(_))
    }

    /// Reserves this socket for an in-progress filesystem `bind(2)` without holding
    /// `UnixSocketInnerLock` across VFS node creation.
    pub(in crate::vfs) fn reserve_bind<'a>(
        &'a self,
        socket: &'a SocketHandle,
    ) -> Result<UnixSocketBindReservation<'a>, Errno> {
        debug_assert!(std::ptr::eq(self, downcast_socket_to_unix(socket)));
        let mut inner = self.lock();
        if !inner.address.is_unbound() {
            return error!(EINVAL);
        }
        inner.address = UnixSocketAddressState::Binding;
        Ok(UnixSocketBindReservation { unix_socket: self, socket, committed: false })
    }

    fn get_receive_capacity(&self) -> usize {
        self.lock().receive_capacity
    }

    fn set_receive_capacity(&self, requested_capacity: usize) {
        self.lock().receive_capacity = requested_capacity.clamp(SOCK_MIN_RCVBUF, SOCKET_MAX_SIZE);
    }

    /// Runs `operation` while holding `self.lock()` and wakes peer/datagram `POLLOUT` waiters
    /// after releasing the lock whenever the operation increased available queue capacity.
    fn with_write_space_notify<R>(
        &self,
        socket_type: SocketType,
        operation: impl FnOnce(&mut UnixSocketInner) -> R,
    ) -> R {
        let (result, targets) = {
            let mut inner = self.lock();
            let available_before = inner.messages.available_capacity();
            let result = operation(&mut inner);
            let targets = (inner.messages.available_capacity() > available_before)
                .then(|| inner.take_write_space_targets(socket_type))
                .flatten();
            (result, targets)
        };
        if let Some(targets) = targets {
            self.notify_write_space(targets);
        }
        result
    }

    fn set_messages_capacity(&self, socket_type: SocketType, requested_capacity: usize) {
        self.with_write_space_notify(socket_type, |inner| {
            inner.set_capacity(requested_capacity);
        });
    }

    fn get_send_capacity(&self) -> usize {
        let peer = {
            if let Some(peer) = self.lock().peer() {
                peer.clone()
            } else {
                return 0;
            }
        };
        match as_unix_peer(&peer) {
            UnixPeer::Unix(unix_socket) => unix_socket.lock().messages.capacity(),
            UnixPeer::Kernel(_) => SOCKET_DEFAULT_SIZE,
        }
    }

    fn set_send_capacity(&self, requested_capacity: usize) {
        let peer = {
            if let Some(peer) = self.lock().peer() {
                peer.clone()
            } else {
                return;
            }
        };
        if let UnixPeer::Unix(unix_socket) = as_unix_peer(&peer) {
            unix_socket.set_messages_capacity(peer.socket_type, requested_capacity);
        }
    }

    fn get_linger(&self) -> uapi::linger {
        let inner = self.lock();
        inner.linger
    }

    fn set_linger(&self, linger: uapi::linger) {
        let mut inner = self.lock();
        inner.linger = linger;
    }

    fn get_passcred(&self) -> PasscredMode {
        let inner = self.lock();
        inner.passcred
    }

    fn set_passcred(&self, passcred: PasscredMode) {
        let mut inner = self.lock();
        inner.passcred = passcred;
    }

    fn get_passsec(&self) -> bool {
        let inner = self.lock();
        inner.passsec
    }

    fn set_passsec(&self, passsec: bool) {
        let mut inner = self.lock();
        inner.passsec = passsec;
    }

    fn get_broadcast(&self) -> bool {
        let inner = self.lock();
        inner.broadcast
    }

    fn set_broadcast(&self, broadcast: bool) {
        let mut inner = self.lock();
        inner.broadcast = broadcast;
    }

    fn get_no_check(&self) -> bool {
        let inner = self.lock();
        inner.no_check
    }

    fn set_no_check(&self, no_check: bool) {
        let mut inner = self.lock();
        inner.no_check = no_check;
    }

    fn get_reuseaddr(&self) -> bool {
        let inner = self.lock();
        inner.reuseaddr
    }

    fn set_reuseaddr(&self, reuseaddr: bool) {
        let mut inner = self.lock();
        inner.reuseaddr = reuseaddr;
    }

    fn get_reuseport(&self) -> bool {
        let inner = self.lock();
        inner.reuseport
    }

    fn set_reuseport(&self, reuseport: bool) {
        let mut inner = self.lock();
        inner.reuseport = reuseport;
    }

    fn get_keepalive(&self) -> bool {
        let inner = self.lock();
        inner.keepalive
    }

    fn set_keepalive(&self, keepalive: bool) {
        let mut inner = self.lock();
        inner.keepalive = keepalive;
    }

    fn set_bpf_program(&self, program: Option<UnixSocketFilter>) {
        let mut inner = self.lock();
        inner.bpf_program = program;
    }

    /// Returns the `SO_PEERCRED` credentials recorded on this socket: the peer's credentials for a
    /// connected socket, or the listener's own credentials for a listening socket.
    pub fn peer_cred(&self) -> Option<ucred> {
        self.lock().credentials
    }

    fn resolve_security_state(current_task: &CurrentTask, read_info: &mut MessageReadInfo) {
        if let Some(security_token) = read_info.security_state.take() {
            if let Some(context) =
                security::security_token_to_context_with_nul(current_task, security_token)
            {
                read_info
                    .ancillary_data
                    .push(AncillaryData::Unix(UnixControlData::Security(context.into())));
            }
        }
    }

    /// Non-blockingly reads a single `AF_UNIX` `SOCK_SEQPACKET` datagram or returns `Ok(None)` on
    /// empty-queue peer EOF, distinguishing a 0-byte datagram (`Ok(Some(info))`) from peer
    /// shutdown (`Ok(None)`).
    ///
    /// # Errors
    /// - `EAFNOSUPPORT`: `socket` is not a `UnixSocket`.
    /// - `EPROTOTYPE`: `socket` is not `SocketType::SeqPacket`.
    /// - `EACCES`: denied by the LSM/SELinux `recvmsg` hook.
    /// - `ENOTCONN`: the socket is not connected (e.g., unconnected or listening).
    /// - `EAGAIN`: the queue is empty and the peer is still open.
    /// - `ECONNRESET`: the peer closed with unread data pending (consumed once; subsequent reads
    ///   return `Ok(None)`).
    /// - `EFAULT`: copying the dequeued payload into `data` faulted (after waking `POLLOUT`).
    pub fn read_seqpacket_or_eof(
        socket: &Socket,
        current_task: &CurrentTask,
        data: &mut dyn OutputBuffer,
    ) -> Result<Option<MessageReadInfo>, Errno> {
        let unix_socket =
            socket.downcast_socket::<UnixSocket>().ok_or_else(|| errno!(EAFNOSUPPORT))?;
        if socket.socket_type != SocketType::SeqPacket {
            return error!(EPROTOTYPE);
        }
        security::check_socket_recvmsg_access(current_task, socket)?;
        // Wake the peer with POLLOUT whenever dequeuing freed queue capacity (even if the
        // caller passed a 0-byte output buffer or failed while copying to userspace).
        let result = unix_socket.with_write_space_notify(socket.socket_type, |inner| {
            if !matches!(inner.state, UnixSocketState::Connected(_)) {
                return error!(ENOTCONN);
            }
            inner.read_or_eof(data, socket.socket_type, SocketMessageFlags::empty())
        });
        let Some(mut read_info) = result? else {
            return Ok(None);
        };
        Self::resolve_security_state(current_task, &mut read_info);
        Ok(Some(read_info))
    }

    fn notify_shutdown(&self, has_error: bool) {
        let mut events =
            FdEvents::POLLIN | FdEvents::POLLOUT | FdEvents::POLLHUP | FdEvents::POLLRDHUP;
        if has_error {
            events |= FdEvents::POLLERR;
        }
        self.waiters.notify_fd_events(events);
    }

    fn notify_write_space(&self, targets: WriteSpaceTargets) {
        match targets {
            WriteSpaceTargets::ConnectedPeer(peer) => {
                if let Some(peer_socket) = peer.downcast_socket::<UnixSocket>() {
                    peer_socket.waiters.notify_fd_events(FdEvents::POLLOUT);
                }
            }
            WriteSpaceTargets::DatagramWaiters(write_waiters) => {
                if let Some(peer_write_waiters) = self.peer_write_waiters.as_ref() {
                    peer_write_waiters.notify_fd_events(FdEvents::POLLOUT);
                }
                for waiter_queue in write_waiters {
                    if let Some(waiters) = waiter_queue.upgrade() {
                        waiters.notify_fd_events(FdEvents::POLLOUT);
                    }
                }
            }
        }
    }

    fn update_peer_write_waiter(
        waiters: &WaitQueue,
        peer_inner: &mut UnixSocketInner,
        changed_from_peer: bool,
    ) -> bool {
        if waiters.is_empty() {
            return false;
        }
        let writable = matches!(peer_inner.state, UnixSocketState::Closed)
            || peer_inner.messages.query_events().contains(FdEvents::POLLOUT);
        if changed_from_peer && writable {
            true
        } else {
            peer_inner.register_write_waiter(waiters);
            false
        }
    }

    fn register_write_waiter_if_peer(&self, peer: &SocketHandle) {
        let UnixPeer::Unix(unix_peer) = as_unix_peer(peer) else {
            return;
        };
        let mut locked = self.lock_with(unix_peer);
        if locked.first().peer().is_some_and(|p| Arc::ptr_eq(p, peer)) {
            locked.second_mut().register_write_waiter(&self.waiters);
        }
    }

    fn unregister_write_waiter_if_not_peer(&self, old_peer: &SocketHandle) {
        let UnixPeer::Unix(unix_peer) = as_unix_peer(old_peer) else {
            return;
        };
        let mut locked = self.lock_with(unix_peer);
        if !locked.first().peer().is_some_and(|p| Arc::ptr_eq(p, old_peer)) {
            locked.second_mut().unregister_write_waiter(&self.waiters);
        }
    }

    /// Closes this socket, releasing queued messages, bound nodes, and any unaccepted connections.
    ///
    /// When `mode` is [`CloseMode::ResetPeer`], the connected peer is unconditionally marked for
    /// `ECONNRESET` even when no unread messages are queued.
    fn close_internal(&self, socket: &Socket, mode: CloseMode) {
        if socket.socket_type.is_connection_oriented() {
            let peer = self.lock().peer().cloned();
            if let Some(peer) = peer {
                let peer_socket = downcast_socket_to_unix(&peer);
                debug_assert!(!std::ptr::eq(self, peer_socket));
                // Keep `drained_messages` and `_maybe_fs_node` alive until after the locks are
                // dropped so releasing queued `SCM_RIGHTS` `FileHandle`s or dropping a bound
                // `FsNode` never re-enters `UnixSocketInnerLock` or inverts lock order.
                let (self_has_error, peer_has_error, drained_messages, _maybe_fs_node) = {
                    // Lock both endpoints in a deterministic order so peer closure, peer shutdown
                    // flags, and any pending `ECONNRESET` become visible atomically to concurrent
                    // `query_events`, `SO_ERROR`, and `SOCK_SEQPACKET` I/O.
                    let (mut inner, mut peer_inner) = ordered_lock(&self.inner, &peer_socket.inner);
                    let has_unread = inner.has_readable_messages(socket.socket_type);
                    let drained_messages = inner.messages.drain_all();
                    let self_has_error = inner.pending_error.is_some();
                    inner.is_read_shutdown = true;
                    inner.state = UnixSocketState::Closed;

                    if mode == CloseMode::ResetPeer || has_unread {
                        peer_inner.pending_error = Some(ECONNRESET);
                    }
                    peer_inner.peer_closed = true;
                    peer_inner.is_read_shutdown = true;
                    peer_inner.is_write_shutdown = true;
                    let peer_has_error = peer_inner.pending_error.is_some();

                    (self_has_error, peer_has_error, drained_messages, inner.fs_node.take())
                };
                self.notify_shutdown(self_has_error);
                peer_socket.notify_shutdown(peer_has_error);
                std::mem::drop(drained_messages);
                return;
            }
        }

        // Keep `old_state`, `drained_messages`, and `_maybe_fs_node` alive until after `self.lock()`
        // is dropped so releasing queued `SCM_RIGHTS` `FileHandle`s, closing unaccepted sockets,
        // or dropping a bound `FsNode` never re-enters `UnixSocketInnerLock` or inverts lock order.
        let (old_state, drained_messages, self_has_error, write_waiters, _maybe_fs_node) = {
            let mut inner = self.lock();
            inner.is_read_shutdown = true;
            let old_state = std::mem::replace(&mut inner.state, UnixSocketState::Closed);
            let drained_messages = inner.messages.drain_all();
            let self_has_error = inner.pending_error.is_some();
            let write_waiters = inner.take_write_waiters();
            (old_state, drained_messages, self_has_error, write_waiters, inner.fs_node.take())
        };
        self.notify_shutdown(self_has_error);
        match old_state {
            UnixSocketState::Listening(accept_queue) => {
                for unaccepted in accept_queue.sockets {
                    unaccepted.set_bpf_state(SocketBpfState::Close);
                    downcast_socket_to_unix(&unaccepted)
                        .close_internal(&unaccepted, CloseMode::ResetPeer);
                }
            }
            old_state if !socket.socket_type.is_connection_oriented() => {
                self.notify_write_space(WriteSpaceTargets::DatagramWaiters(write_waiters));
                if let UnixSocketState::Connected(peer) = old_state {
                    self.unregister_write_waiter_if_not_peer(&peer);
                }
            }
            _ => {}
        }
        std::mem::drop(drained_messages);
    }
}

impl SocketOps for UnixSocket {
    fn connect(
        &self,
        socket: &SocketHandle,
        current_task: &CurrentTask,
        peer: SocketPeer,
    ) -> Result<(), Errno> {
        let peer = match peer {
            SocketPeer::Handle(handle) => handle,
            SocketPeer::Address(SocketAddress::Unspecified) => {
                if socket.socket_type == SocketType::Datagram {
                    let old_peer = {
                        let mut inner = self.lock();
                        match std::mem::replace(&mut inner.state, UnixSocketState::Disconnected) {
                            UnixSocketState::Connected(old_peer) => Some(old_peer),
                            _ => None,
                        }
                    };
                    if let Some(old_peer) = old_peer {
                        self.unregister_write_waiter_if_not_peer(&old_peer);
                        self.waiters.notify_fd_events(FdEvents::POLLOUT);
                    }
                    return Ok(());
                }
                return error!(EINVAL);
            }
            SocketPeer::Address(_) => return error!(EINVAL),
        };
        match socket.socket_type {
            SocketType::Stream | SocketType::SeqPacket => {
                self.connect_stream(socket, current_task, &peer)
            }
            SocketType::Datagram | SocketType::Raw => {
                self.connect_datagram(socket, current_task, &peer)
            }
            _ => error!(EINVAL),
        }
    }

    fn listen(&self, socket: &Socket, backlog: i32, credentials: ucred) -> Result<(), Errno> {
        match socket.socket_type {
            SocketType::Stream | SocketType::SeqPacket => {}
            _ => return error!(EOPNOTSUPP),
        }
        let mut inner = self.lock();
        let is_bound = inner.address.is_bound();
        let backlog = if backlog < 0 { DEFAULT_LISTEN_BACKLOG } else { backlog as usize };
        match &mut inner.state {
            UnixSocketState::Disconnected if is_bound => {
                inner.state = UnixSocketState::Listening(AcceptQueue::new(backlog));
            }
            UnixSocketState::Listening(queue) => {
                queue.set_backlog(backlog)?;
            }
            _ => return error!(EINVAL),
        }
        inner.credentials = Some(credentials);
        Ok(())
    }

    fn accept(&self, socket: &Socket, _current_task: &CurrentTask) -> Result<SocketHandle, Errno> {
        match socket.socket_type {
            SocketType::Stream | SocketType::SeqPacket => {}
            _ => return error!(EOPNOTSUPP),
        }
        let mut inner = self.lock();
        let queue = match &mut inner.state {
            UnixSocketState::Listening(queue) => queue,
            _ => return error!(EINVAL),
        };
        queue.sockets.pop_front().ok_or_else(|| errno!(EAGAIN))
    }

    fn bind(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        socket_address: SocketAddress,
    ) -> Result<(), Errno> {
        match socket_address {
            SocketAddress::Unix(_) => {}
            _ => return error!(EINVAL),
        }
        self.lock().bind(socket_address)
    }

    fn read(
        &self,
        socket: &Socket,
        current_task: &CurrentTask,
        data: &mut dyn OutputBuffer,
        flags: SocketMessageFlags,
    ) -> Result<MessageReadInfo, Errno> {
        let mut info = MessageReadInfo::default();
        self.read_and_append(socket, current_task, &mut info, data, flags)?;
        Ok(info)
    }

    fn read_and_append(
        &self,
        socket: &Socket,
        current_task: &CurrentTask,
        read_info: &mut MessageReadInfo,
        data: &mut dyn OutputBuffer,
        flags: SocketMessageFlags,
    ) -> Result<bool, Errno> {
        let can_coalesce = self.with_write_space_notify(socket.socket_type, |inner| {
            inner.read_and_append(read_info, data, socket.socket_type, flags)
        })?;
        Self::resolve_security_state(current_task, read_info);
        Ok(can_coalesce)
    }

    fn write(
        &self,
        socket: &Socket,
        current_task: &CurrentTask,
        data: &mut dyn InputBuffer,
        dest_address: &mut Option<SocketAddress>,
        ancillary_data: &mut Vec<AncillaryData>,
    ) -> Result<usize, Errno> {
        self.write_with_waiter(socket, current_task, data, dest_address, ancillary_data, None)
    }

    fn write_with_waiter(
        &self,
        socket: &Socket,
        current_task: &CurrentTask,
        data: &mut dyn InputBuffer,
        dest_address: &mut Option<SocketAddress>,
        ancillary_data: &mut Vec<AncillaryData>,
        waiter: Option<BlockingOpWaiter<'_>>,
    ) -> Result<usize, Errno> {
        let (connected_peer, local_address, local_passcred, is_write_shutdown) = {
            let mut inner = self.lock();
            // On Linux, `SOCK_SEQPACKET` sends report and clear any pending socket error before
            // checking write-shutdown or peer closure, whereas `SOCK_STREAM` sends report `EPIPE`
            // without consuming the pending error.
            if socket.socket_type == SocketType::SeqPacket {
                if let Some(error_code) = inner.pending_error.take() {
                    return Err(Errno::new(error_code));
                }
            }
            (
                inner.peer().map(|p| p.clone()),
                inner.address.bound_address().cloned(),
                inner.passcred,
                inner.is_write_shutdown,
            )
        };

        if socket.socket_type == SocketType::Stream && dest_address.is_some() {
            return if connected_peer.is_some() { error!(EISCONN) } else { error!(EOPNOTSUPP) };
        }
        if socket.socket_type.is_connection_oriented() && connected_peer.is_none() {
            return error!(ENOTCONN);
        }
        if is_write_shutdown {
            return error!(EPIPE);
        }

        let peer = match (connected_peer, dest_address) {
            (Some(peer), None) => peer,
            (Some(peer), Some(_)) if socket.socket_type == SocketType::SeqPacket => peer,
            (_, Some(SocketAddress::Unix(name))) => {
                if name.is_empty() {
                    return error!(EINVAL);
                }
                resolve_unix_socket_address(current_task, name.as_ref())?
            }
            (_, Some(_)) => return error!(EINVAL),
            (None, None) => return error!(ENOTCONN),
        };

        if socket.socket_type == SocketType::Datagram {
            security::unix_may_send(current_task, socket, &peer)?;
        }

        let unix_socket = match as_unix_peer(&peer) {
            UnixPeer::Kernel(kernel_peer) => {
                if socket.socket_type != SocketType::Datagram {
                    return error!(EPROTOTYPE);
                }
                if !ancillary_data.is_empty() {
                    return error!(EOPNOTSUPP);
                }
                return kernel_peer.dispatch_write(current_task, data);
            }
            UnixPeer::Unix(unix_socket) => unix_socket,
        };

        let dgram_security = if socket.socket_type == SocketType::Datagram {
            security::socket_getpeersec_dgram(current_task, socket)
        } else {
            None
        };

        let peer_unaccepted = peer.fs_node().is_none();
        let mut new_wait_canceler = None;
        let write_result = {
            let mut peer = unix_socket.lock();
            let default_creds =
                (local_passcred.is_enabled() || peer.passcred.is_enabled() || peer_unaccepted)
                    .then(|| current_task.current_ucred());
            let result = peer.write(
                current_task,
                data,
                local_address,
                default_creds,
                dgram_security,
                ancillary_data,
                socket,
            );
            if matches!(&result, Err(err) if err.code == EAGAIN) {
                if let (Some(peer_write_waiters), Some(waiter)) =
                    (unix_socket.peer_write_waiters.as_ref(), waiter.as_ref())
                {
                    new_wait_canceler = Some(peer_write_waiters.wait_async_fd_events(
                        waiter.waiter(),
                        FdEvents::POLLOUT,
                        EventHandler::None,
                    ));
                }
            }
            result
        };
        if let (Some(canceler), Some(mut waiter)) = (new_wait_canceler, waiter) {
            waiter.add_canceler(canceler);
        }

        if let Err(ref err) = write_result {
            if err.code == ECONNREFUSED && socket.socket_type == SocketType::Datagram {
                let disconnected = {
                    let mut inner = self.lock();
                    if inner.peer().is_some_and(|connected_peer| Arc::ptr_eq(connected_peer, &peer))
                    {
                        inner.state = UnixSocketState::Disconnected;
                        true
                    } else {
                        false
                    }
                };
                if disconnected {
                    self.waiters.notify_fd_events(FdEvents::POLLOUT);
                }
            } else if err.code == EPIPE && socket.socket_type == SocketType::SeqPacket {
                // If the peer closed with unread data after `self.lock()` was released above,
                // `close()` has already published `pending_error` atomically with `peer.state` via
                // `ordered_lock`. Consume and report that error instead of `EPIPE`.
                if let Some(error_code) = self.lock().pending_error.take() {
                    return Err(Errno::new(error_code));
                }
            }
        }

        let UnixWriteResult { bytes_written, notify_pollin } = write_result?;
        if notify_pollin {
            unix_socket.waiters.notify_fd_events(FdEvents::POLLIN);
        }
        Ok(bytes_written)
    }

    fn wait_async(
        &self,
        socket: &Socket,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> WaitCanceler {
        let canceler = self.waiters.wait_async_fd_events(waiter, events, handler);
        if !socket.socket_type.is_connection_oriented()
            && events.intersects(FdEvents::POLLOUT.add_equivalent_fd_events())
        {
            let peer = self.lock().peer().cloned();
            if let Some(peer) = peer {
                self.register_write_waiter_if_peer(&peer);
            }
        }
        canceler
    }

    fn query_events(
        &self,
        socket: &Socket,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        let connection_oriented = socket.socket_type.is_connection_oriented();

        // Note that self.lock() must be dropped before acquiring peer.inner.lock() to avoid
        // potential deadlocks.
        let (mut events, peer, read_dead, write_dead) = {
            let inner = self.lock();

            let mut events = FdEvents::empty();
            if inner.has_readable_messages(socket.socket_type) {
                events |= FdEvents::POLLIN;
            }

            // Per `poll(2)`:
            // > `POLLERR`: Error condition (only returned in `revents`; ignored in `events`).
            if inner.pending_error.is_some() {
                events |= FdEvents::POLLERR;
            }

            // Listening socket gets POLLIN when there are pending connections.
            if let UnixSocketState::Listening(queue) = &inner.state {
                if !queue.sockets.is_empty() {
                    events |= FdEvents::POLLIN;
                }
            }

            let is_closed = matches!(inner.state, UnixSocketState::Closed);
            let is_disconnected = matches!(inner.state, UnixSocketState::Disconnected);
            if is_closed || is_disconnected || inner.peer_closed {
                events |= FdEvents::POLLOUT;
            }
            if connection_oriented && is_disconnected {
                events |= FdEvents::POLLHUP;
            }

            (
                events,
                (!inner.peer_closed).then(|| inner.peer().cloned()).flatten(),
                inner.is_read_shutdown || is_closed,
                inner.is_write_shutdown || is_closed,
            )
        };

        if let Some(peer) = peer {
            match as_unix_peer(&peer) {
                UnixPeer::Kernel(_) => {
                    events |= FdEvents::POLLOUT;
                }
                UnixPeer::Unix(unix_socket) => {
                    let peer_inner = unix_socket.lock();

                    // Connection-oriented sockets mirror peer shutdown and closure onto local flags
                    // atomically with `pending_error`. For datagram sockets, a closed peer becomes
                    // immediately writable (producing `ECONNREFUSED` on send) without asserting
                    // `POLLHUP`.
                    if (!connection_oriented && matches!(peer_inner.state, UnixSocketState::Closed))
                        || peer_inner.messages.available_capacity() > 0
                    {
                        events |= FdEvents::POLLOUT;
                    }
                }
            }
        }

        if read_dead {
            events |= FdEvents::POLLIN | FdEvents::POLLRDHUP;
        }
        if read_dead && write_dead {
            events |= FdEvents::POLLHUP;
        }

        Ok(events)
    }

    /// Shuts down reception and/or transmission on this socket according to `how`
    /// ([`SocketShutdownFlags`]), notifying waiters with the resulting [`FdEvents`].
    ///
    /// Used by the `shutdown(2)` syscall.
    fn shutdown(&self, socket: &Socket, how: SocketShutdownFlags) -> Result<(), Errno> {
        // Acquire and release `self.lock()` before locking `peer` below to avoid ABBA deadlocks
        // when both endpoints call `shutdown(2)` concurrently.
        let (peer, self_notify_events) = {
            let mut inner = self.lock();
            let events = inner.shutdown(how);
            (inner.peer().cloned(), events)
        };
        let mut peer_notify_events = FdEvents::empty();
        if let Some(peer) = &peer {
            if socket.socket_type.is_connection_oriented() {
                // For a connected `AF_UNIX` pair `(self, peer)`, the two unidirectional
                // channels are controlled by:
                //   - `self -> peer`: `(self.is_write_shutdown, peer.is_read_shutdown)`
                //   - `peer -> self`: `(peer.is_write_shutdown, self.is_read_shutdown)`
                //
                // Transposing `READ` <-> `WRITE` on `peer` ensures that `SHUT_WR` on `self` shuts
                // down reads on `peer` (`peer_inner.is_read_shutdown`) and `SHUT_RD` on `self`
                // shuts down writes on `peer` (`peer_inner.is_write_shutdown`).
                let mut peer_how = SocketShutdownFlags::empty();
                if how.contains(SocketShutdownFlags::WRITE) {
                    peer_how |= SocketShutdownFlags::READ;
                }
                if how.contains(SocketShutdownFlags::READ) {
                    peer_how |= SocketShutdownFlags::WRITE;
                }
                let peer_socket = downcast_socket_to_unix(peer);
                peer_notify_events = peer_socket.lock().shutdown(peer_how);
            }
        }
        if !self_notify_events.is_empty() {
            self.waiters.notify_fd_events(self_notify_events);
        }
        if !peer_notify_events.is_empty() {
            if let Some(peer) = &peer {
                let peer_socket = downcast_socket_to_unix(peer);
                peer_socket.waiters.notify_fd_events(peer_notify_events);
            }
        }
        Ok(())
    }

    /// Closes this socket.
    ///
    /// Called by `SocketFile` when the file descriptor holding this socket is closed.
    ///
    /// Differs from `shutdown` in two ways:
    /// 1. On connection-oriented sockets, closing with unread data in the receive queue sets a
    ///    pending `ECONNRESET` error on the peer (surfaced via `POLLERR`, `SO_ERROR`, and I/O).
    /// 2. Drains queued messages (releasing any queued `SCM_RIGHTS` file handles), closes
    ///    unaccepted connections on listening sockets (resetting their peers with `ECONNRESET`),
    ///    transitions the socket to `Closed`, and releases any bound filesystem node, breaking
    ///    reference cycles in the connected, listening, and bound states.
    fn close(&self, _current_task: &CurrentTask, socket: &Socket) {
        self.close_internal(socket, CloseMode::Normal);
    }

    /// Returns the name of this socket.
    ///
    /// The name is derived from the address and domain. A socket
    /// will always have a name, even if it is not bound to an address.
    fn getsockname(&self, socket: &Socket) -> Result<SocketAddress, Errno> {
        let inner = self.lock();
        if let Some(address) = inner.address.bound_address() {
            Ok(address.clone())
        } else {
            Ok(SocketAddress::default_for_domain(socket.domain))
        }
    }

    /// Returns the name of the peer of this socket, if such a peer exists.
    ///
    /// Returns an error if the socket is not connected.
    fn getpeername(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        let peer = self.lock().peer().ok_or_else(|| errno!(ENOTCONN))?.clone();
        peer.getsockname()
    }

    fn setsockopt(
        &self,
        _socket: &Socket,
        current_task: &CurrentTask,
        level: u32,
        optname: u32,
        optval: SockOptValue,
    ) -> Result<(), Errno> {
        match level {
            SOL_SOCKET => match optname {
                SO_SNDBUF => {
                    let requested_capacity: socklen_t = optval.read(current_task)?;
                    // See StreamUnixSocketPairTest.SetSocketSendBuf for why we multiply by 2 here.
                    self.set_send_capacity((requested_capacity as usize).saturating_mul(2));
                }
                SO_RCVBUF => {
                    let requested_capacity: socklen_t = optval.read(current_task)?;
                    // SO_RCVBUF doubles the requested capacity to leave space for bookkeeping.
                    // See https://man7.org/linux/man-pages/man7/socket.7.html
                    self.set_receive_capacity((requested_capacity as usize).saturating_mul(2));
                }
                SO_LINGER => {
                    let mut linger: uapi::linger = optval.read(current_task)?;
                    if linger.l_onoff != 0 {
                        linger.l_onoff = 1;
                    }
                    self.set_linger(linger);
                }
                SO_PASSCRED => {
                    let passcred: u32 = optval.read(current_task)?;
                    self.set_passcred(PasscredMode::from(passcred != 0));
                }
                SO_PASSSEC => {
                    let passsec: u32 = optval.read(current_task)?;
                    self.set_passsec(passsec != 0);
                }
                SO_BROADCAST => {
                    let broadcast: u32 = optval.read(current_task)?;
                    self.set_broadcast(broadcast != 0);
                }
                SO_NO_CHECK => {
                    let no_check: u32 = optval.read(current_task)?;
                    self.set_no_check(no_check != 0);
                }
                SO_REUSEADDR => {
                    let reuseaddr: u32 = optval.read(current_task)?;
                    self.set_reuseaddr(reuseaddr != 0);
                }
                SO_REUSEPORT => {
                    let reuseport: u32 = optval.read(current_task)?;
                    self.set_reuseport(reuseport != 0);
                }
                SO_KEEPALIVE => {
                    let keepalive: u32 = optval.read(current_task)?;
                    self.set_keepalive(keepalive != 0);
                }
                SO_ATTACH_BPF => {
                    let fd: FdNumber = optval.read(current_task)?;
                    let object = get_bpf_object(current_task, fd)?;
                    let program = object.as_program()?;

                    let linked_program = program.link(ProgramType::SocketFilter)?;

                    self.set_bpf_program(Some(linked_program));
                }
                _ => return error!(ENOPROTOOPT),
            },
            _ => return error!(ENOPROTOOPT),
        }
        Ok(())
    }

    fn getsockopt(
        &self,
        socket: &Socket,
        current_task: &CurrentTask,
        level: u32,
        optname: u32,
        _optlen: u32,
    ) -> Result<Vec<u8>, Errno> {
        match level {
            SOL_SOCKET => match optname {
                SO_PEERCRED => Ok(self
                    .peer_cred()
                    .unwrap_or(ucred { pid: 0, uid: uid_t::MAX, gid: gid_t::MAX })
                    .as_bytes()
                    .to_owned()),
                // Like Linux, report peer labels only for connection-oriented Unix sockets.
                SO_PEERSEC => match socket.socket_type {
                    SocketType::Stream | SocketType::SeqPacket => {
                        security::socket_getpeersec_stream(current_task, socket)
                    }
                    _ => error!(ENOPROTOOPT),
                },
                SO_ACCEPTCONN =>
                {
                    #[allow(clippy::bool_to_int_with_if)]
                    Ok(if self.is_listening() { 1u32 } else { 0u32 }.to_ne_bytes().to_vec())
                }
                SO_SNDBUF => Ok((self.get_send_capacity() as socklen_t).to_ne_bytes().to_vec()),
                SO_RCVBUF => Ok((self.get_receive_capacity() as socklen_t).to_ne_bytes().to_vec()),
                SO_LINGER => Ok(self.get_linger().as_bytes().to_vec()),
                SO_PASSCRED => Ok((self.get_passcred().is_enabled() as u32).as_bytes().to_vec()),
                SO_PASSSEC => Ok((self.get_passsec() as u32).as_bytes().to_vec()),
                SO_BROADCAST => Ok((self.get_broadcast() as u32).as_bytes().to_vec()),
                SO_NO_CHECK => Ok((self.get_no_check() as u32).as_bytes().to_vec()),
                SO_REUSEADDR => Ok((self.get_reuseaddr() as u32).as_bytes().to_vec()),
                SO_REUSEPORT => Ok((self.get_reuseport() as u32).as_bytes().to_vec()),
                SO_KEEPALIVE => Ok((self.get_keepalive() as u32).as_bytes().to_vec()),
                // Per `socket(7)`:
                // > `SO_ERROR`: Get and clear the pending socket error. This socket option is
                // > read-only. Expects an integer.
                SO_ERROR => {
                    let error =
                        self.lock().pending_error.take().map_or(0u32, |code| code.error_code());
                    Ok(error.to_ne_bytes().to_vec())
                }
                _ => error!(ENOPROTOOPT),
            },
            _ => error!(ENOPROTOOPT),
        }
    }

    fn ioctl(
        &self,
        socket: &Socket,
        _file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        let user_addr = UserAddress::from(arg);
        match request {
            FIONREAD if socket.socket_type == SocketType::Stream => {
                let length: i32 =
                    self.lock().messages.len().try_into().map_err(|_| errno!(EINVAL))?;
                current_task.write_object(UserRef::<i32>::new(user_addr), &length)?;
                Ok(SUCCESS)
            }
            _ => error!(ENOTTY),
        }
    }
}

struct UnixWriteResult {
    bytes_written: usize,
    notify_pollin: bool,
}

impl UnixSocketInner {
    fn bind(&mut self, socket_address: SocketAddress) -> Result<(), Errno> {
        if !self.address.is_unbound() {
            return error!(EINVAL);
        }
        self.address = UnixSocketAddressState::Bound(socket_address);
        Ok(())
    }

    /// Shuts down the local endpoint directions specified by `how` ([`SocketShutdownFlags`])
    /// and returns the [`FdEvents`] to notify on this endpoint's wait queue.
    ///
    /// Per `shutdown(2)`:
    /// > "The `shutdown()` call causes all or part of a full-duplex connection on
    /// > the socket associated with `sockfd` to be shut down. If `how` is `SHUT_RD`,
    /// > further receptions will be disallowed. If `how` is `SHUT_WR`, further
    /// > transmissions will be disallowed. If `how` is `SHUT_RDWR`, further
    /// > receptions and transmissions will be disallowed."
    ///
    /// Per `poll(2)`:
    /// > "`POLLHUP`: Hang up (only returned in `revents`; ignored in `events`).
    /// > Note that when reading from a channel such as a pipe or a stream socket,
    /// > this event merely indicates that the peer closed its end of the channel."
    /// > "`POLLRDHUP` (since Linux 2.6.17): Stream socket peer closed connection,
    /// > or shut down writing half of connection."
    fn shutdown(&mut self, how: SocketShutdownFlags) -> FdEvents {
        let mut notify_events = FdEvents::empty();
        if how.contains(SocketShutdownFlags::READ) {
            self.is_read_shutdown = true;
            notify_events |= FdEvents::POLLIN | FdEvents::POLLRDHUP;
        }
        if how.contains(SocketShutdownFlags::WRITE) {
            self.is_write_shutdown = true;
            notify_events |= FdEvents::POLLOUT;
        }
        if self.is_read_shutdown && self.is_write_shutdown {
            notify_events |= FdEvents::POLLHUP;
        }
        notify_events
    }

    fn set_capacity(&mut self, requested_capacity: usize) {
        let capacity = requested_capacity.clamp(SOCK_MIN_SNDBUF, SOCKET_MAX_SIZE);
        let capacity = std::cmp::max(capacity, self.messages.len());
        // We have validated capacity sufficiently that set_capacity should always succeed.
        self.messages.set_capacity(capacity).unwrap();
    }

    fn register_write_waiter(&mut self, waiters: &WaitQueue) {
        if matches!(self.state, UnixSocketState::Closed) {
            return;
        }
        if self.write_waiters.contains(&waiters.key()) {
            return;
        }
        if !self.write_waiters.is_empty()
            && self.write_waiters.len() >= self.write_waiters.capacity()
        {
            self.write_waiters.retain(WeakWaitQueue::is_alive);
        }
        self.write_waiters.insert(waiters.downgrade());
    }

    fn unregister_write_waiter(&mut self, waiters: &WaitQueue) {
        self.write_waiters.remove(&waiters.key());
    }

    fn take_write_waiters(&mut self) -> FxHashSet<WeakWaitQueue> {
        std::mem::take(&mut self.write_waiters)
    }

    fn take_write_space_targets(&mut self, socket_type: SocketType) -> Option<WriteSpaceTargets> {
        if socket_type.is_connection_oriented() {
            self.peer().cloned().map(WriteSpaceTargets::ConnectedPeer)
        } else {
            Some(WriteSpaceTargets::DatagramWaiters(self.take_write_waiters()))
        }
    }

    /// Returns true if the receive queue contains data receivable on `socket_type`.
    ///
    /// On packet-oriented Unix sockets (`SOCK_DGRAM`, `SOCK_SEQPACKET`), a zero-length message
    /// (with or without ancillary data) is a discrete receivable message. Stream sockets remain
    /// readable only when payload bytes are queued.
    fn has_readable_messages(&self, socket_type: SocketType) -> bool {
        if socket_type == SocketType::Stream {
            !self.messages.is_empty()
        } else {
            self.messages.has_messages()
        }
    }

    /// Returns the socket that is connected to this socket, if such a peer exists. Returns
    /// ENOTCONN otherwise.
    fn peer(&self) -> Option<&SocketHandle> {
        match &self.state {
            UnixSocketState::Connected(peer) => Some(peer),
            _ => None,
        }
    }

    /// Reads the contents of this socket into `data`, returning `Ok(None)` when the queue is empty
    /// and the read half has been shut down (EOF).
    ///
    /// Will stop reading if a message with ancillary data is encountered (after the message with
    /// ancillary data has been read).
    fn read_or_eof(
        &mut self,
        data: &mut dyn OutputBuffer,
        socket_type: SocketType,
        flags: SocketMessageFlags,
    ) -> Result<Option<MessageReadInfo>, Errno> {
        // On Linux, `SOCK_SEQPACKET` reports and clears any pending socket error before
        // dequeuing buffered messages, whereas `SOCK_STREAM` drains buffered data first.
        if socket_type == SocketType::SeqPacket {
            if let Some(error_code) = self.pending_error.take() {
                return Err(Errno::new(error_code));
            }
        }
        let (mut info, has_message) = if socket_type == SocketType::Stream {
            if flags.contains(SocketMessageFlags::PEEK) {
                self.messages.peek_stream(data, self.passcred)?
            } else {
                self.messages.read_stream_with_passcred(data, self.passcred)?
            }
        } else if flags.contains(SocketMessageFlags::PEEK) {
            self.messages.peek_datagram(data)?
        } else {
            self.messages.read_datagram(data)?
        };
        if !has_message {
            if let Some(error_code) = self.pending_error.take() {
                return Err(Errno::new(error_code));
            }
            if !self.is_read_shutdown {
                return error!(EAGAIN);
            }
            return Ok(None);
        }

        if self.passcred.is_enabled() {
            let creds = info.credentials.unwrap_or_else(UnixControlData::unknown_ucred);
            info.credentials = Some(creds);
            // Allow credentials to take priority if they are enabled, so insert at 0.
            info.ancillary_data.insert(0, AncillaryData::Unix(UnixControlData::Credentials(creds)));
        } else {
            info.credentials = None;
        }

        // Security labels are only delivered if passsec is currently enabled on this socket.
        if !self.passsec {
            info.security_state = None;
        }

        Ok(Some(info))
    }

    /// Reads the contents of this socket into `data`.
    ///
    /// Will stop reading if a message with ancillary data is encountered (after the message with
    /// ancillary data has been read).
    ///
    /// # Parameters
    /// - `data`: The `OutputBuffer` to write the data to.
    ///
    /// Returns the number of bytes that were read into the buffer, and any ancillary data that was
    /// read from the socket.
    fn read(
        &mut self,
        data: &mut dyn OutputBuffer,
        socket_type: SocketType,
        flags: SocketMessageFlags,
    ) -> Result<MessageReadInfo, Errno> {
        self.read_or_eof(data, socket_type, flags).map(Option::unwrap_or_default)
    }

    fn read_and_append(
        &mut self,
        read_info: &mut MessageReadInfo,
        data: &mut dyn OutputBuffer,
        socket_type: SocketType,
        flags: SocketMessageFlags,
    ) -> Result<bool, Errno> {
        if socket_type == SocketType::Stream
            && !self.messages.can_coalesce_with(read_info, self.passcred)
        {
            return Ok(false);
        }
        let mut info = self.read(data, socket_type, flags)?;
        let bytes_read = info.bytes_read;
        read_info.append(&mut info);
        if socket_type != SocketType::Stream || bytes_read == 0 {
            return Ok(false);
        }
        Ok(self.messages.can_coalesce_with(read_info, self.passcred))
    }

    /// Writes the the contents of `InputBuffer` into this socket.
    ///
    /// # Parameters
    /// - `data`: The `InputBuffer` to read the data from.
    /// - `ancillary_data`: Any ancillary data to write to the socket. Note that the ancillary data
    ///                     will only be written if the entirety of the requested write completes.
    ///
    /// Returns the number of bytes that were written to the socket.
    fn write(
        &mut self,
        current_task: &CurrentTask,
        data: &mut dyn InputBuffer,
        address: Option<SocketAddress>,
        default_credentials: Option<ucred>,
        dgram_security: Option<security::SecurityContextToken>,
        ancillary_data: &mut Vec<AncillaryData>,
        socket: &Socket,
    ) -> Result<UnixWriteResult, Errno> {
        if matches!(self.state, UnixSocketState::Closed) {
            if !socket.socket_type.is_connection_oriented() {
                return error!(ECONNREFUSED);
            } else {
                return error!(EPIPE);
            }
        }
        if self.is_read_shutdown {
            return error!(EPIPE);
        }
        let filter = |mut message: Message| {
            message.security_state = dgram_security;
            let Some(bpf_program) = self.bpf_program.as_ref() else {
                return Some(message);
            };

            // TODO(https://fxbug.dev/385015056): Fill in SkBuf.
            let mut sk_buf = SkBuf::default();

            let mut context = EbpfRunContextImpl::<'_>::new(current_task);
            let s = bpf_program.run(&mut context, &mut sk_buf);
            if s == 0 {
                None
            } else {
                message.truncate(s as usize);
                Some(message)
            }
        };
        let messages_before = self.messages.peek_queue().len();
        let bytes_written = if socket.socket_type == SocketType::Stream {
            self.messages.write_stream_with_filter(
                data,
                address,
                default_credentials,
                ancillary_data,
                filter,
            )?
        } else {
            self.messages.write_datagram_with_filter(
                data,
                address,
                default_credentials,
                ancillary_data,
                filter,
            )?
        };
        let notify_pollin = self.messages.peek_queue().len() > messages_before;
        Ok(UnixWriteResult { bytes_written, notify_pollin })
    }
}

pub fn resolve_unix_socket_address(
    current_task: &CurrentTask,
    name: &FsStr,
) -> Result<SocketHandle, Errno> {
    if name[0] == b'\0' {
        current_task.running_state().abstract_socket_namespace.lookup(name)
    } else {
        let mut context = LookupContext::default();
        let (parent, basename) =
            current_task.lookup_parent_at(&mut context, FdNumber::AT_FDCWD, name)?;
        let name = parent.lookup_child(current_task, &mut context, basename).map_err(|errno| {
            if matches!(errno.code, EACCES | EPERM | EINTR) { errno } else { errno!(ECONNREFUSED) }
        })?;
        name.check_access(current_task, AccessCheck::for_internal(Access::WRITE))?;
        name.entry.node.bound_socket().map(|s| s.clone()).ok_or_else(|| errno!(ECONNREFUSED))
    }
}

// Packet buffer representation used for eBPF filters.
#[repr(C)]
#[derive(Default)]
pub struct SkBuf {
    pub sk_buff: __sk_buff,
}

impl Packet for &mut SkBuf {
    fn load(&self, _offset: i32, _width: DataWidth) -> Option<BpfValue> {
        // TODO(https://fxbug.dev/385015056): Implement packet access.
        None
    }
}

impl SkBuff for &'_ mut SkBuf {
    fn get_socket_uid(&self) -> Option<uid_t> {
        track_stub!(TODO("https://fxbug.dev/385015056"), "bpf_get_socket_uid");
        None
    }

    fn load_bytes_relative(
        &self,
        _base: LoadBytesBase,
        _offset: usize,
        _buf: ebpf::EbpfBufferPtr<'_>,
    ) -> i64 {
        track_stub!(TODO("https://fxbug.dev/385015056"), "bpf_load_bytes_relative");
        -1
    }
}

impl ProgramArgument for &'_ mut SkBuf {
    fn get_type() -> &'static Type {
        &*SOCKET_FILTER_SK_BUF_TYPE
    }
}

impl HasSocketCookie for &'_ mut SkBuf {
    fn get_socket_cookie(&self) -> Option<u64> {
        track_stub!(TODO("https://fxbug.dev/385015056"), "bpf_get_socket_cookie");
        None
    }
}

pub struct UnixSocketEbpfContext {}
impl BpfProgramContext for UnixSocketEbpfContext {
    type RunContext<'a> = EbpfRunContextImpl<'a>;
    type Packet<'a> = &'a mut SkBuf;
    type Map = LinkedBpfMap;
    const CBPF_CONFIG: &'static CbpfConfig = &SOCKET_FILTER_CBPF_CONFIG;
}

ebpf_api::ebpf_program_context_type!(UnixSocketEbpfContext, SocketFilterProgramContext);

type UnixSocketFilter = EbpfProgram<UnixSocketEbpfContext>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::MemoryAccessor;
    use crate::testing::{
        anon_test_file, map_memory, spawn_kernel_and_run, spawn_kernel_with_selinux_and_run,
    };
    use crate::vfs::buffers::{
        Buffer, OutputBufferCallback, PeekBufferSegmentsCallback, VecInputBuffer, VecOutputBuffer,
    };
    use crate::vfs::pseudo::simple_file::BytesFile;
    use crate::vfs::{
        CacheMode, DirEntry, DirectoryMode, FileOps, FileSystem, FileSystemOps, FileSystemOptions,
        FsNode, FsNodeInfo, FsNodeOps, FsString, NamespaceNode, PosixAcl, PosixAclEntry,
        PosixAclKind, PosixAclSetOp, PosixAclTag, UnlinkKind, WeakFsNodeHandle,
        fs_node_impl_not_dir,
    };
    use assert_matches::assert_matches;
    use starnix_types::user_buffer::UserBuffer;
    use starnix_uapi::auth::FsCred;
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::file_mode::{Access, FileMode, mode};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use test_case::test_case;

    #[::fuchsia::test]
    async fn test_socket_send_capacity() {
        spawn_kernel_and_run(async |current_task| {
            let _kernel = current_task.kernel();
            let socket = Socket::new(
                &current_task,
                SocketDomain::Unix,
                SocketType::Stream,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("Failed to create socket.");
            socket
                .bind(&current_task, SocketAddress::Unix(b"\0".into()))
                .expect("Failed to bind socket.");
            socket.listen(&current_task, 10).expect("Failed to listen.");
            let connecting_socket = Socket::new(
                &current_task,
                SocketDomain::Unix,
                SocketType::Stream,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("Failed to connect socket.");
            connecting_socket
                .ops
                .connect(&connecting_socket, &current_task, SocketPeer::Handle(socket.clone()))
                .expect("Failed to connect socket.");
            assert_eq!(Ok(FdEvents::POLLIN), socket.query_events(&current_task));
            let server_socket = socket.accept(&current_task).unwrap();

            let opt_size = std::mem::size_of::<socklen_t>();
            let user_address = map_memory(&current_task, UserAddress::default(), opt_size as u64);
            let send_capacity: socklen_t = 4 * 4096;
            current_task.write_memory(user_address, &send_capacity.to_ne_bytes()).unwrap();
            let user_buffer = UserBuffer { address: user_address, length: opt_size };
            server_socket
                .setsockopt(&current_task, SOL_SOCKET, SO_SNDBUF, user_buffer.into())
                .unwrap();

            let opt_bytes =
                server_socket.getsockopt(&current_task, SOL_SOCKET, SO_SNDBUF, 0).unwrap();
            let retrieved_capacity = socklen_t::from_ne_bytes(opt_bytes.try_into().unwrap());
            // Setting SO_SNDBUF actually sets it to double the size
            assert_eq!(2 * send_capacity, retrieved_capacity);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_datagram_socket_disconnect_af_unspec() {
        spawn_kernel_and_run(async |current_task| {
            let socket1 = Socket::new(
                &current_task,
                SocketDomain::Unix,
                SocketType::Datagram,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("Failed to create socket 1.");
            socket1
                .bind(&current_task, SocketAddress::Unix(b"\0sock1".into()))
                .expect("Failed to bind socket 1.");

            let socket2 = Socket::new(
                &current_task,
                SocketDomain::Unix,
                SocketType::Datagram,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("Failed to create socket 2.");
            socket2
                .bind(&current_task, SocketAddress::Unix(b"\0sock2".into()))
                .expect("Failed to bind socket 2.");

            // Connect socket1 to socket2.
            socket1
                .ops
                .connect(&socket1, &current_task, SocketPeer::Handle(socket2.clone()))
                .expect("Failed to connect socket1 to socket2.");

            // Disconnect socket1 using AF_UNSPEC.
            socket1
                .ops
                .connect(&socket1, &current_task, SocketPeer::Address(SocketAddress::Unspecified))
                .expect("Failed to disconnect socket1 with AF_UNSPEC.");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_bind_socket_retains_fs_node_until_close() {
        spawn_kernel_and_run(async |current_task| {
            let socket = Socket::new(
                &current_task,
                SocketDomain::Unix,
                SocketType::Stream,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("Failed to create socket.");

            let root = current_task.fs().root();
            let bound_node = root
                .bind_socket(
                    &current_task,
                    "test_sock".into(),
                    socket.clone(),
                    SocketAddress::Unix("test_sock".into()),
                    mode!(IFSOCK, 0o777),
                )
                .expect("Failed to bind socket to node.");
            let weak_fs_node = Arc::downgrade(&bound_node.entry.node);
            std::mem::drop(bound_node);

            // Unlink the directory entry so that `TmpFs`'s permanent `DirEntryCache` drops its
            // reference to the `DirEntry` and `FsNode`, simulating `DirEntryCache::Lru` eviction on
            // cached filesystems (such as `RemoteFs`).
            root.unlink(
                &current_task,
                "test_sock".into(),
                UnlinkKind::NonDirectory,
                DirectoryMode::AllowAny,
            )
            .expect("Failed to unlink socket.");
            current_task.trigger_delayed_releaser();

            // While the socket remains open, it must retain the bound `FsNode` and its
            // `bound_socket` association.
            let fs_node =
                weak_fs_node.upgrade().expect("FsNode should remain alive while socket is open");
            assert!(fs_node.bound_socket().is_some());
            std::mem::drop(fs_node);

            // Closing the socket must release its reference to the `FsNode`, breaking the
            // `Socket` <-> `FsNode` reference cycle so both can be freed.
            let weak_socket = Arc::downgrade(&socket);
            socket.close(&current_task);
            std::mem::drop(socket);
            current_task.trigger_delayed_releaser();

            assert!(weak_fs_node.upgrade().is_none());
            assert!(weak_socket.upgrade().is_none());
        })
        .await;
    }

    fn new_unix_stream_socket(current_task: &CurrentTask) -> SocketHandle {
        Socket::new(
            current_task,
            SocketDomain::Unix,
            SocketType::Stream,
            SocketProtocol::default(),
            /* kernel_private = */ false,
        )
        .expect("Failed to create UNIX stream socket.")
    }

    #[::fuchsia::test]
    async fn test_set_bound_socket_duplicate_returns_eaddrinuse() {
        spawn_kernel_and_run(async |current_task| {
            let socket1 = new_unix_stream_socket(&current_task);
            let socket2 = new_unix_stream_socket(&current_task);

            let root = current_task.fs().root();
            let bound_node = root
                .bind_socket(
                    &current_task,
                    "dup_set_bound_sock".into(),
                    socket1.clone(),
                    SocketAddress::Unix("dup_set_bound_sock".into()),
                    mode!(IFSOCK, 0o777),
                )
                .expect("Failed to bind socket1.");

            assert_eq!(bound_node.entry.node.set_bound_socket(socket2.clone()), error!(EADDRINUSE));
            let bound = bound_node.entry.node.bound_socket().expect("node should stay bound");
            assert!(Arc::ptr_eq(bound, &socket1));

            socket1.close(&current_task);
            socket2.close(&current_task);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_bind_reservation_duplicate_leaves_socket_unbound() {
        spawn_kernel_and_run(async |current_task| {
            let socket1 = new_unix_stream_socket(&current_task);
            let socket2 = new_unix_stream_socket(&current_task);

            let root = current_task.fs().root();
            let bound_node1 = root
                .bind_socket(
                    &current_task,
                    "dup_bind_sock1".into(),
                    socket1.clone(),
                    SocketAddress::Unix("dup_bind_sock1".into()),
                    mode!(IFSOCK, 0o777),
                )
                .expect("Failed to bind socket1.");

            let unix_socket2 = socket2.downcast_socket::<UnixSocket>().expect("unix socket2");
            assert_eq!(
                unix_socket2
                    .reserve_bind(&socket2)
                    .expect("socket2 reserve should succeed")
                    .bind_to_node(
                        SocketAddress::Unix("dup_bind_sock2".into()),
                        &bound_node1.entry.node
                    ),
                error!(EADDRINUSE)
            );
            {
                let inner2 = unix_socket2.lock();
                assert!(inner2.address.is_unbound());
                assert!(inner2.fs_node.is_none());
            }
            assert!(Arc::ptr_eq(
                bound_node1.entry.node.bound_socket().expect("node1 should remain bound"),
                &socket1,
            ));

            // Reserving an already-bound socket must fail with EINVAL before touching the node.
            let unix_socket1 = socket1.downcast_socket::<UnixSocket>().expect("unix socket1");
            assert_eq!(unix_socket1.reserve_bind(&socket1).err(), Some(errno!(EINVAL)));

            // Because `socket2` remained unbound after the failed bind, binding it to a distinct
            // node succeeds.
            let bound_node2 = root
                .bind_socket(
                    &current_task,
                    "dup_bind_sock2".into(),
                    socket2.clone(),
                    SocketAddress::Unix("dup_bind_sock2".into()),
                    mode!(IFSOCK, 0o777),
                )
                .expect("Failed to bind socket2 to a distinct path.");
            assert!(Arc::ptr_eq(
                bound_node2.entry.node.bound_socket().expect("node2 should be bound"),
                &socket2,
            ));

            socket1.close(&current_task);
            socket2.close(&current_task);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_namespace_bind_socket_reused_node_returns_eaddrinuse_without_unlink() {
        struct ReusingSocketFs;
        impl FileSystemOps for ReusingSocketFs {
            fn statfs(
                &self,
                _fs: &FileSystem,
                _current_task: &CurrentTask,
            ) -> Result<starnix_uapi::statfs, Errno> {
                Ok(Default::default())
            }

            fn name(&self) -> &'static FsStr {
                "reusing_socket_fs".into()
            }

            fn uses_external_node_ids(&self) -> bool {
                true
            }

            fn supports_posix_acl(&self) -> bool {
                true
            }
        }

        struct DummySocketNode {
            set_posix_acl_count: Arc<AtomicUsize>,
        }
        impl FsNodeOps for DummySocketNode {
            fs_node_impl_not_dir!();

            fn create_file_ops(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _flags: OpenFlags,
            ) -> Result<Box<dyn FileOps>, Errno> {
                error!(ENXIO)
            }

            fn set_posix_acl(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _kind: PosixAclKind,
                _op: PosixAclSetOp,
            ) -> Result<(), Errno> {
                self.set_posix_acl_count.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        struct ReusingSocketDirNode {
            reused_node: OnceLock<WeakFsNodeHandle>,
            unlink_count: Arc<AtomicUsize>,
            set_posix_acl_count: Arc<AtomicUsize>,
            default_acl: Arc<PosixAcl>,
        }

        impl FsNodeOps for ReusingSocketDirNode {
            fn create_file_ops(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _flags: OpenFlags,
            ) -> Result<Box<dyn FileOps>, Errno> {
                error!(ENOSYS)
            }

            fn get_posix_acl(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                kind: PosixAclKind,
            ) -> Result<Option<Arc<PosixAcl>>, Errno> {
                Ok((kind == PosixAclKind::Default).then(|| self.default_acl.clone()))
            }

            fn mknod(
                &self,
                node: &FsNode,
                _current_task: &CurrentTask,
                _name: &FsStr,
                mode: FileMode,
                _dev: DeviceId,
                owner: FsCred,
            ) -> Result<FsNodeHandle, Errno> {
                if let Some(existing) = self.reused_node.get().and_then(|weak| weak.upgrade()) {
                    return Ok(existing);
                }
                let child = node.fs().create_node(
                    2,
                    DummySocketNode { set_posix_acl_count: self.set_posix_acl_count.clone() },
                    FsNodeInfo::new(mode, owner),
                );
                let _ = self.reused_node.set(Arc::downgrade(&child));
                Ok(child)
            }

            fn mkdir(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _name: &FsStr,
                _mode: FileMode,
                _owner: FsCred,
            ) -> Result<FsNodeHandle, Errno> {
                error!(ENOSYS)
            }

            fn create_symlink(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _name: &FsStr,
                _target: &FsStr,
                _owner: FsCred,
            ) -> Result<FsNodeHandle, Errno> {
                error!(ENOSYS)
            }

            fn unlink(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _name: &FsStr,
                _child: &FsNodeHandle,
            ) -> Result<(), Errno> {
                self.unlink_count.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        spawn_kernel_and_run(async |current_task| {
            let unlink_count = Arc::new(AtomicUsize::new(0));
            let set_posix_acl_count = Arc::new(AtomicUsize::new(0));
            let default_acl = Arc::new(
                PosixAcl::new(vec![
                    PosixAclEntry { tag: PosixAclTag::UserObj, perm: Access::READ | Access::WRITE },
                    PosixAclEntry { tag: PosixAclTag::User(1000), perm: Access::READ },
                    PosixAclEntry {
                        tag: PosixAclTag::GroupObj,
                        perm: Access::READ | Access::WRITE,
                    },
                    PosixAclEntry { tag: PosixAclTag::Mask, perm: Access::READ | Access::WRITE },
                    PosixAclEntry { tag: PosixAclTag::Other, perm: Access::EXIST },
                ])
                .expect("valid default ACL"),
            );
            let fs = FileSystem::new(
                current_task.kernel(),
                CacheMode::Uncached,
                ReusingSocketFs,
                FileSystemOptions::default(),
            )
            .expect("create reusing socket fs");
            let root_node = fs.create_node(
                1,
                ReusingSocketDirNode {
                    reused_node: OnceLock::new(),
                    unlink_count: unlink_count.clone(),
                    set_posix_acl_count: set_posix_acl_count.clone(),
                    default_acl,
                },
                FsNodeInfo::new(mode!(IFDIR, 0o777), FsCred::root()),
            );
            let root_dir = NamespaceNode::new_anonymous(DirEntry::new(root_node, None, "".into()));

            let socket1 = new_unix_stream_socket(&current_task);
            let socket2 = new_unix_stream_socket(&current_task);

            let bound1 = root_dir
                .bind_socket(
                    &current_task,
                    "sock1".into(),
                    socket1.clone(),
                    SocketAddress::Unix("sock1".into()),
                    mode!(IFSOCK, 0o777),
                )
                .expect("First bind should succeed.");
            assert_eq!(set_posix_acl_count.load(Ordering::SeqCst), 1);

            let err = root_dir
                .bind_socket(
                    &current_task,
                    "sock2".into(),
                    socket2.clone(),
                    SocketAddress::Unix("sock2".into()),
                    mode!(IFSOCK, 0o777),
                )
                .expect_err("Second bind on reused node must fail");
            assert_eq!(err, errno!(EADDRINUSE));
            assert_eq!(unlink_count.load(Ordering::SeqCst), 0);
            assert_eq!(set_posix_acl_count.load(Ordering::SeqCst), 1);
            assert!(Arc::ptr_eq(
                bound1.entry.node.bound_socket().expect("first socket must stay bound"),
                &socket1,
            ));

            let unix_socket2 = socket2.downcast_socket::<UnixSocket>().expect("unix socket2");
            {
                let inner2 = unix_socket2.lock();
                assert!(inner2.address.is_unbound());
                assert!(inner2.fs_node.is_none());
            }

            socket1.close(&current_task);
            socket2.close(&current_task);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_unix_socket_bind_reservation_blocks_concurrent_binds_and_releases_on_drop() {
        spawn_kernel_and_run(async |current_task| {
            let socket = new_unix_stream_socket(&current_task);
            let unix_socket = socket.downcast_socket::<UnixSocket>().expect("unix socket");

            let reservation =
                unix_socket.reserve_bind(&socket).expect("initial reserve should succeed");
            assert_eq!(unix_socket.reserve_bind(&socket).err(), Some(errno!(EINVAL)));
            assert_eq!(
                socket.bind(&current_task, SocketAddress::Unix(b"\0reserved_race".into())),
                error!(EINVAL)
            );

            // Dropping the uncommitted reservation resets `Binding` back to `Unbound` so binding
            // can proceed.
            std::mem::drop(reservation);
            assert_eq!(
                socket.bind(&current_task, SocketAddress::Unix(b"\0reserved_ok".into())),
                Ok(())
            );
            assert_eq!(unix_socket.reserve_bind(&socket).err(), Some(errno!(EINVAL)));

            socket.close(&current_task);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_datagram_passsec_deferred_resolution_and_peek() {
        spawn_kernel_with_selinux_and_run(async |current_task, security_server| {
            let policy_bytes = include_bytes!(
                "../../../../lib/selinux/testdata/micro_policies/hooks_tests_policy"
            )
            .to_vec();
            security_server.set_enforcing(false);
            security::selinuxfs_load_policy(current_task, policy_bytes).expect("load policy");

            let (sender_file, receiver_file) = UnixSocket::new_pair(
                current_task,
                SocketDomain::Unix,
                SocketType::Datagram,
                OpenFlags::RDWR,
            )
            .expect("new_pair");
            let sender = Socket::get_from_file(&sender_file).expect("sender socket");
            let receiver = Socket::get_from_file(&receiver_file).expect("receiver socket");

            let expected_token = security::socket_getpeersec_dgram(current_task, sender)
                .expect("expected security token");
            let expected_context: FsString =
                security::security_token_to_context_with_nul(current_task, expected_token)
                    .expect("expected security context")
                    .into();
            assert!(!expected_context.is_empty());

            // When `SO_PASSSEC` is disabled, no `SCM_SECURITY` ancillary data is delivered.
            let mut input = VecInputBuffer::new(b"first");
            assert_eq!(
                sender.write(current_task, &mut input, &mut None, &mut Vec::new()).expect("write"),
                5
            );
            let mut out = VecOutputBuffer::new(16);
            let info =
                receiver.read(current_task, &mut out, SocketMessageFlags::empty()).expect("read");
            assert_eq!(info.bytes_read, 5);
            assert!(info.security_state.is_none());
            assert!(info.ancillary_data.is_empty());

            // Write a datagram before `SO_PASSSEC` is enabled, then enable `SO_PASSSEC` and verify
            // both `MSG_PEEK` and consuming `read` materialize `SCM_SECURITY`.
            let mut input = VecInputBuffer::new(b"second");
            assert_eq!(
                sender.write(current_task, &mut input, &mut None, &mut Vec::new()).expect("write"),
                6
            );
            downcast_socket_to_unix(receiver).set_passsec(true);

            let mut peek_out = VecOutputBuffer::new(16);
            let peek_info = receiver
                .read(current_task, &mut peek_out, SocketMessageFlags::PEEK)
                .expect("peek read");
            assert_eq!(peek_info.bytes_read, 6);
            assert_eq!(
                peek_info.ancillary_data,
                vec![AncillaryData::Unix(UnixControlData::Security(expected_context.clone()))]
            );

            let mut read_out = VecOutputBuffer::new(16);
            let read_info = receiver
                .read(current_task, &mut read_out, SocketMessageFlags::empty())
                .expect("consuming read");
            assert_eq!(read_info.bytes_read, 6);
            assert_eq!(
                read_info.ancillary_data,
                vec![AncillaryData::Unix(UnixControlData::Security(expected_context))]
            );
        })
        .await;
    }

    fn create_dgram_socket(current_task: &CurrentTask) -> SocketHandle {
        Socket::new(
            current_task,
            SocketDomain::Unix,
            SocketType::Datagram,
            SocketProtocol::default(),
            /* kernel_private = */ false,
        )
        .expect("create datagram socket")
    }

    fn create_dgram_socket_with_capacity(
        current_task: &CurrentTask,
        capacity: usize,
    ) -> SocketHandle {
        let socket = create_dgram_socket(current_task);
        downcast_socket_to_unix(&socket).set_messages_capacity(SocketType::Datagram, capacity);
        socket
    }

    #[::fuchsia::test]
    async fn test_datagram_many_to_one_pollout_wakeup_on_drain() {
        spawn_kernel_and_run(async |current_task| {
            let server = create_dgram_socket_with_capacity(current_task, SOCK_MIN_SNDBUF);
            server
                .bind(current_task, SocketAddress::Unix(b"\0dgram_drain_srv".into()))
                .expect("bind server");

            let client1 = create_dgram_socket(current_task);
            client1
                .ops
                .connect(&client1, current_task, SocketPeer::Handle(server.clone()))
                .expect("connect client1");

            let client2 = create_dgram_socket(current_task);
            client2
                .ops
                .connect(&client2, current_task, SocketPeer::Handle(server.clone()))
                .expect("connect client2");

            // Fill server's message queue completely using 512-byte datagrams.
            let chunk = vec![b'a'; 512];
            let mut written_count = 0;
            loop {
                let mut input = VecInputBuffer::new(&chunk);
                match client1.write(current_task, &mut input, &mut None, &mut Vec::new()) {
                    Ok(n) => {
                        assert_eq!(n, chunk.len());
                        written_count += 1;
                    }
                    Err(e) if e == EAGAIN => break,
                    Err(e) => panic!("unexpected write error: {e:?}"),
                }
            }
            assert_eq!(written_count, SOCK_MIN_SNDBUF / chunk.len());

            // Neither connected client should report POLLOUT while server's queue is full.
            assert!(!client1.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));
            assert!(!client2.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));

            let waiter1 = Waiter::new();
            let waiter2 = Waiter::new();
            client1.wait_async(current_task, &waiter1, FdEvents::POLLOUT, EventHandler::None);
            client2.wait_async(current_task, &waiter2, FdEvents::POLLWRNORM, EventHandler::None);

            // MSG_PEEK does not free queue space and must not spuriously wake POLLOUT waiters.
            let mut peek_buf = VecOutputBuffer::new(chunk.len());
            let peek_info = server
                .read(current_task, &mut peek_buf, SocketMessageFlags::PEEK)
                .expect("peek read");
            assert_eq!(peek_info.bytes_read, chunk.len());
            assert_eq!(
                waiter1.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );
            assert_eq!(
                waiter2.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );

            // Draining a datagram (even with a 0-byte output buffer) frees queue space and wakes
            // both connected senders (including POLLWRNORM-only waiters).
            let mut empty_out = VecOutputBuffer::new(0);
            let read_info = server
                .read(current_task, &mut empty_out, SocketMessageFlags::empty())
                .expect("consuming read");
            assert_eq!(read_info.message_length, chunk.len());

            assert_eq!(waiter1.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));
            assert_eq!(waiter2.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));
            assert!(client1.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));
            assert!(client2.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_datagram_many_to_one_pollout_wakeup_on_close() {
        spawn_kernel_and_run(async |current_task| {
            let server = create_dgram_socket_with_capacity(current_task, SOCK_MIN_SNDBUF);
            server
                .bind(current_task, SocketAddress::Unix(b"\0dgram_close_srv".into()))
                .expect("bind server");

            let client = create_dgram_socket(current_task);
            client
                .ops
                .connect(&client, current_task, SocketPeer::Handle(server.clone()))
                .expect("connect client");

            let chunk = vec![b'b'; SOCK_MIN_SNDBUF];
            let mut input = VecInputBuffer::new(&chunk);
            assert_eq!(
                client.write(current_task, &mut input, &mut None, &mut Vec::new()).unwrap(),
                SOCK_MIN_SNDBUF
            );
            assert!(!client.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));

            let pollout_waiter = Waiter::new();
            let pollin_hup_waiter = Waiter::new();
            client.wait_async(current_task, &pollout_waiter, FdEvents::POLLOUT, EventHandler::None);
            client.wait_async(
                current_task,
                &pollin_hup_waiter,
                FdEvents::POLLIN | FdEvents::POLLHUP,
                EventHandler::None,
            );

            server.close(current_task);

            assert_eq!(pollout_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));
            assert_eq!(
                pollin_hup_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );
            assert_eq!(client.query_events(current_task).unwrap(), FdEvents::POLLOUT);

            // First write reports ECONNREFUSED and disconnects; second write reports ENOTCONN.
            let mut input = VecInputBuffer::new(b"x");
            assert_eq!(
                client.write(current_task, &mut input, &mut None, &mut Vec::new()),
                error!(ECONNREFUSED)
            );
            let mut input = VecInputBuffer::new(b"x");
            assert_eq!(
                client.write(current_task, &mut input, &mut None, &mut Vec::new()),
                error!(ENOTCONN)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_datagram_unconnected_sendto_wakeup_and_waiter_cleanup() {
        spawn_kernel_and_run(async |current_task| {
            let server = create_dgram_socket_with_capacity(current_task, SOCK_MIN_SNDBUF);
            let addr_name: FsString = b"\0dgram_unconnected_srv".into();
            current_task
                .running_state()
                .abstract_socket_namespace
                .bind(current_task, addr_name.clone(), &server)
                .expect("bind abstract server");
            let dest_addr = SocketAddress::Unix(addr_name);

            let client = create_dgram_socket(current_task);

            // Fill server's queue via unconnected sendto.
            let chunk = vec![b'c'; SOCK_MIN_SNDBUF];
            let mut input = VecInputBuffer::new(&chunk);
            assert_eq!(
                client
                    .write(current_task, &mut input, &mut Some(dest_addr.clone()), &mut Vec::new())
                    .unwrap(),
                SOCK_MIN_SNDBUF
            );

            // Unconnected datagram socket still reports POLLOUT for poll().
            assert_eq!(client.query_events(current_task).unwrap(), FdEvents::POLLOUT);

            // Non-blocking sendto (waiter = None, e.g. MSG_DONTWAIT/O_NONBLOCK) must not register
            // any waiter on server even when client has an active waiter on self.waiters.
            let poll_waiter = Waiter::new();
            client.wait_async(current_task, &poll_waiter, FdEvents::POLLIN, EventHandler::None);
            let mut input = VecInputBuffer::new(b"nb");
            assert_eq!(
                client.write(
                    current_task,
                    &mut input,
                    &mut Some(dest_addr.clone()),
                    &mut Vec::new(),
                ),
                error!(EAGAIN)
            );
            assert!(downcast_socket_to_unix(&server).lock().write_waiters.is_empty());
            assert!(
                downcast_socket_to_unix(&server).peer_write_waiters.as_ref().unwrap().is_empty()
            );

            // Blocking sendto passes Some(BlockingOpWaiter) and registers on
            // server.peer_write_waiters rather than sharing client.waiters / server.write_waiters.
            let sendto_waiter = Waiter::new();
            let mut sendto_canceler = None;
            let mut input = VecInputBuffer::new(b"hi");
            assert_eq!(
                client.ops.write_with_waiter(
                    &client,
                    current_task,
                    &mut input,
                    &mut Some(dest_addr.clone()),
                    &mut Vec::new(),
                    Some(BlockingOpWaiter::new(&sendto_waiter, &mut sendto_canceler)),
                ),
                error!(EAGAIN)
            );
            assert!(sendto_canceler.is_some());
            assert!(downcast_socket_to_unix(&server).lock().write_waiters.is_empty());
            assert!(
                !downcast_socket_to_unix(&server).peer_write_waiters.as_ref().unwrap().is_empty()
            );
            assert_eq!(
                sendto_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );

            // Draining server wakes the blocked sendto waiter so it can retry.
            let mut out = VecOutputBuffer::new(SOCK_MIN_SNDBUF);
            server.read(current_task, &mut out, SocketMessageFlags::empty()).expect("read");
            assert_eq!(sendto_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));
            sendto_canceler.take().unwrap().cancel();
            let mut input = VecInputBuffer::new(b"hi");
            assert_eq!(
                client
                    .write(current_task, &mut input, &mut Some(dest_addr.clone()), &mut Vec::new())
                    .unwrap(),
                2
            );

            // Refill server and verify Waiter::drop cleans up timed-out or interrupted sendto
            // waiters from server.peer_write_waiters automatically.
            let mut out = VecOutputBuffer::new(2);
            server.read(current_task, &mut out, SocketMessageFlags::empty()).expect("drain");
            let mut input = VecInputBuffer::new(&chunk);
            assert_eq!(
                client
                    .write(current_task, &mut input, &mut Some(dest_addr.clone()), &mut Vec::new())
                    .unwrap(),
                SOCK_MIN_SNDBUF
            );
            {
                let dropped_waiter = Waiter::new();
                let mut dropped_canceler = None;
                let mut inp = VecInputBuffer::new(b"t");
                assert_eq!(
                    client.ops.write_with_waiter(
                        &client,
                        current_task,
                        &mut inp,
                        &mut Some(dest_addr.clone()),
                        &mut Vec::new(),
                        Some(BlockingOpWaiter::new(&dropped_waiter, &mut dropped_canceler)),
                    ),
                    error!(EAGAIN)
                );
                assert!(dropped_canceler.is_some());
                assert!(
                    !downcast_socket_to_unix(&server)
                        .peer_write_waiters
                        .as_ref()
                        .unwrap()
                        .is_empty()
                );
            }
            assert!(
                downcast_socket_to_unix(&server).peer_write_waiters.as_ref().unwrap().is_empty()
            );

            // Closing a connected client removes its write_waiters entry from server.
            let connected = create_dgram_socket(current_task);
            connected
                .ops
                .connect(&connected, current_task, SocketPeer::Handle(server.clone()))
                .expect("connect");
            let connected_waiter = Waiter::new();
            connected.wait_async(
                current_task,
                &connected_waiter,
                FdEvents::POLLOUT,
                EventHandler::None,
            );
            assert_eq!(downcast_socket_to_unix(&server).lock().write_waiters.len(), 1);
            connected.close(current_task);
            assert!(downcast_socket_to_unix(&server).lock().write_waiters.is_empty());

            // Dead weak entries in write_waiters from dropped connected sockets are pruned before
            // capacity growth.
            for _ in 0..64 {
                let ephemeral = create_dgram_socket(current_task);
                ephemeral
                    .ops
                    .connect(&ephemeral, current_task, SocketPeer::Handle(server.clone()))
                    .expect("connect ephemeral");
                let w = Waiter::new();
                ephemeral.wait_async(current_task, &w, FdEvents::POLLOUT, EventHandler::None);
            }
            assert!(
                downcast_socket_to_unix(&server).lock().write_waiters.len() <= 8,
                "dead write_waiters should be pruned instead of growing unboundedly"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_datagram_cross_target_sendto_does_not_wake_pollout() {
        spawn_kernel_and_run(async |current_task| {
            let server1 = create_dgram_socket_with_capacity(current_task, SOCK_MIN_SNDBUF);
            let server2 = create_dgram_socket_with_capacity(current_task, SOCK_MIN_SNDBUF);
            let addr1_name: FsString = b"\0dgram_cross_srv1".into();
            let addr2_name: FsString = b"\0dgram_cross_srv2".into();
            current_task
                .running_state()
                .abstract_socket_namespace
                .bind(current_task, addr1_name.clone(), &server1)
                .expect("bind server1");
            current_task
                .running_state()
                .abstract_socket_namespace
                .bind(current_task, addr2_name.clone(), &server2)
                .expect("bind server2");
            let addr1 = SocketAddress::Unix(addr1_name);
            let addr2 = SocketAddress::Unix(addr2_name);

            let fill_server = |addr: &SocketAddress| {
                let filler = create_dgram_socket(current_task);
                let chunk = vec![b'x'; SOCK_MIN_SNDBUF];
                let mut input = VecInputBuffer::new(&chunk);
                assert_eq!(
                    filler
                        .write(current_task, &mut input, &mut Some(addr.clone()), &mut Vec::new())
                        .unwrap(),
                    SOCK_MIN_SNDBUF
                );
            };
            fill_server(&addr1);
            fill_server(&addr2);

            // Case 1: Connected client polling POLLOUT on full server1 performs cross-target
            // sendto(server2) (both non-blocking and blocking). Draining server2 must wake only the
            // blocking sendto waiter, never client's POLLOUT waiter while server1 is still full.
            let client = create_dgram_socket(current_task);
            client
                .ops
                .connect(&client, current_task, SocketPeer::Handle(server1.clone()))
                .expect("connect server1");
            let pollout_waiter = Waiter::new();
            client.wait_async(current_task, &pollout_waiter, FdEvents::POLLOUT, EventHandler::None);

            // Non-blocking cross-target sendto to full server2.
            let mut inp = VecInputBuffer::new(b"1");
            assert_eq!(
                client.write(current_task, &mut inp, &mut Some(addr2.clone()), &mut Vec::new()),
                error!(EAGAIN)
            );
            // Blocking cross-target sendto to full server2.
            let sendto_waiter = Waiter::new();
            let mut sendto_canceler = None;
            let mut inp = VecInputBuffer::new(b"2");
            assert_eq!(
                client.ops.write_with_waiter(
                    &client,
                    current_task,
                    &mut inp,
                    &mut Some(addr2.clone()),
                    &mut Vec::new(),
                    Some(BlockingOpWaiter::new(&sendto_waiter, &mut sendto_canceler)),
                ),
                error!(EAGAIN)
            );
            assert!(sendto_canceler.is_some());

            let mut out = VecOutputBuffer::new(SOCK_MIN_SNDBUF);
            server2.read(current_task, &mut out, SocketMessageFlags::empty()).expect("drain s2");
            assert_eq!(sendto_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));
            sendto_canceler.take().unwrap().cancel();
            assert_eq!(
                pollout_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );
            assert!(!client.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));

            let mut out = VecOutputBuffer::new(SOCK_MIN_SNDBUF);
            server1.read(current_task, &mut out, SocketMessageFlags::empty()).expect("drain s1");
            assert_eq!(pollout_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));

            // Case 2: Unconnected client with an active POLLIN waiter hits EAGAIN on sendto(server1)
            // (both non-blocking and a timed-out/interrupted blocking waiter), then connects to full
            // server2 and waits on POLLOUT. Draining server1 must not wake client's POLLOUT waiter.
            fill_server(&addr1);
            fill_server(&addr2);
            let client2 = create_dgram_socket(current_task);
            let pollin_waiter = Waiter::new();
            client2.wait_async(current_task, &pollin_waiter, FdEvents::POLLIN, EventHandler::None);
            let mut inp = VecInputBuffer::new(b"3");
            assert_eq!(
                client2.write(current_task, &mut inp, &mut Some(addr1.clone()), &mut Vec::new()),
                error!(EAGAIN)
            );
            {
                let aborted_waiter = Waiter::new();
                let mut aborted_canceler = None;
                let mut inp = VecInputBuffer::new(b"4");
                assert_eq!(
                    client2.ops.write_with_waiter(
                        &client2,
                        current_task,
                        &mut inp,
                        &mut Some(addr1.clone()),
                        &mut Vec::new(),
                        Some(BlockingOpWaiter::new(&aborted_waiter, &mut aborted_canceler)),
                    ),
                    error!(EAGAIN)
                );
                assert!(aborted_canceler.is_some());
            }

            client2
                .ops
                .connect(&client2, current_task, SocketPeer::Handle(server2.clone()))
                .expect("connect server2");
            let pollout_waiter2 = Waiter::new();
            client2.wait_async(
                current_task,
                &pollout_waiter2,
                FdEvents::POLLOUT,
                EventHandler::None,
            );

            let mut out = VecOutputBuffer::new(SOCK_MIN_SNDBUF);
            server1.read(current_task, &mut out, SocketMessageFlags::empty()).expect("drain s1");
            assert_eq!(
                pollout_waiter2.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );
            assert!(!client2.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));

            let mut out = VecOutputBuffer::new(SOCK_MIN_SNDBUF);
            server2.read(current_task, &mut out, SocketMessageFlags::empty()).expect("drain s2");
            assert_eq!(
                pollout_waiter2.wait_until(current_task, zx::MonotonicInstant::ZERO),
                Ok(())
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_datagram_reconnect_and_disconnect_pollout() {
        spawn_kernel_and_run(async |current_task| {
            let fill_server = |s: &SocketHandle| {
                let filler = create_dgram_socket(current_task);
                filler
                    .ops
                    .connect(&filler, current_task, SocketPeer::Handle(s.clone()))
                    .expect("connect filler");
                let chunk = vec![b'd'; SOCK_MIN_SNDBUF];
                let mut input = VecInputBuffer::new(&chunk);
                assert_eq!(
                    filler.write(current_task, &mut input, &mut None, &mut Vec::new()).unwrap(),
                    SOCK_MIN_SNDBUF
                );
            };

            let server1 = create_dgram_socket_with_capacity(current_task, SOCK_MIN_SNDBUF);
            let server2 = create_dgram_socket_with_capacity(current_task, SOCK_MIN_SNDBUF);
            let server3 = create_dgram_socket_with_capacity(current_task, SOCK_MIN_SNDBUF);
            fill_server(&server1);
            fill_server(&server3);

            let client = create_dgram_socket(current_task);
            client
                .ops
                .connect(&client, current_task, SocketPeer::Handle(server1.clone()))
                .expect("connect server1");

            // Wait on full server1, then reconnect to full server3: should move registration
            // without a spurious wakeup, then wake when server3 drains.
            let waiter = Waiter::new();
            client.wait_async(current_task, &waiter, FdEvents::POLLOUT, EventHandler::None);
            client
                .ops
                .connect(&client, current_task, SocketPeer::Handle(server3.clone()))
                .expect("reconnect server3");
            assert!(downcast_socket_to_unix(&server1).lock().write_waiters.is_empty());
            assert_eq!(downcast_socket_to_unix(&server3).lock().write_waiters.len(), 1);
            assert_eq!(
                waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );

            let mut out = VecOutputBuffer::new(SOCK_MIN_SNDBUF);
            server3
                .read(current_task, &mut out, SocketMessageFlags::empty())
                .expect("read server3");
            assert_eq!(waiter.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));

            // Re-fill server3, wait on POLLOUT, then reconnect to non-full server2 -> wakes.
            fill_server(&server3);
            let waiter2 = Waiter::new();
            client.wait_async(current_task, &waiter2, FdEvents::POLLOUT, EventHandler::None);
            client
                .ops
                .connect(&client, current_task, SocketPeer::Handle(server2.clone()))
                .expect("reconnect server2");
            assert!(downcast_socket_to_unix(&server3).lock().write_waiters.is_empty());
            assert_eq!(waiter2.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));

            // Reconnect to full server3, wait on POLLOUT, then disconnect with AF_UNSPEC -> wakes.
            client
                .ops
                .connect(&client, current_task, SocketPeer::Handle(server3.clone()))
                .expect("reconnect server3");
            let waiter3 = Waiter::new();
            client.wait_async(current_task, &waiter3, FdEvents::POLLOUT, EventHandler::None);
            client
                .ops
                .connect(&client, current_task, SocketPeer::Address(SocketAddress::Unspecified))
                .expect("disconnect");
            assert!(downcast_socket_to_unix(&server3).lock().write_waiters.is_empty());
            assert_eq!(waiter3.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));

            // Calling AF_UNSPEC while already disconnected must not fire a spurious POLLOUT edge.
            let disconnected_waiter = Waiter::new();
            client.wait_async(
                current_task,
                &disconnected_waiter,
                FdEvents::POLLOUT,
                EventHandler::None,
            );
            client
                .ops
                .connect(&client, current_task, SocketPeer::Address(SocketAddress::Unspecified))
                .expect("disconnect while already disconnected");
            assert_eq!(
                disconnected_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );

            // Connecting a disconnected datagram socket to an already-writable peer must not fire
            // a spurious POLLOUT edge, yet must register so a subsequent fill-then-drain wakes.
            client
                .ops
                .connect(&client, current_task, SocketPeer::Handle(server2.clone()))
                .expect("connect disconnected client to writable server2");
            assert_eq!(
                disconnected_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );
            assert_eq!(downcast_socket_to_unix(&server2).lock().write_waiters.len(), 1);
            fill_server(&server2);
            let mut out = VecOutputBuffer::new(SOCK_MIN_SNDBUF);
            server2
                .read(current_task, &mut out, SocketMessageFlags::empty())
                .expect("drain server2");
            assert_eq!(
                disconnected_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
                Ok(())
            );
            client
                .ops
                .connect(&client, current_task, SocketPeer::Address(SocketAddress::Unspecified))
                .expect("disconnect from server2");

            // Self-connected datagram socket must not deadlock ordered_lock across connect,
            // wait_async, drain, reconnect, and disconnect.
            downcast_socket_to_unix(&client)
                .set_messages_capacity(SocketType::Datagram, SOCK_MIN_SNDBUF);
            client
                .ops
                .connect(&client, current_task, SocketPeer::Handle(client.clone()))
                .expect("self connect");
            let chunk = vec![b's'; SOCK_MIN_SNDBUF];
            let mut input = VecInputBuffer::new(&chunk);
            assert_eq!(
                client.write(current_task, &mut input, &mut None, &mut Vec::new()).unwrap(),
                SOCK_MIN_SNDBUF
            );
            assert!(!client.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));
            let self_waiter = Waiter::new();
            client.wait_async(current_task, &self_waiter, FdEvents::POLLOUT, EventHandler::None);
            let mut out = VecOutputBuffer::new(SOCK_MIN_SNDBUF);
            client.read(current_task, &mut out, SocketMessageFlags::empty()).expect("self read");
            assert_eq!(self_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));
            client
                .ops
                .connect(&client, current_task, SocketPeer::Address(SocketAddress::Unspecified))
                .expect("self disconnect");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_datagram_set_capacity_pollout_wakeup() {
        spawn_kernel_and_run(async |current_task| {
            let server = create_dgram_socket_with_capacity(current_task, SOCK_MIN_SNDBUF);
            let client = create_dgram_socket(current_task);
            client
                .ops
                .connect(&client, current_task, SocketPeer::Handle(server.clone()))
                .expect("connect client");

            let chunk = vec![b'c'; SOCK_MIN_SNDBUF];
            let mut input = VecInputBuffer::new(&chunk);
            assert_eq!(
                client.write(current_task, &mut input, &mut None, &mut Vec::new()).unwrap(),
                SOCK_MIN_SNDBUF
            );
            assert!(!client.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));

            let waiter = Waiter::new();
            client.wait_async(current_task, &waiter, FdEvents::POLLOUT, EventHandler::None);

            // Setting SO_RCVBUF (same, smaller, or larger) only records receive_capacity without
            // mutating messages.capacity() or waking POLLOUT waiters.
            let same_rcvbuf = ((SOCK_MIN_SNDBUF / 2) as socklen_t).to_ne_bytes().to_vec();
            server
                .setsockopt(current_task, SOL_SOCKET, SO_RCVBUF, same_rcvbuf.into())
                .expect("setsockopt SO_RCVBUF same");
            let smaller_rcvbuf = ((SOCK_MIN_RCVBUF / 2) as socklen_t).to_ne_bytes().to_vec();
            server
                .setsockopt(current_task, SOL_SOCKET, SO_RCVBUF, smaller_rcvbuf.into())
                .expect("setsockopt SO_RCVBUF smaller");
            let grown_rcvbuf = ((SOCK_MIN_SNDBUF * 2) as socklen_t).to_ne_bytes().to_vec();
            server
                .setsockopt(current_task, SOL_SOCKET, SO_RCVBUF, grown_rcvbuf.into())
                .expect("setsockopt SO_RCVBUF grow");
            assert_eq!(
                downcast_socket_to_unix(&server).lock().messages.capacity(),
                SOCK_MIN_SNDBUF
            );

            // Setting SO_SNDBUF without increasing available capacity must not spuriously wake
            // POLLOUT waiters (SO_SNDBUF doubles the requested size, so SOCK_MIN_SNDBUF / 2
            // requests SOCK_MIN_SNDBUF).
            let same_sndbuf = ((SOCK_MIN_SNDBUF / 2) as socklen_t).to_ne_bytes().to_vec();
            client
                .setsockopt(current_task, SOL_SOCKET, SO_SNDBUF, same_sndbuf.into())
                .expect("setsockopt SO_SNDBUF same");
            assert_eq!(
                downcast_socket_to_unix(&server).lock().messages.capacity(),
                SOCK_MIN_SNDBUF
            );
            assert_eq!(
                waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );
            assert!(!client.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));

            // Growing peer queue capacity via SO_SNDBUF wakes blocked datagram POLLOUT waiters.
            // SO_SNDBUF doubles the requested size (SOCK_MIN_SNDBUF -> 2 * SOCK_MIN_SNDBUF).
            let grown_sndbuf = (SOCK_MIN_SNDBUF as socklen_t).to_ne_bytes().to_vec();
            client
                .setsockopt(current_task, SOL_SOCKET, SO_SNDBUF, grown_sndbuf.into())
                .expect("setsockopt SO_SNDBUF grow");
            assert_eq!(
                downcast_socket_to_unix(&server).lock().messages.capacity(),
                SOCK_MIN_SNDBUF * 2
            );
            assert_eq!(waiter.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));
            assert!(client.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));
        })
        .await;
    }

    #[derive(Debug)]
    struct FaultingOutputBuffer {
        available: usize,
    }

    impl Buffer for FaultingOutputBuffer {
        fn segments_count(&self) -> Result<usize, Errno> {
            error!(ENOTSUP)
        }

        fn peek_each_segment(
            &mut self,
            _callback: &mut PeekBufferSegmentsCallback<'_>,
        ) -> Result<(), Errno> {
            error!(ENOTSUP)
        }
    }

    impl OutputBuffer for FaultingOutputBuffer {
        fn write_each(&mut self, _callback: &mut OutputBufferCallback<'_>) -> Result<usize, Errno> {
            error!(EFAULT)
        }

        fn available(&self) -> usize {
            self.available
        }

        fn bytes_written(&self) -> usize {
            0
        }

        fn zero(&mut self) -> Result<usize, Errno> {
            error!(EFAULT)
        }

        unsafe fn advance(&mut self, _length: usize) -> Result<(), Errno> {
            error!(EFAULT)
        }
    }

    #[::fuchsia::test]
    async fn test_datagram_read_efault_wakes_pollout() {
        spawn_kernel_and_run(async |current_task| {
            let server = create_dgram_socket_with_capacity(current_task, SOCK_MIN_SNDBUF);
            let client = create_dgram_socket(current_task);
            client
                .ops
                .connect(&client, current_task, SocketPeer::Handle(server.clone()))
                .expect("connect client");

            let chunk = vec![b'f'; SOCK_MIN_SNDBUF];
            let mut input = VecInputBuffer::new(&chunk);
            assert_eq!(
                client.write(current_task, &mut input, &mut None, &mut Vec::new()).unwrap(),
                SOCK_MIN_SNDBUF
            );
            assert!(!client.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));

            let waiter = Waiter::new();
            client.wait_async(current_task, &waiter, FdEvents::POLLOUT, EventHandler::None);

            // MSG_PEEK with a faulting output buffer leaves the datagram queued and must not wake.
            let mut faulting_out = FaultingOutputBuffer { available: SOCK_MIN_SNDBUF };
            assert_eq!(
                server.read(current_task, &mut faulting_out, SocketMessageFlags::PEEK).map(|_| ()),
                error!(EFAULT)
            );
            assert_eq!(
                waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );

            // A consuming datagram read pops the message before copy_to_user() faults, so it frees
            // queue capacity and must wake blocked POLLOUT waiters before returning EFAULT.
            assert_eq!(
                server
                    .read(current_task, &mut faulting_out, SocketMessageFlags::empty())
                    .map(|_| ()),
                error!(EFAULT)
            );
            assert_eq!(waiter.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));
            assert!(client.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_datagram_asymmetric_peer_no_spurious_pollout_wakeup() {
        spawn_kernel_and_run(async |current_task| {
            // Directed datagram chain a -> b -> c: a.peer() == b, while b.peer() == c.
            let a = create_dgram_socket_with_capacity(current_task, SOCK_MIN_SNDBUF);
            let b = create_dgram_socket_with_capacity(current_task, SOCK_MIN_SNDBUF);
            let c = create_dgram_socket_with_capacity(current_task, SOCK_MIN_SNDBUF);
            let filler_for_a = create_dgram_socket_with_capacity(current_task, SOCK_MIN_SNDBUF);

            a.ops.connect(&a, current_task, SocketPeer::Handle(b.clone())).expect("connect a -> b");
            b.ops.connect(&b, current_task, SocketPeer::Handle(c.clone())).expect("connect b -> c");
            filler_for_a
                .ops
                .connect(&filler_for_a, current_task, SocketPeer::Handle(a.clone()))
                .expect("connect filler -> a");

            // Fill both c (so b is blocked on POLLOUT) and a (so a can be drained).
            let chunk = vec![b'a'; SOCK_MIN_SNDBUF];
            let mut input_c = VecInputBuffer::new(&chunk);
            assert_eq!(
                b.write(current_task, &mut input_c, &mut None, &mut Vec::new()).unwrap(),
                SOCK_MIN_SNDBUF
            );
            let mut input_a = VecInputBuffer::new(&chunk);
            assert_eq!(
                filler_for_a.write(current_task, &mut input_a, &mut None, &mut Vec::new()).unwrap(),
                SOCK_MIN_SNDBUF
            );
            assert!(!b.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));

            let waiter_b = Waiter::new();
            b.wait_async(current_task, &waiter_b, FdEvents::POLLOUT, EventHandler::None);

            // Draining a must not notify a.peer() (b), because b is waiting on c, not a.
            let mut out = VecOutputBuffer::new(SOCK_MIN_SNDBUF);
            a.read(current_task, &mut out, SocketMessageFlags::empty()).expect("drain a");
            assert_eq!(
                waiter_b.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );
            assert!(!b.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));

            // Growing a's SO_RCVBUF must also not spuriously wake b.
            let grown_rcvbuf = ((SOCK_MIN_SNDBUF * 2) as socklen_t).to_ne_bytes().to_vec();
            a.setsockopt(current_task, SOL_SOCKET, SO_RCVBUF, grown_rcvbuf.into())
                .expect("grow a SO_RCVBUF");
            assert_eq!(
                waiter_b.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );
            assert!(!b.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));

            // Growing a's queue capacity via filler_for_a's SO_SNDBUF must also not spuriously
            // wake b.
            let grown_sndbuf = (SOCK_MIN_SNDBUF as socklen_t).to_ne_bytes().to_vec();
            filler_for_a
                .setsockopt(current_task, SOL_SOCKET, SO_SNDBUF, grown_sndbuf.into())
                .expect("grow filler_for_a SO_SNDBUF");
            assert_eq!(downcast_socket_to_unix(&a).lock().messages.capacity(), SOCK_MIN_SNDBUF * 2);
            assert_eq!(
                waiter_b.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );
            assert!(!b.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));

            // Draining c wakes b as expected.
            let mut out = VecOutputBuffer::new(SOCK_MIN_SNDBUF);
            c.read(current_task, &mut out, SocketMessageFlags::empty()).expect("drain c");
            assert_eq!(waiter_b.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));
            assert!(b.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_datagram_cross_target_sendto_retry_cancels_waiters() {
        spawn_kernel_and_run(async |current_task| {
            // Connection-oriented Unix sockets do not allocate peer_write_waiters.
            for socket_type in [SocketType::Stream, SocketType::SeqPacket] {
                let sock = Socket::new(
                    current_task,
                    SocketDomain::Unix,
                    socket_type,
                    SocketProtocol::default(),
                    /* kernel_private = */ false,
                )
                .expect("create connection-oriented socket");
                assert!(downcast_socket_to_unix(&sock).peer_write_waiters.is_none());
            }

            let server1 = create_dgram_socket_with_capacity(current_task, SOCK_MIN_SNDBUF);
            let server2 = create_dgram_socket_with_capacity(current_task, SOCK_MIN_SNDBUF);
            let addr1_name: FsString = b"\0dgram_retry_srv1".into();
            let addr2_name: FsString = b"\0dgram_retry_srv2".into();
            current_task
                .running_state()
                .abstract_socket_namespace
                .bind(current_task, addr1_name.clone(), &server1)
                .expect("bind server1");
            current_task
                .running_state()
                .abstract_socket_namespace
                .bind(current_task, addr2_name.clone(), &server2)
                .expect("bind server2");
            let addr1 = SocketAddress::Unix(addr1_name);
            let addr2 = SocketAddress::Unix(addr2_name);

            let fill_server = |addr: &SocketAddress| {
                let filler = create_dgram_socket(current_task);
                let chunk = vec![b'r'; SOCK_MIN_SNDBUF];
                let mut input = VecInputBuffer::new(&chunk);
                assert_eq!(
                    filler
                        .write(current_task, &mut input, &mut Some(addr.clone()), &mut Vec::new())
                        .unwrap(),
                    SOCK_MIN_SNDBUF
                );
            };
            fill_server(&addr1);
            fill_server(&addr2);

            let client_file = SocketFile::new_socket(
                current_task,
                SocketDomain::Unix,
                SocketType::Datagram,
                OpenFlags::RDWR,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("create client file");
            let client = SocketFile::get_from_file(&client_file).unwrap().socket().clone();
            client
                .ops
                .connect(&client, current_task, SocketPeer::Handle(server1.clone()))
                .expect("connect client to server1");

            let server2_peer_waiters =
                downcast_socket_to_unix(&server2).peer_write_waiters.as_ref().unwrap();
            let client_waiters = &downcast_socket_to_unix(&client).waiters;

            // Repeatedly wake the blocking_op_with_waiter loop via connected server1 draining
            // while cross-target server2 remains full. Each retry must cancel the previous
            // iteration's wait on server2.peer_write_waiters so entries never accumulate.
            let mut attempt = 0usize;
            let result = client_file.blocking_op_with_waiter(
                current_task,
                FdEvents::POLLOUT | FdEvents::POLLHUP,
                None,
                |mut waiter| {
                    attempt += 1;
                    if let Some(w) = waiter.as_ref() {
                        assert_eq!(server2_peer_waiters.len(), 0);
                        assert_eq!(w.waiter().wait_queues_len(), 1);
                        assert_eq!(w.waiter().callbacks_len(), 1);
                    }

                    let mut inp = VecInputBuffer::new(b"ok");
                    let mut dest = Some(addr2.clone());
                    let res = client.ops.write_with_waiter(
                        &client,
                        current_task,
                        &mut inp,
                        &mut dest,
                        &mut Vec::new(),
                        waiter.as_mut().map(BlockingOpWaiter::reborrow),
                    );

                    if attempt == 1 {
                        assert_eq!(res, error!(EAGAIN));
                        return res;
                    }

                    let Some(w) = waiter else {
                        panic!("expected waiter on blocking retry {attempt}");
                    };
                    if attempt <= 6 {
                        assert_eq!(res, error!(EAGAIN));
                        assert!(w.has_canceler());
                        assert_eq!(server2_peer_waiters.len(), 1);
                        assert_eq!(w.waiter().wait_queues_len(), 2);
                        assert_eq!(w.waiter().callbacks_len(), 2);

                        let mut out = VecOutputBuffer::new(SOCK_MIN_SNDBUF);
                        if attempt <= 5 {
                            // Connected peer server1 drains (waking client.waiters) and refills
                            // while cross-target server2 stays full.
                            server1
                                .read(current_task, &mut out, SocketMessageFlags::empty())
                                .expect("drain server1");
                            fill_server(&addr1);
                        } else {
                            // Finally drain cross-target server2 to wake server2.peer_write_waiters.
                            server2
                                .read(current_task, &mut out, SocketMessageFlags::empty())
                                .expect("drain server2");
                        }
                    } else {
                        assert_eq!(res, Ok(2));
                        assert!(!w.has_canceler());
                    }
                    res
                },
            );
            assert_eq!(result, Ok(2));
            assert_eq!(attempt, 7);
            assert!(server2_peer_waiters.is_empty());
            assert!(client_waiters.is_empty());

            // Verify timeout loop exit also cancels both op_canceler and file_canceler cleanly.
            let mut out = VecOutputBuffer::new(2);
            server2.read(current_task, &mut out, SocketMessageFlags::empty()).expect("read ok");
            fill_server(&addr2);
            let timeout_res = client_file.blocking_op_with_waiter(
                current_task,
                FdEvents::POLLOUT | FdEvents::POLLHUP,
                Some(zx::MonotonicInstant::ZERO),
                |waiter| {
                    let mut inp = VecInputBuffer::new(b"to");
                    let mut dest = Some(addr2.clone());
                    client.ops.write_with_waiter(
                        &client,
                        current_task,
                        &mut inp,
                        &mut dest,
                        &mut Vec::new(),
                        waiter,
                    )
                },
            );
            assert_eq!(timeout_res, error!(EAGAIN));
            assert!(server2_peer_waiters.is_empty());
            assert!(client_waiters.is_empty());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_socket_rcvbuf_and_sndbuf_min_capacity() {
        spawn_kernel_and_run(async |current_task| {
            let (left_file, right_file) = UnixSocket::new_pair(
                current_task,
                SocketDomain::Unix,
                SocketType::Stream,
                OpenFlags::RDWR,
            )
            .expect("new_pair");
            let left = Socket::get_from_file(&left_file).expect("left socket");
            let right = Socket::get_from_file(&right_file).expect("right socket");

            let read_opt = |sock: &SocketHandle, optname: u32| -> usize {
                socklen_t::from_ne_bytes(
                    sock.getsockopt(current_task, SOL_SOCKET, optname, 0)
                        .expect("getsockopt")
                        .try_into()
                        .unwrap(),
                ) as usize
            };

            // Setting SO_RCVBUF = 0 on `right` clamps `right`'s SO_RCVBUF to SOCK_MIN_RCVBUF
            // without changing `left`'s SO_SNDBUF or `right`'s message queue capacity.
            right
                .setsockopt(
                    current_task,
                    SOL_SOCKET,
                    SO_RCVBUF,
                    SockOptValue::from(0u32.as_bytes().to_vec()),
                )
                .expect("setsockopt SO_RCVBUF 0");
            assert_eq!(read_opt(right, SO_RCVBUF), SOCK_MIN_RCVBUF);
            assert_eq!(read_opt(left, SO_SNDBUF), SOCKET_DEFAULT_SIZE);
            assert_eq!(
                downcast_socket_to_unix(right).lock().messages.capacity(),
                SOCKET_DEFAULT_SIZE
            );

            // Setting SO_SNDBUF = 0 on `left` clamps `left`'s SO_SNDBUF (and `right`'s queue
            // capacity) to SOCK_MIN_SNDBUF without overwriting `right`'s SO_RCVBUF.
            left.setsockopt(
                current_task,
                SOL_SOCKET,
                SO_SNDBUF,
                SockOptValue::from(0u32.as_bytes().to_vec()),
            )
            .expect("setsockopt SO_SNDBUF 0");
            assert_eq!(read_opt(left, SO_SNDBUF), SOCK_MIN_SNDBUF);
            assert_eq!(downcast_socket_to_unix(right).lock().messages.capacity(), SOCK_MIN_SNDBUF);
            assert_eq!(read_opt(right, SO_RCVBUF), SOCK_MIN_RCVBUF);

            // Both SO_RCVBUF and SO_SNDBUF double requested values above the minimum.
            left.setsockopt(
                current_task,
                SOL_SOCKET,
                SO_RCVBUF,
                SockOptValue::from(2000u32.as_bytes().to_vec()),
            )
            .expect("setsockopt SO_RCVBUF 2000");
            assert_eq!(read_opt(left, SO_RCVBUF), 4000);

            left.setsockopt(
                current_task,
                SOL_SOCKET,
                SO_SNDBUF,
                SockOptValue::from(3000u32.as_bytes().to_vec()),
            )
            .expect("setsockopt SO_SNDBUF 3000");
            assert_eq!(read_opt(left, SO_SNDBUF), 6000);

            // Upper-bound (i32::MAX) and negative-int (u32::MAX) values clamp to SOCKET_MAX_SIZE.
            for val in [i32::MAX as u32, u32::MAX] {
                left.setsockopt(
                    current_task,
                    SOL_SOCKET,
                    SO_RCVBUF,
                    SockOptValue::from(0u32.as_bytes().to_vec()),
                )
                .expect("reset SO_RCVBUF");
                left.setsockopt(
                    current_task,
                    SOL_SOCKET,
                    SO_RCVBUF,
                    SockOptValue::from(val.as_bytes().to_vec()),
                )
                .expect("setsockopt SO_RCVBUF max");
                assert_eq!(read_opt(left, SO_RCVBUF), SOCKET_MAX_SIZE);

                left.setsockopt(
                    current_task,
                    SOL_SOCKET,
                    SO_SNDBUF,
                    SockOptValue::from(0u32.as_bytes().to_vec()),
                )
                .expect("reset SO_SNDBUF");
                left.setsockopt(
                    current_task,
                    SOL_SOCKET,
                    SO_SNDBUF,
                    SockOptValue::from(val.as_bytes().to_vec()),
                )
                .expect("setsockopt SO_SNDBUF max");
                assert_eq!(read_opt(left, SO_SNDBUF), SOCKET_MAX_SIZE);
                assert_eq!(
                    downcast_socket_to_unix(right).lock().messages.capacity(),
                    SOCKET_MAX_SIZE
                );
            }

            // Accepted stream and seqpacket sockets are created with default `receive_capacity`
            // rather than inheriting the listener's `SO_RCVBUF`.
            for (socket_type, addr) in [
                (SocketType::Stream, b"\0rcvbuf_accept_stream".as_slice()),
                (SocketType::SeqPacket, b"\0rcvbuf_accept_seqpacket".as_slice()),
            ] {
                let listener = Socket::new(
                    current_task,
                    SocketDomain::Unix,
                    socket_type,
                    SocketProtocol::default(),
                    /* kernel_private = */ false,
                )
                .expect("listener");
                listener.bind(current_task, SocketAddress::Unix(addr.into())).expect("bind");
                listener.listen(current_task, 5).expect("listen");
                listener
                    .setsockopt(
                        current_task,
                        SOL_SOCKET,
                        SO_RCVBUF,
                        SockOptValue::from(0u32.as_bytes().to_vec()),
                    )
                    .expect("listener SO_RCVBUF");
                assert_eq!(read_opt(&listener, SO_RCVBUF), SOCK_MIN_RCVBUF);

                let client = Socket::new(
                    current_task,
                    SocketDomain::Unix,
                    socket_type,
                    SocketProtocol::default(),
                    /* kernel_private = */ false,
                )
                .expect("client");
                client
                    .ops
                    .connect(&client, current_task, SocketPeer::Handle(listener.clone()))
                    .expect("connect");
                let server = listener.accept(current_task).expect("accept");
                assert_eq!(read_opt(&server, SO_RCVBUF), SOCKET_DEFAULT_SIZE);
                assert_eq!(
                    downcast_socket_to_unix(&server).lock().messages.capacity(),
                    SOCKET_DEFAULT_SIZE
                );
            }
        })
        .await;
    }

    fn send_file_rights(
        current_task: &CurrentTask,
        sender: &Socket,
        payload: &[u8],
        file: FileHandle,
    ) {
        let mut input = VecInputBuffer::new(payload);
        let mut ancillary = vec![AncillaryData::Unix(UnixControlData::Rights(vec![file]))];
        assert_eq!(
            sender.write(current_task, &mut input, &mut None, &mut ancillary).expect("write"),
            payload.len()
        );
    }

    #[test_case(SocketType::Stream; "stream")]
    #[test_case(SocketType::Datagram; "datagram")]
    #[test_case(SocketType::SeqPacket; "seqpacket")]
    #[::fuchsia::test]
    async fn test_close_releases_queued_scm_rights_and_breaks_peer_fd_cycle(
        socket_type: SocketType,
    ) {
        spawn_kernel_and_run(async move |current_task| {
            // 1. Closing the receiver must release queued `SCM_RIGHTS` file handles immediately
            // while the sender stays open.
            let (sender_file, receiver_file) = UnixSocket::new_pair(
                current_task,
                SocketDomain::Unix,
                socket_type,
                OpenFlags::RDWR,
            )
            .expect("new_pair");
            let payload_file =
                anon_test_file(current_task, Box::new(BytesFile::new(vec![])), OpenFlags::RDONLY);
            let weak_payload = Arc::downgrade(&payload_file);

            send_file_rights(
                current_task,
                Socket::get_from_file(&sender_file).expect("sender socket"),
                b"x",
                payload_file,
            );
            current_task.trigger_delayed_releaser();
            assert!(weak_payload.upgrade().is_some(), "payload file should remain queued");

            std::mem::drop(receiver_file);
            current_task.trigger_delayed_releaser();
            assert!(
                weak_payload.upgrade().is_none(),
                "closing receiver must release queued SCM_RIGHTS handles"
            );
            std::mem::drop(sender_file);
            current_task.trigger_delayed_releaser();

            // 2. Sending the sender's own `FileHandle` over the socketpair, closing the sender,
            // and then closing the receiver must release both sockets without deadlocking or
            // leaking a `Socket` <-> `FileHandle` reference cycle.
            let (sender_file, receiver_file) = UnixSocket::new_pair(
                current_task,
                SocketDomain::Unix,
                socket_type,
                OpenFlags::RDWR,
            )
            .expect("new_pair");
            let weak_sender = Arc::downgrade(Socket::get_from_file(&sender_file).expect("sender"));
            let weak_receiver =
                Arc::downgrade(Socket::get_from_file(&receiver_file).expect("receiver"));
            send_file_rights(
                current_task,
                Socket::get_from_file(&sender_file).expect("sender"),
                b"y",
                sender_file.clone(),
            );
            std::mem::drop(sender_file);
            current_task.trigger_delayed_releaser();
            assert!(weak_sender.upgrade().is_some());

            std::mem::drop(receiver_file);
            current_task.trigger_delayed_releaser();
            assert!(weak_sender.upgrade().is_none());
            assert!(weak_receiver.upgrade().is_none());
        })
        .await;
    }

    #[test_case(SocketType::Stream; "stream")]
    #[test_case(SocketType::SeqPacket; "seqpacket")]
    #[::fuchsia::test]
    async fn test_listener_close_releases_unaccepted_queued_scm_rights_and_resets_idle_client(
        socket_type: SocketType,
    ) {
        spawn_kernel_and_run(async move |current_task| {
            let listener = Socket::new(
                current_task,
                SocketDomain::Unix,
                socket_type,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("listener");
            listener
                .bind(current_task, SocketAddress::Unix(b"\0listener_close_rights".into()))
                .expect("bind");
            listener.listen(current_task, 4).expect("listen");

            let client_with_rights = Socket::new(
                current_task,
                SocketDomain::Unix,
                socket_type,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("client_with_rights");
            client_with_rights
                .ops
                .connect(&client_with_rights, current_task, SocketPeer::Handle(listener.clone()))
                .expect("connect");

            let idle_client = Socket::new(
                current_task,
                SocketDomain::Unix,
                socket_type,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("idle_client");
            idle_client
                .ops
                .connect(&idle_client, current_task, SocketPeer::Handle(listener.clone()))
                .expect("connect idle");

            let payload_file =
                anon_test_file(current_task, Box::new(BytesFile::new(vec![])), OpenFlags::RDONLY);
            let weak_payload = Arc::downgrade(&payload_file);
            send_file_rights(current_task, &client_with_rights, b"z", payload_file);
            current_task.trigger_delayed_releaser();
            assert!(weak_payload.upgrade().is_some());

            // Closing the listener without accepting must close queued unaccepted sockets,
            // release their queued `SCM_RIGHTS` file handles, and reset idle pending clients
            // with `ECONNRESET`.
            listener.close(current_task);
            std::mem::drop(listener);
            current_task.trigger_delayed_releaser();
            assert!(weak_payload.upgrade().is_none());

            let mut out = VecOutputBuffer::new(8);
            assert_matches!(
                idle_client.read(current_task, &mut out, SocketMessageFlags::empty()),
                Err(e) if e == errno!(ECONNRESET)
            );
            let eof = idle_client
                .read(current_task, &mut out, SocketMessageFlags::empty())
                .expect("second read after ECONNRESET should return EOF");
            assert_eq!(eof.bytes_read, 0);

            client_with_rights.close(current_task);
            idle_client.close(current_task);
        })
        .await;
    }

    #[test_case(SocketType::Datagram; "datagram")]
    #[test_case(SocketType::SeqPacket; "seqpacket")]
    #[::fuchsia::test]
    async fn test_zero_length_non_stream_send_notifies_and_reports_pollin(socket_type: SocketType) {
        spawn_kernel_and_run(async move |current_task| {
            let (sender_file, receiver_file) = UnixSocket::new_pair(
                current_task,
                SocketDomain::Unix,
                socket_type,
                OpenFlags::RDWR,
            )
            .expect("new_pair");
            let sender = Socket::get_from_file(&sender_file).expect("sender socket");
            let receiver = Socket::get_from_file(&receiver_file).expect("receiver socket");

            assert!(
                !receiver.query_events(current_task).expect("query").contains(FdEvents::POLLIN)
            );

            let waiter = Waiter::new();
            let _canceler =
                receiver.wait_async(current_task, &waiter, FdEvents::POLLIN, EventHandler::None);
            assert_eq!(
                waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );

            let payload_file =
                anon_test_file(current_task, Box::new(BytesFile::new(vec![])), OpenFlags::RDONLY);
            send_file_rights(current_task, sender, b"", payload_file);
            assert!(
                receiver.query_events(current_task).expect("query").contains(FdEvents::POLLIN),
                "zero-length non-stream message must report POLLIN"
            );
            waiter
                .wait_until(current_task, zx::MonotonicInstant::ZERO)
                .expect("zero-length non-stream send must wake POLLIN");

            let mut out = VecOutputBuffer::new(0);
            let info =
                receiver.read(current_task, &mut out, SocketMessageFlags::empty()).expect("read");
            assert_eq!(info.bytes_read, 0);
            assert_eq!(info.ancillary_data.len(), 1);
            assert!(
                !receiver.query_events(current_task).expect("query").contains(FdEvents::POLLIN)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_seqpacket_close_with_zero_length_unread_message_resets_peer() {
        spawn_kernel_and_run(async move |current_task| {
            let (sender_file, receiver_file) = UnixSocket::new_pair(
                current_task,
                SocketDomain::Unix,
                SocketType::SeqPacket,
                OpenFlags::RDWR,
            )
            .expect("new_pair");
            let sender = Socket::get_from_file(&sender_file).expect("sender socket");

            let mut input = VecInputBuffer::new(b"");
            assert_eq!(
                sender.write(current_task, &mut input, &mut None, &mut Vec::new()).expect("write"),
                0
            );

            std::mem::drop(receiver_file);
            current_task.trigger_delayed_releaser();

            let mut out = VecOutputBuffer::new(8);
            assert_matches!(
                sender.read(current_task, &mut out, SocketMessageFlags::empty()),
                Err(e) if e == errno!(ECONNRESET)
            );
            let eof = sender
                .read(current_task, &mut out, SocketMessageFlags::empty())
                .expect("second read after ECONNRESET should return EOF");
            assert_eq!(eof.bytes_read, 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_zero_length_stream_send_does_not_report_pollin() {
        spawn_kernel_and_run(async move |current_task| {
            let (sender_file, receiver_file) = UnixSocket::new_pair(
                current_task,
                SocketDomain::Unix,
                SocketType::Stream,
                OpenFlags::RDWR,
            )
            .expect("new_pair");
            let sender = Socket::get_from_file(&sender_file).expect("sender socket");
            let receiver = Socket::get_from_file(&receiver_file).expect("receiver socket");

            let mut input = VecInputBuffer::new(b"");
            assert_eq!(
                sender.write(current_task, &mut input, &mut None, &mut Vec::new()).expect("write"),
                0
            );
            assert!(
                !receiver.query_events(current_task).expect("query").contains(FdEvents::POLLIN)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_seqpacket_zero_byte_message_vs_eof() {
        spawn_kernel_and_run(async |current_task| {
            let (sender_file, receiver_file) = UnixSocket::new_pair(
                current_task,
                SocketDomain::Unix,
                SocketType::SeqPacket,
                OpenFlags::RDWR,
            )
            .expect("new_pair seqpacket");
            let sender = Socket::get_from_file(&sender_file).expect("sender socket");
            let receiver = Socket::get_from_file(&receiver_file).expect("receiver socket");

            // Empty queue while the peer is still open must return EAGAIN.
            let mut output_buffer = VecOutputBuffer::new(16);
            assert_eq!(
                UnixSocket::read_seqpacket_or_eof(receiver, current_task, &mut output_buffer)
                    .map(|info| info.is_some()),
                error!(EAGAIN)
            );

            // Reading a normal non-empty payload must return its byte counts and payload contents.
            let mut payload_input = VecInputBuffer::new(b"hello");
            assert_eq!(
                sender
                    .write(current_task, &mut payload_input, &mut None, &mut Vec::new())
                    .expect("non-empty seqpacket write"),
                5
            );
            assert!(
                receiver
                    .query_events(current_task)
                    .expect("query_events after payload write")
                    .contains(FdEvents::POLLIN)
            );
            let payload_frame =
                UnixSocket::read_seqpacket_or_eof(receiver, current_task, &mut output_buffer)
                    .expect("read non-empty frame")
                    .expect("non-empty frame must be Some");
            assert_eq!(payload_frame.bytes_read, 5);
            assert_eq!(payload_frame.message_length, 5);
            assert_eq!(output_buffer.data(), b"hello");
            output_buffer.reset();
            assert!(
                !receiver
                    .query_events(current_task)
                    .expect("query_events after consuming non-empty frame")
                    .contains(FdEvents::POLLIN)
            );

            // Reading a 0-byte frame while the peer remains open must return Some, clear POLLIN,
            // and return EAGAIN on a subsequent read.
            let mut empty_input = VecInputBuffer::new(&[]);
            assert_eq!(
                sender
                    .write(current_task, &mut empty_input, &mut None, &mut Vec::new())
                    .expect("0-byte seqpacket write while open"),
                0
            );
            assert!(
                receiver
                    .query_events(current_task)
                    .expect("query_events after open 0-byte write")
                    .contains(FdEvents::POLLIN)
            );
            let open_frame =
                UnixSocket::read_seqpacket_or_eof(receiver, current_task, &mut output_buffer)
                    .expect("read open 0-byte frame")
                    .expect("open 0-byte frame must be Some");
            assert_eq!(open_frame.bytes_read, 0);
            assert_eq!(open_frame.message_length, 0);
            assert!(
                !receiver
                    .query_events(current_task)
                    .expect("query_events after consuming open 0-byte frame")
                    .contains(FdEvents::POLLIN)
            );
            assert_eq!(
                UnixSocket::read_seqpacket_or_eof(receiver, current_task, &mut output_buffer)
                    .map(|info| info.is_some()),
                error!(EAGAIN)
            );

            // Queue another 0-byte frame and close the sender; first read returns Some(frame),
            // second read returns Ok(None) for peer EOF.
            let mut empty_input = VecInputBuffer::new(&[]);
            assert_eq!(
                sender
                    .write(current_task, &mut empty_input, &mut None, &mut Vec::new())
                    .expect("0-byte seqpacket write before close"),
                0
            );
            assert!(
                receiver
                    .query_events(current_task)
                    .expect("query_events")
                    .contains(FdEvents::POLLIN)
            );

            sender.close(current_task);

            let first =
                UnixSocket::read_seqpacket_or_eof(receiver, current_task, &mut output_buffer)
                    .expect("read queued 0-byte frame")
                    .expect("0-byte frame must be Some");
            assert_eq!(first.bytes_read, 0);
            assert_eq!(first.message_length, 0);

            let second =
                UnixSocket::read_seqpacket_or_eof(receiver, current_task, &mut output_buffer)
                    .expect("read subsequent EOF");
            assert!(second.is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_seqpacket_read_or_eof_eafnosupport_for_non_unix() {
        struct NonUnixSocketOps;
        impl SocketOps for NonUnixSocketOps {
            fn connect(
                &self,
                _socket: &SocketHandle,
                _current_task: &CurrentTask,
                _peer: SocketPeer,
            ) -> Result<(), Errno> {
                unreachable!()
            }
            fn listen(
                &self,
                _socket: &Socket,
                _backlog: i32,
                _credentials: ucred,
            ) -> Result<(), Errno> {
                unreachable!()
            }
            fn accept(
                &self,
                _socket: &Socket,
                _current_task: &CurrentTask,
            ) -> Result<SocketHandle, Errno> {
                unreachable!()
            }
            fn bind(
                &self,
                _socket: &Socket,
                _current_task: &CurrentTask,
                _socket_address: SocketAddress,
            ) -> Result<(), Errno> {
                unreachable!()
            }
            fn read(
                &self,
                _socket: &Socket,
                _current_task: &CurrentTask,
                _data: &mut dyn OutputBuffer,
                _flags: SocketMessageFlags,
            ) -> Result<MessageReadInfo, Errno> {
                unreachable!()
            }
            fn write(
                &self,
                _socket: &Socket,
                _current_task: &CurrentTask,
                _data: &mut dyn InputBuffer,
                _dest_address: &mut Option<SocketAddress>,
                _ancillary_data: &mut Vec<AncillaryData>,
            ) -> Result<usize, Errno> {
                unreachable!()
            }
            fn wait_async(
                &self,
                _socket: &Socket,
                _current_task: &CurrentTask,
                _waiter: &Waiter,
                _events: FdEvents,
                _handler: EventHandler,
            ) -> WaitCanceler {
                unreachable!()
            }
            fn query_events(
                &self,
                _socket: &Socket,
                _current_task: &CurrentTask,
            ) -> Result<FdEvents, Errno> {
                unreachable!()
            }
            fn shutdown(&self, _socket: &Socket, _how: SocketShutdownFlags) -> Result<(), Errno> {
                unreachable!()
            }
            fn close(&self, _current_task: &CurrentTask, _socket: &Socket) {}
            fn getsockname(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
                unreachable!()
            }
            fn getpeername(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
                unreachable!()
            }
        }

        spawn_kernel_and_run(async |current_task| {
            let non_unix_socket = Socket::new_with_ops_and_info(
                Box::new(NonUnixSocketOps),
                SocketDomain::Vsock,
                SocketType::SeqPacket,
                SocketProtocol::default(),
            );
            let mut output_buffer = VecOutputBuffer::new(16);
            assert_eq!(
                UnixSocket::read_seqpacket_or_eof(
                    &non_unix_socket,
                    current_task,
                    &mut output_buffer
                )
                .map(|info| info.is_some()),
                error!(EAFNOSUPPORT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_seqpacket_read_or_eof_eprototype_for_non_seqpacket() {
        spawn_kernel_and_run(async |current_task| {
            for socket_type in [SocketType::Stream, SocketType::Datagram] {
                let (_sender_file, receiver_file) = UnixSocket::new_pair(
                    current_task,
                    SocketDomain::Unix,
                    socket_type,
                    OpenFlags::RDWR,
                )
                .expect("new_pair non-seqpacket");
                let receiver = Socket::get_from_file(&receiver_file).expect("receiver socket");
                let mut output_buffer = VecOutputBuffer::new(16);
                assert_eq!(
                    UnixSocket::read_seqpacket_or_eof(receiver, current_task, &mut output_buffer)
                        .map(|info| info.is_some()),
                    error!(EPROTOTYPE)
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_seqpacket_read_or_eof_enotconn_when_unconnected_or_listening() {
        spawn_kernel_and_run(async |current_task| {
            let socket = Socket::new(
                current_task,
                SocketDomain::Unix,
                SocketType::SeqPacket,
                SocketProtocol::default(),
                false,
            )
            .expect("unconnected seqpacket socket");
            let unix_socket = downcast_socket_to_unix(&socket);
            assert!(!unix_socket.is_listening());
            let mut output_buffer = VecOutputBuffer::new(16);
            assert_eq!(
                UnixSocket::read_seqpacket_or_eof(&socket, current_task, &mut output_buffer)
                    .map(|info| info.is_some()),
                error!(ENOTCONN)
            );

            socket
                .bind(current_task, SocketAddress::Unix(b"\0seqpacket_enotconn_listen".into()))
                .expect("bind");
            socket.listen(current_task, 4).expect("listen");
            assert!(unix_socket.is_listening());
            assert_eq!(
                UnixSocket::read_seqpacket_or_eof(&socket, current_task, &mut output_buffer)
                    .map(|info| info.is_some()),
                error!(ENOTCONN)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_seqpacket_read_or_eof_notifies_peer_pollout_on_zero_byte_and_faulting_buffer() {
        spawn_kernel_and_run(async |current_task| {
            let (sender_file, receiver_file) = UnixSocket::new_pair(
                current_task,
                SocketDomain::Unix,
                SocketType::SeqPacket,
                OpenFlags::RDWR,
            )
            .expect("new_pair seqpacket");
            let sender = Socket::get_from_file(&sender_file).expect("sender socket");
            let receiver = Socket::get_from_file(&receiver_file).expect("receiver socket");

            let mut non_empty_in = VecInputBuffer::new(b"frame");
            assert_eq!(
                sender
                    .write(current_task, &mut non_empty_in, &mut None, &mut Vec::new())
                    .expect("non-empty seqpacket write"),
                5
            );

            let poll_waiter = Waiter::new();
            let _canceler = sender.wait_async(
                current_task,
                &poll_waiter,
                FdEvents::POLLOUT,
                EventHandler::None,
            );
            assert_eq!(
                poll_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );

            // Passing a 0-byte output buffer copies 0 bytes, yet still dequeues the 5-byte frame
            // and notifies the peer with POLLOUT.
            let mut zero_out = VecOutputBuffer::new(0);
            let info = UnixSocket::read_seqpacket_or_eof(receiver, current_task, &mut zero_out)
                .expect("read truncated frame")
                .expect("frame must be Some");
            assert_eq!(info.bytes_read, 0);
            assert_eq!(info.message_length, 5);
            assert_eq!(poll_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));

            // A faulting output buffer also pops the frame and frees queue capacity, so it must
            // notify the peer with POLLOUT before propagating EFAULT.
            let mut second_frame = VecInputBuffer::new(b"fault");
            assert_eq!(
                sender
                    .write(current_task, &mut second_frame, &mut None, &mut Vec::new())
                    .expect("second seqpacket write"),
                5
            );
            let fault_waiter = Waiter::new();
            let _fault_canceler = sender.wait_async(
                current_task,
                &fault_waiter,
                FdEvents::POLLOUT,
                EventHandler::None,
            );
            assert_eq!(
                fault_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );

            let mut faulting_output = FaultingOutputBuffer { available: 16 };
            assert_eq!(
                UnixSocket::read_seqpacket_or_eof(receiver, current_task, &mut faulting_output)
                    .map(|info| info.is_some()),
                error!(EFAULT)
            );
            assert_eq!(fault_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_seqpacket_read_or_eof_peer_close_with_unread_data_returns_econnreset() {
        spawn_kernel_and_run(async |current_task| {
            let (sender_file, receiver_file) = UnixSocket::new_pair(
                current_task,
                SocketDomain::Unix,
                SocketType::SeqPacket,
                OpenFlags::RDWR,
            )
            .expect("new_pair seqpacket");
            let sender = Socket::get_from_file(&sender_file).expect("sender socket");
            let receiver = Socket::get_from_file(&receiver_file).expect("receiver socket");

            // Queue an unread non-empty frame on `sender`, then close `sender` so `receiver`
            // observes ECONNRESET once followed by EOF (`Ok(None)`).
            let mut unread_input = VecInputBuffer::new(b"unread");
            assert_eq!(
                receiver
                    .write(current_task, &mut unread_input, &mut None, &mut Vec::new())
                    .expect("non-empty seqpacket write"),
                6
            );
            sender.close(current_task);

            let mut output_buffer = VecOutputBuffer::new(16);
            assert_eq!(
                UnixSocket::read_seqpacket_or_eof(receiver, current_task, &mut output_buffer)
                    .map(|info| info.is_some()),
                error!(ECONNRESET)
            );
            assert!(
                UnixSocket::read_seqpacket_or_eof(receiver, current_task, &mut output_buffer)
                    .expect("EOF after ECONNRESET")
                    .is_none()
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_unix_socket_peer_cred_states() {
        spawn_kernel_and_run(async |current_task| {
            let expected_credentials = current_task.current_ucred();
            let listener_socket = Socket::new(
                current_task,
                SocketDomain::Unix,
                SocketType::SeqPacket,
                SocketProtocol::default(),
                false,
            )
            .expect("listener socket");
            assert_eq!(downcast_socket_to_unix(&listener_socket).peer_cred(), None);

            listener_socket
                .bind(current_task, SocketAddress::Unix(b"\0unix_peer_cred_states".into()))
                .expect("bind");
            listener_socket.listen(current_task, 4).expect("listen");
            let listener_credentials = downcast_socket_to_unix(&listener_socket)
                .peer_cred()
                .expect("listening socket must expose listener credentials");
            assert_eq!(listener_credentials.pid, expected_credentials.pid);
            assert_eq!(listener_credentials.uid, expected_credentials.uid);
            assert_eq!(listener_credentials.gid, expected_credentials.gid);

            let connecting_socket = Socket::new(
                current_task,
                SocketDomain::Unix,
                SocketType::SeqPacket,
                SocketProtocol::default(),
                false,
            )
            .expect("connecting socket");
            connecting_socket
                .ops
                .connect(
                    &connecting_socket,
                    current_task,
                    SocketPeer::Handle(listener_socket.clone()),
                )
                .expect("connect");
            let accepted_socket = listener_socket.accept(current_task).expect("accept");
            for connected_socket in [&connecting_socket, &accepted_socket] {
                let peer_credentials = downcast_socket_to_unix(connected_socket)
                    .peer_cred()
                    .expect("connected socket must expose peer credentials");
                assert_eq!(peer_credentials.pid, expected_credentials.pid);
                assert_eq!(peer_credentials.uid, expected_credentials.uid);
                assert_eq!(peer_credentials.gid, expected_credentials.gid);
            }

            let (pair_left_file, pair_right_file) = UnixSocket::new_pair(
                current_task,
                SocketDomain::Unix,
                SocketType::SeqPacket,
                OpenFlags::RDWR,
            )
            .expect("new_pair seqpacket");
            for pair_file in [&pair_left_file, &pair_right_file] {
                let pair_socket = Socket::get_from_file(pair_file).expect("pair socket");
                let peer_credentials = downcast_socket_to_unix(pair_socket)
                    .peer_cred()
                    .expect("socketpair socket must expose peer credentials");
                assert_eq!(peer_credentials.pid, expected_credentials.pid);
                assert_eq!(peer_credentials.uid, expected_credentials.uid);
                assert_eq!(peer_credentials.gid, expected_credentials.gid);
            }
        })
        .await;
    }
}
