// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use discovery::emulator_watcher::EmulatorWatcher;
use discovery::fastboot_file_watcher::FastbootWatcher;
use discovery::gce_watcher::GceWatcher;
use discovery::query::TargetInfoQuery;
use discovery::uart_watcher::UartWatcher;
use discovery::usb_vsock_watcher::UsbVsockWatcher;
use discovery::{
    DiscoveryBuilder, DiscoverySources, TargetEvent, TargetHandle, TargetStream, TargetStreamConfig,
};
use ffx_config::EnvironmentContext;
use ffx_diagnostics::NotificationType;
use fho::{FfxContext, Result};
use futures::channel::mpsc::{self, UnboundedSender};
use futures::stream::StreamExt;
use manual_targets::watcher::ManualTargetEvent;
use safe_string::TermSafe;
use std::future::Future;
use usb_driver_api::DeviceEvent;
use usb_fastboot_discovery::FastbootEvent;

pub struct NotifierMessage {
    pub ty: NotificationType,
    pub msg: String,
}

/// A trait for resolving targets for diagnostics. Intends to be used where the caller requests
/// a stream to be constructed with a specific notifier, and the caller then joins on the stream
/// and the incoming information sent by the stream discovery methods.
pub trait DiagnosticsResolver {
    /// Creates a new resolver with the given discovery sources and notifier sender.
    fn from_sources_and_notifier_sender(
        sources: DiscoverySources,
        notifier_sender: UnboundedSender<NotifierMessage>,
    ) -> Self;

    /// Converts the resolver into Vec<TargetHandle> of discovered devices.
    fn discovered_targets(
        self,
        query: TargetInfoQuery,
        ctx: &EnvironmentContext,
    ) -> impl Future<Output = Result<Vec<TargetHandle>>>;
}

pub struct SingleTargetResolver {
    sources: DiscoverySources,
    notifier_sender: UnboundedSender<NotifierMessage>,
}

impl DiagnosticsResolver for SingleTargetResolver {
    fn from_sources_and_notifier_sender(
        sources: DiscoverySources,
        notifier_sender: UnboundedSender<NotifierMessage>,
    ) -> Self {
        Self { sources, notifier_sender }
    }

    async fn discovered_targets(
        self,
        query: TargetInfoQuery,
        ctx: &EnvironmentContext,
    ) -> Result<Vec<TargetHandle>> {
        let paths = ffx_target::DiscoveryPaths::from_context(self.sources, ctx);
        let stream =
            build_discovery_stream(ctx, self.sources, &paths, self.notifier_sender.clone())?;
        let mut builder = DiscoveryBuilder::default();
        if let Some(timeout_msecs) = ctx.get::<u64, _>(ffx_config::keys::DISCOVERY_TIMEOUT_MS).ok()
        {
            builder = builder.with_timeout_msecs(Some(timeout_msecs));
        }

        if matches!(
            query,
            TargetInfoQuery::NodenameOrId(_)
                | TargetInfoQuery::Nodename(_)
                | TargetInfoQuery::Id(_)
        ) {
            let discoverer = builder.with_short_circuit(false).build_with_stream(ctx, stream);
            let event_stream =
                discoverer.discovery_stream(query.clone()).with_user_message(|| {
                    format!("failed to discovery devices for query: {query:?}")
                })?;
            let short_circuit_sources = paths.reachable_short_circuit_sources(self.sources);
            let vsock_enabled = ffx_target::TransportConfig::from_context(ctx).vsock;
            let mut filtered = std::pin::pin!(ffx_target::short_circuit_events_by_sources(
                event_stream,
                query,
                short_circuit_sources,
                vsock_enabled,
            ));
            let mut targets = discovery::TargetSet::new();
            while let Some(event) = filtered.next().await {
                targets.process_event(event);
            }
            Ok(targets.into_targets())
        } else {
            let discoverer = builder.build_with_stream(ctx, stream);
            discoverer
                .discover_devices(query.clone())
                .await
                .with_user_message(|| format!("failed to discovery devices for query: {query:?}"))
        }
    }
}

trait NotifierSenderExt {
    fn info(&self, msg: impl Into<String>);
}

impl NotifierSenderExt for UnboundedSender<NotifierMessage> {
    fn info(&self, msg: impl Into<String>) {
        let _ =
            self.unbounded_send(NotifierMessage { ty: NotificationType::Info, msg: msg.into() });
    }
}

