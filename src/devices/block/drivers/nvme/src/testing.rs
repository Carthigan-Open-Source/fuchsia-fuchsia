// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Integration tests for [`NvmeController`] and [`NvmeDriver`].

mod fake_controller;

pub use fake_controller::{FakeMmio, map_fake_bar0};

use crate::commands::{
    AdminCommandOpcode, Completion, GenericStatus, IoCommandOpcode, LbaFormat, StatusCodeType,
    Submission,
};
use crate::controller::{AcquiredResources, NvmeController};
use crate::driver::NvmeDriver;
use crate::namespace::IoDispatcher;
use block_client::{
    BlockClient, BlockFifoCommand, BlockFifoRequest, BlockFifoResponse, BufferSlice,
    MutableBufferSlice, RemoteBlockClient, WriteFlags, WriteOptions,
};
use diagnostics_assertions::assert_data_tree;
use fake_controller::*;
use fdf_component::testing::harness::DriverUnderTest;
use fidl::endpoints::{create_proxy, create_proxy_and_stream};
use fidl_fuchsia_driver_token as ftoken;
use fidl_fuchsia_hardware_block_volume as fvolume;
use fidl_fuchsia_inspect::InspectSinkRequest;
use fidl_fuchsia_storage_block as fblock;
use fidl_next_fuchsia_hardware_pci::InterruptMode;
use fuchsia_async::{self as fasync, OnSignals, Scope, yield_now};
use fuchsia_inspect::reader;
use fuchsia_sync::Mutex;
use futures::channel::{mpsc, oneshot};
use futures::future::join_all;
use futures::stream::StreamExt;
use mapping::{Extent, Extents, MAPPINGS_COMMAND, PENDING_COMMANDS_CAPACITY, RawMappingCommand};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use vmo_fifo::{Alignment, SyncSender};
use zx::{
    BootDuration, BootInstant, Event, Rights, Signals, Status, Vmo, ok as zx_ok,
    system_get_page_size,
};

/// Returns the driver's controller, which is `Send` and `Sync` and so can be used from the test.
async fn get_controller(started: &DriverUnderTest<'_, NvmeDriver>) -> Arc<NvmeController> {
    started.run_on_driver(async |driver| Arc::clone(driver.controller())).await
}

fn connect_namespace_volume(
    started_driver: &DriverUnderTest<'_, NvmeDriver>,
    instance: &str,
) -> fblock::BlockProxy {
    let svc = started_driver
        .driver_outgoing()
        .service::<fvolume::ServiceProxy>()
        .instance(instance)
        .connect()
        .expect("connect volume service");
    svc.connect_to_volume().expect("connect volume protocol")
}

fn connect_namespace_token(
    started_driver: &DriverUnderTest<'_, NvmeDriver>,
    instance: &str,
) -> ftoken::NodeTokenProxy {
    let svc = started_driver
        .driver_outgoing()
        .service::<fvolume::ServiceProxy>()
        .instance(instance)
        .connect()
        .expect("connect volume service");
    svc.connect_to_token().expect("connect token protocol")
}

fn connect_namespace_mapper(
    started_driver: &DriverUnderTest<'_, NvmeDriver>,
    instance: &str,
) -> fblock::MapperProxy {
    let svc = started_driver
        .driver_outgoing()
        .service::<fvolume::ServiceProxy>()
        .instance(instance)
        .connect()
        .expect("connect volume service");
    svc.connect_to_mapper().expect("connect mapper protocol")
}

#[fuchsia::test]
async fn basic_test() {
    let ctrl = FakeController::new();
    let (mut harness, mut inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start nvme driver");

    // Verify `InspectSink::Publish` was invoked on incoming service directory with tree name
    // `"nvme"` and that the published `fuchsia.inspect.Tree` serves the full hierarchy over FIDL.
    let mut sink_stream = inspect_rx.next().await.expect("inspect sink connection");
    let tree_proxy = match sink_stream.next().await {
        Some(Ok(InspectSinkRequest::Publish { payload, .. })) => {
            assert_eq!(payload.name.as_deref(), Some("nvme"));
            payload.tree.expect("tree channel").into_proxy()
        }
        other => panic!("Expected InspectSinkRequest::Publish, got {other:?}"),
    };
    let hierarchy = reader::read(&tree_proxy).await.expect("read published inspect tree");
    assert_data_tree!(hierarchy, root: {
        nvme: contains {
            interrupt_mode: 3u64,
            io_irq_vector: 1u64,
            interrupt_count: 0u64,
            io_submission_queue_size: 256i64,
            io_completion_queue_size: 256i64,
            version: {
                major: 1i64,
                minor: 4i64,
                tertiary: 0i64,
            },
            capabilities: contains {
                nvm_command_set_support: true,
                doorbell_stride_bytes: 4i64,
                max_queue_entries: 512i64,
            },
            controller: contains {
                model_number: FAKE_MODEL_NUMBER,
                serial_number: FAKE_SERIAL_NUMBER,
                firmware_rev: FAKE_FIRMWARE_REV,
                max_data_transfer_bytes: DEFAULT_FAKE_MAX_TRANSFER_BYTES,
                volatile_write_cache_present: true,
                volatile_write_cache_enabled: true,
            },
        }
    });
    drop(tree_proxy);

    started.stop_driver().await;
}

#[fuchsia::test]
async fn namespace_block_info() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);
    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    let block_proxy = connect_namespace_volume(&started, "namespace-1");
    let info = block_proxy.get_info().await.expect("fidl").expect("get_info");
    assert_eq!(info.block_size, 512);
    assert_eq!(info.block_count, 1024);
    assert!(info.flags.contains(fblock::DeviceFlag::FUA_SUPPORT));

    let controller = get_controller(&started).await;
    assert_data_tree!(controller.inspector(), root: {
        nvme: contains {
            "namespace-1": contains {
                block_size_bytes: 512i64,
                namespace_size_blocks: 1024i64,
                active_lba_format_index: 0i64,
                lba_format_0_block_size_bytes: 512i64,
                max_transfer_bytes: DEFAULT_FAKE_MAX_TRANSFER_BYTES,
            }
        }
    });

    started.stop_driver().await;
}

#[fuchsia::test]
async fn namespace_read_test() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);
    ctrl.add_io_command(IoCommandOpcode::Read, |ctrl, sub, cqe| {
        ctrl.dma_write_prp(sub.prp1(), sub.prp2(), &[0xa5; 512]);
        cqe.set_status_code(GenericStatus::Success as u8);
    });

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    let client = RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
        .await
        .expect("block client");
    let mut buf = [0u8; 512];
    client.read_at(MutableBufferSlice::Memory(&mut buf), 0).await.expect("read");
    assert_eq!(buf, [0xa5; 512]);
    client.close().await.expect("close");

    started.stop_driver().await;
}

#[fuchsia::test]
async fn duplicate_io_completion() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);
    ctrl.add_async_io_command(IoCommandOpcode::Read, |ctrl, sub| {
        let mut cqe = Completion::default();
        cqe.set_command_id(sub.cid())
            .set_sq_id(1)
            .set_status_code_type(StatusCodeType::Generic)
            .set_status_code(GenericStatus::Success as u8);
        ctrl.submit_completion(cqe, true);

        // Inject a duplicate completion into the CQ right after the valid one.
        ctrl.submit_completion(cqe, true);
    });

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    let client = RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
        .await
        .expect("block client");
    let mut buf = [0u8; 512];
    client.read_at(MutableBufferSlice::Memory(&mut buf), 0).await.expect("read");
    client.close().await.expect("close");

    started.stop_driver().await;
}

#[fuchsia::test]
async fn namespace_write_test() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);
    let captured = Arc::new(Mutex::new((Vec::new(), false)));
    let captured_clone = Arc::clone(&captured);
    ctrl.add_io_command(IoCommandOpcode::Write, move |ctrl, sub, cqe| {
        let data = ctrl.dma_read_prp(sub.prp1(), sub.prp2(), 512);
        *captured_clone.lock() = (data, sub.force_unit_access());
        cqe.set_status_code(GenericStatus::Success as u8);
    });

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    let client = RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
        .await
        .expect("block client");
    let payload = [0x3c_u8; 512];
    client
        .write_at_with_opts(
            BufferSlice::Memory(&payload),
            0,
            WriteOptions { flags: WriteFlags::FORCE_ACCESS, ..Default::default() },
        )
        .await
        .expect("write with FUA");
    client.close().await.expect("close");

    let (written_bytes, saw_fua) = captured.lock().clone();
    assert_eq!(written_bytes, payload);
    assert!(saw_fua);

    started.stop_driver().await;
}

