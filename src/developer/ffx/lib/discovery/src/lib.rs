// Copyright 2021 The Fuchsia Authors. All rights 1eserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

extern crate fidl_fuchsia_developer_remotecontrol_common as fidl_fuchsia_developer_remotecontrol;

pub use crate::desc::Description;
use crate::emulator_watcher::EmulatorWatcher;
use crate::error::Result;
pub use crate::events::{
    FastbootConnectionState, FastbootTargetState, TargetEvent, TargetHandle, TargetState,
};
use crate::fastboot_file_watcher::FastbootWatcher;
use crate::gce_watcher::GceWatcher;
use crate::query::TargetInfoQuery;
use crate::uart_watcher::UartWatcher;
use crate::usb_vsock_watcher::UsbVsockWatcher;
use bitflags::bitflags;
use ffx_config::EnvironmentContext;
use futures::channel::mpsc::{UnboundedReceiver, unbounded};
use futures::channel::oneshot;
use futures::{FutureExt, Stream, StreamExt};
use manual_targets::watcher::{
    ManualTargetEvent, ManualTargetEventHandler, ManualTargetWatcher,
    recommended_watcher as manual_recommended_watcher,
    recommended_watcher_with_initial_scan_done as manual_recommended_watcher_with_initial_scan_done,
};
pub use mdns_discovery::{
    FastbootInterface, MdnsBindEvent, MdnsEventHandler, MdnsEventType, MdnsTargetInfo, MdnsWatcher,
    TargetAddrInfo, TargetIp, TargetIpPort, recommended_watcher,
};
use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use usb_fastboot_discovery::{
    FastbootEvent, FastbootEventHandler, FastbootUsbWatcher,
    recommended_watcher as fastboot_watcher,
    recommended_watcher_with_initial_scan_done as fastboot_watcher_with_initial_scan_done,
};

pub mod desc;
pub mod emulator_watcher;
pub mod error;
pub mod events;
pub mod fastboot_file_watcher;
pub mod gce_watcher;
pub mod instance_watcher;
mod merge;
pub use merge::TargetSet;
pub mod query;
pub mod uart_watcher;
pub mod usb_vsock_watcher;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);

enum InitialScanState {
    Disabled,
    Pending(oneshot::Receiver<()>),
    Complete,
}

#[allow(dead_code)]
/// A stream of new devices as they appear on the bus. See [`wait_for_devices`].
pub struct TargetStream {
    /// Watches mdns events
    mdns_watcher: Option<MdnsWatcher>,

    /// Watches for FastbootUsb events
    fastboot_usb_watcher: Option<FastbootUsbWatcher>,

    /// Watches for USB VSOCK events
    usb_vsock_watcher: Option<UsbVsockWatcher>,

    /// Watches for ManualTarget events
    manual_targets_watcher: Option<ManualTargetWatcher>,

    /// Watches for Emulator events
    emulator_watcher: Option<EmulatorWatcher>,

    /// Watches for Emulator events
    fastboot_file_watcher: Option<FastbootWatcher>,

    /// Watches for GCE instance events
    gce_watcher: Option<GceWatcher>,

    /// Watches for UART events
    uart_watcher: Option<UartWatcher>,

    /// This is where results from the various watchers are published.
    queue: UnboundedReceiver<TargetEvent>,

    /// Tracks initial-scan completion for snapshot discovery without mDNS. Once `Pending`
    /// resolves, transitions to `Complete` so the oneshot future is never polled again.
    initial_scan: InitialScanState,

    /// Coordinator task that completes `initial_scan` after all async watchers finish their
    /// initial enumeration pass.
    _initial_scan_task: Option<fuchsia_async::Task<()>>,
}

pub struct TargetStreamConfig<Mdns, Fusb, Man>
where
    Mdns: MdnsEventHandler,
    Fusb: FastbootEventHandler,
    Man: ManualTargetEventHandler,
{
    /// MDNS event handler.
    pub mdns_event_handler: Option<Mdns>,

    /// Fastboot USB event handler.
    pub fastboot_event_handler: Option<Fusb>,

    /// Manual target watcher.
    pub manual_targets_event_handler: Option<Man>,

    /// Emulator watcher.
    pub emulator_watcher: Option<EmulatorWatcher>,

    /// Watches for USB VSOCK events
    pub usb_vsock_watcher: Option<UsbVsockWatcher>,

    /// Fastboot file watcher.
    pub fastboot_file_watcher: Option<FastbootWatcher>,

    /// GCE watcher.
    pub gce_watcher: Option<GceWatcher>,

    /// Watches for UART events
    pub uart_watcher: Option<UartWatcher>,
}

impl<Mdns, Fusb, Man> TargetStreamConfig<Mdns, Fusb, Man>
where
    Mdns: MdnsEventHandler,
    Fusb: FastbootEventHandler,
    Man: ManualTargetEventHandler,
{
    pub fn new() -> Self {
        // The type constraints make doing a derive of Default not doable.
        Self {
            mdns_event_handler: None,
            fastboot_event_handler: None,
            manual_targets_event_handler: None,
            emulator_watcher: None,
            usb_vsock_watcher: None,
            fastboot_file_watcher: None,
            gce_watcher: None,
            uart_watcher: None,
        }
    }

    pub fn set_mdns_event_handler(&mut self, e: Mdns) {
        self.mdns_event_handler = Some(e);
    }

    pub fn set_fastboot_event_handler(&mut self, e: Fusb) {
        self.fastboot_event_handler = Some(e);
    }

    pub fn set_manual_event_handler(&mut self, e: Man) {
        self.manual_targets_event_handler = Some(e);
    }

    pub fn set_emulator_watcher(&mut self, e: EmulatorWatcher) {
        self.emulator_watcher = Some(e);
    }

    pub fn set_usb_vsock_watcher(&mut self, e: UsbVsockWatcher) {
        self.usb_vsock_watcher = Some(e);
    }

    pub fn set_fastboot_file_watcher(&mut self, f: FastbootWatcher) {
        self.fastboot_file_watcher = Some(f)
    }

    pub fn set_gce_watcher(&mut self, g: GceWatcher) {
        self.gce_watcher = Some(g);
    }

    /// Configures an active [`UartWatcher`] to observe UART target connections.
    pub fn set_uart_watcher(&mut self, watcher: UartWatcher) {
        self.uart_watcher = Some(watcher);
    }
}

