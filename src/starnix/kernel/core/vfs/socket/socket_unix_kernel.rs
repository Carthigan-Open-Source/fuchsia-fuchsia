// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Kernel-terminated `AF_UNIX` `SOCK_DGRAM` sockets.
//!
//! Allows Starnix modules to consume `AF_UNIX` datagrams synchronously on the sending thread
//! without adding fields to [`super::UnixSocket`] or path-override side tables to VFS socket
//! lookup. Connection-oriented sockets (`SOCK_STREAM` and `SOCK_SEQPACKET`) should use regular
//! [`super::UnixSocket`] + [`crate::vfs::socket::SocketFile`] instances instead.

use crate::security;
use crate::task::{CurrentTask, EventHandler, WaitCanceler, Waiter};
use crate::vfs::FsString;
use crate::vfs::buffers::{
    AncillaryData, Buffer, InputBuffer, InputBufferCallback, MessageReadInfo, OutputBuffer,
    PeekBufferSegmentsCallback,
};
use crate::vfs::socket::{
    Socket, SocketAddress, SocketDomain, SocketHandle, SocketMessageFlags, SocketOps, SocketPeer,
    SocketProtocol, SocketShutdownFlags, SocketType,
};
use starnix_uapi::errors::Errno;
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{error, ucred};
use std::mem::MaybeUninit;
use std::sync::Arc;

/// Callback trait for `AF_UNIX` `SOCK_DGRAM` sockets handled synchronously in-kernel.
pub trait KernelUnixSocketHandler: Send + Sync + 'static {
    /// Handles a datagram written to this socket by `current_task` on the sending thread with no
    /// `UnixSocket` lock held.
    ///
    /// Writes carrying ancillary data (such as `SCM_RIGHTS`) are rejected with `EOPNOTSUPP` and
    /// payloads exceeding `SOCKET_DEFAULT_SIZE` are rejected with `EMSGSIZE` before reaching this
    /// method. Because kernel peers always report `POLLOUT` and have no peer write wait queue,
    /// implementations must not return `EAGAIN` (which can block `sendmsg` callers indefinitely).
    /// Any unread trailing bytes in `data` are drained automatically on `Ok(())`.
    fn on_write(&self, current_task: &CurrentTask, data: &mut dyn InputBuffer)
    -> Result<(), Errno>;
}

/// `SocketOps` for kernel-terminated `AF_UNIX` `SOCK_DGRAM` sockets.
pub(super) struct KernelUnixSocket {
    address: SocketAddress,
    handler: Arc<dyn KernelUnixSocketHandler>,
}

/// Creates a kernel-terminated `AF_UNIX` `SOCK_DGRAM` socket reporting `address`.
///
/// Runs socket-create security checks and attaches a `sockfs` node on `current_task` (matching
/// [`crate::vfs::socket::SocketFile::new_socket`]) so `unix_may_send` applies normally.
///
/// Callers must attach the returned [`SocketHandle`] directly to a retained VFS `IFSOCK` node via
/// `FsNode::set_bound_socket` (so normal path lookup, DAC, and `sock_file` SELinux checks apply).
/// Do not bind it via `NamespaceNode::bind_socket` (which fails with `EOPNOTSUPP`) or wrap it in
/// `SocketFile::from_socket` (which panics because a `sockfs` node is already attached).
pub fn new_kernel_unix_datagram_socket(
    current_task: &CurrentTask,
    address: FsString,
    handler: Arc<dyn KernelUnixSocketHandler>,
) -> Result<SocketHandle, Errno> {
    let protocol = SocketProtocol::default();
    security::check_socket_create_access(
        current_task,
        SocketDomain::Unix,
        SocketType::Datagram,
        protocol,
        /* kernel_private = */ false,
    )?;
    let socket = Socket::new_with_ops_and_info(
        Box::new(KernelUnixSocket { address: SocketAddress::Unix(address), handler }),
        SocketDomain::Unix,
        SocketType::Datagram,
        protocol,
    );
    socket.attach_fs_node(current_task, /* kernel_private = */ false)?;
    Ok(socket)
}