fn format_usb_vsock_event(event: &DeviceEvent, nodename: Option<&str>) -> String {
    match event {
        DeviceEvent::Added { cid, serial } => {
            let serial_str = serial
                .as_deref()
                .map(|s| format!(", serial: \"{}\"", TermSafe::from_str_escaped(s)))
                .unwrap_or_default();
            let nodename_str = nodename
                .map(|n| format!(", nodename: \"{}\"", TermSafe::from_str_escaped(n)))
                .unwrap_or_default();
            format!("Got USB VSOCK event: device added (cid: {cid}{serial_str}{nodename_str})")
        }
        DeviceEvent::Removed { cid } => {
            format!("Got USB VSOCK event: device removed (cid: {cid})")
        }
    }
}

pub(crate) fn build_discovery_stream(
    ctx: &EnvironmentContext,
    sources: DiscoverySources,
    paths: &ffx_target::DiscoveryPaths,
    notifier_sender: UnboundedSender<NotifierMessage>,
) -> Result<TargetStream> {
    let mut config = TargetStreamConfig::new();
    let (sender, queue) = mpsc::unbounded();

    if sources.contains(DiscoverySources::MDNS) {
        let mdns_sender = sender.clone();
        let ns_clone = notifier_sender.clone();
        config.set_mdns_event_handler(move |res: discovery::MdnsEventType| {
            ns_clone.info(format!(
                "Got MDNS event: {}",
                ffx_diagnostics_formatting::format_mdns_event(&res)
            ));
            let event = TargetEvent::try_from(res).ok();
            if let Some(event) = event {
                let _ = mdns_sender.unbounded_send(event);
            }
        })
    }

    if sources.contains(DiscoverySources::USB_FASTBOOT) {
        let fastboot_sender = sender.clone();
        let ns_clone = notifier_sender.clone();
        config.set_fastboot_event_handler(move |res: FastbootEvent| {
            ns_clone.info(format!("Got Fastboot event: {res:?}"));
            let event = res.into();
            let _ = fastboot_sender.unbounded_send(event);
        })
    }

    if sources.contains(DiscoverySources::USB_VSOCK)
        && let Some(socket_path) = paths.usb_driver_socket.clone()
    {
        let ns_clone = notifier_sender.clone();
        config.set_usb_vsock_watcher(UsbVsockWatcher::new_with_observer(
            socket_path,
            sender.clone(),
            move |event, nodename| {
                ns_clone.info(format_usb_vsock_event(event, nodename));
            },
        ));
    }

    if sources.contains(DiscoverySources::MANUAL) {
        let manual_targets_sender = sender.clone();
        config.set_manual_event_handler(move |res: ManualTargetEvent| {
            notifier_sender.info(format!("Got manual event: {res:?}"));
            let event = res.into();
            let _ = manual_targets_sender.unbounded_send(event);
        })
    }

    if sources.contains(DiscoverySources::EMULATOR)
        && let Some(emu_instance_root) = paths.emulator_instance_root.clone()
    {
        config.set_emulator_watcher(EmulatorWatcher::new(emu_instance_root, sender.clone()).bug()?)
    }

    if sources.contains(DiscoverySources::FASTBOOT_FILE)
        && let Some(fastboot_devices_file) = paths.fastboot_file_path.clone()
    {
        config.set_fastboot_file_watcher(
            FastbootWatcher::new(ctx.clone(), fastboot_devices_file, sender.clone(), None).bug()?,
        )
    }

    if sources.contains(DiscoverySources::GCE)
        && let Some(gce_root) = paths.gce_instance_root.clone()
    {
        config.set_gce_watcher(GceWatcher::new(gce_root, sender.clone()).bug()?)
    }

    if sources.contains(DiscoverySources::UART)
        && let Some(uart_socket_dir) = paths.uart_driver_socket_dir.clone()
    {
        config.set_uart_watcher(UartWatcher::new(uart_socket_dir, sender).bug()?)
    }

    Ok(TargetStream::new(ctx, config, queue))
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::test_utils::{FakeUsbTargetOptions, spawn_fake_usb_target};
    use addr::TargetAddr;
    use discovery::TargetState;
    use ffx_config::environment::ExecutableKind;
    use futures::channel::mpsc;

    #[fuchsia::test]
    async fn test_build_discovery_stream_strict_without_shared_data() {
        let strict_ctx =
            EnvironmentContext::strict(ExecutableKind::Test, ffx_config::ConfigMap::new()).unwrap();
        let paths =
            ffx_target::DiscoveryPaths::from_context(DiscoverySources::EMULATOR, &strict_ctx);
        let (tx, _rx) = mpsc::unbounded();
        // Should not error on missing EMU_INSTANCE_ROOT_DIR in strict mode.
        let stream = build_discovery_stream(&strict_ctx, DiscoverySources::EMULATOR, &paths, tx);
        assert!(stream.is_ok());
    }

    #[fuchsia::test]
    async fn test_single_target_resolver_usb_vsock_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("ffx_usb.sock");
        let fake_target = spawn_fake_usb_target(
            socket_path.clone(),
            FakeUsbTargetOptions {
                nodename: Some("usb-test-node".to_string()),
                ..Default::default()
            },
        );

        let env = ffx_config::test_env()
            .runtime_config(usb_driver_api::CONFIG_USB_SOCKET_PATH, socket_path.to_str().unwrap())
            .runtime_config(ffx_config::keys::DISCOVERY_TIMEOUT_MS, serde_json::json!(200))
            .runtime_config("connectivity.usb_driver_autostart", serde_json::json!(false))
            .build()
            .unwrap();

        let (tx, mut rx) = mpsc::unbounded();
        let resolver = SingleTargetResolver::from_sources_and_notifier_sender(
            DiscoverySources::MDNS | DiscoverySources::USB_VSOCK,
            tx,
        );
        // Searching by nodename with both MDNS and USB_VSOCK should find the USB target.
        let handles = resolver
            .discovered_targets(
                TargetInfoQuery::NodenameOrId("usb-test-node".to_string()),
                &env.context,
            )
            .await
            .unwrap();
        assert_eq!(handles.len(), 1);
        assert_eq!(handles[0].node_name.as_deref(), Some("usb-test-node"));
        assert_eq!(
            handles[0].state,
            TargetState::Product {
                addrs: vec![TargetAddr::UsbCtx(fake_target.cid)],
                serial: Some(fake_target.serial.clone()),
            }
        );

        drop(fake_target);
        let mut msgs = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            msgs.push(msg.msg);
        }
        assert!(
            msgs.iter()
                .any(|m| m.contains("Got USB VSOCK event: device added")
                    && m.contains("usb-test-node")),
            "Expected USB VSOCK notification in: {msgs:?}"
        );
    }

    #[fuchsia::test]
    async fn test_single_target_resolver_default_timeout_and_unreachable_usb_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("stale_usb.sock");
        // Bind a Unix datagram socket so a real socket inode exists on disk without ever
        // accepting UnixStream connections (immune to parallel fork() FD-inheritance races).
        drop(std::os::unix::net::UnixDatagram::bind(&socket_path).unwrap());
        assert!(socket_path.exists());

        let env = ffx_config::test_env()
            .runtime_config(usb_driver_api::CONFIG_USB_SOCKET_PATH, socket_path.to_str().unwrap())
            .runtime_config("connectivity.usb_driver_autostart", serde_json::json!(false))
            .build()
            .unwrap();

        let paths = ffx_target::DiscoveryPaths::from_context(
            DiscoverySources::MDNS | DiscoverySources::USB_VSOCK,
            &env.context,
        );
        assert_eq!(
            paths.reachable_short_circuit_sources(
                DiscoverySources::MDNS | DiscoverySources::USB_VSOCK
            ),
            DiscoverySources::MDNS
        );

        let (tx, _rx) = mpsc::unbounded();
        let resolver = SingleTargetResolver::from_sources_and_notifier_sender(
            DiscoverySources::MDNS | DiscoverySources::USB_VSOCK,
            tx,
        );
        let start = std::time::Instant::now();
        let handles = resolver
            .discovered_targets(
                TargetInfoQuery::NodenameOrId("nonexistent-node-12345".to_string()),
                &env.context,
            )
            .await
            .unwrap();
        assert!(handles.is_empty());
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "Discovery should preserve default timeout instead of hanging; elapsed={:?}",
            start.elapsed()
        );
    }

    #[fuchsia::test]
    async fn test_format_usb_vsock_event_escapes_control_chars() {
        let event = DeviceEvent::Added { cid: 9, serial: Some("ser\x1b[31m_bad".to_string()) };
        let formatted = format_usb_vsock_event(&event, Some("node\x1b[2J_bad"));
        assert!(!formatted.contains('\x1b'));
        assert!(formatted.contains("ser\\u{1b}[31m_bad"));
        assert!(formatted.contains("node\\u{1b}[2J_bad"));
    }
}
