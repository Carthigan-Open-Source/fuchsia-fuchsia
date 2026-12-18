// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "512"]

use starnix_core::bpf::attachments::SetSockOptProgramResult;
use starnix_core::mm::{MemoryAccessor, MemoryAccessorExt};
use starnix_core::security;
use starnix_core::task::{CurrentTask, IpTables, WaitCallback, Waiter};
use starnix_core::time::TimeSpecPtr;
use starnix_core::vfs::socket::{
    MsgHdr, MsgHdrPtr, SockOptValue, Socket, SocketAddress, SocketDomain, SocketFile, SocketPeer,
    SocketProtocol, SocketShutdownFlags, SocketType, UnixSocket, parse_socket_address,
    recvmsg_impl, recvmsg_with_header, resolve_unix_socket_address, sendmsg_with_header,
    write_socket_address,
};
pub use starnix_core::vfs::socket::{
    recvfrom_impl as sys_recvfrom, sendmsg_impl as sys_sendmsg, sendto_impl as sys_sendto,
};
use starnix_core::vfs::{FdFlags, FdNumber, FsString, LookupContext};
use starnix_logging::{log_trace, track_stub};
use starnix_types::time::duration_from_timespec;
use starnix_uapi::errors::{EEXIST, EINPROGRESS, Errno};
use starnix_uapi::file_mode::FileMode;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    MSG_DONTWAIT, MSG_WAITFORONE, SHUT_RD, SHUT_RDWR, SHUT_WR, SOCK_CLOEXEC, SOCK_NONBLOCK,
    UIO_MAXIOV, errno, error, socklen_t, uapi,
};

pub type MMsgHdrPtr = UserRef<uapi::mmsghdr>;

struct MMsgHdr {
    hdr: MsgHdr,
    len: usize,
}

uapi::translate_data! {
    BidiTryFrom<MMsgHdr, uapi::mmsghdr> {
        hdr = msg_hdr;
        len = msg_len;
        .., Default::default()
    }
}

pub fn sys_socket(
    current_task: &CurrentTask,
    domain: u32,
    socket_type: u32,
    protocol: u32,
) -> Result<FdNumber, Errno> {
    let flags = socket_type & (SOCK_NONBLOCK | SOCK_CLOEXEC);
    let domain = parse_socket_domain(domain)?;
    let socket_type = parse_socket_type(domain, socket_type)?;
    // Should we use parse_socket_protocol here?
    let protocol = SocketProtocol::from_raw(protocol);
    let open_flags = socket_flags_to_open_flags(flags);
    let socket_file = SocketFile::new_socket(
        current_task,
        domain,
        socket_type,
        open_flags,
        protocol,
        /*kernel_private=*/ false,
    )?;

    let fd_flags = socket_flags_to_fd_flags(flags);
    let fd = current_task.add_file(socket_file, fd_flags)?;
    Ok(fd)
}

fn socket_flags_to_open_flags(flags: u32) -> OpenFlags {
    OpenFlags::RDWR
        | if flags & SOCK_NONBLOCK != 0 { OpenFlags::NONBLOCK } else { OpenFlags::empty() }
}

fn socket_flags_to_fd_flags(flags: u32) -> FdFlags {
    if flags & SOCK_CLOEXEC != 0 { FdFlags::CLOEXEC } else { FdFlags::empty() }
}

fn parse_socket_domain(domain: u32) -> Result<SocketDomain, Errno> {
    SocketDomain::from_raw(domain.try_into().map_err(|_| errno!(EAFNOSUPPORT))?).ok_or_else(|| {
        track_stub!(TODO("https://fxbug.dev/322875074"), "parse socket domain", domain);
        errno!(EAFNOSUPPORT)
    })
}

fn parse_socket_type(domain: SocketDomain, socket_type: u32) -> Result<SocketType, Errno> {
    let socket_type = SocketType::from_raw(socket_type & 0xf).ok_or_else(|| {
        track_stub!(TODO("https://fxbug.dev/322875418"), "parse socket type", socket_type);
        errno!(EINVAL)
    })?;
    // For AF_UNIX, SOCK_RAW sockets are treated as if they were SOCK_DGRAM.
    Ok(if domain == SocketDomain::Unix && socket_type == SocketType::Raw {
        SocketType::Datagram
    } else {
        socket_type
    })
}

