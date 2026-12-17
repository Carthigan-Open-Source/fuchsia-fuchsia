// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use discovery::{FastbootConnectionState, TargetHandle, TargetState};
use ffx_config::EnvironmentContext;
use ffx_diagnostics::{Check, CheckFut, Notifier};
use ffx_diagnostics_analytics::{PointOfFailure, ResultExt};
use ffx_fastboot_connection_factory::{
    ConnectionFactory, FastbootConnectionFactory, FastbootConnectionKind,
};

#[derive(thiserror::Error, Debug)]
enum FastbootStatusError {
    #[error("received non-fastboot target handle: {handle:?}")]
    NonFastbootHandle { handle: TargetHandle },
    #[error(
        "Fastboot device requires {transport} connectivity, which is disabled in ffx config via '{config_key}=false'."
    )]
    TransportDisabled { transport: &'static str, config_key: &'static str },
}

pub async fn check_fastboot_device<N>(
    context: &EnvironmentContext,
    notifier: &mut N,
    device: TargetHandle,
) -> fho::Result<()>
where
    N: Notifier + std::marker::Unpin,
{
    let factory = ConnectionFactory::new(context);
    check_fastboot_device_impl(context, &factory, notifier, device).await
}

pub(crate) async fn check_fastboot_device_impl<N, F>(
    context: &EnvironmentContext,
    factory: &F,
    notifier: &mut N,
    device: TargetHandle,
) -> fho::Result<()>
where
    N: Notifier + std::marker::Unpin,
    F: FastbootConnectionFactory,
{
    let (info, notifier) = FastbootDeviceStatus::new(context, factory)
        .check_with_notifier(device, notifier)
        .await
        .map_err(|e| fho::Error::User(e.into()))?;
    let colors = crate::colors_for_context(context);
    let safe_info = safe_string::TermSafe::from_str_escaped(&info);
    notifier.on_success(format!("Got device info: {}{safe_info}{}", colors.green, colors.reset))?;
    Ok(())
}

pub struct FastbootDeviceStatus<'a, F, N> {
    context: &'a EnvironmentContext,
    factory: &'a F,
    _w: std::marker::PhantomData<N>,
}

impl<'a, F, N> FastbootDeviceStatus<'a, F, N> {
    pub fn new(context: &'a EnvironmentContext, factory: &'a F) -> Self {
        Self { context, factory, _w: Default::default() }
    }
}

#[derive(thiserror::Error, Debug)]
#[error(
    "\nUnable to connect to Fastboot device. Consult {doc_link}\nUnderlying error: {underlying:#}"
)]
pub struct FastbootConnectionError {
    pub doc_link: String,
    #[source]
    pub underlying: anyhow::Error,
}