#[fuchsia::test]
async fn multipage_prp_dma_round_trip_with_non_contiguous_paddrs() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    let client = RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
        .await
        .expect("block client");

    let page_size = system_get_page_size() as usize;
    let vmo_bytes = 6 * page_size;
    let vmo = Vmo::create(vmo_bytes as u64).expect("create test vmo");

    // SAFETY: `vmo` is created locally and never memory-mapped, so no Rust references into its
    // backing pages exist during I/O (host accesses use `Vmo::read`/`Vmo::write` syscalls between
    // completed requests). `vmo` is attached once for its lifetime and discarded when the test
    // returns.
    let vmo_id = unsafe { client.attach_vmo(&vmo) }.await.expect("attach test vmo");

    // 1. Single-page transfer with non-zero LBA (LBA 7) and sub-page VMO offset (`512` bytes into
    // page 0 so `PRP1` carries a non-zero intra-page offset).
    let single_page_len = 3 * 512;
    let single_pattern: Vec<u8> =
        (0..single_page_len).map(|i| ((i * 7 + 3) & 0xff) as u8).collect();
    vmo.write(&single_pattern, 512).expect("seed VMO for single-page write");
    client
        .write_at(BufferSlice::new_with_vmo_id(&vmo_id, 512, single_page_len as u64), 7 * 512)
        .await
        .expect("write single-page sub-page offset");

    vmo.write(&[0u8; 3 * 512], 1024).expect("clear VMO read region");
    client
        .read_at(
            MutableBufferSlice::new_with_vmo_id(&vmo_id, 1024, single_page_len as u64),
            7 * 512,
        )
        .await
        .expect("read single-page sub-page offset");
    let mut read_back = vec![0u8; single_page_len];
    vmo.read(&mut read_back, 1024).expect("read VMO");
    assert_eq!(read_back, single_pattern);

    // Neighbouring LBA 6 must remain untouched (all zeroes).
    let mut untouched = [0xffu8; 512];
    client.read_at(MutableBufferSlice::Memory(&mut untouched), 6 * 512).await.expect("read LBA 6");
    assert_eq!(untouched, [0u8; 512]);

    // 2. Two-page transfer (`PRP1` + direct `PRP2`): both page-aligned (`8 KiB`) and sub-page
    // offset (`4 KiB` starting at VMO offset `512`, crossing page 0 -> page 1).
    let two_page_len = 2 * page_size;
    let two_page_pattern: Vec<u8> =
        (0..two_page_len).map(|i| ((i * 13 + 0x21) & 0xff) as u8).collect();
    client
        .write_at(BufferSlice::Memory(&two_page_pattern), 20 * 512)
        .await
        .expect("write 2-page direct PRP2");
    let mut two_page_out = vec![0u8; two_page_len];
    client
        .read_at(MutableBufferSlice::Memory(&mut two_page_out), 20 * 512)
        .await
        .expect("read 2-page direct PRP2");
    assert_eq!(two_page_out, two_page_pattern);

    let cross_page_len = page_size;
    let cross_pattern: Vec<u8> =
        (0..cross_page_len).map(|i| ((i * 17 + 0x55) & 0xff) as u8).collect();
    vmo.write(&cross_pattern, 512).expect("seed cross-page VMO");
    client
        .write_at(BufferSlice::new_with_vmo_id(&vmo_id, 512, cross_page_len as u64), 50 * 512)
        .await
        .expect("write sub-page 2-page direct PRP2");
    vmo.write(&vec![0u8; cross_page_len], 512).expect("zero cross-page VMO");
    client
        .read_at(MutableBufferSlice::new_with_vmo_id(&vmo_id, 512, cross_page_len as u64), 50 * 512)
        .await
        .expect("read sub-page 2-page direct PRP2");
    let mut cross_out = vec![0u8; cross_page_len];
    vmo.read(&mut cross_out, 512).expect("read cross-page VMO");
    assert_eq!(cross_out, cross_pattern);

    // 3. Multi-page `PRP2` PRP-list transfer: `16 KiB` (`4` pages at 4 KiB = `MDTS`, using `PRP1` +
    // 3-entry PRP list) AND `12 KiB` starting at sub-page VMO offset `512` (spanning 4 physical
    // pages via sub-page `PRP1` + 3-entry PRP list).
    let four_page_len = 4 * page_size;
    let four_page_pattern: Vec<u8> =
        (0..four_page_len).map(|i| ((i * 29 + (i >> 8) * 11 + 0x7a) & 0xff) as u8).collect();
    client
        .write_at(BufferSlice::Memory(&four_page_pattern), 100 * 512)
        .await
        .expect("write 4-page PRP-list");
    let mut four_page_out = vec![0u8; four_page_len];
    client
        .read_at(MutableBufferSlice::Memory(&mut four_page_out), 100 * 512)
        .await
        .expect("read 4-page PRP-list");
    assert_eq!(four_page_out, four_page_pattern);

    let unaligned_prp_list_len = 3 * page_size;
    let unaligned_prp_pattern: Vec<u8> = (0..unaligned_prp_list_len)
        .map(|i| ((i * 31 + (i >> 7) * 5 + 0x19) & 0xff) as u8)
        .collect();
    vmo.write(&unaligned_prp_pattern, 512).expect("seed unaligned PRP-list VMO");
    client
        .write_at(
            BufferSlice::new_with_vmo_id(&vmo_id, 512, unaligned_prp_list_len as u64),
            200 * 512,
        )
        .await
        .expect("write unaligned 4-page PRP-list");
    vmo.write(&vec![0u8; unaligned_prp_list_len], 512).expect("zero unaligned PRP-list VMO");
    client
        .read_at(
            MutableBufferSlice::new_with_vmo_id(&vmo_id, 512, unaligned_prp_list_len as u64),
            200 * 512,
        )
        .await
        .expect("read unaligned 4-page PRP-list");
    let mut unaligned_prp_out = vec![0u8; unaligned_prp_list_len];
    vmo.read(&mut unaligned_prp_out, 512).expect("read unaligned PRP-list VMO");
    assert_eq!(unaligned_prp_out, unaligned_prp_pattern);

    client.detach_vmo(vmo_id).await.expect("detach vmo");
    client.close().await.expect("close");
    started.stop_driver().await;
}

#[fuchsia::test]
async fn namespace_flush_and_io_completion_error_status() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    let client = RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
        .await
        .expect("block client");

    assert_eq!(ctrl.flush_count(1), 0);
    client.flush().await.expect("end-to-end flush");
    assert_eq!(ctrl.flush_count(1), 1);

    // Inject a non-zero NVMe Generic Status (`0x04` Data Transfer Error) on Read and verify it
    // maps to `Err(Status::IO)`.
    ctrl.add_io_command(IoCommandOpcode::Read, |_ctrl, _sub, cqe| {
        cqe.set_status_code_type(StatusCodeType::Generic).set_status_code(0x04);
    });
    let mut buf = [0u8; 512];
    let err = client
        .read_at(MutableBufferSlice::Memory(&mut buf), 0)
        .await
        .expect_err("non-zero CQE status must fail read");
    assert_eq!(err, Status::IO);

    client.close().await.expect("close");
    started.stop_driver().await;
}

#[fuchsia::test]
async fn invalid_io_request_frees_command_and_replies_without_deadlock() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    let client = RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
        .await
        .expect("block client");
    let mut buf = [0u8; 512];

    // Issue 70 (> 64 FIFO batch limit) out-of-range reads to verify error paths neither deadlock
    // nor leak request entries.
    for _ in 0..70 {
        let status =
            client.read_at(MutableBufferSlice::Memory(&mut buf), 1024 * 512).await.unwrap_err();
        assert_eq!(status, Status::OUT_OF_RANGE);
    }
    client.read_at(MutableBufferSlice::Memory(&mut buf), 0).await.expect("valid read succeeds");
    client.close().await.expect("close");

    started.stop_driver().await;
}

#[fuchsia::test]
async fn stop_deletes_io_queues_before_normal_shutdown() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    let client = RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
        .await
        .expect("block client");
    let payload = [0x42u8; 512];
    client.write_at(BufferSlice::Memory(&payload), 0).await.expect("write");
    let mut out = [0u8; 512];
    client.read_at(MutableBufferSlice::Memory(&mut out), 0).await.expect("read");
    assert_eq!(out, payload);
    client.close().await.expect("close");

    started.stop_driver().await;

    assert_eq!(
        ctrl.registers().shutdown_events(),
        vec![
            ShutdownEvent::DeleteIoSubmissionQueue(1),
            ShutdownEvent::DeleteIoCompletionQueue(1),
            ShutdownEvent::NormalShutdownNotification,
            ShutdownEvent::ControllerDisabled,
        ]
    );
}

#[fuchsia::test]
async fn teardown_with_active_client() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    let client = Arc::new(
        RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
            .await
            .expect("block client"),
    );
    let stopped = Arc::new(AtomicBool::new(false));
    let stopped_bg = Arc::clone(&stopped);
    let client_bg = Arc::clone(&client);
    let (active_tx, active_rx) = oneshot::channel::<()>();

    let scope = Scope::new_with_name("active-client-test");
    let bg_task = scope.compute(async move {
        let mut active_tx = Some(active_tx);
        let mut completed = 0usize;
        let mut buf = [0u8; 512];
        while !stopped_bg.load(Ordering::Acquire) {
            match client_bg.read_at(MutableBufferSlice::Memory(&mut buf), 0).await {
                Ok(()) => {
                    completed += 1;
                    if completed >= 2
                        && let Some(tx) = active_tx.take()
                    {
                        let _: Result<(), ()> = tx.send(());
                    }
                }
                Err(_) => break,
            }
        }
    });

    active_rx.await.expect("client completed active reads before stop");
    started.stop_driver().await;
    stopped.store(true, Ordering::Release);
    bg_task.await;
}

#[fuchsia::test]
async fn teardown_with_pending_request() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);

    // Hold LBA 0 at a barrier while immediately completing probe reads on other LBAs so we can
    // deterministically detect the exact moment `NvmeDriver::stop()` terminates idle sessions and
    // waits in the drain window for the in-flight LBA 0 request.
    let (in_flight_tx, in_flight_rx) = oneshot::channel::<(u16, u64)>();
    let in_flight_tx = Mutex::new(Some(in_flight_tx));
    ctrl.add_async_io_command(IoCommandOpcode::Read, move |ctrl, sub| {
        if sub.start_lba() == 0
            && let Some(tx) = in_flight_tx.lock().take()
        {
            let _: Result<(), (u16, u64)> = tx.send((sub.cid(), sub.prp1()));
            return;
        }
        let mut cqe = Completion::default();
        cqe.set_command_id(sub.cid())
            .set_sq_id(1)
            .set_status_code_type(StatusCodeType::Generic)
            .set_status_code(GenericStatus::Success as u8);
        ctrl.submit_completion(cqe, true);
    });

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    let client = Arc::new(
        RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
            .await
            .expect("block client"),
    );
    let probe_client = RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
        .await
        .expect("probe block client");

    let scope = Scope::new_with_name("pending-request-test");
    let client_bg = Arc::clone(&client);
    let reader_task = scope.compute(async move {
        let mut buf = [0u8; 512];
        let res = client_bg.read_at(MutableBufferSlice::Memory(&mut buf), 0).await;
        (res, buf)
    });

    let (cid, prp1) = in_flight_rx.await.expect("LBA 0 read reached hardware SQ 1");

    let mut stop_fut = Box::pin(started.stop_driver());
    let mut probe_buf = [0u8; 512];
    loop {
        assert!(
            futures::poll!(&mut stop_fut).is_pending(),
            "stop_driver must remain parked in drain window while LBA 0 read is held"
        );
        if probe_client.read_at(MutableBufferSlice::Memory(&mut probe_buf), 512).await
            == Err(Status::CANCELED)
        {
            break;
        }
        yield_now().await;
    }

    // `NvmeDriver::stop()` has initiated session termination and is waiting in the drain window;
    // queue deletion and controller shutdown must not have started yet.
    assert!(futures::poll!(&mut stop_fut).is_pending());
    assert!(ctrl.registers().shutdown_events().is_empty());

    // Complete the held I/O during the drain window.
    ctrl.dma_write_prp(prp1, 0, &[0x7e; 512]);
    let mut cqe = Completion::default();
    cqe.set_command_id(cid)
        .set_sq_id(1)
        .set_status_code_type(StatusCodeType::Generic)
        .set_status_code(GenericStatus::Success as u8);
    ctrl.submit_completion(cqe, true);

    stop_fut.await;
    let (read_res, read_buf) = reader_task.await;
    assert_eq!(read_res, Ok(()));
    assert_eq!(read_buf, [0x7e; 512]);

    assert_eq!(
        ctrl.registers().shutdown_events(),
        vec![
            ShutdownEvent::DeleteIoSubmissionQueue(1),
            ShutdownEvent::DeleteIoCompletionQueue(1),
            ShutdownEvent::NormalShutdownNotification,
            ShutdownEvent::ControllerDisabled,
        ]
    );
    assert_eq!(ctrl.bti().info().expect("bti info").pmo_count, 0);
}