fn parse_socket_protocol(
    domain: SocketDomain,
    socket_type: SocketType,
    protocol: u32,
) -> Result<SocketProtocol, Errno> {
    let protocol = SocketProtocol::from_raw(protocol);
    if domain == SocketDomain::Inet {
        match (socket_type, protocol) {
            (SocketType::Raw, _) => {
                // Should we have different behavior error when called by root?
                return error!(EPROTONOSUPPORT);
            }
            (SocketType::Datagram, SocketProtocol::UDP) => (),
            (SocketType::Datagram, _) => return error!(EPROTONOSUPPORT),
            (SocketType::Stream, SocketProtocol::TCP) => (),
            (SocketType::Stream, _) => return error!(EPROTONOSUPPORT),
            _ => (),
        }
    }
    Ok(protocol)
}

// See "Autobind feature" section of https://man7.org/linux/man-pages/man7/unix.7.html
fn generate_autobind_address() -> FsString {
    let mut bytes = [0u8; 4];
    starnix_crypto::cprng_draw(&mut bytes);
    let value = u32::from_ne_bytes(bytes) & 0xFFFFF;
    format!("\0{value:05x}").into()
}

// Minimum IPv6 sockaddr length before sin6_scope_id (RFC 2133), matching Linux SIN6_LEN_RFC2133.
const SIN6_LEN_RFC2133: usize = 24;

pub fn sys_bind(
    current_task: &CurrentTask,
    fd: FdNumber,
    user_socket_address: UserAddress,
    user_address_length: usize,
) -> Result<(), Errno> {
    let file = current_task.get_file(fd)?;
    let socket = Socket::get_from_file(&file)?;
    let address = parse_socket_address(current_task, user_socket_address, user_address_length)?;
    if !address.valid_for_domain(socket.domain) {
        return match socket.domain {
            SocketDomain::Unix
            | SocketDomain::Vsock
            | SocketDomain::Netlink
            | SocketDomain::Key
            | SocketDomain::Packet
            | SocketDomain::Qipcrtr => error!(EINVAL),
            SocketDomain::Inet => {
                if user_address_length < std::mem::size_of::<uapi::sockaddr_in>() {
                    return error!(EINVAL);
                }
                if address == SocketAddress::Unspecified {
                    if let Ok(local_addr) = socket.getsockname() {
                        if local_addr.maybe_inet_port().unwrap_or(0) != 0 {
                            return Ok(());
                        }
                    }
                }
                error!(EAFNOSUPPORT)
            }
            SocketDomain::Inet6 => {
                if user_address_length < SIN6_LEN_RFC2133 {
                    error!(EINVAL)
                } else {
                    error!(EAFNOSUPPORT)
                }
            }
        };
    }
    security::check_socket_bind_access(current_task, socket, &address)?;
    match address {
        SocketAddress::Unspecified => return error!(EINVAL),
        SocketAddress::Unix(mut name) => {
            if name.is_empty() {
                // If the name is empty, then we're supposed to generate an
                // autobind address, which is always abstract.
                name = generate_autobind_address();
            }
            // If there is a null byte at the start of the sun_path, then the
            // address is abstract.
            if name[0] == b'\0' {
                current_task.running_state().abstract_socket_namespace.bind(
                    current_task,
                    name,
                    socket,
                )?;
            } else {
                let mode = file.node().info().mode.with_type(FileMode::IFSOCK);
                let (parent, basename) = current_task.lookup_parent_at(
                    &mut LookupContext::default(),
                    FdNumber::AT_FDCWD,
                    name.as_ref(),
                )?;

                parent
                    .bind_socket(
                        current_task,
                        basename,
                        socket.clone(),
                        SocketAddress::Unix(name.clone()),
                        mode,
                    )
                    .map_err(|errno| if errno == EEXIST { errno!(EADDRINUSE) } else { errno })?;
            }
        }
        SocketAddress::Vsock { port, .. } => {
            current_task.running_state().abstract_vsock_namespace.bind(
                current_task,
                port,
                socket,
            )?;
        }
        SocketAddress::Inet(_)
        | SocketAddress::Inet6(_)
        | SocketAddress::Netlink(_)
        | SocketAddress::Packet(_)
        | SocketAddress::Qipcrtr(_) => socket.bind(current_task, address)?,
    }

    Ok(())
}