/// Adapts an [`InputBuffer`] so reads/advances from a [`KernelUnixSocketHandler`] remain local
/// until [`KernelUnixSocket::dispatch_write`] commits the datagram on `Ok(())`.
///
/// Leaving the underlying buffer untouched on `Err` ensures
/// [`crate::vfs::socket::SocketFile::sendmsg`] propagates handler errors rather than mistaking
/// partial reads for a short write.
struct UncommittedInputBuffer<'a> {
    inner: &'a mut dyn InputBuffer,
    offset: usize,
}

impl std::fmt::Debug for UncommittedInputBuffer<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UncommittedInputBuffer")
            .field("offset", &self.offset)
            .field("available", &self.available())
            .finish()
    }
}

impl Buffer for UncommittedInputBuffer<'_> {
    fn segments_count(&self) -> Result<usize, Errno> {
        if self.offset == 0 { self.inner.segments_count() } else { error!(ENOTSUP) }
    }

    fn peek_each_segment(
        &mut self,
        callback: &mut PeekBufferSegmentsCallback<'_>,
    ) -> Result<(), Errno> {
        if self.offset == 0 { self.inner.peek_each_segment(callback) } else { error!(ENOTSUP) }
    }
}

impl InputBuffer for UncommittedInputBuffer<'_> {
    fn peek(&mut self, buffer: &mut [MaybeUninit<u8>]) -> Result<usize, Errno> {
        if self.offset == 0 {
            return self.inner.peek(buffer);
        }
        let mut index = 0;
        self.peek_each(&mut |data| {
            let size = std::cmp::min(buffer.len() - index, data.len());
            buffer[index..index + size].write_copy_of_slice(&data[..size]);
            index += size;
            Ok(size)
        })
    }

    fn peek_each(&mut self, callback: &mut InputBufferCallback<'_>) -> Result<usize, Errno> {
        if self.available() == 0 {
            return Ok(0);
        }
        if self.offset == 0 {
            return self.inner.peek_each(callback);
        }
        let mut to_skip = self.offset;
        let mut read = 0;
        self.inner.peek_each(&mut |segment| {
            if to_skip >= segment.len() {
                to_skip -= segment.len();
                return Ok(segment.len());
            }
            let skipped = to_skip;
            to_skip = 0;
            let taken = callback(&segment[skipped..])?;
            read += taken;
            Ok(skipped + taken)
        })?;
        Ok(read)
    }

    fn available(&self) -> usize {
        self.inner.available() - self.offset
    }

    fn bytes_read(&self) -> usize {
        self.offset
    }

    fn drain(&mut self) -> usize {
        let remaining = self.available();
        self.offset += remaining;
        remaining
    }

    fn advance(&mut self, length: usize) -> Result<(), Errno> {
        if length > self.available() {
            return error!(EINVAL);
        }
        self.offset += length;
        Ok(())
    }
}

impl KernelUnixSocket {
    pub(super) fn dispatch_write(
        &self,
        current_task: &CurrentTask,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        if data.available() > super::SOCKET_DEFAULT_SIZE {
            return error!(EMSGSIZE);
        }
        let mut uncommitted = UncommittedInputBuffer { inner: data, offset: 0 };
        self.handler.on_write(current_task, &mut uncommitted)?;
        Ok(data.drain())
    }
}

impl SocketOps for KernelUnixSocket {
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

    fn read(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
        _data: &mut dyn OutputBuffer,
        _flags: SocketMessageFlags,
    ) -> Result<MessageReadInfo, Errno> {
        error!(EOPNOTSUPP)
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
        _waiter: &Waiter,
        _events: FdEvents,
        _handler: EventHandler,
    ) -> WaitCanceler {
        WaitCanceler::new_noop()
    }

    fn query_events(
        &self,
        _socket: &Socket,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        Ok(FdEvents::POLLOUT)
    }

    fn shutdown(&self, _socket: &Socket, _how: SocketShutdownFlags) -> Result<(), Errno> {
        error!(EOPNOTSUPP)
    }

    fn close(&self, _current_task: &CurrentTask, _socket: &Socket) {}

    fn getsockname(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        Ok(self.address.clone())
    }