#[fuchsia::test]
async fn teardown_polls_delayed_shutdown_status_until_complete() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);
    ctrl.registers().set_delayed_shutdown_polls(3);

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");
    started.stop_driver().await;

    assert!(ctrl.registers().shutdown_status_polls() >= 4);
    assert!(ctrl.registers().saw_normal_shutdown());
    assert!(ctrl.bme_disabled_after_normal_shutdown());
    assert!(ctrl.bme_disabled_after_controller_disabled());
    assert_eq!(ctrl.bti().info().expect("bti info").pmo_count, 0);
}

#[fuchsia::test]
async fn pcie_surprise_removal_aborts_promptly_and_quarantines_dma() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);

    let (in_flight_tx, in_flight_rx) = oneshot::channel::<()>();
    let in_flight_tx = Mutex::new(Some(in_flight_tx));
    ctrl.add_async_io_command(IoCommandOpcode::Read, move |_ctrl, _sub| {
        if let Some(tx) = in_flight_tx.lock().take() {
            let _: Result<(), ()> = tx.send(());
        }
    });

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");
    let nvme_ctrl = get_controller(&started).await;

    let client = Arc::new(
        RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
            .await
            .expect("block client"),
    );
    let scope = Scope::new_with_name("surprise-removal-test");
    let client_bg = Arc::clone(&client);
    let reader_task = scope.compute(async move {
        let mut buf = [0u8; 512];
        client_bg.read_at(MutableBufferSlice::Memory(&mut buf), 0).await
    });

    in_flight_rx.await.expect("read submitted to SQ 1");
    let pinned_before = ctrl.bti().info().expect("bti info").pmo_count;
    assert!(pinned_before >= 1);

    // Simulate PCIe link loss / surprise removal: BAR 0 returns `0xFFFF_FFFF` and PCI config
    // writes (`set_bus_mastering(false)`) fail with `IO_NOT_PRESENT`.
    ctrl.set_simulate_removed(true, true);

    assert_eq!(
        nvme_ctrl.do_admin_command(Submission::get_volatile_write_cache(), None).await.err(),
        Some(Status::IO_NOT_PRESENT)
    );

    started.stop_driver().await;
    assert!(reader_task.await.is_err());

    // Neither `DeleteIo*Queue` nor `CC.SHN = Normal` should be issued after surprise removal, and
    // live DMA pages MUST remain quarantined (`pmo_count >= pinned_before`) rather than unpinned
    // when neither `CSTS.RDY == 0` nor `set_bus_mastering(false)` could confirm DMA halted.
    assert!(ctrl.registers().shutdown_events().is_empty());
    assert!(ctrl.bti().info().expect("bti info after surprise removal").pmo_count >= pinned_before);
}

#[fuchsia::test]
async fn watchdog_cfs_halt_with_stuck_rdy_skips_redundant_reset_wait_on_stop() {
    let ctrl = FakeController::new();

    // `CAP.TO = 1` sets the controller ready/reset timeout to the 500 ms floor so the watchdog's
    // single reset wait completes quickly while still proving `stop()` skips a second 500 ms wait.
    ctrl.registers().set_timeout_units(1);
    ctrl.add_namespace(1);

    let (in_flight_tx, in_flight_rx) = oneshot::channel::<()>();
    let in_flight_tx = Mutex::new(Some(in_flight_tx));
    ctrl.add_async_io_command(IoCommandOpcode::Read, move |_ctrl, _sub| {
        if let Some(tx) = in_flight_tx.lock().take() {
            let _: Result<(), ()> = tx.send(());
        }
    });

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    let client = Arc::new(
        RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
            .await
            .expect("block client"),
    );
    let scope = Scope::new_with_name("watchdog-cfs-test");
    let client_bg = Arc::clone(&client);
    let reader_task = scope.compute(async move {
        let mut buf = [0u8; 512];
        client_bg.read_at(MutableBufferSlice::Memory(&mut buf), 0).await
    });

    in_flight_rx.await.expect("read submitted to SQ 1");

    // Inject `CSTS.CFS = 1` with `CSTS.RDY = 1` stuck across `CC.EN = 0`. The I/O watchdog must
    // clear `CC.EN`, time out once waiting for `RDY == 0`, disable PCI bus mastering, and fail the
    // wedged read with `Err(Status::IO)`.
    ctrl.registers().inject_runtime_cfs_with_stuck_ready();
    assert_eq!(reader_task.await, Err(Status::IO));
    assert!(!ctrl.registers().cc().enabled());
    assert!(!ctrl.bus_master_enabled());

    let polls_after_watchdog = ctrl.registers().csts_reads_while_cc_disabled();
    assert!(polls_after_watchdog >= 2);

    // `stop_driver()` must observe `!cc.enabled() && watchdog_bme_disabled`, skip a second
    // redundant `wait_for_reset(false)` loop, and release all DMA pins cleanly.
    started.stop_driver().await;
    let polls_after_stop = ctrl.registers().csts_reads_while_cc_disabled();
    assert!(
        polls_after_stop <= polls_after_watchdog + 3,
        "stop() polled CSTS redundantly ({polls_after_watchdog} -> {polls_after_stop})"
    );
    assert_eq!(ctrl.bti().info().expect("bti info").pmo_count, 0);
}

#[fuchsia::test]
async fn unclean_drop_unblocks_parked_session_and_quarantines_dma() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);

    let (cid_tx, mut cid_rx) = mpsc::unbounded::<u16>();
    ctrl.add_async_io_command(IoCommandOpcode::Read, move |_ctrl, sub| {
        let _: Result<(), mpsc::TrySendError<u16>> = cid_tx.unbounded_send(sub.cid());
    });

    let resources = AcquiredResources {
        pci: ctrl.pci_client(),
        bar0_mmio: ctrl.bar0_mmio(),
        bti: ctrl.bti().duplicate_handle(Rights::SAME_RIGHTS).expect("dup fake bti"),
    };
    let controller = NvmeController::init(resources).await.expect("init controller");

    // Mirror `NvmeDriver`'s exact field declaration order: `io_drop_guard` BEFORE `scope` and
    // `controller`.
    let io_drop_guard = controller.create_drop_guard();
    let scope = Scope::new_with_name("unclean-drop-services");

    let (_nsid, ns_server) = &controller.namespaces()[0];
    let (block_proxy, block_stream) = create_proxy_and_stream::<fblock::BlockMarker>();
    let ns_bg = Arc::clone(ns_server);
    scope.spawn(async move {
        ns_bg.serve_block(block_stream).await;
    });

    let (session, session_server) = create_proxy::<fblock::SessionMarker>();
    block_proxy.open_session(session_server).expect("open_session");

    let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> =
        session.get_fifo().await.expect("fidl").expect("get_fifo").into();
    let vmo = Vmo::create(system_get_page_size() as u64).expect("create vmo");
    let vmo_id = session
        .attach_vmo(vmo.duplicate_handle(Rights::SAME_RIGHTS).expect("dup vmo"))
        .await
        .expect("fidl")
        .expect("attach_vmo");

    // Saturate all 255 usable hardware SQ 1 slots across the 4-page submission ring.
    let mut num_requests = 0u32;
    for _ in 0..255 {
        OnSignals::new(&fifo, Signals::FIFO_WRITABLE).await.expect("fifo writable");
        let req = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Read.into_primitive(),
                ..Default::default()
            },
            reqid: num_requests,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 0,
            dev_offset: 0,
            ..Default::default()
        };
        assert_eq!(fifo.write(&[req]).expect("write saturation req").get(), 1);
        num_requests += 1;
        let _cid = cid_rx.next().await.expect("hardware CID for SQ 1 slot");
    }
    let pinned_in_flight = ctrl.bti().info().expect("bti info with full SQ 1").pmo_count;
    assert!(pinned_in_flight >= 255);

    // Submit one additional request (`reqid = 255`) while SQ 1 is full and wait until the
    // `nvme-ns1-session` thread has pinned its 1 unsubmitted `PreparedDma` and is about to park on
    // `slot_available` under `IoProcessor::state`.
    let slot_wait_rx = controller.io_processor().notify_next_slot_wait();
    OnSignals::new(&fifo, Signals::FIFO_WRITABLE).await.expect("fifo writable");
    let parked_req = BlockFifoRequest {
        command: BlockFifoCommand {
            opcode: fblock::BlockOpcode::Read.into_primitive(),
            ..Default::default()
        },
        reqid: num_requests,
        vmoid: vmo_id.id,
        length: 1,
        vmo_offset: 0,
        dev_offset: 0,
        ..Default::default()
    };
    assert_eq!(fifo.write(&[parked_req]).expect("write parked req").get(), 1);
    num_requests += 1;
    assert_eq!(num_requests, 256);

    slot_wait_rx.await.expect("session thread parked waiting for SQ 1 slot");
    assert_eq!(
        ctrl.bti().info().expect("bti info with parked waiter").pmo_count,
        pinned_in_flight + 1
    );

    // Synchronously drop in `NvmeDriver` field declaration order WITHOUT calling `teardown()`,
    // while keeping the client `session` and `fifo` open. `io_drop_guard` must wake the parked
    // `nvme-ns1-session` thread (allowing it to unwind `submit_prepared_io` and cleanly unpin its
    // 1 unsubmitted `PreparedDma`), fail pending tokens, and quarantine the live I/O queue, while
    // `NvmeController::drop` clears `CC.EN` and quarantines the admin queue (`pinned_in_flight`
    // total hardware-exposed DMA mappings).
    drop(io_drop_guard);
    drop(scope);
    drop(controller);

    assert!(!ctrl.registers().cc().enabled());

    // Because the running `nvme-ns1-session` thread retains an `Arc<Session>` whose
    // `Session::helper` holds a strong `Arc<SessionManager>`, `drop(controller)` does not run
    // `SessionManager::drop()` or synchronously join `nvme-ns1-session`. In
    // `IoProcessor::submit_prepared_io`, `drop(prepared)` runs strictly before
    // `complete_in_flight(..., Err(Status::PEER_CLOSED))`, so draining all `num_requests`
    // `PEER_CLOSED` responses from `fifo` deterministically synchronizes with the unsubmitted
    // `PreparedDma` being unpinned before querying `ctrl.bti().info()`.
    let mut seen_reqids = vec![false; num_requests as usize];
    let mut received = 0u32;
    let mut resp_buf = [BlockFifoResponse::default(); 16];
    while received < num_requests {
        OnSignals::new(&fifo, Signals::FIFO_READABLE).await.expect("fifo readable");
        match fifo.read(&mut resp_buf) {
            Ok(count) => {
                for resp in &resp_buf[..count.get()] {
                    assert_eq!(zx_ok(resp.status), Err(Status::PEER_CLOSED));
                    let idx = usize::try_from(resp.reqid).expect("valid reqid");
                    assert!(
                        !std::mem::replace(&mut seen_reqids[idx], true),
                        "duplicate FIFO response for reqid {}",
                        resp.reqid
                    );
                    received += 1;
                }
            }
            Err(Status::SHOULD_WAIT) => {}
            Err(other) => panic!("Unexpected FIFO read error: {other}"),
        }
    }
    assert!(seen_reqids.into_iter().all(|seen| seen));

    let bti_info = ctrl.bti().info().expect("bti info after unclean drop");
    assert_eq!(bti_info.pmo_count, pinned_in_flight);
    assert_eq!(bti_info.quarantine_count, pinned_in_flight);

    drop(fifo);
    drop(session);
    drop(block_proxy);
}

