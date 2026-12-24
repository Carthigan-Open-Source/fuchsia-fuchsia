// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::discovery_stream::{DiagnosticsResolver, NotifierMessage, SingleTargetResolver};
use discovery::query::TargetInfoQuery;
use discovery::{DiscoverySources, TargetHandle, TargetState};
use ffx_config::EnvironmentContext;
use ffx_diagnostics::{Check, CheckFut, Notifier};
use ffx_diagnostics_analytics::ResultExt;
use ffx_diagnostics_formatting::{AsDiagnosticMessage, TargetInfoQueryExt};
use ffx_target::{RegistryError, TargetInfo};
use futures::stream::StreamExt;
use safe_string::TermSafe;
use std::marker::PhantomData;
use std::path::PathBuf;

#[derive(thiserror::Error, Debug)]
enum ResolveTargetError {
    #[error("Unable to find any matching devices")]
    NoMatchingDevices,
    #[error("No registered targets in '{}' matched query", path.display())]
    NoMatchingRegisteredTargets { path: PathBuf },
    #[error(
        "No target registry is configured or present in strict mode (set '{}' or provide targets.json in 'shared_data')",
        ffx_config::keys::REGISTERED_TARGETS_CONFIG
    )]
    NoTargetRegistry,
    #[error(
        "Too many targets. You may need to be more specific in the device you are checking. Found: {targets:?}"
    )]
    TooManyMatchingTargets { targets: Vec<TargetHandle> },
    #[error("Failed to load registered targets")]
    Registry(#[from] RegistryError),
}

pub struct ResolveTarget<'a, N, R = SingleTargetResolver> {
    ctx: &'a EnvironmentContext,
    _resolver: PhantomData<R>,
    _notifier: PhantomData<N>,
}

impl<'a, N, R> ResolveTarget<'a, N, R>
where
    R: DiagnosticsResolver,
{
    pub fn new(ctx: &'a EnvironmentContext) -> Self {
        Self { ctx, _resolver: Default::default(), _notifier: Default::default() }
    }
}

fn select_registered_target(
    input: &TargetInfoQuery,
    path: PathBuf,
    infos: Vec<TargetInfo>,
) -> Result<TargetHandle, (ResolveTargetError, ffx_target::analytics::PointOfFailure<'static>)> {
    let mut targets: Vec<TargetHandle> = infos
        .into_iter()
        .filter(|ti| ti.match_query(input))
        .filter_map(TargetInfo::into_product_target_handle)
        .collect();
    if targets.is_empty() {
        return Err((
            ResolveTargetError::NoMatchingRegisteredTargets { path },
            ffx_target::analytics::PointOfFailure::NoMatchingTargets {
                query: Some(input.to_analytics_tag()),
                discovery_sources: DiscoverySources::empty(),
            },
        ));
    }
    if targets.len() > 1 {
        return Err((
            ResolveTargetError::TooManyMatchingTargets { targets },
            ffx_target::analytics::PointOfFailure::TooManyMatchingTargets {
                query: Some(input.to_analytics_tag()),
                discovery_sources: DiscoverySources::empty(),
            },
        ));
    }
    Ok(targets.pop().unwrap())
}

// Filters base query discovery sources according to enabled connectivity settings and strict mode.
fn sources_from_query(query: &TargetInfoQuery, ctx: &EnvironmentContext) -> DiscoverySources {
    let sources = match query {
        TargetInfoQuery::NodenameOrId(_)
        | TargetInfoQuery::Nodename(_)
        | TargetInfoQuery::First
        | TargetInfoQuery::Id(_) => DiscoverySources::all(),
        TargetInfoQuery::VSock(_) => {
            DiscoverySources::USB_FASTBOOT
                | DiscoverySources::EMULATOR
                | DiscoverySources::USB_VSOCK
        }
        TargetInfoQuery::Usb(_) => DiscoverySources::USB_FASTBOOT | DiscoverySources::USB_VSOCK,
        TargetInfoQuery::Addr(_) => {
            DiscoverySources::MDNS
                | DiscoverySources::FASTBOOT_FILE
                | DiscoverySources::EMULATOR
                | DiscoverySources::MANUAL
                | DiscoverySources::GCE
        }
        TargetInfoQuery::Uart(_) => DiscoverySources::UART,
    };
    let mut sources =
        ffx_target::TransportConfig::from_context(ctx).filter_discovery_sources(sources, query);
    if ctx.is_strict() {
        sources.remove(DiscoverySources::MANUAL);
        if ctx.get::<Vec<PathBuf>, _>(ffx_config::keys::EMU_INSTANCE_ROOT_DIR).is_err() {
            sources.remove(DiscoverySources::EMULATOR);
        }
        if ctx.get::<PathBuf, _>(ffx_config::keys::FASTBOOT_FILE_PATH).is_err() {
            sources.remove(DiscoverySources::FASTBOOT_FILE);
        }
        if ctx.get::<PathBuf, _>(ffx_config::keys::GCE_INSTANCE_ROOT_DIR).is_err() {
            sources.remove(DiscoverySources::GCE);
        }
        if ffx_target::uart_driver_socket_dir(ctx).is_none() {
            sources.remove(DiscoverySources::UART);
        }
    }
    sources
}