    fn getpeername(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
        error!(ENOTCONN)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{SOCK_MIN_SNDBUF, SOCKET_DEFAULT_SIZE, UnixSocket};
    use super::*;
    use crate::testing::{spawn_kernel_and_run_sync, spawn_kernel_with_selinux_and_run};
    use crate::vfs::buffers::{InputBufferExt, UnixControlData, VecInputBuffer};
    use crate::vfs::socket::SocketFile;
    use starnix_sync::Mutex;
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::errno;
    use starnix_uapi::file_mode::mode;
    use starnix_uapi::open_flags::OpenFlags;

    struct RecordingHandler {
        received: Mutex<Vec<Vec<u8>>>,
    }

    impl RecordingHandler {
        fn new() -> Arc<Self> {
            Arc::new(Self { received: Mutex::new(Vec::new()) })
        }
    }

    impl KernelUnixSocketHandler for RecordingHandler {
        fn on_write(
            &self,
            _current_task: &CurrentTask,
            data: &mut dyn InputBuffer,
        ) -> Result<(), Errno> {
            self.received.lock().push(data.read_all()?);
            Ok(())
        }
    }

    struct PrefixHandler {
        received: Mutex<Vec<Vec<u8>>>,
    }

    impl KernelUnixSocketHandler for PrefixHandler {
        fn on_write(
            &self,
            _current_task: &CurrentTask,
            data: &mut dyn InputBuffer,
        ) -> Result<(), Errno> {
            let mut prefix = data.read_to_vec_limited(2)?;
            prefix.extend_from_slice(&data.read_to_vec_limited(2)?);
            self.received.lock().push(prefix);
            Ok(())
        }
    }

    struct PartialErrorHandler;

    impl KernelUnixSocketHandler for PartialErrorHandler {
        fn on_write(
            &self,
            _current_task: &CurrentTask,
            data: &mut dyn InputBuffer,
        ) -> Result<(), Errno> {
            let _ = data.read_to_vec_limited(4)?;
            error!(EINVAL)
        }
    }

    fn new_unix_client(current_task: &CurrentTask, socket_type: SocketType) -> SocketHandle {
        Socket::new(
            current_task,
            SocketDomain::Unix,
            socket_type,
            SocketProtocol::default(),
            /* kernel_private = */ false,
        )
        .expect("create unix client socket")
    }

    #[::fuchsia::test]
    async fn test_kernel_datagram_connected_and_unconnected() {
        spawn_kernel_and_run_sync(|current_task| {
            let handler = RecordingHandler::new();
            let server =
                new_kernel_unix_datagram_socket(current_task, b"/k_dgram".into(), handler.clone())
                    .expect("create kernel datagram");

            let node = current_task
                .fs()
                .root()
                .create_node(current_task, "k_dgram".into(), mode!(IFSOCK, 0o222), DeviceId::NONE)
                .expect("create socket node");
            node.entry
                .node
                .set_bound_socket(server.clone())
                .expect("set_bound_socket should succeed");

            // Unconnected sendto through normal VFS path lookup.
            let client = new_unix_client(current_task, SocketType::Datagram);
            let mut input = VecInputBuffer::new(b"unconnected");
            let mut dest = Some(SocketAddress::Unix(b"/k_dgram".into()));
            assert_eq!(
                client.write(current_task, &mut input, &mut dest, &mut Vec::new()).unwrap(),
                11
            );

            // Connected send, peer metadata, events, and ancillary rejection.
            client
                .ops
                .connect(&client, current_task, SocketPeer::Handle(server))
                .expect("connect datagram");
            assert_eq!(client.getpeername().unwrap(), SocketAddress::Unix(b"/k_dgram".into()));
            assert!(client.query_events(current_task).unwrap().contains(FdEvents::POLLOUT));

            // Ancillary data is rejected with EOPNOTSUPP rather than silently dropped.
            let mut anc = vec![AncillaryData::Unix(UnixControlData::Credentials(ucred::default()))];
            let mut anc_input = VecInputBuffer::new(b"x");
            assert_eq!(
                client.write(current_task, &mut anc_input, &mut None, &mut anc).unwrap_err(),
                errno!(EOPNOTSUPP)
            );

            let mut input = VecInputBuffer::new(b"connected");
            assert_eq!(
                client.write(current_task, &mut input, &mut None, &mut Vec::new()).unwrap(),
                9
            );

            // Handlers that read only a prefix (even across multiple reads) still drain trailing
            // bytes on Ok(()).
            let prefix_handler = Arc::new(PrefixHandler { received: Mutex::default() });
            let prefix_server = new_kernel_unix_datagram_socket(
                current_task,
                b"/k_prefix".into(),
                prefix_handler.clone(),
            )
            .expect("create prefix kernel datagram");
            client
                .ops
                .connect(&client, current_task, SocketPeer::Handle(prefix_server))
                .expect("connect prefix datagram");
            let mut long_input = VecInputBuffer::new(b"0123456789");
            assert_eq!(
                client.write(current_task, &mut long_input, &mut None, &mut Vec::new()).unwrap(),
                10
            );
            assert_eq!(long_input.available(), 0);
            assert_eq!(*prefix_handler.received.lock(), vec![b"0123".to_vec()]);

            // Errors returned after reading part of `data` must propagate through `sendmsg`
            // rather than being swallowed as a short write.
            let err_server = new_kernel_unix_datagram_socket(
                current_task,
                b"/k_err".into(),
                Arc::new(PartialErrorHandler),
            )
            .expect("create error kernel datagram");
            let client_file = SocketFile::new_socket(
                current_task,
                SocketDomain::Unix,
                SocketType::Datagram,
                OpenFlags::RDWR,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("create client file");
            let client_socket_file = client_file.downcast_file::<SocketFile>().unwrap();
            client_socket_file
                .socket()
                .ops
                .connect(client_socket_file.socket(), current_task, SocketPeer::Handle(err_server))
                .expect("connect error server");
            let mut err_input = VecInputBuffer::new(b"0123456789");
            assert_eq!(
                client_socket_file
                    .sendmsg(
                        current_task,
                        &client_file,
                        &mut err_input,
                        None,
                        Vec::new(),
                        SocketMessageFlags::empty(),
                    )
                    .unwrap_err(),
                errno!(EINVAL)
            );
            assert_eq!(err_input.bytes_read(), 0);
            assert_eq!(err_input.available(), 10);

            client.close(current_task);

            assert_eq!(
                *handler.received.lock(),
                vec![b"unconnected".to_vec(), b"connected".to_vec()]
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_kernel_datagram_capacity_wait_and_reconnect() {
        spawn_kernel_and_run_sync(|current_task| {
            // Fill a regular UnixSocket peer so a connected client registers a peer write waiter.
            let regular_server = new_unix_client(current_task, SocketType::Datagram);
            regular_server
                .downcast_socket::<UnixSocket>()
                .unwrap()
                .set_messages_capacity(SocketType::Datagram, SOCK_MIN_SNDBUF);
            let filler = new_unix_client(current_task, SocketType::Datagram);
            filler
                .ops
                .connect(&filler, current_task, SocketPeer::Handle(regular_server.clone()))
                .expect("connect filler");
            let chunk = vec![b'x'; SOCK_MIN_SNDBUF];
            let mut fill_input = VecInputBuffer::new(&chunk);
            assert_eq!(
                filler.write(current_task, &mut fill_input, &mut None, &mut Vec::new()).unwrap(),
                SOCK_MIN_SNDBUF
            );

            let client = new_unix_client(current_task, SocketType::Datagram);
            client
                .ops
                .connect(&client, current_task, SocketPeer::Handle(regular_server.clone()))
                .expect("connect regular server");
            let waiter = Waiter::new();
            client.wait_async(current_task, &waiter, FdEvents::POLLOUT, EventHandler::None);
            assert_eq!(
                regular_server.downcast_socket::<UnixSocket>().unwrap().lock().write_waiters.len(),
                1
            );

            // Reconnecting from the full regular peer to a kernel peer removes the old peer's
            // write waiter and wakes POLLOUT.
            let handler1 = RecordingHandler::new();
            let server1 = new_kernel_unix_datagram_socket(
                current_task,
                b"/k_dgram1".into(),
                handler1.clone(),
            )
            .expect("create first kernel datagram");
            client
                .ops
                .connect(&client, current_task, SocketPeer::Handle(server1))
                .expect("reconnect to kernel peer");
            assert!(
                regular_server
                    .downcast_socket::<UnixSocket>()
                    .unwrap()
                    .lock()
                    .write_waiters
                    .is_empty()
            );
            assert_eq!(waiter.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));
            assert_eq!(client.getpeername().unwrap(), SocketAddress::Unix(b"/k_dgram1".into()));

            let unix_client = client.downcast_socket::<UnixSocket>().unwrap();
            assert_eq!(unix_client.get_send_capacity(), SOCKET_DEFAULT_SIZE);
            unix_client.set_send_capacity(4096);
            assert_eq!(unix_client.get_send_capacity(), SOCKET_DEFAULT_SIZE);

            // Payloads exceeding `SOCKET_DEFAULT_SIZE` fail with EMSGSIZE before invoking the
            // handler.
            let oversized = vec![b'z'; SOCKET_DEFAULT_SIZE + 1];
            let mut oversized_input = VecInputBuffer::new(&oversized);
            assert_eq!(
                client
                    .write(current_task, &mut oversized_input, &mut None, &mut Vec::new())
                    .unwrap_err(),
                errno!(EMSGSIZE)
            );
            assert!(handler1.received.lock().is_empty());

            let kernel_waiter = Waiter::new();
            let canceler = client.wait_async(
                current_task,
                &kernel_waiter,
                FdEvents::POLLOUT,
                EventHandler::None,
            );
            canceler.cancel();

            let mut msg1 = VecInputBuffer::new(b"first");
            assert_eq!(
                client.write(current_task, &mut msg1, &mut None, &mut Vec::new()).unwrap(),
                5
            );

            // Reconnecting to a second kernel peer updates the destination cleanly.
            let handler2 = RecordingHandler::new();
            let server2 = new_kernel_unix_datagram_socket(
                current_task,
                b"/k_dgram2".into(),
                handler2.clone(),
            )
            .expect("create second kernel datagram");
            client
                .ops
                .connect(&client, current_task, SocketPeer::Handle(server2))
                .expect("reconnect to second kernel peer");
            assert_eq!(client.getpeername().unwrap(), SocketAddress::Unix(b"/k_dgram2".into()));

            let mut msg2 = VecInputBuffer::new(b"second");
            assert_eq!(
                client.write(current_task, &mut msg2, &mut None, &mut Vec::new()).unwrap(),
                6
            );

            client.close(current_task);
            filler.close(current_task);
            regular_server.close(current_task);

            assert_eq!(*handler1.received.lock(), vec![b"first".to_vec()]);
            assert_eq!(*handler2.received.lock(), vec![b"second".to_vec()]);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_kernel_datagram_type_mismatches() {
        spawn_kernel_and_run_sync(|current_task| {
            let handler = RecordingHandler::new();
            let path_server =
                new_kernel_unix_datagram_socket(current_task, b"/kd".into(), handler.clone())
                    .expect("create path kernel datagram");
            let abstract_server =
                new_kernel_unix_datagram_socket(current_task, b"\0kd".into(), handler)
                    .expect("create abstract kernel datagram");
            let kd_node = current_task
                .fs()
                .root()
                .create_node(current_task, "kd".into(), mode!(IFSOCK, 0o222), DeviceId::NONE)
                .expect("create kd node");
            kd_node
                .entry
                .node
                .set_bound_socket(path_server.clone())
                .expect("set_bound_socket should succeed");

            for sock_type in [SocketType::Stream, SocketType::SeqPacket] {
                let client = new_unix_client(current_task, sock_type);
                assert_eq!(
                    client
                        .ops
                        .connect(&client, current_task, SocketPeer::Handle(path_server.clone()))
                        .unwrap_err(),
                    errno!(EPROTOTYPE)
                );
                assert_eq!(
                    client
                        .ops
                        .connect(&client, current_task, SocketPeer::Handle(abstract_server.clone()))
                        .unwrap_err(),
                    errno!(ECONNREFUSED)
                );
                client.close(current_task);
            }

            // Non-datagram Unix sockets (such as SOCK_RDM) are rejected with EPROTOTYPE on
            // unconnected writes to a kernel datagram peer.
            let rdm_client = new_unix_client(current_task, SocketType::Rdm);
            let mut rdm_input = VecInputBuffer::new(b"x");
            let mut rdm_dest = Some(SocketAddress::Unix(b"/kd".into()));
            assert_eq!(
                rdm_client
                    .write(current_task, &mut rdm_input, &mut rdm_dest, &mut Vec::new())
                    .unwrap_err(),
                errno!(EPROTOTYPE)
            );
            rdm_client.close(current_task);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_kernel_datagram_selinux_unix_may_send() {
        spawn_kernel_with_selinux_and_run(async |current_task, security_server| {
            let policy_bytes = include_bytes!(
                "../../../../lib/selinux/testdata/micro_policies/hooks_tests_policy"
            )
            .to_vec();
            security_server.set_enforcing(false);
            security::selinuxfs_load_policy(current_task, policy_bytes).expect("load policy");

            let handler = RecordingHandler::new();
            let labeled_server = new_kernel_unix_datagram_socket(
                current_task,
                b"/k_labeled".into(),
                handler.clone(),
            )
            .expect("create labeled server");
            assert!(!labeled_server.fs_node().expect("labeled fs_node").is_private());

            let new_client = || {
                SocketFile::new_socket(
                    current_task,
                    SocketDomain::Unix,
                    SocketType::Datagram,
                    OpenFlags::RDWR,
                    SocketProtocol::default(),
                    /* kernel_private = */ false,
                )
                .expect("create client socket")
            };
            let client_file = new_client();
            let client = Socket::get_from_file(&client_file).expect("client socket");

            let connected_file = new_client();
            let connected = Socket::get_from_file(&connected_file).expect("connected socket");
            connected
                .ops
                .connect(connected, current_task, SocketPeer::Handle(labeled_server.clone()))
                .expect("connect while permissive");

            // Under enforcing mode, `hooks_tests_policy` denies `unix_dgram_socket` `create` and
            // `sendto` (`handle_unknown deny`), confirming both hooks run against the attached
            // `sockfs` node.
            security_server.set_enforcing(true);
            assert_eq!(
                new_kernel_unix_datagram_socket(current_task, b"/k_denied".into(), handler).err(),
                Some(errno!(EACCES))
            );
            assert_eq!(
                client
                    .ops
                    .connect(client, current_task, SocketPeer::Handle(labeled_server))
                    .unwrap_err(),
                errno!(EACCES)
            );
            let mut denied_input = VecInputBuffer::new(b"no");
            assert_eq!(
                connected
                    .write_unchecked(
                        current_task,
                        &mut denied_input,
                        &mut None,
                        &mut Vec::new(),
                        None,
                    )
                    .unwrap_err(),
                errno!(EACCES)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_uncommitted_input_buffer_forwards_peek_at_offset_zero() {
        #[derive(Debug)]
        struct CountingInputBuffer {
            inner: VecInputBuffer,
            peek_calls: usize,
            peek_each_calls: usize,
        }

        impl Buffer for CountingInputBuffer {
            fn segments_count(&self) -> Result<usize, Errno> {
                self.inner.segments_count()
            }
            fn peek_each_segment(
                &mut self,
                callback: &mut PeekBufferSegmentsCallback<'_>,
            ) -> Result<(), Errno> {
                self.inner.peek_each_segment(callback)
            }
        }

        impl InputBuffer for CountingInputBuffer {
            fn peek(&mut self, buffer: &mut [MaybeUninit<u8>]) -> Result<usize, Errno> {
                self.peek_calls += 1;
                self.inner.peek(buffer)
            }
            fn peek_each(
                &mut self,
                callback: &mut InputBufferCallback<'_>,
            ) -> Result<usize, Errno> {
                self.peek_each_calls += 1;
                self.inner.peek_each(callback)
            }
            fn available(&self) -> usize {
                self.inner.available()
            }
            fn bytes_read(&self) -> usize {
                self.inner.bytes_read()
            }
            fn drain(&mut self) -> usize {
                self.inner.drain()
            }
            fn advance(&mut self, length: usize) -> Result<(), Errno> {
                self.inner.advance(length)
            }
        }

        let mut inner = CountingInputBuffer {
            inner: VecInputBuffer::new(b"abcdef"),
            peek_calls: 0,
            peek_each_calls: 0,
        };
        {
            let mut uncommitted = UncommittedInputBuffer { inner: &mut inner, offset: 0 };
            assert_eq!(uncommitted.read_to_vec_exact(2).unwrap(), b"ab");
            assert_eq!(uncommitted.read_to_vec_exact(4).unwrap(), b"cdef");
        }
        assert_eq!(inner.peek_calls, 1);
        assert_eq!(inner.peek_each_calls, 1);
        assert_eq!(inner.bytes_read(), 0);
    }
}