#[fuchsia::test]
async fn multi_namespace_skips_unsupported_and_caps_at_max_namespaces() {
    // Part 1: NSID 1 has unsupported metadata (`MS = 8`), NSID 2 is valid 512B, NSID 3 is valid
    // 4096B. NSID 1 must be skipped while NSID 2 and NSID 3 bind and serve independent I/O.
    {
        let ctrl = FakeController::new();
        ctrl.add_namespace_with_config(
            1,
            FakeNamespaceConfig { metadata_bytes: 8, ..FakeNamespaceConfig::default() },
        );
        ctrl.add_namespace_with_config(
            2,
            FakeNamespaceConfig {
                block_count: 512,
                block_size_log2: 9,
                ..FakeNamespaceConfig::default()
            },
        );
        ctrl.add_namespace_with_config(
            3,
            FakeNamespaceConfig {
                block_count: 256,
                block_size_log2: 12,
                ..FakeNamespaceConfig::default()
            },
        );

        let (mut harness, _inspect_rx) = ctrl.make_harness(None);
        let started = harness.start_driver().await.expect("start driver with mixed namespaces");

        // Unsupported `namespace-1` should have no bound volume server (requests fail with
        // `PEER_CLOSED`).
        let ns1_proxy = connect_namespace_volume(&started, "namespace-1");
        assert!(ns1_proxy.get_info().await.is_err());

        let client2 = RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-2"))
            .await
            .expect("client namespace-2");
        let client3 = RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-3"))
            .await
            .expect("client namespace-3");
        assert_eq!(client2.block_size(), 512);
        assert_eq!(client3.block_size(), 4096);

        let data2 = [0x22u8; 512];
        let data3 = [0x33u8; 4096];
        client2.write_at(BufferSlice::Memory(&data2), 0).await.expect("write ns2");
        client3.write_at(BufferSlice::Memory(&data3), 0).await.expect("write ns3");

        let mut read2 = [0u8; 512];
        let mut read3 = [0u8; 4096];
        client2.read_at(MutableBufferSlice::Memory(&mut read2), 0).await.expect("read ns2");
        client3.read_at(MutableBufferSlice::Memory(&mut read3), 0).await.expect("read ns3");
        assert_eq!(read2, data2);
        assert_eq!(read3, data3);

        client2.close().await.expect("close ns2");
        client3.close().await.expect("close ns3");
        started.stop_driver().await;
    }

    // Part 2: Controller exposing 6 valid active namespaces caps cleanly at
    // `MAX_NAMESPACES_TO_BIND` (`4`).
    {
        let ctrl = FakeController::new();
        for nsid in 1..=6 {
            ctrl.add_namespace(nsid);
        }

        let (mut harness, _inspect_rx) = ctrl.make_harness(None);
        let started = harness.start_driver().await.expect("start driver with 6 namespaces");

        for nsid in 1..=4 {
            let name = format!("namespace-{nsid}");
            let client = RemoteBlockClient::new(connect_namespace_volume(&started, &name))
                .await
                .expect("bound namespace client");
            assert_eq!(client.block_size(), 512);
            client.close().await.expect("close bound client");
        }
        for skipped_nsid in [5, 6] {
            let name = format!("namespace-{skipped_nsid}");
            let proxy = connect_namespace_volume(&started, &name);
            assert!(proxy.get_info().await.is_err());
        }

        started.stop_driver().await;
    }
}

#[fuchsia::test]
async fn namespace_with_seventeen_lba_formats_binds_lbaf16() {
    let ctrl = FakeController::new();

    // `NLBAF = 16` means 17 supported LBA formats (`LBAF0..=LBAF16`). Per NVM Command Set 1.0c
    // Figure 97, `FLBAS` bits `6:5` carry bits `5:4` of the 6-bit format index (`0b01 << 5` selects
    // `LBAF16`).
    ctrl.add_namespace_with_config(
        1,
        FakeNamespaceConfig {
            block_count: 512,
            block_size_log2: 9,
            metadata_bytes: 0,
            nlbaf: 16,
            flbas: 0b01 << 5,
            extra_lba_formats: vec![(16, LbaFormat::from_parts(12, 0, 1))],
        },
    );

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver with LBAF16");

    let client = RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
        .await
        .expect("client namespace-1");
    assert_eq!(client.block_size(), 4096);

    let payload = [0x6du8; 4096];
    client.write_at(BufferSlice::Memory(&payload), 4096).await.expect("write 4 KiB block at LBA 1");
    let mut out = [0u8; 4096];
    client
        .read_at(MutableBufferSlice::Memory(&mut out), 4096)
        .await
        .expect("read 4 KiB block at LBA 1");
    assert_eq!(out, payload);
    client.close().await.expect("close");

    let controller = get_controller(&started).await;
    assert_data_tree!(controller.inspector(), root: {
        nvme: contains {
            "namespace-1": contains {
                active_lba_format_index: 16i64,
                block_size_bytes: 4096i64,
                lba_format_0_block_size_bytes: 512i64,
                lba_format_16_block_size_bytes: 4096i64,
                lba_format_16_relative_performance: 1i64,
                lba_format_16_metadata_size_bytes: 0i64,
            }
        }
    });

    started.stop_driver().await;
}

#[fuchsia::test]
async fn io_pushback() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);

    let (cid_tx, mut cid_rx) = mpsc::unbounded::<u16>();
    ctrl.add_async_io_command(IoCommandOpcode::Read, move |_ctrl, sub| {
        let _: Result<(), mpsc::TrySendError<u16>> = cid_tx.unbounded_send(sub.cid());
    });

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    let block_proxy = connect_namespace_volume(&started, "namespace-1");
    let (session, session_server) = create_proxy::<fblock::SessionMarker>();
    block_proxy.open_session(session_server).expect("open_session");

    let fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> =
        session.get_fifo().await.expect("fidl").expect("get_fifo").into();
    let vmo = Vmo::create(system_get_page_size() as u64).expect("create vmo");
    let vmo_id = session
        .attach_vmo(vmo.duplicate_handle(Rights::SAME_RIGHTS).expect("dup vmo"))
        .await
        .expect("fidl")
        .expect("attach_vmo");

    // First saturate all 255 usable hardware SQ 1 slots across the 4-page 256-entry submission ring
    // one by one, awaiting `FIFO_WRITABLE` and each hardware submission's CID on `cid_rx` so the
    // 16-entry kernel Zircon FIFO never overflows prematurely.
    let mut num_requests = 0usize;
    let mut pending_cids = Vec::with_capacity(255);
    for _ in 0..255 {
        OnSignals::new(&fifo, Signals::FIFO_WRITABLE).await.expect("fifo writable");
        let req = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Read.into_primitive(),
                ..Default::default()
            },
            reqid: num_requests as u32,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 0,
            dev_offset: 0,
            ..Default::default()
        };
        assert_eq!(fifo.write(&[req]).expect("write SQ 1 saturation req").get(), 1);
        num_requests += 1;
        let cid = cid_rx.next().await.expect("hardware CID for SQ 1 slot");
        pending_cids.push(cid);
    }

    // Write the 256th request (parking the session thread inside `IoProcessor::submit_io` on
    // `Condvar::wait`) and keep writing until the 16-entry kernel FIFO applies backpressure with
    // `Status::SHOULD_WAIT`.
    loop {
        let req = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Read.into_primitive(),
                ..Default::default()
            },
            reqid: num_requests as u32,
            vmoid: vmo_id.id,
            length: 1,
            vmo_offset: 0,
            dev_offset: 0,
            ..Default::default()
        };
        match fifo.write(&[req]) {
            Ok(n) if n.get() == 1 => num_requests += 1,
            Ok(_) => unreachable!(),
            Err(Status::SHOULD_WAIT) => break,
            Err(other) => panic!("Unexpected FIFO write error: {other}"),
        }
    }
    assert!(num_requests > 255);

    // Complete all queued and incoming hardware CIDs asynchronously on a local Scope task.
    let scope = Scope::new_with_name("io-pushback-completer");
    let ctrl_bg = Arc::clone(&ctrl);
    let completer_task = scope.compute(async move {
        for cid in pending_cids {
            let mut cqe = Completion::default();
            cqe.set_command_id(cid)
                .set_sq_id(1)
                .set_status_code_type(StatusCodeType::Generic)
                .set_status_code(GenericStatus::Success as u8);
            ctrl_bg.submit_completion(cqe, true);
        }
        while let Some(cid) = cid_rx.next().await {
            let mut cqe = Completion::default();
            cqe.set_command_id(cid)
                .set_sq_id(1)
                .set_status_code_type(StatusCodeType::Generic)
                .set_status_code(GenericStatus::Success as u8);
            ctrl_bg.submit_completion(cqe, true);
        }
    });

    // Drain responses as needed until the FIFO becomes writable again (response-queue backpressure
    // pauses reading new requests once `MAX_REQUESTS` responses are queued), then submit one more
    // request.
    let extra_req = BlockFifoRequest {
        command: BlockFifoCommand {
            opcode: fblock::BlockOpcode::Read.into_primitive(),
            ..Default::default()
        },
        reqid: 9999,
        vmoid: vmo_id.id,
        length: 1,
        vmo_offset: 0,
        dev_offset: 0,
        ..Default::default()
    };
    let mut resp = [BlockFifoResponse::default()];
    loop {
        match fifo.write(&[extra_req]) {
            Ok(n) => {
                assert_eq!(n.get(), 1);
                num_requests += 1;
                break;
            }
            Err(Status::SHOULD_WAIT) => {
                let signals =
                    OnSignals::new(&fifo, Signals::FIFO_WRITABLE | Signals::FIFO_READABLE)
                        .await
                        .expect("fifo writable or readable");
                if signals.contains(Signals::FIFO_READABLE)
                    && !signals.contains(Signals::FIFO_WRITABLE)
                {
                    let count = fifo.read(&mut resp).expect("fifo read").get();
                    assert_eq!(count, 1);
                    assert_eq!(zx_ok(resp[0].status), Ok(()));
                    num_requests -= 1;
                }
            }
            Err(other) => panic!("Unexpected FIFO write error for extra req: {other}"),
        }
    }

    let mut saw_extra_req = false;
    while num_requests > 0 {
        OnSignals::new(&fifo, Signals::FIFO_READABLE).await.expect("fifo readable");
        let count = fifo.read(&mut resp).expect("fifo read").get();
        assert_eq!(count, 1);
        assert_eq!(zx_ok(resp[0].status), Ok(()));
        if resp[0].reqid == extra_req.reqid {
            saw_extra_req = true;
        }
        num_requests -= 1;
    }
    assert!(saw_extra_req, "never observed completion for extra_req");

    // Detach VMO cleanly via CloseVmo.
    let close_req = BlockFifoRequest {
        command: BlockFifoCommand {
            opcode: fblock::BlockOpcode::CloseVmo.into_primitive(),
            ..Default::default()
        },
        vmoid: vmo_id.id,
        ..Default::default()
    };
    OnSignals::new(&fifo, Signals::FIFO_WRITABLE).await.expect("fifo writable for close_vmo");
    assert_eq!(fifo.write(&[close_req]).expect("write close_vmo").get(), 1);
    OnSignals::new(&fifo, Signals::FIFO_READABLE).await.expect("close_vmo readable");
    assert_eq!(fifo.read(&mut resp).expect("read close_vmo").get(), 1);
    assert_eq!(zx_ok(resp[0].status), Ok(()));

    drop(fifo);
    drop(session);
    drop(block_proxy);

    // Restore default handler so `cid_tx` drops and `completer_task` exits cleanly.
    ctrl.add_io_command(IoCommandOpcode::Read, |_ctrl, _sub, cqe| {
        cqe.set_status_code(GenericStatus::Success as u8);
    });
    completer_task.await;
    started.stop_driver().await;
}