fn mdns_allowed_interfaces(context: &EnvironmentContext) -> Option<HashSet<String>> {
    let entries: Vec<String> = context.get(ffx_config::keys::DISCOVERY_MDNS_INTERFACES).ok()?;
    let interfaces: HashSet<String> = entries
        .iter()
        .flat_map(|entry| entry.split(','))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    if interfaces.is_empty() { None } else { Some(interfaces) }
}

impl TargetStream {
    /// Constructs a new target stream using the config, with each watcher defaulting to the
    /// recommended one.
    pub fn new<M, F, Man>(
        context: &EnvironmentContext,
        config: TargetStreamConfig<M, F, Man>,
        queue: UnboundedReceiver<TargetEvent>,
    ) -> Self
    where
        M: MdnsEventHandler,
        F: FastbootEventHandler,
        Man: ManualTargetEventHandler,
    {
        Self {
            mdns_watcher: config
                .mdns_event_handler
                .map(|e| recommended_watcher(e, mdns_allowed_interfaces(context))),
            fastboot_usb_watcher: config.fastboot_event_handler.map(|e| fastboot_watcher(e)),
            manual_targets_watcher: config
                .manual_targets_event_handler
                .map(|e| manual_recommended_watcher(context, e)),
            emulator_watcher: config.emulator_watcher,
            usb_vsock_watcher: config.usb_vsock_watcher,
            fastboot_file_watcher: config.fastboot_file_watcher,
            gce_watcher: config.gce_watcher,
            uart_watcher: config.uart_watcher,
            queue,
            initial_scan: InitialScanState::Disabled,
            _initial_scan_task: None,
        }
    }
}

pub struct DiscoveryBuilder {
    emulator_instance_root: Option<Vec<PathBuf>>,
    fastboot_devices_file_path: Option<PathBuf>,
    usb_vsock_driver_socket_path: Option<PathBuf>,
    gce_instance_root: Option<PathBuf>,
    uart_driver_socket_dir: Option<PathBuf>,
    sources: DiscoverySources,
    timeout: Option<Duration>,
    state_filter: TargetStateFilter,
    short_circuit: bool,
    short_circuit_on_first: bool,
    stop_on_initial_scan: bool,
}

impl DiscoveryBuilder {
    pub fn set_source(mut self, source: DiscoverySources) -> Self {
        self.sources = source;
        self
    }

    /// Removes `source` from the sources to discover targets from.
    pub fn without_source(mut self, source: DiscoverySources) -> Self {
        self.sources.remove(source);
        self
    }

    #[cfg(test)]
    pub fn with_source(mut self, source: DiscoverySources) -> Self {
        self.sources.insert(source);
        self
    }

    pub fn with_emulator_instance_root(
        mut self,
        emulator_instance_root: Option<Vec<PathBuf>>,
    ) -> Self {
        if emulator_instance_root.is_some() {
            self.emulator_instance_root = emulator_instance_root;
            self.sources.insert(DiscoverySources::EMULATOR);
        }
        self
    }

    pub fn with_fastboot_devices_file_path(
        mut self,
        fastboot_devices_file_path: Option<PathBuf>,
    ) -> Self {
        if fastboot_devices_file_path.is_some() {
            self.fastboot_devices_file_path = fastboot_devices_file_path;
            self.sources.insert(DiscoverySources::FASTBOOT_FILE);
        }
        self
    }

    pub fn with_usb_vsock_driver_socket_path(
        mut self,
        usb_vsock_driver_socket_path: Option<PathBuf>,
    ) -> Self {
        if usb_vsock_driver_socket_path.is_some() {
            self.usb_vsock_driver_socket_path = usb_vsock_driver_socket_path;
            self.sources.insert(DiscoverySources::USB_VSOCK);
        }
        self
    }

    pub fn with_gce_instance_root(mut self, gce_instance_root: Option<PathBuf>) -> Self {
        if gce_instance_root.is_some() {
            self.gce_instance_root = gce_instance_root;
            self.sources.insert(DiscoverySources::GCE);
        }
        self
    }

    /// Configures the directory containing UART driver metadata files and daemon sockets.
    ///
    /// If `uart_driver_socket_dir` is `Some`, automatically enables [`DiscoverySources::UART`].
    pub fn with_uart_driver_socket_dir(mut self, uart_driver_socket_dir: Option<PathBuf>) -> Self {
        if uart_driver_socket_dir.is_some() {
            self.uart_driver_socket_dir = uart_driver_socket_dir;
            self.sources.insert(DiscoverySources::UART);
        }
        self
    }

    /// Specify the timeout in milliseconds. (Specified as u64 instead of
    /// Duration because the value will normally come from config, so we'll do
    /// the conversion here rather then having every caller do it.)
    pub fn with_timeout_msecs(mut self, timeout_msecs: Option<u64>) -> Self {
        self.timeout = timeout_msecs.map(Duration::from_millis);
        self
    }

    /// Filter discovered targets by target state.
    pub fn with_state_filter(mut self, state_filter: TargetStateFilter) -> Self {
        self.state_filter = state_filter;
        self
    }

    /// Control whether non-`First` queries short-circuit on the first matching event.
    /// By default (`true`), non-`First` queries close the stream on the first match.
    pub fn with_short_circuit(mut self, short_circuit: bool) -> Self {
        self.short_circuit = short_circuit;
        self
    }

    /// Control whether `TargetInfoQuery::First` short-circuits on the first match.
    /// By default (`false`), `First` waits for the discovery window to complete to detect ambiguity.
    pub fn with_short_circuit_on_first(mut self, short_circuit_on_first: bool) -> Self {
        self.short_circuit_on_first = short_circuit_on_first;
        self
    }

    /// Control whether non-mDNS bounded discovery ends as soon as all active watchers finish their
    /// initial snapshot scan instead of waiting for the full timeout.
    /// By default (`false`), bounded discovery waits up to `timeout` so callers expecting to wait
    /// for a target to appear are unaffected.
    pub fn with_stop_on_initial_scan(mut self, stop_on_initial_scan: bool) -> Self {
        self.stop_on_initial_scan = stop_on_initial_scan;
        self
    }

    pub fn build(self, context: &EnvironmentContext) -> Discovery {
        Discovery {
            emulator_instance_root: self.emulator_instance_root,
            fastboot_devices_file_path: self.fastboot_devices_file_path,
            usb_vsock_driver_socket_path: self.usb_vsock_driver_socket_path,
            gce_instance_root: self.gce_instance_root,
            uart_driver_socket_dir: self.uart_driver_socket_dir,
            sources: self.sources,
            timeout: self.timeout,
            state_filter: self.state_filter,
            short_circuit: self.short_circuit,
            short_circuit_on_first: self.short_circuit_on_first,
            stop_on_initial_scan: self.stop_on_initial_scan,
            stream: Mutex::new(None),
            context: context.clone(),
        }
    }

