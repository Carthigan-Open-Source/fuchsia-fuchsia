// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::task::CurrentTask;
use crate::vfs::socket::{SocketDomain, SocketOps, SocketProtocol, SocketType};
use starnix_sync::{LockDepMutex, SocketDomainRegistryLock};
use starnix_uapi::errors::Errno;
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::Arc;

type CreateSocketOps = Arc<
    dyn Fn(&CurrentTask, SocketType, SocketProtocol) -> Result<Box<dyn SocketOps>, Errno>
        + Send
        + Sync
        + 'static,
>;

/// Per-kernel registry mapping [`SocketDomain`] variants to their [`SocketOps`] factories.
///
/// Stored in `kernel.expando` so Starnix modules can register socket domain implementations
/// without `starnix_core` depending on them directly.
#[derive(Default)]
pub struct SocketDomainRegistry {
    registry: LockDepMutex<BTreeMap<SocketDomain, CreateSocketOps>, SocketDomainRegistryLock>,
}

impl std::fmt::Debug for SocketDomainRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let domains: Vec<SocketDomain> = self.registry.lock().keys().copied().collect();
        f.debug_struct("SocketDomainRegistry").field("domains", &domains).finish()
    }
}

impl SocketDomainRegistry {
    /// Registers a factory closure for `domain`.
    ///
    /// Panics if a factory for `domain` is already registered.
    pub fn register<F>(&self, domain: SocketDomain, create_socket_ops: F)
    where
        F: Fn(&CurrentTask, SocketType, SocketProtocol) -> Result<Box<dyn SocketOps>, Errno>
            + Send
            + Sync
            + 'static,
    {
        match self.registry.lock().entry(domain) {
            Entry::Vacant(entry) => {
                entry.insert(Arc::new(create_socket_ops));
            }
            Entry::Occupied(_) => {
                panic!("socket domain {domain:?} is already registered");
            }
        }
    }