#[fuchsia::test]
async fn node_token() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);
    let token = Event::create();
    let token_dup = token.duplicate_handle(Rights::SAME_RIGHTS).expect("dup token");

    let (mut harness, _inspect_rx) = ctrl.make_harness(Some(token_dup));
    let started = harness.start_driver().await.expect("start driver");

    let token_proxy = connect_namespace_token(&started, "namespace-1");
    let got_token = token_proxy
        .get()
        .await
        .expect("fidl")
        .map_err(Status::err_from_raw)
        .expect("NodeToken::Get");
    assert_eq!(token.koid().unwrap(), got_token.koid().unwrap());

    drop(token_proxy);
    started.stop_driver().await;
}

#[fuchsia::test]
async fn init_failure_cleans_up_threads_and_bus_mastering() {
    let ctrl = FakeController::new();
    ctrl.add_admin_command(AdminCommandOpcode::Identify, |_ctrl, _sub, cqe| {
        cqe.set_status_code_type(StatusCodeType::Generic)
            .set_status_code(GenericStatus::InvalidField as u8);
    });

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let err = harness.start_driver().await.err().expect("start should fail");
    assert_eq!(err, Status::IO);
    assert!(!ctrl.bus_master_enabled());
    assert_eq!(ctrl.bti().info().expect("bti info").pmo_count, 0);
}

#[fuchsia::test]
async fn two_vector_msix_uses_dedicated_io_vector_and_avoids_admin_addr_reads() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    assert_eq!(ctrl.configured_irq_count(), 2);
    assert_eq!(ctrl.mapped_irq_vector(), Some(1));
    assert_eq!(ctrl.io_cq_interrupt_vector(), Some(1));
    assert_eq!(ctrl.registers().admin_queue_addr_reads(), 0);

    let controller = get_controller(&started).await;
    assert_eq!(controller.irq_mode(), InterruptMode::MsiX);
    assert_eq!(controller.io_irq_vector(), 1);

    let client = RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
        .await
        .expect("block client");
    let mut buf = [0u8; 512];
    client.read_at(MutableBufferSlice::Memory(&mut buf), 0).await.expect("read");
    client.close().await.expect("close");

    assert_data_tree!(controller.inspector(), root: {
        nvme: contains {
            interrupt_mode: 3u64,
            io_irq_vector: 1u64,
            interrupt_count: 1u64,
        }
    });

    started.stop_driver().await;
}

#[fuchsia::test]
async fn single_vector_msix_fallback_uses_vector_zero() {
    let ctrl = FakeController::new();
    ctrl.set_max_irqs(1);
    ctrl.add_namespace(1);

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    assert_eq!(ctrl.configured_irq_count(), 1);
    assert_eq!(ctrl.mapped_irq_vector(), Some(0));
    assert_eq!(ctrl.io_cq_interrupt_vector(), Some(0));
    assert_eq!(get_controller(&started).await.io_irq_vector(), 0);

    let client = RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
        .await
        .expect("block client");
    let mut buf = [0u8; 512];
    client.read_at(MutableBufferSlice::Memory(&mut buf), 0).await.expect("read");
    client.close().await.expect("close");

    started.stop_driver().await;
}

#[fuchsia::test]
async fn multi_vector_msi_falls_back_to_single_shared_vector_zero() {
    let ctrl = FakeController::new();
    ctrl.set_max_irqs(2);
    ctrl.set_supported_irq_mode(InterruptMode::Msi);
    ctrl.add_namespace(1);

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    assert_eq!(ctrl.configured_irq_count(), 1);
    assert_eq!(ctrl.mapped_irq_vector(), Some(0));
    assert_eq!(ctrl.io_cq_interrupt_vector(), Some(0));
    let controller = get_controller(&started).await;
    assert_eq!(controller.irq_mode(), InterruptMode::Msi);
    assert_eq!(controller.io_irq_vector(), 0);

    assert_data_tree!(controller.inspector(), root: {
        nvme: contains {
            interrupt_mode: 2u64,
            io_irq_vector: 0u64,
        }
    });

    let client = RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
        .await
        .expect("block client");
    let mut buf = [0u8; 512];
    client.read_at(MutableBufferSlice::Memory(&mut buf), 0).await.expect("read");
    client.close().await.expect("close");

    started.stop_driver().await;
}

#[fuchsia::test]
async fn legacy_irq_shared_vector_bringup_and_latched_pending_completion() {
    let ctrl = FakeController::new();
    ctrl.set_max_irqs(1);
    ctrl.set_supported_irq_mode(InterruptMode::Legacy);
    ctrl.add_namespace(1);

    let (sub_tx, mut sub_rx) = mpsc::unbounded::<(u16, u64, u64)>();
    ctrl.add_async_io_command(IoCommandOpcode::Read, move |_ctrl, sub| {
        let _: Result<(), mpsc::TrySendError<(u16, u64, u64)>> =
            sub_tx.unbounded_send((sub.cid(), sub.start_lba(), sub.prp1()));
    });

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver in Legacy IRQ mode");

    let controller = get_controller(&started).await;
    assert_eq!(controller.irq_mode(), InterruptMode::Legacy);
    assert_eq!(controller.io_irq_vector(), 0);
    assert_eq!(ctrl.registers().pending_irq_mask(), 0);
    assert_data_tree!(controller.inspector(), root: {
        nvme: contains {
            interrupt_mode: 1u64,
            io_irq_vector: 0u64,
        }
    });

    // Wait for the I/O interrupt thread to finish draining the single coalesced bring-up Admin
    // interrupt on shared vector 0 before clearing and recording `irq_ordering_events`.
    ctrl.registers().wait_for_mask_clears(1).await;

    // Open two independent `RemoteBlockClient` sessions so their internal `temp_vmo` mutexes do
    // not serialize the two concurrent `MutableBufferSlice::Memory` reads before reaching SQ 1.
    let client_a = Arc::new(
        RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
            .await
            .expect("block client A"),
    );
    let client_b = Arc::new(
        RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
            .await
            .expect("block client B"),
    );

    let scope = Scope::new_with_name("legacy-latched-irq-test");
    let client_a_bg = Arc::clone(&client_a);
    let read_a = scope.compute(async move {
        let mut buf = [0u8; 512];
        client_a_bg.read_at(MutableBufferSlice::Memory(&mut buf), 0).await.expect("read A");
        buf
    });
    let client_b_bg = Arc::clone(&client_b);
    let read_b = scope.compute(async move {
        let mut buf = [0u8; 512];
        client_b_bg.read_at(MutableBufferSlice::Memory(&mut buf), 512).await.expect("read B");
        buf
    });

    let first = sub_rx.next().await.expect("first read submitted");
    let second = sub_rx.next().await.expect("second read submitted");
    let ((cid_lba0, _, prp_lba0), (cid_lba1, _, prp_lba1)) =
        if first.1 == 0 { (first, second) } else { (second, first) };

    ctrl.registers().clear_irq_ordering_events();

    // When the I/O interrupt thread consumes `cid_lba0` and rings `CQ1HDBL` while `INTMS[0]` is
    // still set, immediately post `cid_lba1`'s CQE. Because vector 0 is masked, `FakeController`
    // must latch bit 0 in `pending_irq_mask` and deliver the interrupt as soon as `INTMC[0]`
    // unmasks it.
    ctrl.registers().set_on_io_cq_doorbell_once(move |ctrl_hook| {
        ctrl_hook.dma_write_prp(prp_lba1, 0, &[0xb2; 512]);
        let mut cqe_b = Completion::default();
        cqe_b
            .set_command_id(cid_lba1)
            .set_sq_id(1)
            .set_status_code_type(StatusCodeType::Generic)
            .set_status_code(GenericStatus::Success as u8);
        ctrl_hook.submit_completion(cqe_b, true);
        assert_eq!(ctrl_hook.registers().pending_irq_mask(), 1);
    });

    ctrl.dma_write_prp(prp_lba0, 0, &[0xa1; 512]);
    let mut cqe_a = Completion::default();
    cqe_a
        .set_command_id(cid_lba0)
        .set_sq_id(1)
        .set_status_code_type(StatusCodeType::Generic)
        .set_status_code(GenericStatus::Success as u8);
    ctrl.submit_completion(cqe_a, true);

    assert_eq!(read_a.await, [0xa1; 512]);
    assert_eq!(read_b.await, [0xb2; 512]);
    ctrl.registers().wait_for_mask_clears(3).await;
    assert_eq!(ctrl.registers().pending_irq_mask(), 0);
    assert_eq!(
        ctrl.registers().irq_ordering_events(),
        vec![
            IrqOrderingEvent::MaskSet(1 << 0),
            IrqOrderingEvent::IoCqDoorbell,
            IrqOrderingEvent::MaskClear(1 << 0),
            IrqOrderingEvent::MaskSet(1 << 0),
            IrqOrderingEvent::IoCqDoorbell,
            IrqOrderingEvent::MaskClear(1 << 0),
        ]
    );

    client_a.close().await.expect("close A");
    client_b.close().await.expect("close B");
    started.stop_driver().await;
}