    /// Builds the discovery stream with a dependency-injected stream.
    ///
    /// Keep in mind that this means most of the fields in the builder _except for the timeout_ will
    /// be ignored:
    /// -- emulator_instance_root
    /// -- fastboot_devices_file_path
    /// -- sources
    pub fn build_with_stream<S>(self, context: &EnvironmentContext, stream: S) -> Discovery
    where
        S: Stream<Item = TargetEvent> + Unpin + Send + Sync + 'static,
    {
        let res = self.build(context);
        let inner_stream: Box<dyn Stream<Item = TargetEvent> + Unpin + Send + Sync> =
            if let Some(t) = res.timeout {
                Box::new(stream.take_until(fuchsia_async::Timer::new(t)))
            } else {
                Box::new(stream)
            };
        res.stream.lock().unwrap().replace(inner_stream);
        res
    }
}

impl Default for DiscoveryBuilder {
    fn default() -> Self {
        Self {
            emulator_instance_root: None,
            fastboot_devices_file_path: None,
            usb_vsock_driver_socket_path: None,
            gce_instance_root: None,
            uart_driver_socket_dir: None,
            sources: DiscoverySources::default(),
            timeout: Some(DEFAULT_TIMEOUT),
            state_filter: TargetStateFilter::default(),
            short_circuit: true,
            short_circuit_on_first: false,
            stop_on_initial_scan: false,
        }
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct TargetStateFilter: u8 {
        const PRODUCT = 1 << 0;
        const FASTBOOT = 1 << 1;
        const ZEDBOOT = 1 << 2;
        const UNKNOWN = 1 << 3;
    }
}

impl Default for TargetStateFilter {
    fn default() -> Self {
        TargetStateFilter::all()
    }
}

impl TargetStateFilter {
    pub fn matches(&self, state: &TargetState) -> bool {
        match state {
            TargetState::Product { .. } => self.contains(TargetStateFilter::PRODUCT),
            TargetState::Fastboot(_) => self.contains(TargetStateFilter::FASTBOOT),
            TargetState::Zedboot => self.contains(TargetStateFilter::ZEDBOOT),
            TargetState::Unknown => self.contains(TargetStateFilter::UNKNOWN),
        }
    }
}

pub struct Discovery {
    emulator_instance_root: Option<Vec<PathBuf>>,
    fastboot_devices_file_path: Option<PathBuf>,
    usb_vsock_driver_socket_path: Option<PathBuf>,
    gce_instance_root: Option<PathBuf>,
    uart_driver_socket_dir: Option<PathBuf>,
    sources: DiscoverySources,
    timeout: Option<Duration>,
    state_filter: TargetStateFilter,
    short_circuit: bool,
    short_circuit_on_first: bool,
    stop_on_initial_scan: bool,
    // For testing purposes, we can provide an arbitrary stream.
    // For example, in the testing module `setup_test()` uses this to store
    // a `Vec<_>` stream iterator.
    stream: Mutex<Option<Box<dyn Stream<Item = TargetEvent> + Unpin + Send + Sync>>>,
    context: EnvironmentContext,
}

impl Discovery {
    pub fn sources(&self) -> DiscoverySources {
        self.sources
    }

    pub fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    pub fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout = timeout;
    }

    // Discover devices via mDNS broadcast, etc, with a time limit
    fn create_stream(&self) -> Result<Pin<Box<dyn Stream<Item = TargetEvent> + Send>>> {
        if let Some(stream) = self.stream.lock().unwrap().take() {
            // In tests, we'll just use the provided stream
            return Ok(Box::pin(stream));
        }
        let stop_on_initial_scan = self.stop_on_initial_scan
            && self.timeout.is_some()
            && !self.sources.contains(DiscoverySources::MDNS);
        let stream = wait_for_devices(
            &self.context,
            self.emulator_instance_root.clone(),
            self.fastboot_devices_file_path.clone(),
            self.usb_vsock_driver_socket_path.clone(),
            self.gce_instance_root.clone(),
            self.uart_driver_socket_dir.clone(),
            self.sources,
            stop_on_initial_scan,
        )?;
        if let Some(timeout) = self.timeout {
            let timer = fuchsia_async::Timer::new(timeout);
            Ok(Box::pin(stream.take_until(timer)))
        } else {
            Ok(Box::pin(stream))
        }
    }

    // Create a stream that is limited by a timer, and will short-circuit query matches:
    // If the match is not "First" (or short_circuit_on_first is true), then close the stream on the first match.
    // Otherwise, close the stream when the timer runs out.
    pub fn discovery_stream(
        &self,
        query: TargetInfoQuery,
    ) -> Result<impl Stream<Item = TargetEvent> + Send + use<>> {
        let stream = self.create_stream()?;
        // The logic here is tricky. We want to close the stream as _soon_
        // as we see a matching query, rather than, say, using scan()
        // to close it on the _next_ event. (Because we may only see the
        // one discovery event, before the timer.) So we'll use a oneshot
        // to create a future that we'll use with stream.take_until().
        //
        // Getting the oneshot tx into the closure is also tricky,
        // due to move semantics, etc. We have to make sure it doesn't
        // get Dropped early, so we wrap it in an Arc<Mutex<>>.
        let (single_target_tx, single_target_rx) = futures::channel::oneshot::channel();
        let single_target_tx = Arc::new(Mutex::new(Some(single_target_tx)));
        let is_indefinite = self.timeout.is_none();
        let state_filter = self.state_filter;
        let short_circuit = self.short_circuit;
        let short_circuit_on_first =
            self.short_circuit_on_first || (is_indefinite && short_circuit);
        Ok(stream
            .filter_map(move |ev| {
                let query = query.clone();
                let sender = Arc::clone(&single_target_tx);
                async move {
                    let th = ev.target_handle();
                    // Only match against the query and state filter
                    if state_filter.matches(&th.state) && query.match_handle(th) {
                        // When we add a handle that matches our query, fire the oneshot if
                        // short-circuiting is enabled for non-First queries, or if
                        // short_circuit_on_first is true.
                        if matches!(ev, TargetEvent::Added(_))
                            && ((!matches!(query, TargetInfoQuery::First) && short_circuit)
                                || short_circuit_on_first)
                        {
                            // We'll only need the oneshot once
                            if let Some(s) = sender.lock().unwrap().take() {
                                let _ = s.send(());
                            }
                        }
                        Some(ev)
                    } else {
                        None
                    }
                }
                .boxed()
            })
            .take_until(single_target_rx))
    }