    /// Creates [`SocketOps`] for `domain` using its registered factory, if any.
    ///
    /// Returns `None` if no factory is registered for `domain`.
    pub(super) fn create(
        &self,
        current_task: &CurrentTask,
        domain: SocketDomain,
        socket_type: SocketType,
        protocol: SocketProtocol,
    ) -> Option<Result<Box<dyn SocketOps>, Errno>> {
        let create_socket_ops = self.registry.lock().get(&domain).map(Arc::clone)?;
        Some(create_socket_ops(current_task, socket_type, protocol))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::{EventHandler, WaitCanceler, Waiter};
    use crate::testing::spawn_kernel_and_run;
    use crate::vfs::buffers::{AncillaryData, InputBuffer, MessageReadInfo, OutputBuffer};
    use crate::vfs::socket::{
        Socket, SocketAddress, SocketHandle, SocketMessageFlags, SocketPeer, SocketShutdownFlags,
        UnixSocket,
    };
    use starnix_uapi::auth::Credentials;
    use starnix_uapi::vfs::FdEvents;
    use starnix_uapi::{errno, error, uapi};

    #[derive(Debug, PartialEq, Eq)]
    struct TestSocketOps {
        socket_type: SocketType,
        protocol: SocketProtocol,
    }

    impl SocketOps for TestSocketOps {
        fn connect(
            &self,
            _socket: &SocketHandle,
            _current_task: &CurrentTask,
            _peer: SocketPeer,
        ) -> Result<(), Errno> {
            error!(EOPNOTSUPP)
        }

        fn listen(
            &self,
            _socket: &Socket,
            _backlog: i32,
            _credentials: uapi::ucred,
        ) -> Result<(), Errno> {
            error!(EOPNOTSUPP)
        }

        fn accept(
            &self,
            _socket: &Socket,
            _current_task: &CurrentTask,
        ) -> Result<SocketHandle, Errno> {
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
            Ok(FdEvents::empty())
        }

        fn shutdown(&self, _socket: &Socket, _how: SocketShutdownFlags) -> Result<(), Errno> {
            Ok(())
        }

        fn close(&self, _current_task: &CurrentTask, _socket: &Socket) {}

        fn getsockname(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
            error!(EOPNOTSUPP)
        }

        fn getpeername(&self, _socket: &Socket) -> Result<SocketAddress, Errno> {
            error!(EOPNOTSUPP)
        }
    }

    fn test_socket_ops(
        _current_task: &CurrentTask,
        socket_type: SocketType,
        protocol: SocketProtocol,
    ) -> Result<Box<dyn SocketOps>, Errno> {
        Ok(Box::new(TestSocketOps { socket_type, protocol }))
    }

    #[fuchsia::test]
    async fn test_register_and_create_passes_args() {
        spawn_kernel_and_run(async |current_task| {
            let registry = SocketDomainRegistry::default();
            assert_eq!(format!("{registry:?}"), "SocketDomainRegistry { domains: [] }");
            assert!(
                registry
                    .create(
                        current_task,
                        SocketDomain::Qipcrtr,
                        SocketType::Datagram,
                        SocketProtocol::default(),
                    )
                    .is_none()
            );

            registry.register(SocketDomain::Qipcrtr, test_socket_ops);
            assert_eq!(format!("{registry:?}"), "SocketDomainRegistry { domains: [Qipcrtr] }");

            let ops = registry
                .create(
                    current_task,
                    SocketDomain::Qipcrtr,
                    SocketType::Datagram,
                    SocketProtocol::from_raw(42),
                )
                .expect("registered domain must return Some")
                .expect("factory succeeded");
            assert_eq!(
                ops.as_any().downcast_ref::<TestSocketOps>(),
                Some(&TestSocketOps {
                    socket_type: SocketType::Datagram,
                    protocol: SocketProtocol::from_raw(42),
                })
            );

            assert!(
                registry
                    .create(
                        current_task,
                        SocketDomain::Vsock,
                        SocketType::Stream,
                        SocketProtocol::default(),
                    )
                    .is_none()
            );
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_capability_checks_run_before_registered_factories() {
        spawn_kernel_and_run(async |current_task| {
            let registry = current_task.kernel().expando.get::<SocketDomainRegistry>();
            for domain in
                [SocketDomain::Inet, SocketDomain::Inet6, SocketDomain::Packet, SocketDomain::Key]
            {
                registry.register(domain, test_socket_ops);
            }

            // Drop all capabilities (including CAP_NET_RAW and CAP_NET_ADMIN).
            current_task.set_creds(Credentials::with_ids(1000, 1000));

            for (domain, socket_type) in [
                (SocketDomain::Inet, SocketType::Raw),
                (SocketDomain::Inet6, SocketType::Raw),
                (SocketDomain::Packet, SocketType::Datagram),
                (SocketDomain::Key, SocketType::Datagram),
            ] {
                let err = Socket::new(
                    current_task,
                    domain,
                    socket_type,
                    SocketProtocol::default(),
                    /* kernel_private = */ false,
                )
                .err()
                .expect("unprivileged socket creation must fail capability check");
                assert_eq!(err, errno!(EPERM));
            }

            // Non-raw Inet sockets do not require CAP_NET_RAW and still reach the registry.
            let inet_stream = Socket::new(
                current_task,
                SocketDomain::Inet,
                SocketType::Stream,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("non-raw registered inet socket must succeed without CAP_NET_RAW");
            assert_eq!(
                inet_stream.downcast_socket::<TestSocketOps>(),
                Some(&TestSocketOps {
                    socket_type: SocketType::Stream,
                    protocol: SocketProtocol::TCP,
                })
            );
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_socket_new_uses_registered_domain_and_falls_back_for_others() {
        spawn_kernel_and_run(async |current_task| {
            let registry = current_task.kernel().expando.get::<SocketDomainRegistry>();
            registry.register(SocketDomain::Qipcrtr, test_socket_ops);

            let registered = Socket::new(
                current_task,
                SocketDomain::Qipcrtr,
                SocketType::Datagram,
                SocketProtocol::from_raw(7),
                /* kernel_private = */ false,
            )
            .expect("registered domain socket creation must succeed");
            assert_eq!(
                registered.downcast_socket::<TestSocketOps>(),
                Some(&TestSocketOps {
                    socket_type: SocketType::Datagram,
                    protocol: SocketProtocol::from_raw(7),
                })
            );

            // Unregistered domains still fall back to built-in implementations.
            let builtin = Socket::new(
                current_task,
                SocketDomain::Unix,
                SocketType::Stream,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("unregistered built-in domain socket creation must succeed");
            assert!(builtin.downcast_socket::<UnixSocket>().is_some());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_registered_factory_error_does_not_fallback() {
        spawn_kernel_and_run(async |current_task| {
            let registry = current_task.kernel().expando.get::<SocketDomainRegistry>();
            registry.register(SocketDomain::Qipcrtr, |_current_task, _socket_type, _protocol| {
                error!(ESOCKTNOSUPPORT)
            });

            let err = Socket::new(
                current_task,
                SocketDomain::Qipcrtr,
                SocketType::Datagram,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .err()
            .expect("registered factory error must propagate");
            assert_eq!(err, errno!(ESOCKTNOSUPPORT));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_unregistered_modular_domains_return_eafnosupport() {
        spawn_kernel_and_run(async |current_task| {
            for (domain, socket_type) in [
                (SocketDomain::Qipcrtr, SocketType::Datagram),
                (SocketDomain::Vsock, SocketType::Stream),
            ] {
                let err = Socket::new(
                    current_task,
                    domain,
                    socket_type,
                    SocketProtocol::default(),
                    /* kernel_private = */ false,
                )
                .err()
                .expect("unregistered modular domain must fail");
                assert_eq!(err, errno!(EAFNOSUPPORT));
            }
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_factory_runs_without_holding_registry_lock() {
        spawn_kernel_and_run(async |current_task| {
            let registry = current_task.kernel().expando.get::<SocketDomainRegistry>();
            registry.register(SocketDomain::Vsock, test_socket_ops);
            registry.register(SocketDomain::Qipcrtr, |current_task, socket_type, protocol| {
                // Re-entering `expando` and `SocketDomainRegistry` from inside a factory must
                // succeed without deadlocking or tripping LockDep.
                let nested = current_task
                    .kernel()
                    .expando
                    .get::<SocketDomainRegistry>()
                    .create(current_task, SocketDomain::Vsock, socket_type, protocol)
                    .expect("nested registered domain must exist")?;
                Ok(nested)
            });

            let socket = Socket::new(
                current_task,
                SocketDomain::Qipcrtr,
                SocketType::Stream,
                SocketProtocol::from_raw(9),
                /* kernel_private = */ false,
            )
            .expect("nested factory invocation must succeed");
            assert_eq!(
                socket.downcast_socket::<TestSocketOps>(),
                Some(&TestSocketOps {
                    socket_type: SocketType::Stream,
                    protocol: SocketProtocol::from_raw(9),
                })
            );
        })
        .await;
    }

    #[fuchsia::test]
    #[should_panic(expected = "socket domain Qipcrtr is already registered")]
    fn test_duplicate_registration_panics() {
        let registry = SocketDomainRegistry::default();
        registry.register(SocketDomain::Qipcrtr, test_socket_ops);
        registry.register(SocketDomain::Qipcrtr, test_socket_ops);
    }
}
