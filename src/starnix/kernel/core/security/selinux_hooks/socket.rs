// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::audit::Auditable;
use super::{
    FsNodeSidAndClass, NonPrivateFsNode, NonPrivateSocket, NonPrivateSocketFile,
    SecurityContextToken, build_permission_check, check_permission, current_task_state,
    fs_node_effective_sid_and_class,
};
use crate::task::CurrentTask;
use crate::vfs::socket::{
    Socket, SocketAddress, SocketDomain, SocketPeer, SocketProtocol, SocketShutdownFlags,
    SocketType,
};
use selinux::permission_check::PermissionCheck;
use selinux::{
    CommonFsNodePermission, CommonSocketPermission, ForClass, FsNodeClass, InitialSid,
    KernelPermission, PolicyCap, SecurityId, SecurityServer, SocketClass, TaskAttrs,
    UnixStreamSocketPermission,
};
use starnix_logging::track_stub;
use starnix_uapi::errors::Errno;
use starnix_uapi::{
    NETLINK_AUDIT, NETLINK_CONNECTOR, NETLINK_CRYPTO, NETLINK_DNRTMSG, NETLINK_FIB_LOOKUP,
    NETLINK_FIREWALL, NETLINK_GENERIC, NETLINK_IP6_FW, NETLINK_ISCSI, NETLINK_KOBJECT_UEVENT,
    NETLINK_NETFILTER, NETLINK_NFLOG, NETLINK_RDMA, NETLINK_ROUTE, NETLINK_SCSITRANSPORT,
    NETLINK_SELINUX, NETLINK_SOCK_DIAG, NETLINK_XFRM, errno,
};

/// Checks that `current_task` has the specified `permission` for the `socket_node`.
pub(super) fn has_socket_permission(
    permission_check: &PermissionCheck<'_>,
    current_task: &CurrentTask,
    subject_sid: SecurityId,
    socket_node: NonPrivateFsNode<'_>,
    permission: impl ForClass<SocketClass, Output = KernelPermission>,
    audit_context: Auditable<'_>,
) -> Result<(), Errno> {
    let FsNodeSidAndClass { sid: socket_sid, class: socket_class } =
        fs_node_effective_sid_and_class(socket_node);
    let FsNodeClass::Socket(socket_class) = socket_class else {
        panic!("socket API called for non-Socket class")
    };

    let audit_context = [audit_context, socket_node.into()];
    check_permission(
        permission_check,
        current_task,
        subject_sid,
        socket_sid,
        permission.for_class(socket_class),
        (&audit_context).into(),
    )
}