pub fn sys_listen(current_task: &CurrentTask, fd: FdNumber, backlog: i32) -> Result<(), Errno> {
    let file = current_task.get_file(fd)?;
    let socket = Socket::get_from_file(&file)?;
    socket.listen(current_task, backlog)?;
    Ok(())
}

pub fn sys_accept(
    current_task: &CurrentTask,
    fd: FdNumber,
    user_socket_address: UserAddress,
    user_address_length: UserRef<socklen_t>,
) -> Result<FdNumber, Errno> {
    sys_accept4(current_task, fd, user_socket_address, user_address_length, 0)
}

pub fn sys_accept4(
    current_task: &CurrentTask,
    fd: FdNumber,
    user_socket_address: UserAddress,
    user_address_length: UserRef<socklen_t>,
    flags: u32,
) -> Result<FdNumber, Errno> {
    let file = current_task.get_file(fd)?;
    let listening_socket = Socket::get_from_file(&file)?;
    let accepted_socket =
        file.blocking_op(current_task, FdEvents::POLLIN | FdEvents::POLLHUP, None, || {
            listening_socket.accept(current_task)
        })?;

    if !user_socket_address.is_null() {
        let address_bytes = accepted_socket.getpeername()?.to_bytes();
        write_socket_address(
            current_task,
            user_socket_address,
            user_address_length,
            &address_bytes,
        )?;
    }

    let open_flags = socket_flags_to_open_flags(flags);
    let accepted_socket_file = SocketFile::from_socket(
        current_task,
        accepted_socket,
        open_flags,
        /* kernel_private= */ false,
    )?;
    let listening_socket = SocketFile::get_from_file(&file)?;
    let accepted_socket = SocketFile::get_from_file(&accepted_socket_file)?;
    security::socket_accept(current_task, listening_socket, accepted_socket)?;
    let fd_flags = if flags & SOCK_CLOEXEC != 0 { FdFlags::CLOEXEC } else { FdFlags::empty() };
    let accepted_fd = current_task.add_file(accepted_socket_file, fd_flags)?;
    Ok(accepted_fd)
}

pub fn sys_connect(
    current_task: &CurrentTask,
    fd: FdNumber,
    user_socket_address: UserAddress,
    user_address_length: usize,
) -> Result<(), Errno> {
    let client = current_task.get_file(fd)?;
    let client = SocketFile::get_from_file(&client)?;
    let address = parse_socket_address(current_task, user_socket_address, user_address_length)?;
    let domain = client.socket().domain;
    if address != SocketAddress::Unspecified && !address.valid_for_domain(domain) {
        match domain {
            SocketDomain::Inet => {
                if user_address_length < std::mem::size_of::<uapi::sockaddr_in>() {
                    return error!(EINVAL);
                }
                return error!(EAFNOSUPPORT);
            }
            SocketDomain::Inet6 => {
                if !(matches!(address, SocketAddress::Inet(_))
                    && client.socket().socket_type == SocketType::Datagram)
                {
                    if user_address_length < SIN6_LEN_RFC2133 {
                        return error!(EINVAL);
                    }
                    return error!(EAFNOSUPPORT);
                }
            }
            SocketDomain::Unix => return error!(EINVAL),
            _ => {}
        }
    }
    let peer = match address {
        SocketAddress::Unspecified => SocketPeer::Address(address),
        SocketAddress::Unix(ref name) => {
            log_trace!("connect to unix socket named \"{name}\"");
            if name.is_empty() {
                return error!(ECONNREFUSED);
            }
            SocketPeer::Handle(resolve_unix_socket_address(current_task, name.as_ref())?)
        }
        // TODO(https://fxbug.dev/445433238): Connect not available for AF_VSOCK
        SocketAddress::Vsock { .. } => return error!(ENOSYS),
        SocketAddress::Inet(ref addr) | SocketAddress::Inet6(ref addr) => {
            log_trace!("connect to inet socket named {:?}", addr);
            SocketPeer::Address(address)
        }
        SocketAddress::Netlink(_) => SocketPeer::Address(address),
        SocketAddress::Packet(ref addr) => {
            log_trace!("connect to packet socket named {:?}", addr);
            SocketPeer::Address(address)
        }
        SocketAddress::Qipcrtr(ref addr) => {
            log_trace!("connect to qipcrtr socket named {:?}", addr);
            SocketPeer::Address(address)
        }
    };
    let result = client.connect(current_task, peer.clone());

    if client.file().is_non_blocking() {
        return result;
    }

    match result {
        // EINPROGRESS may be returned for inet sockets when `connect()` is completed
        // asynchronously.
        Err(errno) if errno.code == EINPROGRESS => {
            let waiter = Waiter::new();
            client.file().wait_async(
                current_task,
                &waiter,
                FdEvents::POLLOUT,
                WaitCallback::none(),
            );
            if !client.file().query_events(current_task)?.contains(FdEvents::POLLOUT) {
                waiter.wait(current_task)?;
            }
            client.connect(current_task, peer)
        }
        // TODO(tbodt): Support blocking when the UNIX domain socket queue fills up. This one's
        // weird because as far as I can tell, removing a socket from the queue does not actually
        // trigger FdEvents on anything.
        result => result,
    }
}