#[fuchsia::test]
async fn init_resets_active_controller_before_enabling_bus_mastering_and_interrupts() {
    let ctrl = FakeController::new();
    ctrl.registers().set_pre_enabled_and_faulted();

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    assert!(!ctrl.irq_configured_while_controller_ready());
    assert!(!ctrl.irq_mapped_while_controller_ready());
    assert!(!ctrl.bme_enabled_while_controller_ready());
    assert!(ctrl.bus_master_enabled());
    assert!(!ctrl.registers().csts().controller_fatal_status());

    started.stop_driver().await;
}

#[fuchsia::test]
async fn non_msix_interrupt_orders_mask_set_before_doorbell_before_mask_clear() {
    let ctrl = FakeController::new();
    ctrl.set_max_irqs(2);
    ctrl.set_supported_irq_mode(InterruptMode::Msi);
    ctrl.add_namespace(1);

    ctrl.add_async_io_command(IoCommandOpcode::Read, |ctrl, sub| {
        let mut cqe = Completion::default();
        cqe.set_command_id(sub.cid())
            .set_sq_id(1)
            .set_status_code_type(StatusCodeType::Generic)
            .set_status_code(GenericStatus::Success as u8);
        ctrl.submit_completion(cqe, true);
    });

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");
    ctrl.registers().wait_for_mask_clears(1).await;
    ctrl.registers().clear_irq_ordering_events();

    let client = RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
        .await
        .expect("block client");
    let mut buf = [0u8; 512];
    client.read_at(MutableBufferSlice::Memory(&mut buf), 0).await.expect("read");
    ctrl.registers().wait_for_mask_clears(2).await;

    assert_eq!(
        ctrl.registers().irq_ordering_events(),
        vec![
            IrqOrderingEvent::MaskSet(1 << 0),
            IrqOrderingEvent::IoCqDoorbell,
            IrqOrderingEvent::MaskClear(1 << 0),
        ]
    );

    client.close().await.expect("close");
    started.stop_driver().await;
}

#[fuchsia::test]
async fn unsupported_nvm_command_set_fails_init() {
    let ctrl = FakeController::new();
    ctrl.registers().set_nvm_command_set_supported(false);

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    assert_eq!(harness.start_driver().await.err(), Some(Status::NOT_SUPPORTED));
}

#[fuchsia::test]
async fn controller_fatal_status_fails_reset_immediately() {
    let ctrl = FakeController::new();
    ctrl.registers().set_fail_enable_with_cfs(true);

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    assert_eq!(harness.start_driver().await.err(), Some(Status::IO));
    assert!(!ctrl.registers().cc().enabled());
    assert!(!ctrl.bus_master_enabled());
    assert_eq!(ctrl.configured_irq_count(), 0);
    assert_eq!(ctrl.bti().info().expect("bti info").pmo_count, 0);
}

#[fuchsia::test]
async fn admin_command_matches_cid_and_skips_invalid_completions() {
    let ctrl = FakeController::new();
    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");
    let nvme_ctrl = get_controller(&started).await;

    // Inject a CQE for an inactive CID ahead of the real CQE and verify `do_admin_command` skips
    // the unexpected completion.
    ctrl.add_async_admin_command(AdminCommandOpcode::GetFeatures, |ctrl, sub| {
        let mut stale = Completion::default();
        stale
            .set_command_id((sub.cid() + 5) % 16)
            .set_sq_id(0)
            .set_status_code_type(StatusCodeType::Generic)
            .set_status_code(GenericStatus::InvalidField as u8);
        ctrl.submit_completion(stale, true);

        let mut valid = Completion::default();
        valid
            .set_command_id(sub.cid())
            .set_sq_id(0)
            .set_volatile_write_cache_enabled(true)
            .set_status_code_type(StatusCodeType::Generic)
            .set_status_code(GenericStatus::Success as u8);
        ctrl.submit_completion(valid, true);
    });

    let cqe1 = nvme_ctrl
        .do_admin_command(Submission::get_volatile_write_cache(), None)
        .await
        .expect("admin cmd 1");
    assert!(cqe1.volatile_write_cache_enabled());

    // Leave an active admin submission in flight, then issue `do_admin_command` whose handler posts
    // a CQE for that other active CID ahead of `do_admin_command`'s own CQE.
    ctrl.add_async_admin_command(AdminCommandOpcode::GetFeatures, |_ctrl, _sub| {});
    let placeholder_cid = nvme_ctrl
        .submit_admin_for_test(Submission::get_volatile_write_cache())
        .await
        .expect("submit placeholder admin");
    assert_eq!(nvme_ctrl.admin_in_flight_count().await, 1);

    ctrl.add_async_admin_command(AdminCommandOpcode::GetFeatures, move |ctrl, sub| {
        let mut other = Completion::default();
        other
            .set_command_id(placeholder_cid)
            .set_sq_id(0)
            .set_status_code_type(StatusCodeType::Generic)
            .set_status_code(GenericStatus::InvalidField as u8);
        ctrl.submit_completion(other, true);

        let mut valid = Completion::default();
        valid
            .set_command_id(sub.cid())
            .set_sq_id(0)
            .set_volatile_write_cache_enabled(false)
            .set_status_code_type(StatusCodeType::Generic)
            .set_status_code(GenericStatus::Success as u8);
        ctrl.submit_completion(valid, true);
    });

    let cqe2 = nvme_ctrl
        .do_admin_command(Submission::get_volatile_write_cache(), None)
        .await
        .expect("admin cmd 2");
    assert!(!cqe2.volatile_write_cache_enabled());
    assert_eq!(nvme_ctrl.admin_in_flight_count().await, 0);

    // Restore default GetFeatures handler so any future admin queries see clean state.
    ctrl.add_admin_command(AdminCommandOpcode::GetFeatures, |_ctrl, _sub, cqe| {
        cqe.set_volatile_write_cache_enabled(true).set_status_code(GenericStatus::Success as u8);
    });

    started.stop_driver().await;
}

#[fuchsia::test]
async fn teardown_performs_normal_shutdown_and_cancels_submitted_in_flight_io() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);

    let (in_flight_tx, in_flight_rx) = oneshot::channel::<()>();
    let in_flight_tx = Mutex::new(Some(in_flight_tx));

    // Accept the Read into SQ 1 without ever posting a CQE (simulating a wedged I/O command that
    // does not drain within the stop drain deadline, forcing `teardown()` cancellation).
    ctrl.add_async_io_command(IoCommandOpcode::Read, move |_ctrl, _sub| {
        if let Some(tx) = in_flight_tx.lock().take() {
            let _: Result<(), ()> = tx.send(());
        }
    });

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");
    let nvme_ctrl = get_controller(&started).await;

    let client = Arc::new(
        RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
            .await
            .expect("block client"),
    );
    let scope = Scope::new_with_name("teardown-in-flight-test");
    let client_bg = Arc::clone(&client);
    let reader_task = scope.compute(async move {
        let mut buf = [0u8; 512];
        client_bg.read_at(MutableBufferSlice::Memory(&mut buf), 0).await
    });

    in_flight_rx.await.expect("read submitted to SQ 1");
    let pinned_before = ctrl.bti().info().expect("bti info").pmo_count;
    assert!(pinned_before >= 1);

    started.stop_driver().await;
    let read_result = reader_task.await;
    assert_eq!(read_result, Err(Status::PEER_CLOSED));

    // Verify `do_admin_command` rejects calls after teardown with `Status::CANCELED`.
    assert_eq!(
        nvme_ctrl.do_admin_command(Submission::get_volatile_write_cache(), None).await.err(),
        Some(Status::CANCELED)
    );

    // Because the I/O command never drained, `stop()` must skip `DeleteIo*Queue` and proceed
    // directly to `CC.SHN = Normal` -> `CC.EN = 0` -> `set_bus_mastering(false)` -> unpin.
    assert_eq!(
        ctrl.registers().shutdown_events(),
        vec![ShutdownEvent::NormalShutdownNotification, ShutdownEvent::ControllerDisabled]
    );
    assert_eq!(ctrl.bti().info().expect("bti info after teardown").pmo_count, 0);
    assert!(ctrl.registers().saw_normal_shutdown());
    assert!(!ctrl.registers().cc().enabled());
    assert!(!ctrl.registers().csts().ready());
    assert!(ctrl.bme_disabled_after_normal_shutdown());
    assert!(ctrl.bme_disabled_after_controller_disabled());
    assert!(!ctrl.bus_master_enabled());
}

#[fuchsia::test]
async fn namespace_mapper_open_session_succeeds() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    let mapper_proxy = connect_namespace_mapper(&started, "namespace-1");
    let (session_proxy, session_server) = create_proxy::<fblock::MapperSessionMarker>();
    let mapping_vmo = Vmo::create(65536).expect("create mapping vmo");

    assert_eq!(
        mapper_proxy
            .open_session(session_server, mapping_vmo, None, None)
            .await
            .expect("open_session fidl"),
        Ok(())
    );
    let (_key, _paged_vmo) = session_proxy
        .create_vmo(8192, fblock::CreateVmoOptions::empty())
        .await
        .expect("create_vmo fidl")
        .expect("create_vmo");
    assert_eq!(session_proxy.close().await.expect("close fidl"), Ok(()));
    drop(session_proxy);
    drop(mapper_proxy);

    started.stop_driver().await;
}

async fn open_test_mapper_session(
    started: &DriverUnderTest<'_, NvmeDriver>,
    instance: &str,
) -> (fblock::MapperProxy, fblock::MapperSessionProxy, SyncSender<RawMappingCommand>) {
    let mapper_proxy = connect_namespace_mapper(started, instance);
    let (session_proxy, session_server) = create_proxy::<fblock::MapperSessionMarker>();
    let mapping_vmo = Vmo::create(512 * 1024).expect("create mapping vmo");
    let mapping_vmo_dup =
        mapping_vmo.duplicate_handle(Rights::SAME_RIGHTS).expect("dup mapping vmo");
    assert_eq!(
        mapper_proxy
            .open_session(session_server, mapping_vmo_dup, None, None)
            .await
            .expect("open_session fidl"),
        Ok(())
    );
    let sender = SyncSender::<RawMappingCommand>::new(
        mapping_vmo,
        Alignment::SIZE_8B,
        PENDING_COMMANDS_CAPACITY,
    )
    .expect("SyncSender::new");
    (mapper_proxy, session_proxy, sender)
}