/// Computes the socket security class for `domain`, `socket_type` and `protocol`.
fn compute_socket_security_class(
    security_server: &SecurityServer,
    domain: SocketDomain,
    socket_type: SocketType,
    protocol: SocketProtocol,
) -> SocketClass {
    let use_extended_classes =
        || security_server.is_policycap_enabled(PolicyCap::ExtendedSocketClass);
    match domain {
        SocketDomain::Unix => match socket_type {
            SocketType::Stream | SocketType::SeqPacket => SocketClass::UnixStreamSocket,
            SocketType::Raw | SocketType::Datagram => SocketClass::UnixDgramSocket,

            // This combination of domain & type has no unique security class.
            SocketType::Rdm | SocketType::Dccp | SocketType::Packet => SocketClass::Socket,
        },
        SocketDomain::Inet | SocketDomain::Inet6 => match socket_type {
            SocketType::Stream => match protocol {
                SocketProtocol::IP | SocketProtocol::TCP => SocketClass::TcpSocket,

                // Protocols other than TCP receive a dedicated security class if extended socket
                // classes are enabled in the policy.
                SocketProtocol::SCTP if use_extended_classes() => SocketClass::SctpSocket,

                // Otherwise allow protocols to be treated "rawip_socket", pending a dedicated
                // security class being introduced.
                _ => SocketClass::RawIpSocket,
            },
            SocketType::Datagram => match protocol {
                SocketProtocol::IP | SocketProtocol::UDP | SocketProtocol::UDPLITE => {
                    SocketClass::UdpSocket
                }

                // Protocols other than UDP & UDP-Lite receive a dedicated security class if
                // extended socket classes are enabled in the policy.
                SocketProtocol::ICMP | SocketProtocol::ICMPV6 if use_extended_classes() => {
                    SocketClass::IcmpSocket
                }

                // Otherwise allow protocols to be treated "rawip_socket", pending a dedicated
                // security class being introduced.
                _ => SocketClass::RawIpSocket,
            },
            SocketType::Raw => SocketClass::RawIpSocket,

            // This combination of domain & type has no unique security class, so default to the
            // "rawip_socket" class until/unless some more specific class is introduced.
            SocketType::SeqPacket | SocketType::Rdm | SocketType::Dccp | SocketType::Packet => {
                SocketClass::RawIpSocket
            }
        },
        SocketDomain::Netlink => match protocol.as_raw() {
            NETLINK_ROUTE => SocketClass::NetlinkRouteSocket,
            NETLINK_FIREWALL => SocketClass::NetlinkFirewallSocket,
            NETLINK_SOCK_DIAG => SocketClass::NetlinkTcpDiagSocket,
            NETLINK_NFLOG => SocketClass::NetlinkNflogSocket,
            NETLINK_XFRM => SocketClass::NetlinkXfrmSocket,
            NETLINK_SELINUX => SocketClass::NetlinkSelinuxSocket,
            NETLINK_ISCSI => SocketClass::NetlinkIscsiSocket,
            NETLINK_AUDIT => SocketClass::NetlinkAuditSocket,
            NETLINK_FIB_LOOKUP => SocketClass::NetlinkFibLookupSocket,
            NETLINK_CONNECTOR => SocketClass::NetlinkConnectorSocket,
            NETLINK_NETFILTER => SocketClass::NetlinkNetfilterSocket,
            NETLINK_IP6_FW => SocketClass::NetlinkIp6FwSocket,
            NETLINK_DNRTMSG => SocketClass::NetlinkDnrtSocket,
            NETLINK_KOBJECT_UEVENT => SocketClass::NetlinkKobjectUeventSocket,
            NETLINK_GENERIC => SocketClass::NetlinkGenericSocket,
            NETLINK_SCSITRANSPORT => SocketClass::NetlinkScsitransportSocket,
            NETLINK_RDMA => SocketClass::NetlinkRdmaSocket,
            NETLINK_CRYPTO => SocketClass::NetlinkCryptoSocket,

            // Other Netlink protocols (such as NETLINK_ECRYPTFS, NETLINK_SMC, NETLINK_USERSOCK,
            // dynamically registered custom protocols, and unknown values) have no specific
            // netlink security class equivalent.
            _ => SocketClass::NetlinkSocket,
        },
        SocketDomain::Vsock if use_extended_classes() => SocketClass::VsockSocket,
        SocketDomain::Qipcrtr if use_extended_classes() => SocketClass::QipcrtrSocket,
        SocketDomain::Vsock | SocketDomain::Qipcrtr => SocketClass::Socket,
        SocketDomain::Packet => SocketClass::PacketSocket,
        SocketDomain::Key => SocketClass::KeySocket,
    }
}

/// Returns the SID to apply to a new socket of `new_socket_class` created by `current_task`.
/// Panics if called before any policy has been loaded.
pub(super) fn compute_new_socket_sid(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    new_socket_class: SocketClass,
) -> Result<SecurityId, Errno> {
    let TaskAttrs { current_sid, sockcreate_sid, .. } = *current_task_state(current_task);
    if let Some(sid) = sockcreate_sid {
        return Ok(sid);
    }

    // `compute_create_sid` fails if the computed security context is invalid under the policy
    // (for example, an unauthorized role/type combination or a non-overlapping `glblub` range).
    let permission_check = build_permission_check(current_task, security_server);
    permission_check
        .compute_create_sid(current_sid, current_sid, new_socket_class.into(), b"")
        .map_err(|_| errno!(EPERM))
}

/// Checks that `current_task` has permission to create a socket with `domain`, `socket_type` and
/// `protocol`.
pub(in crate::security) fn check_socket_create_access(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    domain: SocketDomain,
    socket_type: SocketType,
    protocol: SocketProtocol,
) -> Result<(), Errno> {
    let current_sid = current_task_state(current_task).current_sid;
    let new_socket_class =
        compute_socket_security_class(security_server, domain, socket_type, protocol);
    let new_socket_sid = compute_new_socket_sid(security_server, current_task, new_socket_class)?;

    check_permission(
        &build_permission_check(current_task, security_server),
        current_task,
        current_sid,
        new_socket_sid,
        CommonFsNodePermission::Create.for_class(new_socket_class),
        current_task.into(),
    )
}