    async fn build_devices_from_stream(
        &self,
        mut stream: impl Stream<Item = TargetEvent> + std::marker::Unpin,
    ) -> Vec<TargetHandle> {
        let mut target_set = merge::TargetSet::new();
        while let Some(ev) = stream.next().await {
            target_set.process_event(ev);
        }
        target_set.into_targets()
    }

    pub async fn discover_devices(&self, query: TargetInfoQuery) -> Result<Vec<TargetHandle>> {
        let stream = self.discovery_stream(query)?;
        Ok(self.build_devices_from_stream(stream).await)
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DiscoverySources: u8 {
        const MDNS = 1 << 0;
        const USB_FASTBOOT = 1 << 1;
        const MANUAL = 1 << 2;
        const EMULATOR = 1 << 3;
        const FASTBOOT_FILE = 1 << 4;
        const USB_VSOCK = 1 << 5;
        const GCE = 1 << 6;
        /// Target was discovered or can be queried via the UART transport watcher.
        const UART = 1 << 7;
    }
}

impl Default for DiscoverySources {
    fn default() -> Self {
        DiscoverySources::all()
    }
}

fn wait_for_devices(
    context: &EnvironmentContext,
    emulator_instance_root: Option<Vec<PathBuf>>,
    fastboot_devices_file_path: Option<PathBuf>,
    usb_vsock_driver_socket_path: Option<PathBuf>,
    gce_instance_root: Option<PathBuf>,
    uart_driver_socket_dir: Option<PathBuf>,
    sources: DiscoverySources,
    stop_on_initial_scan: bool,
) -> Result<TargetStream> {
    let (sender, queue) = unbounded();
    let mut pending_initial_scans: Vec<oneshot::Receiver<()>> = Vec::new();

    let mdns_watcher = if sources.contains(DiscoverySources::MDNS) {
        let mdns_sender = sender.clone();
        Some(recommended_watcher(
            move |res: mdns_discovery::MdnsEventType| {
                let event = TargetEvent::try_from(res);
                if let Ok(event) = event {
                    let _ = mdns_sender.unbounded_send(event);
                }
            },
            mdns_allowed_interfaces(context),
        ))
    } else {
        None
    };

    // USB Fastboot watcher
    let fastboot_usb_watcher = if sources.contains(DiscoverySources::USB_FASTBOOT) {
        let fastboot_sender = sender.clone();
        let handler = move |res: FastbootEvent| {
            log::debug!("discovery watcher got fastboot event: {:#?}", res);
            let event = res.into();
            let _ = fastboot_sender.unbounded_send(event);
        };
        if stop_on_initial_scan {
            let (tx, rx) = oneshot::channel();
            pending_initial_scans.push(rx);
            Some(fastboot_watcher_with_initial_scan_done(handler, move || {
                let _ = tx.send(());
            }))
        } else {
            Some(fastboot_watcher(handler))
        }
    } else {
        None
    };

    // USB VSOCK watcher
    let usb_vsock_watcher = if let Some(socket_path) = usb_vsock_driver_socket_path
        && sources.contains(DiscoverySources::USB_VSOCK)
    {
        let usb_vsock_sender = sender.clone();
        if stop_on_initial_scan {
            let (tx, rx) = oneshot::channel();
            pending_initial_scans.push(rx);
            Some(UsbVsockWatcher::new_with_initial_scan_done(
                socket_path,
                usb_vsock_sender,
                Some(tx),
            ))
        } else {
            Some(UsbVsockWatcher::new(socket_path, usb_vsock_sender))
        }
    } else {
        None
    };

    let manual_targets_watcher = if sources.contains(DiscoverySources::MANUAL) {
        let manual_targets_sender = sender.clone();
        let handler = move |res: ManualTargetEvent| {
            log::trace!("discovery watcher got manual target event: {:#?}", res);
            let event = res.into();
            let _ = manual_targets_sender.unbounded_send(event);
        };
        if stop_on_initial_scan {
            let (tx, rx) = oneshot::channel();
            pending_initial_scans.push(rx);
            Some(manual_recommended_watcher_with_initial_scan_done(context, handler, move || {
                let _ = tx.send(());
            }))
        } else {
            Some(manual_recommended_watcher(context, handler))
        }
    } else {
        None
    };

    let emulator_watcher = if sources.contains(DiscoverySources::EMULATOR) {
        if let Some(instance_root) = emulator_instance_root {
            Some(EmulatorWatcher::new(instance_root, sender.clone())?)
        } else {
            None
        }
    } else {
        None
    };

    let fastboot_file_watcher = if sources.contains(DiscoverySources::FASTBOOT_FILE) {
        if let Some(fastboot_devices_file) = fastboot_devices_file_path {
            let initial_scan_done = if stop_on_initial_scan {
                let (tx, rx) = oneshot::channel();
                pending_initial_scans.push(rx);
                Some(tx)
            } else {
                None
            };
            Some(FastbootWatcher::new(
                context.clone(),
                fastboot_devices_file,
                sender.clone(),
                initial_scan_done,
            )?)
        } else {
            None
        }
    } else {
        None
    };

    let gce_watcher = if sources.contains(DiscoverySources::GCE) {
        if let Some(instance_root) = gce_instance_root {
            Some(GceWatcher::new(instance_root, sender.clone())?)
        } else {
            None
        }
    } else {
        None
    };

    // UART watcher
    let uart_watcher = if let Some(socket_dir) = uart_driver_socket_dir
        && sources.contains(DiscoverySources::UART)
    {
        Some(UartWatcher::new(socket_dir, sender)?)
    } else {
        None
    };

    let (initial_scan, initial_scan_task) = if stop_on_initial_scan {
        if pending_initial_scans.is_empty() {
            (InitialScanState::Complete, None)
        } else {
            let (done_tx, done_rx) = oneshot::channel();
            let task = fuchsia_async::Task::local(async move {
                futures::future::join_all(pending_initial_scans).await;
                let _ = done_tx.send(());
            });
            (InitialScanState::Pending(done_rx), Some(task))
        }
    } else {
        (InitialScanState::Disabled, None)
    };

    Ok(TargetStream {
        mdns_watcher,
        fastboot_usb_watcher,
        usb_vsock_watcher,
        manual_targets_watcher,
        emulator_watcher,
        fastboot_file_watcher,
        gce_watcher,
        uart_watcher,
        queue,
        initial_scan,
        _initial_scan_task: initial_scan_task,
    })
}

impl Stream for TargetStream {
    type Item = TargetEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Poll::Ready(item) = Pin::new(&mut self.queue).poll_next(cx) {
            return Poll::Ready(item);
        }
        match &mut self.initial_scan {
            InitialScanState::Disabled => Poll::Pending,
            InitialScanState::Complete => Poll::Ready(None),
            InitialScanState::Pending(done) => {
                if Pin::new(done).poll(cx).is_ready() {
                    self.initial_scan = InitialScanState::Complete;
                    // Every watcher sends all initial events before completing its scan token, so
                    // drain any event queued strictly before `done` fired before ending the stream.
                    if let Ok(item) = self.queue.try_recv() {
                        return Poll::Ready(Some(item));
                    }
                    return Poll::Ready(None);
                }
                Poll::Pending
            }
        }
    }
}