pub fn sys_getsockname(
    current_task: &CurrentTask,
    fd: FdNumber,
    user_socket_address: UserAddress,
    user_address_length: UserRef<socklen_t>,
) -> Result<(), Errno> {
    let file = current_task.get_file(fd)?;
    let socket = Socket::get_from_file(&file)?;
    security::check_socket_getsockname_access(current_task, socket)?;
    let address_bytes = socket.getsockname()?.to_bytes();

    write_socket_address(current_task, user_socket_address, user_address_length, &address_bytes)?;

    Ok(())
}

pub fn sys_getpeername(
    current_task: &CurrentTask,
    fd: FdNumber,
    user_socket_address: UserAddress,
    user_address_length: UserRef<socklen_t>,
) -> Result<(), Errno> {
    let file = current_task.get_file(fd)?;
    let socket = Socket::get_from_file(&file)?;
    security::check_socket_getpeername_access(current_task, socket)?;
    let address_bytes = socket.getpeername()?.to_bytes();

    write_socket_address(current_task, user_socket_address, user_address_length, &address_bytes)?;

    Ok(())
}

pub fn sys_socketpair(
    current_task: &CurrentTask,
    domain: u32,
    socket_type: u32,
    protocol: u32,
    user_sockets: UserRef<[FdNumber; 2]>,
) -> Result<(), Errno> {
    let flags = socket_type & (SOCK_NONBLOCK | SOCK_CLOEXEC);
    let domain = parse_socket_domain(domain)?;
    if !matches!(domain, SocketDomain::Unix | SocketDomain::Inet) {
        return error!(EAFNOSUPPORT);
    }
    let socket_type = parse_socket_type(domain, socket_type)?;
    let _protocol = parse_socket_protocol(domain, socket_type, protocol)?;
    if domain != SocketDomain::Unix {
        return error!(EOPNOTSUPP);
    }
    let open_flags = socket_flags_to_open_flags(flags);

    let (left, right) = UnixSocket::new_pair(current_task, domain, socket_type, open_flags)?;

    let fd_flags = socket_flags_to_fd_flags(flags);
    // TODO: Eventually this will need to allocate two fd numbers (each of which could
    // potentially fail), and only populate the fd numbers (which can't fail) if both allocations
    // succeed.
    let left_fd = current_task.add_file(left, fd_flags)?;
    let right_fd = current_task.add_file(right, fd_flags)?;

    let fds = [left_fd, right_fd];
    log_trace!("socketpair -> [{:#x}, {:#x}]", fds[0].raw(), fds[1].raw());
    current_task.write_object(user_sockets, &fds)?;

    Ok(())
}