/// Sets the peer security context for each socket in the pair.
pub(in crate::security) fn socket_socketpair(
    left: NonPrivateSocketFile<'_>,
    right: NonPrivateSocketFile<'_>,
) -> Result<(), Errno> {
    let left_sid = fs_node_effective_sid_and_class(left.node()).sid;
    let right_sid = fs_node_effective_sid_and_class(right.node()).sid;
    *left.socket().security_state.state.peer_sid.lock() = Some(right_sid);
    *right.socket().security_state.state.peer_sid.lock() = Some(left_sid);
    Ok(())
}

/// Computes and sets the security class and label for `socket`.
pub(in crate::security) fn socket_post_create(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    socket: NonPrivateSocket<'_>,
) {
    let socket_node = socket.fs_node().expect("socket_post_create without FsNode");
    let socket_class = compute_socket_security_class(
        security_server,
        socket.domain,
        socket.socket_type,
        socket.protocol,
    );
    let sid = if security_server.has_policy() {
        compute_new_socket_sid(security_server, current_task, socket_class)
            .unwrap_or_else(|_| InitialSid::Unlabeled.into())
    } else {
        // Sockets created before policy load receive the `kernel` initial SID.
        InitialSid::Kernel.into()
    };
    socket_node.selinux_state().set_sid_and_class(sid, socket_class.into());
}

/// Checks that `current_task` has the right permissions to perform a bind operation on
/// `socket`.
pub(in crate::security) fn check_socket_bind_access(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    socket: NonPrivateSocket<'_>,
    _socket_address: &SocketAddress,
) -> Result<(), Errno> {
    let Some(socket_node) = socket.fs_node() else {
        track_stub!(TODO("https://fxbug.dev/414583985"), "check_socket_bind_access without FsNode");
        return Ok(());
    };

    let current_sid = current_task_state(current_task).current_sid;

    // TODO: https://fxbug.dev/407966325 - Add checks for `name_bind` between the socket and the SID
    // of the port number, and for `node_bind` between the socket and the SID of the IP address.
    has_socket_permission(
        &build_permission_check(current_task, security_server),
        current_task,
        current_sid,
        socket_node,
        CommonSocketPermission::Bind,
        current_task.into(),
    )
}

/// Checks that `current_task` has the right permissions to initiate a connection with
/// `socket`.
pub(in crate::security) fn check_socket_connect_access(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    socket: NonPrivateSocketFile<'_>,
    _socket_peer: &SocketPeer,
) -> Result<(), Errno> {
    let current_sid = current_task_state(current_task).current_sid;

    // TODO: https://fxbug.dev/407966325 - Add checks for `name_connect` between the socket and the
    // SID of the port number for TCP sockets.
    has_socket_permission(
        &build_permission_check(current_task, security_server),
        current_task,
        current_sid,
        socket.node(),
        CommonSocketPermission::Connect,
        current_task.into(),
    )
}

/// Checks that `current_task` has permission to listen on `socket`.
pub(in crate::security) fn check_socket_listen_access(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    socket: NonPrivateSocket<'_>,
    _backlog: i32,
) -> Result<(), Errno> {
    let Some(socket_node) = socket.fs_node() else {
        track_stub!(
            TODO("https://fxbug.dev/414583985"),
            "check_socket_listen_access without FsNode"
        );
        return Ok(());
    };

    let current_sid = current_task_state(current_task).current_sid;
    has_socket_permission(
        &build_permission_check(current_task, security_server),
        current_task,
        current_sid,
        socket_node,
        CommonSocketPermission::Listen,
        current_task.into(),
    )
}

/// Checks that `current_task` has permission to accept a connection on `listening_socket`, and
/// sets the security state for `accepted_socket` to match the context of `listening_socket`.
pub(in crate::security) fn socket_accept(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    listening_socket: NonPrivateSocketFile<'_>,
    accepted_socket: NonPrivateSocketFile<'_>,
) -> Result<(), Errno> {
    let current_sid = current_task_state(current_task).current_sid;
    has_socket_permission(
        &build_permission_check(current_task, security_server),
        current_task,
        current_sid,
        listening_socket.node(),
        CommonSocketPermission::Accept,
        current_task.into(),
    )?;
    let FsNodeSidAndClass { sid, class } = fs_node_effective_sid_and_class(listening_socket.node());
    accepted_socket.node().selinux_state().set_sid_and_class(sid, class);
    Ok(())
}