#[cfg(test)]
pub mod test {
    use super::*;
    use crate::{TargetHandle, TargetInfoQuery, TargetState};
    use addr::TargetAddr;
    use pretty_assertions::assert_eq;
    use std::fs::File;
    use std::io::Write;
    use std::str::FromStr;

    static_assertions::assert_impl_all!(Discovery: Send, Sync);

    fn setup_test(context: &EnvironmentContext) -> (Discovery, TargetHandle, TargetHandle) {
        let handle1 = TargetHandle {
            node_name: Some("test-target-1".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };
        let handle2 = TargetHandle {
            node_name: Some("test-target-2".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };
        let events = vec![TargetEvent::Added(handle1.clone()), TargetEvent::Added(handle2.clone())];
        let stream = Box::new(futures::stream::iter(events));
        let discovery = DiscoveryBuilder::default().build_with_stream(context, stream);
        (discovery, handle1, handle2)
    }

    ///////////////////////////////////////////////////////////////////////////
    // Test DiscoveryBuilder
    ///////////////////////////////////////////////////////////////////////////

    #[test]
    fn test_discovery_builder_default() {
        let env = ffx_config::test_env().build().expect("Test Env Init");
        let discovery = DiscoveryBuilder::default().build(&env.context);
        assert_eq!(discovery.sources, DiscoverySources::all());
        assert!(discovery.emulator_instance_root.is_none());
    }

    #[test]
    fn test_discovery_builder_changes() {
        let env = ffx_config::test_env().build().expect("Test Env Init");
        let discovery = DiscoveryBuilder::default()
            .set_source(DiscoverySources::MANUAL)
            .with_source(DiscoverySources::EMULATOR)
            .set_source(DiscoverySources::MDNS)
            .with_source(DiscoverySources::USB_FASTBOOT)
            .build(&env.context);
        assert_eq!(discovery.sources, DiscoverySources::USB_FASTBOOT | DiscoverySources::MDNS);
        assert!(discovery.emulator_instance_root.is_none());
    }

    #[test]
    fn test_discovery_builder_without_source() {
        let env = ffx_config::test_env().build().expect("Test Env Init");
        let discovery = DiscoveryBuilder::default()
            .set_source(DiscoverySources::MANUAL | DiscoverySources::MDNS)
            .without_source(DiscoverySources::MANUAL)
            .build(&env.context);
        assert_eq!(discovery.sources, DiscoverySources::MDNS);
    }

    #[test]
    fn test_discovery_builder_with_root() {
        let env = ffx_config::test_env().build().expect("Test Env Init");
        let discovery = DiscoveryBuilder::default()
            .set_source(DiscoverySources::MANUAL)
            .with_emulator_instance_root(Some(vec![
                PathBuf::from_str("/tmp").expect("tmp is a valid path"),
            ]))
            .build(&env.context);

        assert_eq!(discovery.sources, DiscoverySources::MANUAL | DiscoverySources::EMULATOR);
        assert_eq!(
            discovery.emulator_instance_root,
            Some(vec![PathBuf::from_str("/tmp").expect("tmp is a valid path")])
        );
    }

    #[test]
    fn test_discovery_builder_with_gce_root() {
        let env = ffx_config::test_env().build().expect("Test Env Init");
        let discovery = DiscoveryBuilder::default()
            .set_source(DiscoverySources::MANUAL)
            .with_gce_instance_root(Some(PathBuf::from_str("/tmp").expect("tmp is a valid path")))
            .build(&env.context);

        assert_eq!(discovery.sources, DiscoverySources::MANUAL | DiscoverySources::GCE);
        assert_eq!(
            discovery.gce_instance_root,
            Some(PathBuf::from_str("/tmp").expect("tmp is a valid path"))
        );
    }

    ///////////////////////////////////////////////////////////////////////////
    ///  TargetStream tests
    ///////////////////////////////////////////////////////////////////////////

    #[fuchsia::test]
    async fn test_target_stream() {
        let (sender, queue) = unbounded();

        let mut stream = TargetStream {
            mdns_watcher: None,
            fastboot_usb_watcher: None,
            manual_targets_watcher: None,
            usb_vsock_watcher: None,
            emulator_watcher: None,
            fastboot_file_watcher: None,
            gce_watcher: None,
            uart_watcher: None,
            queue,
            initial_scan: InitialScanState::Disabled,
            _initial_scan_task: None,
        };

        // Send a few events
        sender
            .unbounded_send(TargetEvent::Added(TargetHandle {
                node_name: Some("Vin".to_string()),
                state: TargetState::Zedboot,
                manual: false,
            }))
            .unwrap();

        sender
            .unbounded_send(TargetEvent::Removed(TargetHandle {
                node_name: Some("Vin".to_string()),
                state: TargetState::Zedboot,
                manual: false,
            }))
            .unwrap();

        assert_eq!(
            stream.next().await.unwrap(),
            TargetEvent::Added(TargetHandle {
                node_name: Some("Vin".to_string()),
                state: TargetState::Zedboot,
                manual: false,
            })
        );

        assert_eq!(
            stream.next().await.unwrap(),
            TargetEvent::Removed(TargetHandle {
                node_name: Some("Vin".to_string()),
                state: TargetState::Zedboot,
                manual: false,
            })
        );
    }

    #[fuchsia::test]
    async fn test_target_stream_stops_after_initial_scan_draining_queued_events() {
        let (sender, queue) = unbounded();
        let (done_tx, done_rx) = oneshot::channel();

        let stream = TargetStream {
            mdns_watcher: None,
            fastboot_usb_watcher: None,
            manual_targets_watcher: None,
            usb_vsock_watcher: None,
            emulator_watcher: None,
            fastboot_file_watcher: None,
            gce_watcher: None,
            uart_watcher: None,
            queue,
            initial_scan: InitialScanState::Pending(done_rx),
            _initial_scan_task: None,
        };

        let handle1 = TargetHandle {
            node_name: Some("usb-dev-1".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };
        let handle2 = TargetHandle {
            node_name: Some("usb-dev-2".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };

        // Queue events and signal initial scan complete even while `sender` remains alive.
        sender.unbounded_send(TargetEvent::Added(handle1.clone())).unwrap();
        sender.unbounded_send(TargetEvent::Added(handle2.clone())).unwrap();
        done_tx.send(()).unwrap();

        let events: Vec<TargetEvent> = stream.collect().await;
        assert_eq!(events, vec![TargetEvent::Added(handle1), TargetEvent::Added(handle2)]);
        // Keep sender alive until after collection completes to prove the stream did not close
        // merely because senders dropped.
        drop(sender);
    }

    #[fuchsia::test]
    async fn test_target_stream_transitions_to_complete_without_repolling_oneshot() {
        let (sender, queue) = unbounded();
        let (done_tx, done_rx) = oneshot::channel();
        let mut stream = TargetStream {
            mdns_watcher: None,
            fastboot_usb_watcher: None,
            manual_targets_watcher: None,
            usb_vsock_watcher: None,
            emulator_watcher: None,
            fastboot_file_watcher: None,
            gce_watcher: None,
            uart_watcher: None,
            queue,
            initial_scan: InitialScanState::Pending(done_rx),
            _initial_scan_task: None,
        };

        // First poll observes Pending (registers waker on `done_rx`), then enqueue an item and
        // fire `done_tx` before the second poll so `done_rx` completes with a queued item.
        let handle = TargetHandle {
            node_name: Some("queued-before-done".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut stream).poll_next(&mut cx).is_pending());

        done_tx.send(()).unwrap();
        sender.unbounded_send(TargetEvent::Added(handle.clone())).unwrap();

        // Drain the item and verify the stream ends cleanly without re-polling `done_rx`.
        assert_eq!(stream.next().await, Some(TargetEvent::Added(handle)));
        assert_eq!(stream.next().await, None);
        assert!(matches!(stream.initial_scan, InitialScanState::Complete));
        drop(sender);
    }

    #[fuchsia::test]
    async fn test_local_only_discovery_requires_opt_in_and_finishes_after_async_initial_scan() {
        let env = ffx_config::test_env().build().unwrap();
        let emu_dir = tempfile::tempdir().unwrap();
        let fastboot_file = tempfile::NamedTempFile::new().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);
        std::fs::write(fastboot_file.path(), format!("tcp:{closed_addr}\n")).unwrap();

        // Without explicit `with_stop_on_initial_scan(true)`, a bounded non-mDNS discovery must
        // wait for its configured timeout instead of exiting early.
        let bounded_wait = DiscoveryBuilder::default()
            .set_source(DiscoverySources::EMULATOR)
            .with_emulator_instance_root(Some(vec![emu_dir.path().to_path_buf()]))
            .with_timeout_msecs(Some(120))
            .build(&env.context);
        let wait_start = std::time::Instant::now();
        let wait_targets = bounded_wait.discover_devices(TargetInfoQuery::First).await.unwrap();
        assert!(wait_targets.is_empty());
        assert!(
            wait_start.elapsed() >= Duration::from_millis(80),
            "expected bounded discovery without opt-in to wait for timeout, elapsed={:?}",
            wait_start.elapsed()
        );

        // With `with_stop_on_initial_scan(true)`, non-empty async watchers (FastbootWatcher via
        // `initial_scan_task`) emit their initial target and close well before the 5s timeout.
        let snapshot = DiscoveryBuilder::default()
            .set_source(DiscoverySources::EMULATOR | DiscoverySources::FASTBOOT_FILE)
            .with_emulator_instance_root(Some(vec![emu_dir.path().to_path_buf()]))
            .with_fastboot_devices_file_path(Some(fastboot_file.path().to_path_buf()))
            .with_timeout_msecs(Some(5_000))
            .with_stop_on_initial_scan(true)
            .build(&env.context);

        let start = std::time::Instant::now();
        let targets = snapshot.discover_devices(TargetInfoQuery::First).await.unwrap();
        let elapsed = start.elapsed();

        assert_eq!(targets.len(), 1);
        assert!(
            elapsed < Duration::from_secs(2),
            "expected local-only snapshot discovery to finish well before 5s timeout, took {elapsed:?}"
        );
    }

    #[fuchsia::test]
    async fn test_discover_devices() {
        let env = ffx_config::test_env().build().expect("Test Env Init");
        let handle = TargetHandle {
            node_name: Some("test-target".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };
        let events = vec![TargetEvent::Added(handle.clone())];
        let stream = Box::new(futures::stream::iter(events));
        let discovery = DiscoveryBuilder::default().build_with_stream(&env.context, stream);
        let targets = discovery.discover_devices(TargetInfoQuery::First).await.unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0], handle);
    }

    #[fuchsia::test]
    async fn test_devices_filtered_short_circuits() {
        let env = ffx_config::test_env().build().expect("Test Env Init");
        let (discovery, handle1, _) = setup_test(&env.context);
        let mut stream = discovery
            .discovery_stream(TargetInfoQuery::NodenameOrId("test-target-1".to_string()))
            .unwrap();

        // We should get the first handle, and then the stream should be closed.
        assert_eq!(stream.next().await.unwrap().target_handle(), &handle1);
        assert!(stream.next().await.is_none());
    }

    #[fuchsia::test]
    async fn test_devices_filtered_no_short_circuit() {
        let env = ffx_config::test_env().build().expect("Test Env Init");
        let handle_ip = TargetHandle {
            node_name: Some("test-target-1".to_string()),
            state: TargetState::Product {
                addrs: vec![TargetAddr::from_str("127.0.0.1:8022").unwrap()],
                serial: None,
            },
            manual: false,
        };
        let handle_usb = TargetHandle {
            node_name: Some("test-target-1".to_string()),
            state: TargetState::Product {
                addrs: vec![TargetAddr::UsbCtx(3)],
                serial: Some("serial-1".to_string()),
            },
            manual: false,
        };
        let events =
            vec![TargetEvent::Added(handle_ip.clone()), TargetEvent::Added(handle_usb.clone())];
        let stream = Box::new(futures::stream::iter(events));
        let discovery = DiscoveryBuilder::default()
            .with_short_circuit(false)
            .build_with_stream(&env.context, stream);
        let mut stream = discovery
            .discovery_stream(TargetInfoQuery::NodenameOrId("test-target-1".to_string()))
            .unwrap();

        assert_eq!(stream.next().await.unwrap().target_handle(), &handle_ip);
        assert_eq!(stream.next().await.unwrap().target_handle(), &handle_usb);
        assert!(stream.next().await.is_none());
    }

    #[fuchsia::test]
    async fn test_devices_filtered_first_query() {
        let env = ffx_config::test_env().build().expect("Test Env Init");
        let (discovery, handle1, handle2) = setup_test(&env.context);
        let mut stream = discovery.discovery_stream(TargetInfoQuery::First).unwrap();

        // We should get both handles.
        assert_eq!(stream.next().await.unwrap().target_handle(), &handle1);
        assert_eq!(stream.next().await.unwrap().target_handle(), &handle2);
        assert!(stream.next().await.is_none());
    }

    // Tests that when discovery is configured with an indefinite timeout (`timeout: None`),
    // querying for the default/first target (`TargetInfoQuery::First`) short-circuits as
    // soon as the first target is added. This ensures that callers waiting indefinitely for a
    // target to appear will return immediately upon detecting the device, rather than hanging
    // indefinitely on an open stream.
    #[fuchsia::test]
    async fn test_indefinite_discovery_stream_first_query() {
        let env = ffx_config::test_env().build().expect("Test Env Init");
        let handle1 = TargetHandle {
            node_name: Some("test-target-1".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };
        let handle2 = TargetHandle {
            node_name: Some("test-target-2".to_string()),
            state: TargetState::Unknown,
            manual: false,
        };
        let (sender, receiver) = futures::channel::mpsc::unbounded();
        sender.unbounded_send(TargetEvent::Added(handle1.clone())).unwrap();
        sender.unbounded_send(TargetEvent::Added(handle2.clone())).unwrap();
        let discovery = DiscoveryBuilder::default()
            .with_timeout_msecs(None)
            .build_with_stream(&env.context, receiver);
        let mut stream = discovery.discovery_stream(TargetInfoQuery::First).unwrap();

        // Under indefinite timeout, First should short-circuit on the first added device.
        assert_eq!(stream.next().await.unwrap().target_handle(), &handle1);
        assert!(stream.next().await.is_none());
    }

    #[fuchsia::test]
    async fn test_discovery_stream_with_state_filter_ignores_product_and_finds_fastboot() {
        let env = ffx_config::test_env().build().expect("Test Env Init");
        let product_handle = TargetHandle {
            node_name: Some("test-target".to_string()),
            state: TargetState::Product { addrs: vec![], serial: Some("fb-123".to_string()) },
            manual: false,
        };
        let fastboot_handle = TargetHandle {
            node_name: Some("".to_string()),
            state: TargetState::Fastboot(FastbootTargetState {
                serial_number: "fb-123".to_string(),
                connection_state: FastbootConnectionState::Usb,
            }),
            manual: false,
        };
        let (sender, receiver) = futures::channel::mpsc::unbounded();
        sender.unbounded_send(TargetEvent::Added(product_handle.clone())).unwrap();
        sender.unbounded_send(TargetEvent::Added(fastboot_handle.clone())).unwrap();
        let discovery = DiscoveryBuilder::default()
            .with_state_filter(TargetStateFilter::FASTBOOT)
            .with_timeout_msecs(None)
            .build_with_stream(&env.context, receiver);
        let mut stream =
            discovery.discovery_stream(TargetInfoQuery::Id("fb-123".to_string())).unwrap();

        // The Product handle must be ignored; the Fastboot handle must be returned.
        assert_eq!(stream.next().await.unwrap().target_handle(), &fastboot_handle);
        assert!(stream.next().await.is_none());
    }

    #[fuchsia::test]
    async fn test_discovery_stream_with_state_filter_matches_nodename_ignores_product() {
        let env = ffx_config::test_env().build().expect("Test Env Init");
        let product_handle = TargetHandle {
            node_name: Some("test-target".to_string()),
            state: TargetState::Product { addrs: vec![], serial: None },
            manual: false,
        };
        let fastboot_handle = TargetHandle {
            node_name: Some("test-target".to_string()),
            state: TargetState::Fastboot(FastbootTargetState {
                serial_number: "fb-456".to_string(),
                connection_state: FastbootConnectionState::Usb,
            }),
            manual: false,
        };
        let (sender, receiver) = futures::channel::mpsc::unbounded();
        sender.unbounded_send(TargetEvent::Added(product_handle.clone())).unwrap();
        sender.unbounded_send(TargetEvent::Added(fastboot_handle.clone())).unwrap();
        let discovery = DiscoveryBuilder::default()
            .with_state_filter(TargetStateFilter::FASTBOOT)
            .with_timeout_msecs(None)
            .build_with_stream(&env.context, receiver);
        let mut stream = discovery
            .discovery_stream(TargetInfoQuery::NodenameOrId("test-target".to_string()))
            .unwrap();

        // The Product handle matching nodename must NOT trigger short-circuit;
        // only the Fastboot handle must be returned.
        assert_eq!(stream.next().await.unwrap().target_handle(), &fastboot_handle);
        assert!(stream.next().await.is_none());
    }

    #[fuchsia::test]
    async fn test_discovery_stream_first_short_circuits_when_configured() {
        let env = ffx_config::test_env().build().expect("Test Env Init");
        let fastboot_handle1 = TargetHandle {
            node_name: Some("".to_string()),
            state: TargetState::Fastboot(FastbootTargetState {
                serial_number: "fb-1".to_string(),
                connection_state: FastbootConnectionState::Usb,
            }),
            manual: false,
        };
        let fastboot_handle2 = TargetHandle {
            node_name: Some("".to_string()),
            state: TargetState::Fastboot(FastbootTargetState {
                serial_number: "fb-2".to_string(),
                connection_state: FastbootConnectionState::Usb,
            }),
            manual: false,
        };
        let (sender, receiver) = futures::channel::mpsc::unbounded();
        sender.unbounded_send(TargetEvent::Added(fastboot_handle1.clone())).unwrap();
        sender.unbounded_send(TargetEvent::Added(fastboot_handle2.clone())).unwrap();
        // Even with a long timeout (100 seconds), First must short-circuit when configured.
        let discovery = DiscoveryBuilder::default()
            .with_state_filter(TargetStateFilter::FASTBOOT)
            .with_short_circuit_on_first(true)
            .with_timeout_msecs(Some(100000))
            .build_with_stream(&env.context, receiver);
        let mut stream = discovery.discovery_stream(TargetInfoQuery::First).unwrap();

        assert_eq!(stream.next().await.unwrap().target_handle(), &fastboot_handle1);
        assert!(stream.next().await.is_none());
    }

    fn build_instance_file(dir: &PathBuf, name: &str) -> std::io::Result<File> {
        let new_instance_dir = dir.join(String::from(name));
        std::fs::create_dir_all(&new_instance_dir)?;
        let new_instance_engine_file = new_instance_dir.join("engine.json");
        use emulator_instance::EmulatorInstanceInfo;
        // Build the expected config JSON contents
        let mut instance_data = emulator_instance::EmulatorInstanceData::new_with_state(
            name,
            emulator_instance::EngineState::Running,
        );
        instance_data.set_pid(std::process::id());
        let config = instance_data.get_emulator_configuration_mut();
        config.host.networking = emulator_instance::NetworkingMode::User;
        config.host.port_map.insert(
            String::from("ssh"),
            emulator_instance::PortMapping { guest: 22, host: Some(3322) },
        );
        let config_str = serde_json::to_string(&instance_data)?;
        let mut config_file = File::create(&new_instance_engine_file)?;
        config_file.write_all(config_str.as_bytes())?;
        config_file.flush()?;
        Ok(config_file)
    }

    #[fuchsia::test]
    async fn test_target_stream_produces_emulator() {
        use tempfile::tempdir;
        let env = ffx_config::test_init().expect("Failed to initialize test env");

        // Create the emulator instance dir
        let temp = tempdir().expect("cannot get tempdir");
        let instance_dir = temp.path().to_path_buf();
        let emu_instances = emulator_instance::EmulatorInstances::new(instance_dir.clone());

        // Add a new emulator
        let config_file = build_instance_file(&instance_dir, "emu-data-instance").unwrap();

        // Before waiting on devices, let's make sure we're actually getting the
        // emulator.
        let existing = emulator_instance::get_all_targets(&emu_instances).unwrap();
        assert_eq!(existing.len(), 1);

        // Start watching the directory
        let mut stream = wait_for_devices(
            &env.context,
            Some(vec![instance_dir.clone()]),
            None,
            None,
            None,
            None,
            DiscoverySources::EMULATOR,
            false,
        )
        .unwrap();

        // Assert that the existing emulator is discovered
        let next =
            stream.next().await.expect("No event was waiting after watching for existing emulator");
        assert_eq!(
            next,
            // The node_name and the state both have to match the contents of the emu_config above.
            TargetEvent::Added(TargetHandle {
                // Name must correspond to "runtime:name" value in config
                node_name: Some("emu-data-instance".to_string()),
                // Addr must correspond to "host:port_map:sh:host" value in config
                state: TargetState::Product {
                    addrs: vec![TargetAddr::from_str("127.0.0.1:3322").unwrap()],
                    serial: None
                },
                manual: false,
            })
        );

        // Add a new (different) emulator
        let config_file2 = build_instance_file(&instance_dir, "emu-data-instance2").unwrap();

        // Assert that the newly-created emulator is discovered
        let next =
            stream.next().await.expect("No event was waiting after watching for new emulator");
        assert_eq!(
            next,
            // The node_name and the state both have to match the contents of the emu_config above.
            TargetEvent::Added(TargetHandle {
                // Name must correspond to "runtime:name" value in config
                node_name: Some("emu-data-instance2".to_string()),
                // Addr must correspond to "host:port_map:sh:host" value in config
                state: TargetState::Product {
                    addrs: vec![TargetAddr::from_str("127.0.0.1:3322").unwrap()],
                    serial: None
                },
                manual: false,
            })
        );

        drop(config_file);
        drop(config_file2);
        std::fs::remove_dir_all(instance_dir.join("emu-data-instance2")).unwrap();
        let next = stream.next().await.expect("No event was waiting after removing emulator");
        assert_eq!(
            next,
            TargetEvent::Removed(TargetHandle {
                node_name: Some("emu-data-instance2".to_string()),
                state: TargetState::Product {
                    addrs: vec![TargetAddr::from_str("127.0.0.1:3322").unwrap()],
                    serial: None,
                },
                manual: false,
            })
        );
    }

    #[fuchsia::test]
    fn test_mdns_allowed_interfaces_unset_or_empty() {
        let env = ffx_config::test_env().build().expect("Test Env Init");
        assert_eq!(mdns_allowed_interfaces(&env.context), None);

        let env_empty_str = ffx_config::test_env()
            .user_config(ffx_config::keys::DISCOVERY_MDNS_INTERFACES, " , ")
            .build()
            .expect("Test Env Init");
        assert_eq!(mdns_allowed_interfaces(&env_empty_str.context), None);

        let env_empty_arr = ffx_config::test_env()
            .user_config(ffx_config::keys::DISCOVERY_MDNS_INTERFACES, serde_json::json!([]))
            .build()
            .expect("Test Env Init");
        assert_eq!(mdns_allowed_interfaces(&env_empty_arr.context), None);
    }

    #[fuchsia::test]
    fn test_mdns_allowed_interfaces_from_array_and_comma_separated_strings() {
        let env_array = ffx_config::test_env()
            .user_config(
                ffx_config::keys::DISCOVERY_MDNS_INTERFACES,
                serde_json::json!(["qemu", "tap0"]),
            )
            .build()
            .expect("Test Env Init");
        assert_eq!(
            mdns_allowed_interfaces(&env_array.context),
            Some(HashSet::from(["qemu".to_string(), "tap0".to_string()]))
        );

        let env_csv = ffx_config::test_env()
            .user_config(ffx_config::keys::DISCOVERY_MDNS_INTERFACES, "qemu, tap0 , ")
            .build()
            .expect("Test Env Init");
        assert_eq!(
            mdns_allowed_interfaces(&env_csv.context),
            Some(HashSet::from(["qemu".to_string(), "tap0".to_string()]))
        );
    }
}