impl<F, N> Check for FastbootDeviceStatus<'_, F, N>
where
    N: Notifier + Sized,
    F: FastbootConnectionFactory,
{
    type Input = TargetHandle;
    type Output = String;
    type Notifier = N;

    fn write_preamble(
        &self,
        input: &Self::Input,
        notifier: &mut Self::Notifier,
    ) -> anyhow::Result<()> {
        notifier.info(format!("Attempting to connect to Fastboot device: {input:?}... "))
    }

    fn check<'a>(
        &'a mut self,
        input: Self::Input,
        _notifier: &'a mut Self::Notifier,
    ) -> CheckFut<'a, Self::Output> {
        Box::pin(async move {
            // Example handle: [TargetHandle { node_name: None, state: Fastboot(FastbootTargetState
            // { serial_number: "", connection_state: Tcp([TargetIpAddr(127.0.0.1:38957)]) }),
            // manual: false, origin: FastbootTcp }]
            let fastboot_state = match input.state {
                TargetState::Fastboot(ref s) => s,
                _ => {
                    ffx_diagnostics_analytics::mark_point_of_failure(
                        PointOfFailure::NonFastbootTargetHandle { handle: input.clone() },
                    )
                    .await;
                    return Err(FastbootStatusError::NonFastbootHandle { handle: input }.into());
                }
            };
            let transport = ffx_target::TransportConfig::from_context(self.context);

            let (connection_kind, doc_section) = match &fastboot_state.connection_state {
                FastbootConnectionState::Usb => {
                    if !transport.usb {
                        return Err(FastbootStatusError::TransportDisabled {
                            transport: "USB",
                            config_key: ffx_config::keys::USB_ENABLED,
                        }
                        .into());
                    }
                    let discovery::TargetState::Fastboot(discovery::FastbootTargetState {
                        ref serial_number,
                        ..
                    }) = input.state
                    else {
                        panic!(
                            "input in incorrect state. Expecting Fastboot state instead found: {input:?}"
                        );
                    };
                    (
                        FastbootConnectionKind::Usb(serial_number.to_owned()),
                        "usb-fastboot-discovery",
                    )
                }
                // This assumes the first address in the array will a.) exist, and b.) be the _most
                // correct_ address from which we're selecting.
                FastbootConnectionState::Tcp(v) => {
                    if !transport.network {
                        return Err(FastbootStatusError::TransportDisabled {
                            transport: "network (Fastboot over TCP)",
                            config_key: ffx_config::keys::NETWORK_ENABLED,
                        }
                        .into());
                    }
                    (
                        FastbootConnectionKind::Tcp(
                            input.node_name.clone().unwrap_or_else(|| "".to_owned()),
                            v[0].into(),
                        ),
                        "fastboot-file-discovery",
                    )
                }
                FastbootConnectionState::Udp(v) => {
                    if !transport.network {
                        return Err(FastbootStatusError::TransportDisabled {
                            transport: "network (Fastboot over UDP)",
                            config_key: ffx_config::keys::NETWORK_ENABLED,
                        }
                        .into());
                    }
                    (
                        FastbootConnectionKind::Udp(
                            input.node_name.clone().unwrap_or_else(|| "".to_owned()),
                            v[0].into(),
                        ),
                        "fastboot-file-discovery",
                    )
                }
            };
            let doc_link = ffx_diagnostics_formatting::doc_link(&format!(
                "development/tools/ffx/workflows/network-connectivity/device-discovery#{doc_section}"
            ));
            // This error is covered within the fastboot library itself, so has no analytics.
            let mut interface =
                self.factory.build_interface(connection_kind).await.map_err(|e| {
                    FastbootConnectionError { doc_link: doc_link.clone(), underlying: e.into() }
                })?;
            interface
                .get_var("serialno")
                .await
                .or_analytics(PointOfFailure::FastbootQueryingSerialNo { handle: input.clone() })
                .await
                .map_err(|e| FastbootConnectionError { doc_link, underlying: e.into() }.into())
        })
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use addr::TargetIpAddr;
    use ffx_fastboot_connection_factory::test::setup_connection_factory;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[fuchsia::test]
    async fn test_fastboot_check_tcp() {
        let env = ffx_config::test_env().build().unwrap();
        let (state, factory) = setup_connection_factory();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 1234);
        let handle = TargetHandle {
            node_name: Some("test-node".to_string()),
            state: TargetState::Fastboot(discovery::FastbootTargetState {
                serial_number: "test-serial".to_string(),
                connection_state: FastbootConnectionState::Tcp(vec![TargetIpAddr::from(addr)]),
            }),
            manual: false,
        };
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let fake_serial = "fake-serial-number".to_string();
        state.lock().unwrap().set_var("serialno".to_string(), fake_serial.clone());
        let mut check = FastbootDeviceStatus::new(&env.context, &factory);
        let res = check.check(handle, &mut notifier).await.unwrap();
        assert_eq!(res, fake_serial);
    }

    #[fuchsia::test]
    async fn test_fastboot_check_udp() {
        let env = ffx_config::test_env().build().unwrap();
        let (state, factory) = setup_connection_factory();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 1234);
        let handle = TargetHandle {
            node_name: Some("test-node".to_string()),
            state: TargetState::Fastboot(discovery::FastbootTargetState {
                serial_number: "test-serial".to_string(),
                connection_state: FastbootConnectionState::Udp(vec![TargetIpAddr::from(addr)]),
            }),
            manual: false,
        };
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let fake_serial = "fake-serial-number".to_string();
        state.lock().unwrap().set_var("serialno".to_string(), fake_serial.clone());
        let mut check = FastbootDeviceStatus::new(&env.context, &factory);
        let res = check.check(handle, &mut notifier).await.unwrap();
        assert_eq!(res, fake_serial);
    }

    #[fuchsia::test]
    async fn test_fastboot_check_usb() {
        let env = ffx_config::test_env().build().unwrap();
        let (state, factory) = setup_connection_factory();
        let handle = TargetHandle {
            node_name: Some("test-node".to_string()),
            state: TargetState::Fastboot(discovery::FastbootTargetState {
                serial_number: "test-serial".to_string(),
                connection_state: FastbootConnectionState::Usb,
            }),
            manual: false,
        };
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let fake_serial = "fake-serial-number".to_string();
        state.lock().unwrap().set_var("serialno".to_string(), fake_serial.clone());
        let mut check = FastbootDeviceStatus::new(&env.context, &factory);
        let res = check.check(handle, &mut notifier).await.unwrap();
        assert_eq!(res, fake_serial);
    }

    #[fuchsia::test]
    async fn test_fastboot_check_failure() {
        let env = ffx_config::test_env().build().unwrap();
        let (_state, factory) = setup_connection_factory();
        let handle = TargetHandle {
            node_name: Some("test-node".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let mut check = FastbootDeviceStatus::new(&env.context, &factory);
        let res = check.check(handle, &mut notifier).await;
        assert!(res.is_err());
    }

    #[fuchsia::test]
    async fn test_fastboot_check_connection_error_doc_links() {
        let env = ffx_config::test_env().build().unwrap();
        // By default, `setup_connection_factory()` leaves the fake fastboot variable map empty, so
        // `get_var("serialno")` fails with `FastbootError::GetVariableError`.
        let (_state, factory) = setup_connection_factory();
        let usb_handle = TargetHandle {
            node_name: Some("test-node".to_string()),
            state: TargetState::Fastboot(discovery::FastbootTargetState {
                serial_number: "test-serial".to_string(),
                connection_state: FastbootConnectionState::Usb,
            }),
            manual: false,
        };
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let mut check = FastbootDeviceStatus::new(&env.context, &factory);
        let err = check.check(usb_handle, &mut notifier).await.unwrap_err().to_string();
        assert!(
            err.contains("#usb-fastboot-discovery"),
            "Expected #usb-fastboot-discovery link in error: {err}"
        );

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 1234);
        let tcp_handle = TargetHandle {
            node_name: Some("test-node".to_string()),
            state: TargetState::Fastboot(discovery::FastbootTargetState {
                serial_number: "test-serial".to_string(),
                connection_state: FastbootConnectionState::Tcp(vec![TargetIpAddr::from(addr)]),
            }),
            manual: false,
        };
        let err = check.check(tcp_handle, &mut notifier).await.unwrap_err().to_string();
        assert!(
            err.contains("#fastboot-file-discovery"),
            "Expected #fastboot-file-discovery link in error: {err}"
        );

        let udp_handle = TargetHandle {
            node_name: Some("test-node".to_string()),
            state: TargetState::Fastboot(discovery::FastbootTargetState {
                serial_number: "test-serial".to_string(),
                connection_state: FastbootConnectionState::Udp(vec![TargetIpAddr::from(addr)]),
            }),
            manual: false,
        };
        let err = check.check(udp_handle, &mut notifier).await.unwrap_err().to_string();
        assert!(
            err.contains("#fastboot-file-discovery"),
            "Expected #fastboot-file-discovery link in error: {err}"
        );
    }

    #[fuchsia::test]
    async fn test_check_fastboot_device_escapes_control_characters() {
        let env = ffx_config::test_env().build().unwrap();
        let (state, factory) = setup_connection_factory();
        let handle = TargetHandle {
            node_name: Some("test-node".to_string()),
            state: TargetState::Fastboot(discovery::FastbootTargetState {
                serial_number: "test-serial".to_string(),
                connection_state: FastbootConnectionState::Usb,
            }),
            manual: false,
        };
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let malicious_serial = "serial\x1b[31m_evil\n\0".to_string();
        state.lock().unwrap().set_var("serialno".to_string(), malicious_serial);
        check_fastboot_device_impl(&env.context, &factory, &mut notifier, handle).await.unwrap();

        let output: String = notifier.into();
        assert!(!output.contains('\x1b'));
        assert!(!output.contains('\0'));
        assert!(output.contains("serial\\u{1b}[31m_evil\\n\\u{0}"));
    }

    #[fuchsia::test]
    async fn test_fastboot_disabled_network_and_usb() {
        let no_net_env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::NETWORK_ENABLED, serde_json::json!(false))
            .build()
            .unwrap();
        let (state, factory) = setup_connection_factory();
        state.lock().unwrap().set_var("serialno".to_string(), "usb-serial".to_string());

        let usb_handle = TargetHandle {
            node_name: None,
            state: TargetState::Fastboot(discovery::FastbootTargetState {
                serial_number: "usb-serial".to_string(),
                connection_state: FastbootConnectionState::Usb,
            }),
            manual: false,
        };
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        check_fastboot_device_impl(
            &no_net_env.context,
            &factory,
            &mut notifier,
            usb_handle.clone(),
        )
        .await
        .expect("USB fastboot must still work when network is disabled");

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 1234);
        let tcp_handle = TargetHandle {
            node_name: None,
            state: TargetState::Fastboot(discovery::FastbootTargetState {
                serial_number: "tcp-serial".to_string(),
                connection_state: FastbootConnectionState::Tcp(vec![TargetIpAddr::from(addr)]),
            }),
            manual: false,
        };
        let mut tcp_notifier = ffx_diagnostics::StringNotifier::new();
        let err = check_fastboot_device_impl(
            &no_net_env.context,
            &factory,
            &mut tcp_notifier,
            tcp_handle,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains(ffx_config::keys::NETWORK_ENABLED), "Got: {err}");

        let no_usb_env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::USB_ENABLED, serde_json::json!(false))
            .build()
            .unwrap();
        let mut usb_notifier = ffx_diagnostics::StringNotifier::new();
        let err = check_fastboot_device_impl(
            &no_usb_env.context,
            &factory,
            &mut usb_notifier,
            usb_handle,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains(ffx_config::keys::USB_ENABLED), "Got: {err}");
    }
}