/// Checks that `current_task` has permission to get socket options on `socket`.
pub(in crate::security) fn check_socket_getsockopt_access(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    socket: NonPrivateSocket<'_>,
    level: u32,
    optname: u32,
) -> Result<(), Errno> {
    let Some(socket_node) = socket.fs_node() else {
        track_stub!(
            TODO("https://fxbug.dev/414583985"),
            "check_socket_getsockopt_access without FsNode"
        );
        return Ok(());
    };

    let audit_context = &[current_task.into(), Auditable::SockOptArguments(level, optname)];
    let current_sid = current_task_state(current_task).current_sid;
    has_socket_permission(
        &build_permission_check(current_task, security_server),
        current_task,
        current_sid,
        socket_node,
        CommonSocketPermission::GetOpt,
        audit_context.into(),
    )
}

/// Checks that `current_task` has permission to set socket options on `socket`.
pub(in crate::security) fn check_socket_setsockopt_access(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    socket: NonPrivateSocket<'_>,
    level: u32,
    optname: u32,
) -> Result<(), Errno> {
    let Some(socket_node) = socket.fs_node() else {
        track_stub!(
            TODO("https://fxbug.dev/414583985"),
            "check_socket_setsockopt_access without FsNode"
        );
        return Ok(());
    };
    let audit_context = &[current_task.into(), Auditable::SockOptArguments(level, optname)];
    let current_sid = current_task_state(current_task).current_sid;
    has_socket_permission(
        &build_permission_check(current_task, security_server),
        current_task,
        current_sid,
        socket_node,
        CommonSocketPermission::SetOpt,
        audit_context.into(),
    )
}

/// Checks that `current_task` has permission to send a message on `socket`.
pub(in crate::security) fn check_socket_sendmsg_access(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    socket: NonPrivateSocket<'_>,
) -> Result<(), Errno> {
    let Some(socket_node) = socket.fs_node() else {
        track_stub!(
            TODO("https://fxbug.dev/414583985"),
            "check_socket_sendmsg_access without FsNode"
        );
        return Ok(());
    };
    let current_sid = current_task_state(current_task).current_sid;
    has_socket_permission(
        &build_permission_check(current_task, security_server),
        current_task,
        current_sid,
        socket_node,
        CommonFsNodePermission::Write,
        current_task.into(),
    )
}

/// Checks that `current_task` has permission to receive a message on `socket`.
pub(in crate::security) fn check_socket_recvmsg_access(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    socket: NonPrivateSocket<'_>,
) -> Result<(), Errno> {
    let Some(socket_node) = socket.fs_node() else {
        track_stub!(
            TODO("https://fxbug.dev/414583985"),
            "check_socket_recvmsg_access without FsNode"
        );
        return Ok(());
    };
    let current_sid = current_task_state(current_task).current_sid;
    has_socket_permission(
        &build_permission_check(current_task, security_server),
        current_task,
        current_sid,
        socket_node,
        CommonFsNodePermission::Read,
        current_task.into(),
    )
}

/// Checks that `current_task` has permission to get the name of `socket`.
pub(in crate::security) fn check_socket_getname_access(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    socket: NonPrivateSocket<'_>,
) -> Result<(), Errno> {
    let Some(socket_node) = socket.fs_node() else {
        track_stub!(
            TODO("https://fxbug.dev/414583985"),
            "check_socket_getname_access without FsNode"
        );
        return Ok(());
    };

    let current_sid = current_task_state(current_task).current_sid;
    has_socket_permission(
        &build_permission_check(current_task, security_server),
        current_task,
        current_sid,
        socket_node,
        CommonFsNodePermission::GetAttr,
        current_task.into(),
    )
}

