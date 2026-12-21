// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{
    GenericMessage, GenericNetlink, GenericNetlinkClientHandle, run_generic_netlink_worker,
};
use futures::channel::mpsc;
use netlink::NETLINK_LOG_TAG;
use netlink::multicast_groups::ModernGroup;
use netlink_packet_core::NetlinkMessage;
use netlink_packet_generic::message::EmptyDeserializeOptions as EmptyDeserializeGenlOptions;
use starnix_core::security;
use starnix_core::task::{CurrentTask, Kernel};
use starnix_core::vfs::buffers::{AncillaryData, InputBuffer};
use starnix_core::vfs::socket::{
    NetlinkSocketAdapter, NetlinkSocketOps, NetlinkSocketState, NetlinkSocketStateHandle,
    NetlinkToClientSender, SOL_NETLINK, SockOptValue, Socket, SocketAddress,
};
use starnix_logging::{log_error, log_warn, track_stub};
use starnix_sync::{LockDepMutex, NetlinkSocketInnerLock};
use starnix_uapi::errors::Errno;
use starnix_uapi::{NETLINK_ADD_MEMBERSHIP, NETLINK_DROP_MEMBERSHIP, NETLINK_GENERIC, error};
use std::sync::{Arc, OnceLock};

#[derive(Default)]
struct GenericNetlinkSlot(OnceLock<Arc<GenericNetlink<NetlinkToClientSender<GenericMessage>>>>);

/// Returns the per-kernel [`GenericNetlink`] server, lazily initializing it and spawning its
/// background worker on first access.
pub fn generic_netlink(
    kernel: &Kernel,
) -> Arc<GenericNetlink<NetlinkToClientSender<GenericMessage>>> {
    let slot = kernel.expando.get::<GenericNetlinkSlot>();
    Arc::clone(slot.0.get_or_init(|| {
        let (generic_netlink, worker_params) = GenericNetlink::new();
        let enable_nl80211 = kernel.features.wifi;
        let suspend_resume_manager = kernel.suspend_resume_manager.clone();
        kernel.kthreads.spawn_future(
            move || async move {
                run_generic_netlink_worker(worker_params, enable_nl80211, suspend_resume_manager)
                    .await;
                log_error!("Generic Netlink future unexpectedly exited");
            },
            "generic_netlink_worker",
        );
        Arc::new(generic_netlink)
    }))
}

/// Registers `NETLINK_GENERIC` in the kernel's
/// [`starnix_core::vfs::socket::NetlinkProtocolRegistry`].
///
/// # Panics
///
/// Panics if `NETLINK_GENERIC` has already been registered on `kernel`.
pub fn generic_netlink_init(kernel: &Kernel) {
    kernel
        .netlink_protocols()
        .register_factory(NETLINK_GENERIC, |kernel, _| {
            Ok(Box::new(NetlinkSocketAdapter::new(GenericNetlinkSocket::new(kernel)?)))
        })
        .expect("NETLINK_GENERIC already registered");
}

/// Socket implementation for the `NETLINK_GENERIC` family of netlink sockets.
struct GenericNetlinkSocket {
    state: NetlinkSocketStateHandle,
    client: GenericNetlinkClientHandle<NetlinkToClientSender<GenericMessage>>,
    message_sender: mpsc::UnboundedSender<NetlinkMessage<GenericMessage>>,
}

impl GenericNetlinkSocket {
    fn new(kernel: &Kernel) -> Result<Self, Errno> {
        let state = Arc::new(LockDepMutex::new(NetlinkSocketState::new()));
        let (message_sender, message_receiver) = mpsc::unbounded();
        match generic_netlink(kernel)
            .new_generic_client(NetlinkToClientSender::new(state.clone()), message_receiver)
        {
            Ok(client) => Ok(Self { state, client, message_sender }),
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
}

impl NetlinkSocketOps for GenericNetlinkSocket {
    fn state(&self) -> &LockDepMutex<NetlinkSocketState, NetlinkSocketInnerLock> {
        &self.state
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

    fn shutdown(&self) -> Result<(), Errno> {
        track_stub!(TODO("https://fxbug.dev/322875507"), "GenericNetlinkSocket::shutdown");
        Ok(())
    }

    fn setsockopt(
        &self,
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
            _ => NetlinkSocketState::setsockopt(&self.state, current_task, level, optname, optval),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_core::vfs::socket::{SocketDomain, SocketProtocol, SocketType};
    use starnix_uapi::errors::{EINVAL, EPROTONOSUPPORT};

    #[::fuchsia::test]
    async fn test_generic_netlink_socket_registration() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();

            // Before module init, NETLINK_GENERIC is not registered.
            let err = Socket::new(
                current_task,
                SocketDomain::Netlink,
                SocketType::Raw,
                SocketProtocol::from_raw(NETLINK_GENERIC),
                /* kernel_private = */ false,
            )
            .err()
            .expect("NETLINK_GENERIC should fail before registration");
            assert_eq!(err, EPROTONOSUPPORT);

            // Register NETLINK_GENERIC and verify socket creation and expando singleton reuse.
            generic_netlink_init(kernel);
            let genl_a = generic_netlink(kernel);
            let genl_b = generic_netlink(kernel);
            assert!(Arc::ptr_eq(&genl_a, &genl_b));

            let socket = Socket::new(
                current_task,
                SocketDomain::Netlink,
                SocketType::Raw,
                SocketProtocol::from_raw(NETLINK_GENERIC),
                /* kernel_private = */ false,
            )
            .expect("NETLINK_GENERIC should succeed after registration");

            // Adding membership to an unknown multicast group returns EINVAL.
            let err = socket
                .setsockopt(
                    current_task,
                    SOL_NETLINK,
                    NETLINK_ADD_MEMBERSHIP,
                    SockOptValue::Value(9999u32.to_ne_bytes().to_vec()),
                )
                .expect_err("unknown multicast group must fail");
            assert_eq!(err, EINVAL);
        })
        .await;
    }
}
