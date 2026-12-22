// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::TargetEvent;
use fidl_fuchsia_developer_remotecontrol as fidl_rcs;
use fuchsia_async::{Task, TimeoutExt, Timer};
use futures::channel::mpsc::UnboundedSender;
use futures::channel::oneshot;
use futures::future::Fuse;
use futures::stream::{FuturesUnordered, Stream, StreamExt};
use futures::{FutureExt, select_biased};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::io::AsyncReadExt;
use usb_driver_api::{ConnectError, DeviceEvent, Driver};

const IDENTIFY_VSOCK_PORT: u32 = 201;

/// Quiescence window after receiving an initial `OnDeviceAppeared` event before considering the
/// USB driver's initial snapshot burst complete.
///
/// The timer is only armed after at least one device event arrives (never on a zero-event stream)
/// so cold `usb-driver` autostart or daemon lock contention cannot prematurely conclude that zero
/// USB devices are attached. Nodename resolution runs concurrently during this window while still
/// collecting all attached devices for ambiguity detection.
const INITIAL_BURST_IDLE_TIMEOUT: Duration = Duration::from_millis(30);

/// Maximum time to wait for a single device's `IDENTIFY_VSOCK_PORT` nodename query so one
/// unresponsive USB device cannot stall discovery of other connected devices.
const NODENAME_FETCH_TIMEOUT: Duration = Duration::from_millis(1000);

/// Watches for devices that speak the USB VSOCK protocol.
#[derive(Debug)]
pub struct UsbVsockWatcher {
    /// Task for the drain loop
    _drain_task: Task<()>,
}