/// Checks that `current_task` has permission to shutdown `socket`.
pub(in crate::security) fn check_socket_shutdown_access(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    socket: NonPrivateSocket<'_>,
    _how: SocketShutdownFlags,
) -> Result<(), Errno> {
    let Some(socket_node) = socket.fs_node() else {
        track_stub!(
            TODO("https://fxbug.dev/414583985"),
            "check_socket_shutdown_access without FsNode"
        );
        return Ok(());
    };

    let current_sid = current_task_state(current_task).current_sid;
    has_socket_permission(
        &build_permission_check(current_task, security_server),
        current_task,
        current_sid,
        socket_node,
        CommonSocketPermission::Shutdown,
        current_task.into(),
    )
}

/// Returns the Security Context with which the [`crate::vfs::Socket`]'s peer is labeled.
pub(in crate::security) fn socket_getpeersec_stream(
    security_server: &SecurityServer,
    _current_task: &CurrentTask,
    socket: NonPrivateSocket<'_>,
) -> Result<Vec<u8>, Errno> {
    let peer_sid =
        socket.security_state.state.peer_sid.lock().unwrap_or(InitialSid::Unlabeled.into());
    // The SELinux Test Suite assumes that `SO_PEERSEC` will return a NUL terminated label.
    Ok(security_server.sid_to_security_context_with_nul(peer_sid).unwrap())
}

/// Returns a [`SecurityContextToken`] encoding the [`SecurityId`] with which messages sent by this
/// [`crate::vfs::Socket`] should be labeled.
pub(in crate::security) fn socket_getpeersec_dgram(
    socket: NonPrivateSocket<'_>,
) -> SecurityContextToken {
    let socket_sid = if let Some(socket_node) = socket.fs_node() {
        fs_node_effective_sid_and_class(socket_node).sid
    } else {
        track_stub!(TODO("https://fxbug.dev/414583985"), "socket_getpeersec_dgram without FsNode");
        InitialSid::Unlabeled.into()
    };
    SecurityContextToken { sid: socket_sid }
}

/// Resolves a [`SecurityContextToken`] into a NUL-terminated Security Context byte string.
pub(in crate::security) fn security_token_to_context_with_nul(
    security_server: &SecurityServer,
    token: SecurityContextToken,
) -> Option<Vec<u8>> {
    security_server.sid_to_security_context_with_nul(token.sid)
}

/// Checks if the Unix domain `sending_socket` is allowed to send a message to the
/// `receiving_socket`.
pub(in crate::security) fn unix_may_send(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    sending_socket: NonPrivateSocket<'_>,
    receiving_socket: NonPrivateSocket<'_>,
) -> Result<(), Errno> {
    let (Some(sending_node), Some(receiving_node)) =
        (sending_socket.fs_node(), receiving_socket.fs_node())
    else {
        track_stub!(TODO("https://fxbug.dev/414583985"), "unix_may_send without FsNode");
        return Ok(());
    };

    let sending_sid = fs_node_effective_sid_and_class(sending_node).sid;
    has_socket_permission(
        &build_permission_check(current_task, security_server),
        current_task,
        sending_sid,
        receiving_node,
        CommonSocketPermission::SendTo,
        current_task.into(),
    )
}

/// Checks if the Unix domain `client_socket` is allowed to connect to `listening_sock`, and
/// initializes security state for the client and server sockets.
pub(in crate::security) fn unix_stream_connect(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
    client_socket: NonPrivateSocket<'_>,
    listening_socket: NonPrivateSocket<'_>,
    server_socket: &Socket,
) -> Result<(), Errno> {
    let (Some(client_node), Some(listening_node)) =
        (client_socket.fs_node(), listening_socket.fs_node())
    else {
        track_stub!(TODO("https://fxbug.dev/414583985"), "unix_stream_connect without FsNode");
        return Ok(());
    };

    // Verify whether the `client_socket` has permission to connect to the `listening_socket`.
    let client_sid = fs_node_effective_sid_and_class(client_node).sid;
    has_socket_permission(
        &build_permission_check(current_task, security_server),
        current_task,
        client_sid,
        listening_node,
        KernelPermission::from(UnixStreamSocketPermission::ConnectTo),
        current_task.into(),
    )?;

    // Permission is granted, so populate the `peer_sid` of the client & server sockets with one
    // another's SIDs, for e.g. `SO_GETPEERSEC` to return.
    // TODO: https://fxbug.dev/414583985 - the `server_socket` does not yet have an associated
    // `FsNode`, nor security label, so the `listening_socket` label must be used for now.
    let listening_sid = fs_node_effective_sid_and_class(listening_node).sid;
    *client_socket.security_state.state.peer_sid.lock() = Some(listening_sid);
    *server_socket.security_state.state.peer_sid.lock() = Some(client_sid);

    Ok(())
}