fn notify_for_discovery_sources<N>(
    ctx: &EnvironmentContext,
    sources: DiscoverySources,
    notifier: &mut N,
) -> anyhow::Result<()>
where
    N: Notifier + Sized,
{
    let transport = ffx_target::TransportConfig::from_context(ctx);
    if !transport.usb {
        notifier
            .info(format!("USB discovery is disabled via '{}'.", ffx_config::keys::USB_ENABLED))?;
    }
    if !transport.network {
        notifier.info(format!(
            "Network discovery is disabled via '{}'.",
            ffx_config::keys::NETWORK_ENABLED
        ))?;
    }
    if sources.contains(DiscoverySources::USB_VSOCK) {
        match ctx.get::<PathBuf, _>(usb_driver_api::CONFIG_USB_SOCKET_PATH) {
            Ok(path) if !path.as_os_str().is_empty() => {
                notifier.info(format!("Checking USB VSOCK driver socket at {}", path.display()))?;
            }
            Err(err) if !crate::is_missing_or_strict_ignored_config_err(&err) => {
                notifier.warn(format!(
                    "Failed to read USB driver socket path ({}): {err}",
                    usb_driver_api::CONFIG_USB_SOCKET_PATH,
                ))?;
            }
            Ok(_) | Err(_) if ctx.is_strict() => {
                notifier.warn(format!(
                    "USB driver socket path ({}) is not set in strict mode. Pass '-c {}=<path>' to enable USB discovery.",
                    usb_driver_api::CONFIG_USB_SOCKET_PATH,
                    usb_driver_api::CONFIG_USB_SOCKET_PATH
                ))?;
            }
            Ok(_) | Err(_) => {}
        }
    }
    if sources.contains(DiscoverySources::EMULATOR)
        && let Ok(emu_instance_roots) =
            ctx.get::<Vec<PathBuf>, _>(ffx_config::keys::EMU_INSTANCE_ROOT_DIR)
    {
        let mut roots = emu_instance_roots.iter();
        if let Some(root) = roots.next() {
            notifier.info(format!("Searching for emulators at {}", root.display()))?;
        }
        for backup_root in roots.filter(|root| root.is_dir()) {
            notifier
                .info(format!("Searching for legacy emulators at {}", backup_root.display()))?;
        }
    }
    if sources.contains(DiscoverySources::FASTBOOT_FILE) {
        let fastboot_file_path: Option<PathBuf> =
            ctx.get(ffx_config::keys::FASTBOOT_FILE_PATH).ok();
        // Note: there are no tests covering the `None` case because this is built into the default
        // config, and despite `no_environment` being set in the config we're still resolving this
        // to $HOME/.fastboot/devices even if nothing is set in our test environment.
        match fastboot_file_path {
            Some(p) => notifier.info(format!("Checking fastboot file at {}", p.display()))?,
            None => notifier.info(format!(
                "No fastboot file set in the config under {}",
                ffx_config::keys::FASTBOOT_FILE_PATH
            ))?,
        }
    }
    if sources.contains(DiscoverySources::GCE) {
        let gce_instance_root: Option<PathBuf> =
            ctx.get(ffx_config::keys::GCE_INSTANCE_ROOT_DIR).ok();
        if let Some(p) = gce_instance_root {
            notifier.info(format!("Searching for GCE instances at {}", p.display()))?;
        }
    }
    Ok(())
}