pub fn sys_recvmsg(
    current_task: &CurrentTask,
    fd: FdNumber,
    user_message_header: MsgHdrPtr,
    flags: u32,
) -> Result<usize, Errno> {
    recvmsg_impl(current_task, fd, &mut user_message_header.into(), flags)
}

pub fn sys_recvmmsg(
    current_task: &CurrentTask,
    fd: FdNumber,
    user_mmsgvec: MMsgHdrPtr,
    vlen: u32,
    mut flags: u32,
    user_timeout: TimeSpecPtr,
) -> Result<usize, Errno> {
    let file = current_task.get_file(fd)?;
    if !file.node().is_sock() {
        return error!(ENOTSOCK);
    }

    if vlen > UIO_MAXIOV {
        return error!(EINVAL);
    }

    let deadline = if user_timeout.is_null() {
        None
    } else {
        let ts = current_task.read_object(user_timeout)?;
        Some(zx::MonotonicInstant::after(duration_from_timespec(ts)?))
    };

    let mut index = 0usize;
    while index < vlen as usize {
        let current_ptr = user_mmsgvec.at(index)?;
        let mut current_mmsghdr = MMsgHdr::try_from(current_task.read_object(current_ptr)?)
            .map_err(|_| errno!(EINVAL))?;
        match recvmsg_with_header(
            current_task,
            &file,
            (&mut current_mmsghdr.hdr).into(),
            flags,
            deadline,
        ) {
            Err(error) => {
                if index == 0 {
                    return Err(error);
                }
                break;
            }
            Ok(bytes_read) => {
                current_mmsghdr.len = bytes_read;
                let current_mmsghdr =
                    uapi::mmsghdr::try_from(current_mmsghdr).map_err(|_| errno!(EINVAL))?;
                current_task.write_object(current_ptr, &current_mmsghdr)?;
            }
        }
        index += 1;
        if flags & MSG_WAITFORONE != 0 {
            flags |= MSG_DONTWAIT;
        }
    }
    Ok(index)
}

pub fn sys_sendmmsg(
    current_task: &CurrentTask,
    fd: FdNumber,
    user_mmsgvec: MMsgHdrPtr,
    mut vlen: u32,
    flags: u32,
) -> Result<usize, Errno> {
    let file = current_task.get_file(fd)?;
    if !file.node().is_sock() {
        return error!(ENOTSOCK);
    }

    // vlen is capped at UIO_MAXIOV.
    if vlen > UIO_MAXIOV {
        vlen = UIO_MAXIOV;
    }

    let mut index = 0usize;
    while index < vlen as usize {
        let current_ptr = user_mmsgvec.at(index)?;
        let mut current_mmsghdr = MMsgHdr::try_from(current_task.read_object(current_ptr)?)
            .map_err(|_| errno!(EINVAL))?;
        match sendmsg_with_header(current_task, &file, &current_mmsghdr.hdr, flags) {
            Err(error) => {
                if index == 0 {
                    return Err(error);
                }
                break;
            }
            Ok(bytes_read) => {
                current_mmsghdr.len = bytes_read;
                let current_mmsghdr =
                    uapi::mmsghdr::try_from(current_mmsghdr).map_err(|_| errno!(EINVAL))?;
                current_task.write_object(current_ptr, &current_mmsghdr)?;
            }
        }
        index += 1;
    }
    Ok(index)
}

pub fn sys_getsockopt(
    current_task: &CurrentTask,
    fd: FdNumber,
    level: u32,
    optname: u32,
    user_optval: UserAddress,
    user_optlen: UserRef<socklen_t>,
) -> Result<(), Errno> {
    let file = current_task.get_file(fd)?;
    let socket = Socket::get_from_file(&file)?;

    let optlen = current_task.read_object(user_optlen)?;
    let user_opt = SockOptValue::from_user(user_optval, optlen)?;
    let buffer_size = user_opt.len();

    let result = if socket.domain.is_inet() && IpTables::can_handle_getsockopt(level, optname) {
        current_task.kernel().iptables().getsockopt(current_task, socket, optname, user_opt)
    } else {
        socket.getsockopt(current_task, level, optname, optlen)
    };

    // Linux getsockopt allows the user to pass a buffer smaller than the option's
    // actual size, in which case the kernel truncates the returned value to fit
    // the buffer and returns success.
    let result = result.map(|mut optval| {
        optval.truncate(buffer_size);
        optval
    });

    // Even if `getsockopt()` above returned an error we still need to run
    // the eBPF program - it may handle the error.
    let root_cgroup = current_task.kernel().ebpf_state.attachments.root_cgroup();
    let optval = root_cgroup.run_getsockopt_prog(
        current_task,
        level,
        optname,
        result,
        buffer_size,
        socket,
    )?;

    assert!(optval.len() <= buffer_size);
    current_task.write_memory(user_optval, &optval)?;
    current_task.write_object(user_optlen, &(optval.len() as u32))?;

    Ok(())
}