#[derive(Debug, Error)]
enum NodeNameFetchError {
    #[error(transparent)]
    ConnectError(#[from] ConnectError),
    #[error("Identify request failed: {0:?}")]
    IdentifyHostError(fidl_rcs::IdentifyHostError),
    #[error(transparent)]
    Fidl(#[from] fidl::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("Identify request timed out")]
    Timeout,
    #[error("RCS did not recognize Identify request")]
    Unknown,
}

impl From<fidl_rcs::IdentifyHostError> for NodeNameFetchError {
    fn from(value: fidl_rcs::IdentifyHostError) -> Self {
        NodeNameFetchError::IdentifyHostError(value)
    }
}

async fn fetch_nodename(driver: Arc<Driver>, cid: u32, serial: Option<String>) -> Option<String> {
    let nodename: Result<Option<String>, NodeNameFetchError> = async {
        let mut data = Vec::new();
        let mut stream = driver.connect(cid, IDENTIFY_VSOCK_PORT).await?;
        let size = stream.read_to_end(&mut data).await?;
        debug_assert!(data.len() == size);

        let (header, bytes) = fidl::encoding::decode_transaction_header(&data)?;
        let body = fidl_message::decode_response_flexible_result::<
            fidl_rcs::IdentifyHostResponse,
            fidl_rcs::IdentifyHostError,
        >(header, bytes)?;

        if let fidl_message::MaybeUnknown::Known(ident) = body {
            Ok(ident?.nodename)
        } else {
            Err(NodeNameFetchError::Unknown)
        }
    }
    .on_timeout(NODENAME_FETCH_TIMEOUT, || Err(NodeNameFetchError::Timeout))
    .await;

    nodename
        .inspect_err(|error| {
            log::warn!(error:?, cid, serial:?; "Could not contact RCS on device");
        })
        .ok()
        .flatten()
}

/// Processes USB VSOCK device events while resolving `Added` nodenames concurrently and
/// preserving strict per-CID `Added`/`Removed` ordering:
/// - `Removed { cid }` cancels any in-flight `Added` fetch for `cid` and only emits
///   `TargetEvent::Removed` if a matching `Added` was already emitted.
/// - When `initial_scan_done` is provided, it fires once the stream closes or after at least one
///   event has arrived, the stream stays idle for `initial_burst_idle_timeout`, and all in-flight
///   nodename fetches for the initial burst have drained.
async fn run_event_loop<S, E, F, Fetch, FetchFut>(
    stream: S,
    sender: UnboundedSender<TargetEvent>,
    mut on_event: F,
    mut initial_scan_done: Option<oneshot::Sender<()>>,
    initial_burst_idle_timeout: Duration,
    mut fetch_nodename_fn: Fetch,
) where
    S: Stream<Item = Result<DeviceEvent, E>>,
    F: FnMut(&DeviceEvent, Option<&str>),
    Fetch: FnMut(u32, Option<String>) -> FetchFut,
    FetchFut: Future<Output = Option<String>>,
{
    let mut stream = std::pin::pin!(stream);
    let mut pending = FuturesUnordered::new();
    let mut next_gen: u64 = 0;
    let mut in_flight_adds: HashMap<u32, u64> = HashMap::new();
    let mut emitted_cids: HashSet<u32> = HashSet::new();

    let emit_added = |cid: u32,
                      generation: u64,
                      event: DeviceEvent,
                      nodename: Option<String>,
                      in_flight_adds: &mut HashMap<u32, u64>,
                      emitted_cids: &mut HashSet<u32>,
                      on_event: &mut F| {
        if in_flight_adds.get(&cid) == Some(&generation) {
            in_flight_adds.remove(&cid);
            emitted_cids.insert(cid);
            on_event(&event, nodename.as_deref());
            let _ = sender.unbounded_send(TargetEvent::from_usb_event(event, nodename));
        }
    };

    let handle_device_event = |event: DeviceEvent,
                               next_gen: &mut u64,
                               in_flight_adds: &mut HashMap<u32, u64>,
                               emitted_cids: &mut HashSet<u32>,
                               pending: &mut FuturesUnordered<_>,
                               on_event: &mut F,
                               fetch_nodename_fn: &mut Fetch| {
        match event {
            DeviceEvent::Added { cid, serial } => {
                let generation = *next_gen;
                *next_gen += 1;
                in_flight_adds.insert(cid, generation);
                let fut = fetch_nodename_fn(cid, serial.clone());
                let added_ev = DeviceEvent::Added { cid, serial };
                pending.push(async move { (cid, generation, added_ev, fut.await) });
            }
            DeviceEvent::Removed { cid } => {
                in_flight_adds.remove(&cid);
                if emitted_cids.remove(&cid) {
                    let removed_ev = DeviceEvent::Removed { cid };
                    on_event(&removed_ev, None);
                    let _ = sender.unbounded_send(TargetEvent::from_usb_event(removed_ev, None));
                }
            }
        }
    };

    if let Some(done) = initial_scan_done.take() {
        // Stay terminated (unarmed) until at least one event arrives so we never close early on a
        // zero-event window while usb-driver is still starting up.
        let mut idle_timer: Fuse<Timer> = Fuse::terminated();
        let mut stream_closed = false;
        loop {
            select_biased! {
                resolved = pending.select_next_some() => {
                    let (cid, generation, event, nodename) = resolved;
                    emit_added(
                        cid,
                        generation,
                        event,
                        nodename,
                        &mut in_flight_adds,
                        &mut emitted_cids,
                        &mut on_event,
                    );
                }
                next_ev = stream.next().fuse() => match next_ev {
                    Some(Ok(event)) => {
                        handle_device_event(
                            event,
                            &mut next_gen,
                            &mut in_flight_adds,
                            &mut emitted_cids,
                            &mut pending,
                            &mut on_event,
                            &mut fetch_nodename_fn,
                        );
                        idle_timer = Timer::new(initial_burst_idle_timeout).fuse();
                    }
                    _ => {
                        stream_closed = true;
                        break;
                    }
                },
                _ = idle_timer => {
                    break;
                }
            }
        }
        while let Some((cid, generation, event, nodename)) = pending.next().await {
            emit_added(
                cid,
                generation,
                event,
                nodename,
                &mut in_flight_adds,
                &mut emitted_cids,
                &mut on_event,
            );
        }
        let _ = done.send(());
        if stream_closed {
            return;
        }
    }

    loop {
        select_biased! {
            resolved = pending.select_next_some() => {
                let (cid, generation, event, nodename) = resolved;
                emit_added(
                    cid,
                    generation,
                    event,
                    nodename,
                    &mut in_flight_adds,
                    &mut emitted_cids,
                    &mut on_event,
                );
            }
            next_ev = stream.next().fuse() => match next_ev {
                Some(Ok(event)) => {
                    handle_device_event(
                        event,
                        &mut next_gen,
                        &mut in_flight_adds,
                        &mut emitted_cids,
                        &mut pending,
                        &mut on_event,
                        &mut fetch_nodename_fn,
                    );
                }
                _ => break,
            }
        }
    }
    while let Some((cid, generation, event, nodename)) = pending.next().await {
        emit_added(
            cid,
            generation,
            event,
            nodename,
            &mut in_flight_adds,
            &mut emitted_cids,
            &mut on_event,
        );
    }
}

impl UsbVsockWatcher {
    /// Create a new [`UsbVsockWatcher`]. Starts a task which begins watching
    /// for devices immediately.
    pub fn new(socket_path: PathBuf, sender: UnboundedSender<TargetEvent>) -> Self {
        Self::new_internal(socket_path, sender, |_, _| {}, None)
    }

    /// Create a new [`UsbVsockWatcher`] that signals `initial_scan_done` once the initial burst
    /// of currently connected devices has been enumerated and emitted to `sender`.
    pub(crate) fn new_with_initial_scan_done(
        socket_path: PathBuf,
        sender: UnboundedSender<TargetEvent>,
        initial_scan_done: Option<oneshot::Sender<()>>,
    ) -> Self {
        Self::new_internal(socket_path, sender, |_, _| {}, initial_scan_done)
    }

    /// Create a new [`UsbVsockWatcher`] with an event observer callback invoked with each
    /// [`DeviceEvent`] and its resolved nodename (if any) before emitting the corresponding
    /// [`TargetEvent`].
    pub fn new_with_observer<F>(
        socket_path: PathBuf,
        sender: UnboundedSender<TargetEvent>,
        on_event: F,
    ) -> Self
    where
        F: FnMut(&DeviceEvent, Option<&str>) + 'static,
    {
        Self::new_internal(socket_path, sender, on_event, None)
    }

    fn new_internal<F>(
        socket_path: PathBuf,
        sender: UnboundedSender<TargetEvent>,
        on_event: F,
        mut initial_scan_done: Option<oneshot::Sender<()>>,
    ) -> Self
    where
        F: FnMut(&DeviceEvent, Option<&str>) + 'static,
    {
        let _drain_task = Task::local(async move {
            let driver = match Driver::init(&socket_path).await {
                Ok(d) => Arc::new(d),
                Err(error) => {
                    log::error!(socket_path = socket_path.display().to_string().as_str(), error:?;
                                "Failed to initialize connection to USB VSOCK driver");
                    if let Some(done) = initial_scan_done.take() {
                        let _ = done.send(());
                    }
                    return;
                }
            };
            let stream = match driver.listen_for_devices().await {
                Ok(s) => s,
                Err(error) => {
                    log::error!(socket_path = socket_path.display().to_string().as_str(), error:?;
                                "Failed to establish USB VSOCK device event stream");
                    if let Some(done) = initial_scan_done.take() {
                        let _ = done.send(());
                    }
                    return;
                }
            };
            run_event_loop(
                stream,
                sender,
                on_event,
                initial_scan_done,
                INITIAL_BURST_IDLE_TIMEOUT,
                move |cid, serial| fetch_nodename(Arc::clone(&driver), cid, serial),
            )
            .await;
        });
        UsbVsockWatcher { _drain_task }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::channel::mpsc;
    use std::sync::Mutex;

    #[fuchsia::test]
    async fn test_initial_scan_done_fires_after_burst_and_concurrent_resolution() {
        let (ev_tx, ev_rx) = mpsc::unbounded::<Result<DeviceEvent, ()>>();
        let (target_tx, mut target_rx) = mpsc::unbounded();
        let (done_tx, done_rx) = oneshot::channel();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_clone = Arc::clone(&observed);

        let task = Task::local(run_event_loop(
            ev_rx,
            target_tx,
            move |ev, name| {
                observed_clone.lock().unwrap().push((ev.clone(), name.map(str::to_string)));
            },
            Some(done_tx),
            Duration::from_millis(20),
            |cid, _| async move {
                Timer::new(Duration::from_millis(if cid == 3 { 15 } else { 5 })).await;
                Some(format!("node-{cid}"))
            },
        ));

        ev_tx.unbounded_send(Ok(DeviceEvent::Added { cid: 3, serial: Some("s3".into()) })).unwrap();
        ev_tx.unbounded_send(Ok(DeviceEvent::Added { cid: 4, serial: Some("s4".into()) })).unwrap();

        done_rx.await.expect("initial_scan_done should fire after burst settles");
        let mut names = Vec::new();
        while let Ok(TargetEvent::Added(handle)) = target_rx.try_recv() {
            names.push(handle.node_name);
        }
        names.sort();
        assert_eq!(names, vec![Some("node-3".to_string()), Some("node-4".to_string())]);
        assert_eq!(observed.lock().unwrap().len(), 2);

        drop(ev_tx);
        task.await;
    }

    #[fuchsia::test]
    async fn test_initial_scan_does_not_fire_on_zero_event_idle_window() {
        let (ev_tx, ev_rx) = mpsc::unbounded::<Result<DeviceEvent, ()>>();
        let (target_tx, mut target_rx) = mpsc::unbounded();
        let (done_tx, mut done_rx) = oneshot::channel();

        let task = Task::local(run_event_loop(
            ev_rx,
            target_tx,
            |_, _| {},
            Some(done_tx),
            Duration::from_millis(15),
            |cid, _| async move { Some(format!("node-{cid}")) },
        ));

        // Wait longer than the burst idle timeout with zero events arriving (simulating cold
        // usb-driver autostart). `initial_scan_done` must NOT fire prematurely.
        Timer::new(Duration::from_millis(60)).await;
        assert!(done_rx.try_recv().unwrap().is_none());

        // Once a device finally arrives, initial_scan_done fires after it resolves.
        ev_tx.unbounded_send(Ok(DeviceEvent::Added { cid: 7, serial: None })).unwrap();
        done_rx.await.expect("initial_scan_done should fire once device arrives");
        let ev = target_rx.try_recv().expect("device event should be queued before done");
        assert_eq!(ev.target_handle().node_name.as_deref(), Some("node-7"));

        drop(ev_tx);
        task.await;
    }

    #[fuchsia::test]
    async fn test_initial_scan_done_fires_on_stream_close_and_init_error() {
        let (ev_tx, ev_rx) = mpsc::unbounded::<Result<DeviceEvent, ()>>();
        let (target_tx, _target_rx) = mpsc::unbounded();
        let (done_tx, done_rx) = oneshot::channel();

        let task = Task::local(run_event_loop(
            ev_rx,
            target_tx,
            |_, _| {},
            Some(done_tx),
            Duration::from_secs(10),
            |_, _| async { None },
        ));
        drop(ev_tx);
        done_rx.await.expect("initial_scan_done should fire when stream closes");
        task.await;

        // Also verify `UsbVsockWatcher::new_with_initial_scan_done` signals when socket is absent.
        let (target_tx2, _target_rx2) = mpsc::unbounded();
        let (done_tx2, done_rx2) = oneshot::channel();
        let missing = PathBuf::from("/nonexistent/ffx_test_usb_driver.sock");
        let _watcher =
            UsbVsockWatcher::new_with_initial_scan_done(missing, target_tx2, Some(done_tx2));
        done_rx2.await.expect("initial_scan_done should fire on Driver::init error");
    }

    #[fuchsia::test]
    async fn test_removed_during_inflight_add_suppresses_ghost_target() {
        let (ev_tx, ev_rx) = mpsc::unbounded::<Result<DeviceEvent, ()>>();
        let (target_tx, mut target_rx) = mpsc::unbounded();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let release_rx = Arc::new(Mutex::new(Some(release_rx)));

        let task = Task::local(run_event_loop(
            ev_rx,
            target_tx,
            |_, _| {},
            None,
            Duration::from_millis(20),
            move |cid, _| {
                let rx = release_rx.lock().unwrap().take();
                async move {
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                    Some(format!("node-{cid}"))
                }
            },
        ));

        ev_tx.unbounded_send(Ok(DeviceEvent::Added { cid: 5, serial: None })).unwrap();
        // Give the loop a tick to start the in-flight nodename fetch.
        Timer::new(Duration::from_millis(10)).await;
        // Disconnect arrives while `Added` nodename fetch is still blocked.
        ev_tx.unbounded_send(Ok(DeviceEvent::Removed { cid: 5 })).unwrap();
        Timer::new(Duration::from_millis(10)).await;
        // Now complete the in-flight nodename fetch and close the stream.
        let _ = release_tx.send(());
        drop(ev_tx);
        task.await;

        // Neither `Removed` nor stale `Added` should have been emitted.
        assert!(target_rx.try_recv().is_err());
    }

    #[fuchsia::test]
    async fn test_removed_after_emitted_add_preserves_order() {
        let (ev_tx, ev_rx) = mpsc::unbounded::<Result<DeviceEvent, ()>>();
        let (target_tx, mut target_rx) = mpsc::unbounded();

        let task = Task::local(run_event_loop(
            ev_rx,
            target_tx,
            |_, _| {},
            None,
            Duration::from_millis(20),
            |cid, _| async move { Some(format!("node-{cid}")) },
        ));

        ev_tx.unbounded_send(Ok(DeviceEvent::Added { cid: 9, serial: Some("s9".into()) })).unwrap();
        let added = target_rx.next().await.expect("expected Added event");
        assert!(
            matches!(added, TargetEvent::Added(ref h) if h.node_name.as_deref() == Some("node-9"))
        );

        ev_tx.unbounded_send(Ok(DeviceEvent::Removed { cid: 9 })).unwrap();
        let removed = target_rx.next().await.expect("expected Removed event");
        assert!(matches!(removed, TargetEvent::Removed(_)));

        drop(ev_tx);
        task.await;
    }

    #[fuchsia::test]
    async fn test_failed_nodename_fetch_still_emits_added_with_none() {
        let (ev_tx, ev_rx) = mpsc::unbounded::<Result<DeviceEvent, ()>>();
        let (target_tx, mut target_rx) = mpsc::unbounded();
        let (done_tx, done_rx) = oneshot::channel();

        let task = Task::local(run_event_loop(
            ev_rx,
            target_tx,
            |_, _| {},
            Some(done_tx),
            Duration::from_millis(15),
            |_, _| async { None },
        ));

        ev_tx
            .unbounded_send(Ok(DeviceEvent::Added { cid: 11, serial: Some("ser11".into()) }))
            .unwrap();
        done_rx.await.expect("initial_scan_done should fire");
        let ev = target_rx.try_recv().expect("expected Added event even when nodename is None");
        assert!(matches!(ev, TargetEvent::Added(ref h) if h.node_name.is_none()));

        drop(ev_tx);
        task.await;
    }
}