impl<N, R> Check for ResolveTarget<'_, N, R>
where
    N: Notifier + Sized,
    R: DiagnosticsResolver,
{
    type Input = TargetInfoQuery;
    type Output = TargetHandle;
    type Notifier = N;

    fn write_preamble(
        &self,
        input: &Self::Input,
        notifier: &mut Self::Notifier,
    ) -> anyhow::Result<()> {
        if self.ctx.is_strict()
            && let Some(addr) = input.get_target_addr()
        {
            return notifier.info(format!(
                "Using explicit target address \"{}\" in strict mode...",
                TermSafe::from_str_escaped(&addr.optional_port_str())
            ));
        }

        // Strict `name:<nodename>` queries resolve exclusively from the target registry and never
        // run active discovery.
        let sources_string =
            if self.ctx.is_strict() && matches!(input, TargetInfoQuery::Nodename(_)) {
                "target registry".to_owned()
            } else {
                let sources = sources_from_query(input, self.ctx);
                if sources.is_empty() {
                    "no enabled discovery sources".to_owned()
                } else {
                    sources.iter_names().map(|(n, _)| n.to_owned()).collect::<Vec<_>>().join(", ")
                }
            };
        let nodename = match input {
            TargetInfoQuery::NodenameOrId(v) | TargetInfoQuery::Nodename(v) => Some(v),
            _ => None,
        };
        if let Some(nodename) = nodename {
            let safe_nodename = TermSafe::from_str_escaped(nodename);
            notifier.info(format!(
                "Attempting to find device \"{safe_nodename}\" via {sources_string}..."
            ))
        } else {
            notifier.info(format!("Attempting to find device via {sources_string}..."))
        }
    }

    fn on_success(
        &self,
        output: &Self::Output,
        notifier: &mut Self::Notifier,
    ) -> anyhow::Result<()> {
        let colors = crate::colors_for_context(self.ctx);
        let state_str = ffx_diagnostics_formatting::format_target_state(&output.state);
        if let Some(name) = &output.node_name {
            let safe_name = TermSafe::from_str_escaped(name);
            notifier.on_success(format!(
                "Device resolved to node: \"{}{}{}\" {state_str}",
                colors.green, safe_name, colors.reset
            ))
        } else {
            notifier.on_success(format!("Device resolved to be {state_str}"))
        }
    }

    fn check<'a>(
        &'a mut self,
        input: Self::Input,
        notifier: &'a mut Self::Notifier,
    ) -> CheckFut<'a, Self::Output> {
        Box::pin(async move {
            let colors = crate::colors_for_context(self.ctx);

            if self.ctx.is_strict()
                && let Some(addr) = input.get_target_addr()
            {
                return Ok(TargetHandle {
                    node_name: None,
                    state: TargetState::Product { addrs: vec![addr], serial: None },
                    manual: true,
                });
            }

            if self.ctx.is_strict() {
                match ffx_target::registered_targets(self.ctx) {
                    Ok(Some((path, infos))) => {
                        notifier
                            .info(format!("Checking registered targets at {}", path.display()))?;
                        return match select_registered_target(&input, path, infos) {
                            Ok(handle) => Ok(handle),
                            Err((err, pof)) => {
                                ffx_diagnostics_analytics::mark_point_of_failure(pof).await;
                                Err(err.into())
                            }
                        };
                    }
                    Ok(None) if matches!(input, TargetInfoQuery::Nodename(_)) => {
                        // Allowing `name:<nodename>` in strict mode must still preserve the
                        // no-active-discovery guarantee, so return `NoTargetRegistry` instead of
                        // falling through to discovery when the registry is missing or
                        // unconfigured. Other queries (including `id:` and internal callers
                        // passing `NodenameOrId`) retain the existing transitional fallback here;
                        // CLI `--strict` rejects bare `NodenameOrId` upfront.
                        ffx_diagnostics_analytics::mark_point_of_failure(
                            ffx_target::analytics::PointOfFailure::NoMatchingTargets {
                                query: Some(input.to_analytics_tag()),
                                discovery_sources: DiscoverySources::empty(),
                            },
                        )
                        .await;
                        return Err(ResolveTargetError::NoTargetRegistry.into());
                    }
                    Ok(None) => {}
                    Err(err) => {
                        notifier.warn(format!("Failed to load registered targets: {err}"))?;
                        return Err(ResolveTargetError::Registry(err).into());
                    }
                }
            }

            let sources = sources_from_query(&input, self.ctx);

            notify_for_discovery_sources(self.ctx, sources, notifier)?;
            let mut targets = if sources.is_empty() {
                Vec::new()
            } else {
                let (notifier_sender, mut notification_stream) =
                    futures::channel::mpsc::unbounded();
                let resolver = R::from_sources_and_notifier_sender(sources, notifier_sender);
                let (targets, ()) =
                    futures::join!(resolver.discovered_targets(input.clone(), self.ctx), async {
                        while let Some(NotifierMessage { ty, msg }) =
                            notification_stream.next().await
                        {
                            let _ = notifier.update_status(ty, msg);
                        }
                    });
                targets
                    .or_analytics(ffx_target::analytics::PointOfFailure::DiscoveryFailure {
                        query: Some(input.to_analytics_tag()),
                        discovery_sources: sources,
                    })
                    .await?
            };

            // If there are no devices and we specify something that can be interpreted as an
            // address, then add it to the discovered list.
            if targets.is_empty()
                && let Some(addr) = input.get_target_addr()
            {
                let handle = TargetHandle {
                    node_name: None,
                    state: TargetState::Product { addrs: vec![addr], serial: None },
                    manual: true,
                };
                targets.push(handle);
            }

            if targets.is_empty() {
                notifier.info(format!(
                    "{}{}No matching devices were found.{} Ensure the diagnostics logs don't contain your device before proceeding to debugging.",
                    colors.bold, colors.red, colors.reset
                ))?;
                let doc_link = ffx_diagnostics_formatting::doc_link(
                    "development/tools/ffx/workflows/network-connectivity/",
                );
                notifier.info(format!(
                    "The following link contains steps for general network debugging: {doc_link}"
                ))?;
                for (name, source) in sources.iter_names() {
                    notifier.info(format!(
                        "{}{} failed to find matching devices.{}",
                        colors.red, name, colors.reset
                    ))?;
                    let additional_message = source.as_diagnostic_message();
                    if !additional_message.is_empty() {
                        notifier.info(additional_message)?;
                    }
                }
                ffx_diagnostics_analytics::mark_point_of_failure(
                    ffx_target::analytics::PointOfFailure::NoMatchingTargets {
                        query: Some(input.to_analytics_tag()),
                        discovery_sources: sources,
                    },
                )
                .await;
                return Err(ResolveTargetError::NoMatchingDevices.into());
            }
            if targets.len() > 1 {
                ffx_diagnostics_analytics::mark_point_of_failure(
                    ffx_target::analytics::PointOfFailure::TooManyMatchingTargets {
                        query: Some(input.to_analytics_tag()),
                        discovery_sources: sources,
                    },
                )
                .await;
                return Err(ResolveTargetError::TooManyMatchingTargets { targets }.into());
            }
            Ok(targets.pop().unwrap())
        })
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use addr::TargetAddr;
    use ffx_config::environment::ExecutableKind;
    use futures::channel::mpsc::UnboundedSender;
    use std::sync::{Arc, Mutex};

    static MOCK_HANDLES_LOCK: std::sync::LazyLock<futures::lock::Mutex<()>> =
        std::sync::LazyLock::new(|| futures::lock::Mutex::new(()));
    static MOCK_HANDLES: std::sync::LazyLock<Arc<Mutex<Vec<TargetHandle>>>> =
        std::sync::LazyLock::new(|| Arc::new(Mutex::new(Vec::new())));

    #[derive(Default)]
    struct MockResolver;

    impl DiagnosticsResolver for MockResolver {
        fn from_sources_and_notifier_sender(
            _source: DiscoverySources,
            _notifier_sender: UnboundedSender<NotifierMessage>,
        ) -> Self {
            Self
        }

        async fn discovered_targets(
            self,
            _query: TargetInfoQuery,
            _ctx: &EnvironmentContext,
        ) -> fho::Result<Vec<TargetHandle>> {
            Ok(MOCK_HANDLES.lock().unwrap().clone())
        }
    }

    #[fuchsia::test]
    async fn test_resolve_target_success() {
        let _guard = MOCK_HANDLES_LOCK.lock().await;
        let env = ffx_config::test_env().build().unwrap();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let handle = TargetHandle {
            node_name: Some("test-node".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };
        {
            *MOCK_HANDLES.lock().unwrap() = vec![handle.clone()];
        }
        let mut check = ResolveTarget::<_, MockResolver>::new(&env.context);
        let res = check.check(TargetInfoQuery::First, &mut notifier).await.unwrap();
        assert_eq!(res, handle);
    }

    #[fuchsia::test]
    async fn test_resolve_target_no_devices_found() {
        let _guard = MOCK_HANDLES_LOCK.lock().await;
        {
            *MOCK_HANDLES.lock().unwrap() = vec![];
        }
        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::UART_ENABLED, serde_json::json!(true))
            .build()
            .unwrap();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let mut check = ResolveTarget::<_, MockResolver>::new(&env.context);
        let res = check.check(TargetInfoQuery::First, &mut notifier).await;
        assert!(res.is_err());
        let output: String = notifier.into();
        assert!(output.contains("#multicast-dns-resolution"));
        assert!(output.contains("#usb-fastboot-discovery"));
        assert!(output.contains("#usb-vsock-discovery"));
        assert!(output.contains("#emulator-discovery"));
        assert!(output.contains("#manual-target-discovery"));
        assert!(output.contains("#fastboot-file-discovery"));
        assert!(output.contains("#gce-discovery"));
        assert!(output.contains("#uart-discovery"));
    }

    #[fuchsia::test]
    async fn test_resolve_target_too_many_devices_found() {
        let _guard = MOCK_HANDLES_LOCK.lock().await;
        let env = ffx_config::test_env().build().unwrap();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let handle1 = TargetHandle {
            node_name: Some("test-node-1".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };
        let handle2 = TargetHandle {
            node_name: Some("test-node-2".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };
        {
            *MOCK_HANDLES.lock().unwrap() = vec![handle1, handle2];
        }
        let mut check = ResolveTarget::<_, MockResolver>::new(&env.context);
        let res = check.check(TargetInfoQuery::First, &mut notifier).await;
        assert!(res.is_err());
    }

    #[fuchsia::test]
    async fn test_notify_for_discovery_sources_emulator() {
        let env = ffx_config::test_env()
            .runtime_config("shared_data", "/tmp/emu-test-shared")
            .build()
            .unwrap();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let sources = DiscoverySources::EMULATOR;
        notify_for_discovery_sources(&env.context, sources, &mut notifier).unwrap();
        let output: String = notifier.into();
        assert!(output.contains("Searching for emulators at /tmp/emu-test-shared/emu/instances"));
        assert!(!output.contains("fastboot"));
    }

    #[fuchsia::test]
    async fn test_notify_for_discovery_sources_fastboot_file_set() {
        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::FASTBOOT_FILE_PATH, "/tmp/fastboot-test.json")
            .build()
            .unwrap();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let sources = DiscoverySources::FASTBOOT_FILE;
        notify_for_discovery_sources(&env.context, sources, &mut notifier).unwrap();
        let output: String = notifier.into();
        assert!(output.contains("Checking fastboot file at /tmp/fastboot-test.json"));
        assert!(!output.contains("emulators"));
    }

    #[fuchsia::test]
    async fn test_notify_for_discovery_sources_both() {
        let env = ffx_config::test_env()
            .runtime_config("shared_data", "/tmp/emu-test-shared")
            .runtime_config(ffx_config::keys::FASTBOOT_FILE_PATH, "/tmp/fastboot-test.json")
            .build()
            .unwrap();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let sources = DiscoverySources::EMULATOR | DiscoverySources::FASTBOOT_FILE;
        notify_for_discovery_sources(&env.context, sources, &mut notifier).unwrap();
        let output: String = notifier.into();
        assert!(output.contains("Searching for emulators at /tmp/emu-test-shared/emu/instances"));
        assert!(output.contains("Checking fastboot file at /tmp/fastboot-test.json"));
    }

    #[fuchsia::test]
    async fn test_notify_for_discovery_sources_none() {
        let env = ffx_config::test_env().build().unwrap();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let sources = DiscoverySources::MANUAL;
        notify_for_discovery_sources(&env.context, sources, &mut notifier).unwrap();
        let output: String = notifier.into();
        assert!(output.is_empty());
    }

    #[fuchsia::test]
    async fn test_resolve_target_escapes_control_characters() {
        let _guard = MOCK_HANDLES_LOCK.lock().await;
        let env = ffx_config::test_env().build().unwrap();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let handle = TargetHandle {
            node_name: Some("malicious\x1b[31m_node\n\r\0".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };
        {
            *MOCK_HANDLES.lock().unwrap() = vec![handle.clone()];
        }
        let check = ResolveTarget::<_, MockResolver>::new(&env.context);
        let query = TargetInfoQuery::NodenameOrId("target\x1b[2J_query".to_string());
        let res = check.check_with_notifier(query, &mut notifier).await.unwrap();
        assert_eq!(res.0, handle);

        let output: String = notifier.into();
        assert!(!output.contains('\x1b'));
        assert!(!output.contains('\0'));
        assert!(!output.contains('\r'));
        assert!(output.contains("target\\u{1b}[2J_query"));
        assert!(output.contains("malicious\\u{1b}[31m_node\\n\\r\\u{0}"));
    }

    #[fuchsia::test]
    async fn test_sources_from_query_uart() {
        let env = ffx_config::test_env().build().unwrap();
        let query = TargetInfoQuery::Uart("/dev/ttyUSB0".to_string());
        assert_eq!(sources_from_query(&query, &env.context), DiscoverySources::UART);
        assert!(
            !sources_from_query(&TargetInfoQuery::First, &env.context)
                .contains(DiscoverySources::UART)
        );

        let no_uart_env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::UART_ENABLED, serde_json::json!(false))
            .build()
            .unwrap();
        assert_eq!(sources_from_query(&query, &no_uart_env.context), DiscoverySources::empty());

        let uart_env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::UART_ENABLED, serde_json::json!(true))
            .build()
            .unwrap();
        assert!(
            sources_from_query(&TargetInfoQuery::First, &uart_env.context)
                .contains(DiscoverySources::UART)
        );
    }

    #[fuchsia::test]
    async fn test_sources_from_query_disabled_network_and_usb() {
        let no_net_env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::NETWORK_ENABLED, serde_json::json!(false))
            .build()
            .unwrap();
        let sources = sources_from_query(&TargetInfoQuery::First, &no_net_env.context);
        assert!(!sources.contains(DiscoverySources::MDNS));
        assert!(!sources.contains(DiscoverySources::FASTBOOT_FILE));
        assert!(!sources.contains(DiscoverySources::MANUAL));
        assert!(!sources.contains(DiscoverySources::GCE));
        assert!(sources.contains(DiscoverySources::USB_VSOCK));
        assert!(sources.contains(DiscoverySources::USB_FASTBOOT));

        let no_usb_env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::USB_ENABLED, serde_json::json!(false))
            .build()
            .unwrap();
        let sources = sources_from_query(&TargetInfoQuery::First, &no_usb_env.context);
        assert!(!sources.contains(DiscoverySources::USB_VSOCK));
        assert!(!sources.contains(DiscoverySources::USB_FASTBOOT));
        assert!(sources.contains(DiscoverySources::MDNS));

        let strict_ctx =
            EnvironmentContext::strict(ExecutableKind::Test, ffx_config::ConfigMap::new()).unwrap();
        let strict_sources =
            sources_from_query(&TargetInfoQuery::Id("SER123".to_string()), &strict_ctx);
        assert_eq!(
            strict_sources,
            DiscoverySources::MDNS | DiscoverySources::USB_FASTBOOT | DiscoverySources::USB_VSOCK
        );

        let strict_no_net_map =
            [("connectivity".to_owned(), serde_json::json!({ "enable_network": false }))]
                .into_iter()
                .collect();
        let strict_no_net_ctx =
            EnvironmentContext::strict(ExecutableKind::Test, strict_no_net_map).unwrap();
        let strict_no_net_sources =
            sources_from_query(&TargetInfoQuery::Id("SER123".to_string()), &strict_no_net_ctx);
        assert_eq!(
            strict_no_net_sources,
            DiscoverySources::USB_FASTBOOT | DiscoverySources::USB_VSOCK
        );
    }

    #[fuchsia::test]
    async fn test_resolve_target_strict_explicit_usb_skips_discovery() {
        let _guard = MOCK_HANDLES_LOCK.lock().await;
        // Put unrelated handles into MockResolver to verify active discovery is NOT called.
        {
            *MOCK_HANDLES.lock().unwrap() = vec![
                TargetHandle {
                    node_name: Some("other-1".to_string()),
                    state: TargetState::Unknown,
                    manual: false,
                },
                TargetHandle {
                    node_name: Some("other-2".to_string()),
                    state: TargetState::Unknown,
                    manual: false,
                },
            ];
        }
        let strict_ctx =
            EnvironmentContext::strict(ExecutableKind::Test, ffx_config::ConfigMap::new()).unwrap();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let check = ResolveTarget::<_, MockResolver>::new(&strict_ctx);
        let (handle, _) =
            check.check_with_notifier(TargetInfoQuery::Usb(7), &mut notifier).await.unwrap();
        assert_eq!(
            handle,
            TargetHandle {
                node_name: None,
                state: TargetState::Product { addrs: vec![TargetAddr::UsbCtx(7)], serial: None },
                manual: true,
            }
        );
        let output: String = notifier.into();
        assert!(output.contains("Using explicit target address \"usb:cid:7\" in strict mode"));
        assert!(!output.contains('\x1b'));
    }

    #[fuchsia::test]
    async fn test_resolve_target_strict_registered_targets() {
        let dir = tempfile::tempdir().unwrap();
        let shared_dir = dir.path().join("shared");
        std::fs::create_dir_all(&shared_dir).unwrap();
        let targets_path = shared_dir.join("targets.json");
        std::fs::write(&targets_path, r#"[{"id":"SER123","address":"usb:cid:7"}]"#).unwrap();

        let config_map =
            [("shared_data".to_owned(), serde_json::json!(shared_dir))].into_iter().collect();
        let strict_ctx = EnvironmentContext::strict(ExecutableKind::Test, config_map).unwrap();

        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let check = ResolveTarget::<_, MockResolver>::new(&strict_ctx);
        let (handle, _) = check
            .check_with_notifier(TargetInfoQuery::Id("SER123".to_string()), &mut notifier)
            .await
            .unwrap();
        assert_eq!(
            handle,
            TargetHandle {
                node_name: None,
                state: TargetState::Product {
                    addrs: vec![TargetAddr::UsbCtx(7)],
                    serial: Some("SER123".to_string()),
                },
                manual: false,
            }
        );
        let output: String = notifier.into();
        assert!(output.contains("Checking registered targets at"));

        // Non-matching query must fail authoritatively without falling back to MockResolver.
        let mut err_notifier = ffx_diagnostics::StringNotifier::new();
        let err_check = ResolveTarget::<_, MockResolver>::new(&strict_ctx);
        let err = err_check
            .check_with_notifier(TargetInfoQuery::Id("MISSING".to_string()), &mut err_notifier)
            .await
            .expect_err("expected authoritative failure from targets.json");
        assert!(err.to_string().contains("No registered targets"), "Got: {err}");

        // Duplicate matching entries in targets.json must fail as ambiguous instead of merging.
        std::fs::write(
            &targets_path,
            r#"[{"id":"SER123","address":"usb:cid:7"},{"id":"SER123","address":"192.168.1.50:22"}]"#,
        )
        .unwrap();
        let mut dup_notifier = ffx_diagnostics::StringNotifier::new();
        let dup_check = ResolveTarget::<_, MockResolver>::new(&strict_ctx);
        let dup_err = dup_check
            .check_with_notifier(TargetInfoQuery::Id("SER123".to_string()), &mut dup_notifier)
            .await
            .expect_err("expected duplicate registered targets to be ambiguous");
        assert!(dup_err.to_string().contains("Too many targets"), "Got: {dup_err}");
    }

    #[fuchsia::test]
    fn test_select_registered_target_reports_empty_discovery_sources() {
        let query = TargetInfoQuery::Nodename("my-node".to_string());
        let path = PathBuf::from("/tmp/targets.json");
        let (err, pof) = select_registered_target(&query, path.clone(), vec![]).unwrap_err();
        assert!(matches!(err, ResolveTargetError::NoMatchingRegisteredTargets { .. }));
        assert!(matches!(
            pof,
            ffx_target::analytics::PointOfFailure::NoMatchingTargets {
                discovery_sources,
                ..
            } if discovery_sources == DiscoverySources::empty()
        ));

        let make_info = |cid: u32| TargetInfo {
            nodename: Some("my-node".to_string()),
            target_state: ffx_target::info::TargetState::Product,
            addresses: vec![TargetAddr::UsbCtx(cid)],
            ..Default::default()
        };
        let (err, pof) =
            select_registered_target(&query, path, vec![make_info(1), make_info(2)]).unwrap_err();
        assert!(matches!(err, ResolveTargetError::TooManyMatchingTargets { .. }));
        assert!(matches!(
            pof,
            ffx_target::analytics::PointOfFailure::TooManyMatchingTargets {
                discovery_sources,
                ..
            } if discovery_sources == DiscoverySources::empty()
        ));
    }

    #[fuchsia::test]
    async fn test_resolve_target_strict_nodename_never_discovers_without_registry() {
        struct PanicResolver;

        impl DiagnosticsResolver for PanicResolver {
            fn from_sources_and_notifier_sender(
                _source: DiscoverySources,
                _notifier_sender: UnboundedSender<NotifierMessage>,
            ) -> Self {
                panic!("strict nodename resolution must not start discovery");
            }

            async fn discovered_targets(
                self,
                _query: TargetInfoQuery,
                _ctx: &EnvironmentContext,
            ) -> fho::Result<Vec<TargetHandle>> {
                panic!("strict nodename resolution must not call discovered_targets");
            }
        }

        let _guard = MOCK_HANDLES_LOCK.lock().await;
        let expected_handle = TargetHandle {
            node_name: Some("my-node".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };
        *MOCK_HANDLES.lock().unwrap() = vec![expected_handle.clone()];

        let dir = tempfile::tempdir().unwrap();
        let missing_config =
            [("shared_data".to_owned(), serde_json::json!(dir.path()))].into_iter().collect();
        for config_map in [ffx_config::ConfigMap::new(), missing_config] {
            let strict_ctx = EnvironmentContext::strict(ExecutableKind::Test, config_map).unwrap();
            let mut notifier = ffx_diagnostics::StringNotifier::new();
            let check = ResolveTarget::<_, PanicResolver>::new(&strict_ctx);
            let err = check
                .check_with_notifier(
                    TargetInfoQuery::Nodename("my-node".to_string()),
                    &mut notifier,
                )
                .await
                .expect_err("expected failure without targets.json");
            assert!(err.to_string().contains("No target registry"), "Got: {err}");
            let output: String = notifier.into();
            assert!(output.contains("via target registry"), "Got: {output}");
            for forbidden in ["MDNS", "USB_FASTBOOT", "USB_VSOCK", "discovery sources"] {
                assert!(!output.contains(forbidden), "unexpected {forbidden} in output: {output}");
            }

            // Internal bare `NodenameOrId` callers retain the existing transitional fallback when
            // no registry is configured or present.
            let mut fallback_notifier = ffx_diagnostics::StringNotifier::new();
            let fallback_check = ResolveTarget::<_, MockResolver>::new(&strict_ctx);
            let (resolved, _) = fallback_check
                .check_with_notifier(
                    TargetInfoQuery::NodenameOrId("my-node".to_string()),
                    &mut fallback_notifier,
                )
                .await
                .expect("expected NodenameOrId fallback without targets.json");
            assert_eq!(resolved, expected_handle);
            let fallback_output: String = fallback_notifier.into();
            assert!(!fallback_output.contains("via target registry"), "Got: {fallback_output}");
        }
    }

    #[fuchsia::test]
    async fn test_notify_for_discovery_sources_strict_usb_socket_path() {
        for config_map in [
            ffx_config::ConfigMap::new(),
            [("connectivity".to_owned(), serde_json::json!({ "usb_socket_path": "" }))]
                .into_iter()
                .collect(),
        ] {
            let strict_ctx = EnvironmentContext::strict(ExecutableKind::Test, config_map).unwrap();
            let mut notifier = ffx_diagnostics::StringNotifier::new();
            notify_for_discovery_sources(&strict_ctx, DiscoverySources::USB_VSOCK, &mut notifier)
                .unwrap();
            let output: String = notifier.into();
            assert!(output.contains("is not set in strict mode"), "Got: {output}");
        }

        let invalid_config_map =
            [("connectivity".to_owned(), serde_json::json!({ "usb_socket_path": 123 }))]
                .into_iter()
                .collect();
        let invalid_strict_ctx =
            EnvironmentContext::strict(ExecutableKind::Test, invalid_config_map).unwrap();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        notify_for_discovery_sources(
            &invalid_strict_ctx,
            DiscoverySources::USB_VSOCK,
            &mut notifier,
        )
        .unwrap();
        let output: String = notifier.into();
        assert!(output.contains("Failed to read USB driver socket path"), "Got: {output}");
        assert!(output.contains("Conversion"), "Got: {output}");
        assert!(!output.contains("is not set in strict mode"), "Got: {output}");
    }
}