pub fn sys_setsockopt(
    current_task: &CurrentTask,
    fd: FdNumber,
    level: u32,
    optname: u32,
    user_optval: UserAddress,
    optlen: socklen_t,
) -> Result<(), Errno> {
    let file = current_task.get_file(fd)?;
    let socket = Socket::get_from_file(&file)?;

    let user_opt = SockOptValue::from_user(user_optval, optlen)?;

    // Run eBPF program if any.
    let root_cgroup = current_task.kernel().ebpf_state.attachments.root_cgroup();
    let optval =
        match root_cgroup.run_setsockopt_prog(current_task, level, optname, user_opt, socket) {
            SetSockOptProgramResult::Allow(value) => value,
            SetSockOptProgramResult::Fail(errno) => return Err(errno),
            SetSockOptProgramResult::Bypass => return Ok(()), // The option was handled by eBPF.
        };

    if socket.domain.is_inet() && IpTables::can_handle_setsockopt(level, optname) {
        current_task.kernel().iptables().setsockopt(current_task, socket, optname, optval)
    } else {
        socket.setsockopt(current_task, level, optname, optval)
    }
}

pub fn sys_shutdown(current_task: &CurrentTask, fd: FdNumber, how: u32) -> Result<(), Errno> {
    let file = current_task.get_file(fd)?;
    let socket = Socket::get_from_file(&file)?;
    let how = match how {
        SHUT_RD => SocketShutdownFlags::READ,
        SHUT_WR => SocketShutdownFlags::WRITE,
        SHUT_RDWR => SocketShutdownFlags::READ | SocketShutdownFlags::WRITE,
        _ => return error!(EINVAL),
    };
    socket.shutdown(current_task, how)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use starnix_core::mm::IOVecPtr;
    use starnix_core::testing::{map_memory, spawn_kernel_and_run};
    use starnix_core::vfs::buffers::{AncillaryData, UnixControlData, VecInputBuffer};
    use starnix_uapi::{AF_INET, AF_UNIX, MSG_CTRUNC, SOCK_STREAM};
    use std::sync::Arc;

    #[::fuchsia::test]
    async fn test_socketpair_invalid_arguments() {
        spawn_kernel_and_run(async |current_task| {
            assert_eq!(
                sys_socketpair(
                    current_task,
                    AF_INET as u32,
                    SOCK_STREAM,
                    0,
                    UserRef::new(UserAddress::default())
                ),
                error!(EPROTONOSUPPORT)
            );
            assert_eq!(
                sys_socketpair(
                    current_task,
                    AF_UNIX as u32,
                    7,
                    0,
                    UserRef::new(UserAddress::default())
                ),
                error!(EINVAL)
            );
            assert_eq!(
                sys_socketpair(
                    current_task,
                    AF_UNIX as u32,
                    SOCK_STREAM,
                    0,
                    UserRef::new(UserAddress::default())
                ),
                error!(EFAULT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_generate_autobind_address() {
        let address = generate_autobind_address();
        assert_eq!(address.len(), 6);
        assert_eq!(address[0], 0);
        for byte in address[1..].iter() {
            match byte {
                b'0'..=b'9' | b'a'..=b'f' => {
                    // Ok.
                }
                bad => {
                    panic!("bad byte: {bad}");
                }
            }
        }
    }

    #[::fuchsia::test]
    async fn test_recvmmsg_null_control_nonzero_controllen() {
        spawn_kernel_and_run(async |current_task| {
            let (dgram_tx_file, dgram_rx_file) = UnixSocket::new_pair(
                current_task,
                SocketDomain::Unix,
                SocketType::Datagram,
                OpenFlags::RDWR,
            )
            .expect("new_pair dgram");
            let dgram_tx = Socket::get_from_file(&dgram_tx_file).expect("dgram_tx");
            let dgram_rx_fd =
                current_task.add_file(dgram_rx_file, FdFlags::empty()).expect("add dgram_rx_fd");

            dgram_tx
                .write(current_task, &mut VecInputBuffer::new(b"one"), &mut None, &mut Vec::new())
                .expect("write one");
            let passed_mmsg = SocketFile::new_socket(
                current_task,
                SocketDomain::Unix,
                SocketType::Datagram,
                OpenFlags::RDWR,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("passed mmsg socket");
            let weak_passed_mmsg =
                Arc::downgrade(Socket::get_from_file(&passed_mmsg).expect("passed mmsg inner"));
            let mut mmsg_ancillary =
                vec![AncillaryData::Unix(UnixControlData::Rights(vec![passed_mmsg]))];
            dgram_tx
                .write(
                    current_task,
                    &mut VecInputBuffer::new(b"two"),
                    &mut None,
                    &mut mmsg_ancillary,
                )
                .expect("write two");

            let buf_addr = map_memory(current_task, UserAddress::default(), 4096);
            let iov0_addr = (buf_addr + 64usize).expect("iov0_addr");
            let iov1_addr = (buf_addr + 128usize).expect("iov1_addr");
            let out0_addr = (buf_addr + 192usize).expect("out0_addr");
            let out1_addr = (buf_addr + 256usize).expect("out1_addr");
            let mmsg_addr = (buf_addr + 512usize).expect("mmsg_addr");

            current_task
                .write_object(
                    UserRef::new(iov0_addr),
                    &uapi::iovec { iov_base: out0_addr.into(), iov_len: 16 },
                )
                .expect("write iov0");
            current_task
                .write_object(
                    UserRef::new(iov1_addr),
                    &uapi::iovec { iov_base: out1_addr.into(), iov_len: 16 },
                )
                .expect("write iov1");

            let mmsg_ptr = MMsgHdrPtr::new(mmsg_addr);
            for (idx, iov_addr) in [(0, iov0_addr), (1, iov1_addr)] {
                let mmsg = uapi::mmsghdr::try_from(MMsgHdr {
                    hdr: MsgHdr {
                        name: UserAddress::NULL,
                        name_len: 0,
                        iov: IOVecPtr::new(iov_addr),
                        iovlen: 1usize.into(),
                        control: UserAddress::NULL,
                        control_len: 64,
                        flags: u32::MAX,
                    },
                    len: 0,
                })
                .expect("mmsghdr");
                current_task
                    .write_object(mmsg_ptr.at(idx).expect("mmsg at"), &mmsg)
                    .expect("write mmsghdr");
            }

            assert_eq!(
                sys_recvmmsg(current_task, dgram_rx_fd, mmsg_ptr, 2, 0, TimeSpecPtr::default()),
                Ok(2)
            );
            let mmsg0 = MMsgHdr::try_from(
                current_task.read_object(mmsg_ptr.at(0).expect("mmsg0")).expect("read mmsg0"),
            )
            .expect("mmsg0 conversion");
            assert_eq!(mmsg0.len, 3);
            assert_eq!(mmsg0.hdr.control_len, 0);
            assert_eq!(mmsg0.hdr.flags, 0);

            let mmsg1 = MMsgHdr::try_from(
                current_task.read_object(mmsg_ptr.at(1).expect("mmsg1")).expect("read mmsg1"),
            )
            .expect("mmsg1 conversion");
            assert_eq!(mmsg1.len, 3);
            assert_eq!(mmsg1.hdr.control_len, 0);
            assert_eq!(mmsg1.hdr.flags, MSG_CTRUNC);

            current_task.trigger_delayed_releaser();
            assert!(weak_passed_mmsg.upgrade().is_none());
        })
        .await;
    }
}