fn commit_mapper_extents(
    sender: &mut SyncSender<RawMappingCommand>,
    key: u64,
    stored_size: u64,
    extents_slice: &[Extent],
) {
    let extents = Extents::try_new(extents_slice, 0).expect("Extents::try_new");
    let encoded: Vec<u64> = Extents::encode_extents(&extents).collect();
    let payload_bytes = encoded.len() * size_of::<u64>();
    let mut payload = sender.reserve_payload(payload_bytes).expect("reserve_payload");
    for (mut chunk, val) in payload.data().chunks_mut(size_of::<u64>()).zip(encoded.iter().copied())
    {
        chunk.copy_from_slice(&val.to_le_bytes());
    }
    let cmd = RawMappingCommand {
        opcode: MAPPINGS_COMMAND,
        offset: payload.offset(),
        key,
        stored_size,
        uncompressed_size: stored_size,
        device_offset: 0,
        metadata_count: 0,
        extent_count: u32::try_from(encoded.len()).expect("extent_count fits"),
    };
    payload.commit(cmd).expect("commit mapping command");
}

#[fuchsia::test]
async fn stop_with_wedged_mapper_session_completes_without_deadlock() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);

    let (in_flight_tx, in_flight_rx) = oneshot::channel::<()>();
    let in_flight_tx = Mutex::new(Some(in_flight_tx));
    ctrl.add_async_io_command(IoCommandOpcode::Read, move |_ctrl, _sub| {
        if let Some(tx) = in_flight_tx.lock().take() {
            let _: Result<(), ()> = tx.send(());
        }
    });

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    let (mapper_proxy, session_proxy, mut sender) =
        open_test_mapper_session(&started, "namespace-1").await;
    let (key, paged_vmo) = session_proxy
        .create_vmo(8192, fblock::CreateVmoOptions::empty())
        .await
        .expect("create_vmo fidl")
        .expect("create_vmo");

    // Push a single `MAPPINGS_COMMAND` into `mapping_vmo` mapping `[0..8192)` to device offset 0
    // so faulting `paged_vmo` triggers an internal `Read` on hardware SQ 1 from `PagerThread`.
    commit_mapper_extents(
        &mut sender,
        key,
        8192,
        &[Extent::try_new(0..8192, Some(0)).expect("Extent::try_new")],
    );

    let fault_task = fasync::unblock(move || {
        let mut buf = [0u8; 4096];
        paged_vmo.read(&mut buf, 0)
    });

    in_flight_rx.await.expect("Mapper pager read reached SQ 1");

    // Keep `session_proxy` and `mapper_proxy` open! Polling `stop_driver` must NOT synchronously
    // drop `serve_mapper_session` / join `PagerThread` on `LocalExecutor` while the SQ 1 read is
    // wedged.
    let mut stop_fut = Box::pin(started.stop_driver());
    assert!(
        futures::poll!(&mut stop_fut).is_pending(),
        "stop_driver must park asynchronously rather than blocking LocalExecutor on PagerThread"
    );

    // Simulate surprise removal (with PCI BME disable still succeeding so DMA halts cleanly) so
    // `run_io_watchdog` aborts the wedged SQ 1 read promptly without waiting 5s.
    ctrl.set_simulate_removed(true, false);

    stop_fut.await;
    assert!(fault_task.await.is_err());
    // All 5 queue PMTs are unpinned once PCI BME disable confirms DMA halted, while the shared
    // `PinnedBufferAllocator` (quarantined immediately on surprise removal) closes its chunk-0 PMT
    // into BTI quarantine and `NvmeDriver::stop` sweeps it via `release_bti_quarantine`.
    let bti_info = ctrl.bti().info().expect("bti info");
    assert_eq!(bti_info.pmo_count, 0);
    assert_eq!(bti_info.quarantine_count, 0);
    drop(session_proxy);
    drop(mapper_proxy);
}

fn synthetic_lba_bytes(start_lba: u64, block_count: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(block_count * 512);
    for blk in 0..block_count {
        let lba = start_lba + blk as u64;
        for word in 0..(512 / 8) {
            let tag = lba.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(word as u64);
            out.extend_from_slice(&tag.to_le_bytes());
        }
    }
    out
}

#[fuchsia::test]
async fn concurrent_multi_session_fifo_io_with_lock_free_pin_and_pushback() {
    let ctrl = FakeController::new();
    ctrl.add_namespace_with_config(
        1,
        FakeNamespaceConfig { block_count: 4096, ..FakeNamespaceConfig::default() },
    );

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    // 1. Drive concurrent multi-page (`16 KiB`, 4-page PRP-list) writes and reads across 4
    //    independent block sessions to exercise lock-free `prepare_unpinned_dma`.
    let mut clients = Vec::with_capacity(4);
    for _ in 0..4 {
        clients.push(Arc::new(
            RemoteBlockClient::new(connect_namespace_volume(&started, "namespace-1"))
                .await
                .expect("block client"),
        ));
    }

    let io_scope = Scope::new_with_name("concurrent-fifo-io");
    let mut session_tasks = Vec::with_capacity(clients.len());
    for (session_idx, client) in clients.iter().enumerate() {
        let client = Arc::clone(client);
        session_tasks.push(io_scope.compute(async move {
            for round in 0..6usize {
                let start_lba = (session_idx * 512 + round * 32) as u64;
                let payload = synthetic_lba_bytes(start_lba, 32);
                client
                    .write_at(BufferSlice::Memory(&payload), start_lba * 512)
                    .await
                    .expect("concurrent multi-page write");
                let mut read_back = vec![0u8; payload.len()];
                client
                    .read_at(MutableBufferSlice::Memory(&mut read_back), start_lba * 512)
                    .await
                    .expect("concurrent multi-page read");
                assert_eq!(read_back, payload);
            }
        }));
    }
    join_all(session_tasks).await;

    // 2. Deterministically verify `SHOULD_WAIT` retry reuses the already-pinned `PreparedDma`
    //    without calling `bti.pin()` a second time.
    let (sub_tx, mut sub_rx) = mpsc::unbounded::<(u16, u64, u32, u64, u64)>();
    ctrl.add_async_io_command(IoCommandOpcode::Read, move |_ctrl, sub| {
        let _: Result<(), _> = sub_tx.unbounded_send((
            sub.cid(),
            sub.start_lba(),
            sub.nlb_block_count(),
            sub.prp1(),
            sub.prp2(),
        ));
    });

    let sat_block = connect_namespace_volume(&started, "namespace-1");
    let (sat_session, sat_server) = create_proxy::<fblock::SessionMarker>();
    sat_block.open_session(sat_server).expect("open saturation session");
    let sat_fifo: zx::Fifo<BlockFifoResponse, BlockFifoRequest> =
        sat_session.get_fifo().await.expect("fidl").expect("get_fifo").into();
    let sat_vmo = Vmo::create(system_get_page_size() as u64).expect("create sat vmo");
    let sat_vmoid = sat_session
        .attach_vmo(sat_vmo.duplicate_handle(Rights::SAME_RIGHTS).expect("dup sat vmo"))
        .await
        .expect("fidl")
        .expect("attach sat vmo");

    let mut held_cids = Vec::with_capacity(255);
    for reqid in 0..255u32 {
        OnSignals::new(&sat_fifo, Signals::FIFO_WRITABLE).await.expect("sat fifo writable");
        let req = BlockFifoRequest {
            command: BlockFifoCommand {
                opcode: fblock::BlockOpcode::Read.into_primitive(),
                ..Default::default()
            },
            reqid,
            vmoid: sat_vmoid.id,
            length: 1,
            vmo_offset: 0,
            dev_offset: u64::from(reqid),
            ..Default::default()
        };
        assert_eq!(sat_fifo.write(&[req]).expect("write sat req").get(), 1);
        let (cid, _lba, _nlb, _prp1, _prp2) = sub_rx.next().await.expect("held SQ 1 slot");
        held_cids.push(cid);
    }

    let pinned_full_sq = ctrl.bti().info().expect("bti info at full SQ").pmo_count;
    let retry_client = Arc::clone(&clients[0]);
    let retry_task = io_scope.compute(async move {
        let mut out = vec![0u8; 16384];
        retry_client
            .read_at(MutableBufferSlice::Memory(&mut out), 3000 * 512)
            .await
            .expect("SHOULD_WAIT retry read succeeds without re-pinning");
        out
    });

    // Wait until `retry_client`'s session thread has pinned its 4-page transfer outside
    // `state.lock()` while SQ 1 is saturated (`pmo_count == pinned_full_sq + 1`).
    while ctrl.bti().info().expect("bti info").pmo_count < pinned_full_sq + 1 {
        fasync::Timer::new(BootInstant::after(BootDuration::from_millis(1))).await;
    }
    assert_eq!(
        ctrl.bti().info().expect("bti info with parked waiter").pmo_count,
        pinned_full_sq + 1
    );

    // Configure a 1-entry paddr list so any 4-page `bti.pin()` attempt fails on page index 1 with
    // `ZX_ERR_OUT_OF_RANGE` (unlike `&[]`, which `FakeBti` treats as default `FAKE_BTI_PHYS_ADDR`).
    ctrl.bti().set_paddrs(&[0xdead_0000]);

    // Free one SQ 1 slot; the parked 4-page read must reuse its `PreparedDma` and submit cleanly.
    let first_cid = held_cids.remove(0);
    let mut first_cqe = Completion::default();
    first_cqe
        .set_command_id(first_cid)
        .set_sq_id(1)
        .set_status_code_type(StatusCodeType::Generic)
        .set_status_code(GenericStatus::Success as u8);
    ctrl.submit_completion(first_cqe, true);

    let (retry_cid, retry_lba, retry_nlb, retry_prp1, retry_prp2) =
        sub_rx.next().await.expect("retried 4-page read submitted to SQ 1");
    assert_eq!(retry_lba, 3000);
    assert_eq!(retry_nlb, 32);

    let expected_retry = synthetic_lba_bytes(3000, 32);
    ctrl.dma_write_prp(retry_prp1, retry_prp2, &expected_retry);
    let mut retry_cqe = Completion::default();
    retry_cqe
        .set_command_id(retry_cid)
        .set_sq_id(1)
        .set_status_code_type(StatusCodeType::Generic)
        .set_status_code(GenericStatus::Success as u8);
    ctrl.submit_completion(retry_cqe, true);
    assert_eq!(retry_task.await, expected_retry);

    for cid in held_cids {
        let mut cqe = Completion::default();
        cqe.set_command_id(cid)
            .set_sq_id(1)
            .set_status_code_type(StatusCodeType::Generic)
            .set_status_code(GenericStatus::Success as u8);
        ctrl.submit_completion(cqe, true);
    }
    let mut resp = [BlockFifoResponse::default()];
    for _ in 0..255 {
        OnSignals::new(&sat_fifo, Signals::FIFO_READABLE).await.expect("sat fifo readable");
        assert_eq!(sat_fifo.read(&mut resp).expect("read sat resp").get(), 1);
        assert_eq!(zx_ok(resp[0].status), Ok(()));
    }

    drop(sat_fifo);
    assert_eq!(sat_session.close().await.expect("sat close fidl"), Ok(()));
    drop(sat_session);
    drop(sat_block);

    for client in clients {
        client.close().await.expect("close client");
    }

    started.stop_driver().await;
    assert_eq!(ctrl.bti().info().expect("bti info after stop").pmo_count, 0);
}