/// Checks that `current_task` has permission to create a new TUN device.
pub(in crate::security) fn check_tun_dev_create_access(
    security_server: &SecurityServer,
    current_task: &CurrentTask,
) -> Result<(), Errno> {
    let current_sid = current_task_state(current_task).current_sid;
    check_permission(
        &build_permission_check(current_task, security_server),
        current_task,
        current_sid,
        current_sid,
        CommonFsNodePermission::Create.for_class(SocketClass::TunSocket),
        current_task.into(),
    )
}

#[cfg(test)]
mod tests {
    use super::super::get_cached_sid;
    use super::*;
    use crate::security::selinux_hooks::testing::{
        mutate_attrs_for_test, spawn_kernel_with_selinux_hooks_test_policy_and_run,
    };
    use crate::vfs::socket::SocketFile;
    use assert_matches::assert_matches;
    use starnix_uapi::errors::EACCES;
    use starnix_uapi::open_flags::OpenFlags;

    #[fuchsia::test]
    async fn socket_post_create() {
        spawn_kernel_with_selinux_hooks_test_policy_and_run(|current_task, security_server| {
            let task_sid = security_server
                .security_context_to_sid(b"u:object_r:test_socket_create_yes_t:s0".into())
                .expect("invalid security context");
            mutate_attrs_for_test(current_task, |attrs| attrs.current_sid = task_sid);

            let socket_node = SocketFile::new_socket(
                current_task,
                SocketDomain::Unix,
                SocketType::Stream,
                OpenFlags::RDWR,
                SocketProtocol::IP,
                /* kernel_private=*/ false,
            )
            .expect("failed to create socket");

            assert_eq!(
                socket_node.node().security_state.selinux_for_test().class(),
                Some(SocketClass::UnixStreamSocket.into())
            );
            assert_eq!(get_cached_sid(socket_node.node()), Some(task_sid));
        })
        .await;
    }

    #[fuchsia::test]
    async fn socket_create_is_allowed() {
        spawn_kernel_with_selinux_hooks_test_policy_and_run(|current_task, security_server| {
            let task_sid = security_server
                .security_context_to_sid(b"u:object_r:test_socket_create_yes_t:s0".into())
                .expect("invalid security context");
            mutate_attrs_for_test(current_task, |attrs| attrs.current_sid = task_sid);

            assert_matches!(
                SocketFile::new_socket(
                    current_task,
                    SocketDomain::Unix,
                    SocketType::Stream,
                    OpenFlags::RDWR,
                    SocketProtocol::IP,
                    /* kernel_private= */ false,
                ),
                Ok(_)
            );
        })
        .await;
    }

    #[fuchsia::test]
    async fn socket_create_is_denied() {
        spawn_kernel_with_selinux_hooks_test_policy_and_run(|current_task, security_server| {
            let task_sid = security_server
                .security_context_to_sid(b"u:object_r:test_socket_create_no_t:s0".into())
                .expect("invalid security context");
            mutate_attrs_for_test(current_task, |attrs| attrs.current_sid = task_sid);

            assert_matches!(SocketFile::new_socket(current_task,
                    SocketDomain::Unix,
                    SocketType::Stream,
                    OpenFlags::RDWR,
                    SocketProtocol::IP,
                    /* kernel_private= */ false,
                ), Err(errno) if errno == EACCES);
        })
        .await;
    }

    #[fuchsia::test]
    async fn compute_socket_security_class_netlink() {
        spawn_kernel_with_selinux_hooks_test_policy_and_run(|_current_task, security_server| {
            assert_eq!(
                compute_socket_security_class(
                    &security_server,
                    SocketDomain::Netlink,
                    SocketType::Raw,
                    SocketProtocol::from_raw(NETLINK_ROUTE),
                ),
                SocketClass::NetlinkRouteSocket
            );
            assert_eq!(
                compute_socket_security_class(
                    &security_server,
                    SocketDomain::Netlink,
                    SocketType::Raw,
                    SocketProtocol::from_raw(29),
                ),
                SocketClass::NetlinkSocket
            );
        })
        .await;
    }
}