#[fuchsia::test]
async fn mapper_pager_reads_use_pre_pinned_buffers_without_per_io_bti_pin_churn() {
    let ctrl = FakeController::new();
    ctrl.add_namespace_with_config(
        1,
        FakeNamespaceConfig { block_count: 4096, ..FakeNamespaceConfig::default() },
    );

    let observed_read_pmos: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let observed_bg = Arc::clone(&observed_read_pmos);
    ctrl.add_io_command(IoCommandOpcode::Read, move |ctrl, sub, cqe| {
        let active_pmos = ctrl.bti().info().expect("bti info during active SQ 1 read").pmo_count;
        observed_bg.lock().push(active_pmos);

        let nlb = usize::try_from(sub.nlb_block_count()).expect("nlb fits");
        let payload = synthetic_lba_bytes(sub.start_lba(), nlb);
        ctrl.dma_write_prp(sub.prp1(), sub.prp2(), &payload);
        cqe.set_status_code(GenericStatus::Success as u8);
    });

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");
    let baseline_pmos = ctrl.bti().info().expect("baseline bti info").pmo_count;

    let (mapper_proxy, session_proxy, mut sender) =
        open_test_mapper_session(&started, "namespace-1").await;

    // 1. First page-in across a 64 KiB extent (four 16 KiB 4-page PRP-list reads across
    //    non-adjacent `FakeBti` pages) uses chunk 0 (`1 MiB`) pinned once at allocator creation.
    let (key1, paged_vmo1) = session_proxy
        .create_vmo(65536, fblock::CreateVmoOptions::empty())
        .await
        .expect("create_vmo fidl")
        .expect("create_vmo 1");
    commit_mapper_extents(
        &mut sender,
        key1,
        65536,
        &[Extent::try_new(0..65536, Some(16 * 512)).expect("extent 1")],
    );

    let read1 = fasync::unblock(move || {
        let mut buf = vec![0u8; 65536];
        paged_vmo1.read(&mut buf, 0).expect("paged_vmo1 read");
        buf
    })
    .await;
    assert_eq!(read1, synthetic_lba_bytes(16, 128));

    let steady_pmos = ctrl.bti().info().expect("steady bti info").pmo_count;
    assert_eq!(steady_pmos, baseline_pmos + 1);
    {
        let recorded = observed_read_pmos.lock();
        assert!(!recorded.is_empty());
        assert!(recorded.iter().all(|&count| count == steady_pmos));
    }

    // 2. Subsequent page-ins across discontiguous multi-extent VMOs and sparse holes keep
    //    `pmo_count` completely constant both during active SQ 1 DMA and across reads.
    observed_read_pmos.lock().clear();

    let (key2, paged_vmo2) = session_proxy
        .create_vmo(32768, fblock::CreateVmoOptions::empty())
        .await
        .expect("create_vmo fidl")
        .expect("create_vmo 2");
    commit_mapper_extents(
        &mut sender,
        key2,
        32768,
        &[
            Extent::try_new(0..16384, Some(200 * 512)).expect("extent 2a"),
            Extent::try_new(16384..32768, Some(504 * 512)).expect("extent 2b"),
        ],
    );

    let (key3, paged_vmo3) = session_proxy
        .create_vmo(49152, fblock::CreateVmoOptions::empty())
        .await
        .expect("create_vmo fidl")
        .expect("create_vmo 3");
    commit_mapper_extents(
        &mut sender,
        key3,
        49152,
        &[
            Extent::try_new(0..16384, Some(800 * 512)).expect("extent 3a"),
            Extent::try_new(16384..32768, None).expect("sparse hole 3b"),
            Extent::try_new(32768..49152, Some(904 * 512)).expect("extent 3c"),
        ],
    );

    let read2 = fasync::unblock(move || {
        let mut buf = vec![0u8; 32768];
        paged_vmo2.read(&mut buf, 0).expect("paged_vmo2 read");
        buf
    })
    .await;
    let mut expected2 = synthetic_lba_bytes(200, 32);
    expected2.extend_from_slice(&synthetic_lba_bytes(504, 32));
    assert_eq!(read2, expected2);
    assert_eq!(ctrl.bti().info().expect("bti info after read2").pmo_count, steady_pmos);

    let read3 = fasync::unblock(move || {
        let mut buf = vec![0u8; 49152];
        paged_vmo3.read(&mut buf, 0).expect("paged_vmo3 read");
        buf
    })
    .await;
    let mut expected3 = synthetic_lba_bytes(800, 32);
    expected3.extend(std::iter::repeat_n(0u8, 16384));
    expected3.extend_from_slice(&synthetic_lba_bytes(904, 32));
    assert_eq!(read3, expected3);
    assert_eq!(ctrl.bti().info().expect("bti info after read3").pmo_count, steady_pmos);

    {
        let recorded = observed_read_pmos.lock();
        assert!(!recorded.is_empty());
        assert!(recorded.iter().all(|&count| count == steady_pmos));
    }

    assert_eq!(session_proxy.close().await.expect("close fidl"), Ok(()));
    drop(session_proxy);
    drop(mapper_proxy);

    started.stop_driver().await;
    let bti_info = ctrl.bti().info().expect("bti info after stop");
    assert_eq!(bti_info.pmo_count, 0);
    assert_eq!(bti_info.quarantine_count, 0);
}

#[fuchsia::test]
async fn surprise_removal_with_failed_bme_disable_quarantines_mapper_pinned_buffers() {
    let ctrl = FakeController::new();
    ctrl.add_namespace(1);

    let (in_flight_tx, in_flight_rx) = oneshot::channel::<u64>();
    let in_flight_tx = Mutex::new(Some(in_flight_tx));
    ctrl.add_async_io_command(IoCommandOpcode::Read, move |_ctrl, sub| {
        if let Some(tx) = in_flight_tx.lock().take() {
            let _: Result<(), u64> = tx.send(sub.prp1());
        }
    });

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");

    let (mapper_proxy, session_proxy, mut sender) =
        open_test_mapper_session(&started, "namespace-1").await;
    let (key, paged_vmo) = session_proxy
        .create_vmo(8192, fblock::CreateVmoOptions::empty())
        .await
        .expect("create_vmo fidl")
        .expect("create_vmo");
    commit_mapper_extents(
        &mut sender,
        key,
        8192,
        &[Extent::try_new(0..8192, Some(0)).expect("extent")],
    );

    let fault_task = fasync::unblock(move || {
        let mut buf = [0u8; 4096];
        paged_vmo.read(&mut buf, 0)
    });

    let prp1 = in_flight_rx.await.expect("Mapper pager read reached SQ 1");
    let pinned_before = ctrl.bti().info().expect("bti info before removal").pmo_count;
    assert!(pinned_before >= 6);
    assert!(ctrl.bti().get_pinned_vmo().find_phys(prp1 as usize).is_some());

    // Simulate PCIe surprise removal with failed `set_bus_mastering(false)` so
    // `dma_halted == false`.
    ctrl.set_simulate_removed(true, true);

    started.stop_driver().await;
    assert!(fault_task.await.is_err());
    drop(session_proxy);
    drop(mapper_proxy);

    assert!(ctrl.registers().shutdown_events().is_empty());
    let bti_info = ctrl.bti().info().expect("bti info after removal");
    assert_eq!(bti_info.pmo_count, pinned_before);
    assert_eq!(bti_info.quarantine_count, pinned_before);
    assert!(
        ctrl.bti().get_pinned_vmo().find_phys(prp1 as usize).is_some(),
        "PinnedBufferAllocator PMT backing wedged Mapper read must remain quarantined"
    );
}

#[fuchsia::test]
async fn teardown_sweeps_quarantined_allocator_pmts_when_dma_halt_later_succeeds() {
    let ctrl = FakeController::new();
    ctrl.add_namespace_with_config(
        1,
        FakeNamespaceConfig { block_count: 1024, ..FakeNamespaceConfig::default() },
    );

    let (mut harness, _inspect_rx) = ctrl.make_harness(None);
    let started = harness.start_driver().await.expect("start driver");
    let nvme_ctrl = get_controller(&started).await;

    // Simulate a `Mapper` buffer allocated on `io_processor` inside `service_scope` whose shared
    // allocator gets quarantined during an earlier `!dma_halted` fault and only drops after
    // `stop_controller` has completed with `dma_halted == true`.
    let held_buf =
        nvme_ctrl.io_processor().allocate_mapper_buffer(4096).expect("allocate mapper buffer");
    nvme_ctrl.io_processor().quarantine_mapper_allocator();

    // Stop the controller cleanly (`dma_halted == true`), then drop `held_buf` (putting chunk 0's
    // PMT into BTI quarantine after `stop_controller`'s initial sweep), and verify
    // `NvmeDriver::stop` sweeps the newly quarantined PMT after `service_scope` teardown.
    nvme_ctrl.stop_controller(true).await;
    let info_after_ctrl_stop = ctrl.bti().info().expect("bti info after stop_controller");
    assert_eq!(info_after_ctrl_stop.pmo_count, 1);
    assert_eq!(info_after_ctrl_stop.quarantine_count, 0);

    drop(held_buf);
    let info_before_final_sweep = ctrl.bti().info().expect("bti info before final sweep");
    assert_eq!(info_before_final_sweep.pmo_count, 1);
    assert_eq!(info_before_final_sweep.quarantine_count, 1);

    started.stop_driver().await;
    let info_after_driver_stop = ctrl.bti().info().expect("bti info after stop_driver");
    assert_eq!(info_after_driver_stop.pmo_count, 0);
    assert_eq!(info_after_driver_stop.quarantine_count, 0);
}
