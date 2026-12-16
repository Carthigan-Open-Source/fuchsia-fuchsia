// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! C bindings for wlansoftmac-rust crate.
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

use driver_diagnostics_log::PublishOptions;
use fidl_fuchsia_wlan_softmac as fidl_softmac;
use fuchsia_async::LocalExecutor;
use log::{error, info};
use std::ffi::c_void;
use std::sync::Once;
use wlan_ffi_transport::completers::Completer;
use wlan_ffi_transport::{EthernetRx, FfiEthernetRx, FfiWlanTx, WlanTx};
use wlan_mlme::device::Device;
use wlan_trace as wtrace;

use fdf::{AsAsyncDispatcherRef, DispatcherBuilder};

static LOGGER_ONCE: Once = Once::new();

/// Start and run a bridged wlansoftmac driver hosting an MLME server and an SME server.
///
/// The driver is "bridged" in the sense that it requires a bridge to a Fuchsia driver to
/// communicate with other Fuchsia drivers over the FDF transport. After the bridged
/// driver starts successfully, `run_start_completer` will be called with `start_completer`.
/// If the bridged driver does not start successfully, this function will return a
/// non-`ZX_OK` status.
///
/// This function returns `ZX_OK` only if shutdown completes successfully. A successful
/// shutdown only occurs if the bridged driver receives a
/// `fuchsia.wlan.softmac/WlanSoftmacIfcBridge.StopBridgedDriver` message and the subsequent
/// teardown of the hosted server succeeds.
///
/// In all other scenarios, e.g., failure during startup, while running, or during shutdown,
/// this function will return a non-`ZX_OK` value.
///
/// # Safety
///
/// This function is unsafe for the following reasons:
///
///   - This function cannot guarantee `run_start_completer` is thread-safe.
///   - This function cannot guarantee `start_completer` points to a valid object when
///     `run_start_completer` is called.
///   - This function cannot guarantee `run_shutdown_completer` is thread-safe.
///   - This function cannot guarantee `shutdown_completer` points to a valid object when
///     `run_shutdown_completer` is called.
///   - This function cannot guarantee `ethernet_rx` and `wlan_tx` contain valid, thread-safe
///     contexts and callbacks that remain valid at least until `run_shutdown_completer` is called.
///   - This function cannot guarantee `wlan_softmac_bridge_client_handle` is a valid handle.
///   - This function cannot guarantee `activity_governor_client_handle` is a valid handle or
///     `ZX_HANDLE_INVALID`.
///
/// By calling this function, the caller promises the following:
///
///   - `run_start_completer` is a non-null, valid, non-unwinding, thread-safe function pointer.
///   - `start_completer` points to a valid object safe to send to and access/destroy from any
///     thread at least until `run_start_completer` is called (once).
///   - `run_shutdown_completer` is a non-null, valid, non-unwinding, thread-safe function pointer.
///   - `shutdown_completer` points to a valid object safe to send to and access/destroy from any
///     thread at least until `run_shutdown_completer` is called (once).
///   - `ethernet_rx` and `wlan_tx` contain non-null, valid, non-unwinding `transfer` callbacks and
///     thread-safe `ctx` pointers valid at least until `run_shutdown_completer` is called.
///   - The `wlan_softmac_bridge_client_handle` is a valid owned channel handle.
///   - The `activity_governor_client_handle` is a valid owned channel handle or
///     `ZX_HANDLE_INVALID`.
// TODO(https://fxbug.dev/587510557): Ensure C++ `SoftmacDriver::Stop` /
// `SoftmacIfcBridge::StopBridgedDriver` waits for the bridged driver's shutdown
// (`run_shutdown_completer`) even on abnormal teardown so `ethernet_rx.ctx` and `wlan_tx.ctx`
// (`SoftmacBridge*`) cannot be freed while in use.
// SAFETY: `start_bridged_wlansoftmac` is the unique C entry point linked by `wlansoftmac` via
// `bindings.h` and does not collide with any other symbol in the driver binary.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn start_bridged_wlansoftmac(
    start_completer: *mut c_void,
    run_start_completer: unsafe extern "C" fn(
        start_completer: *mut c_void,
        status: zx::sys::zx_status_t,
    ),
    shutdown_completer: *mut c_void,
    run_shutdown_completer: unsafe extern "C" fn(
        shutdown_completer: *mut c_void,
        status: zx::sys::zx_status_t,
    ),
    ethernet_rx: FfiEthernetRx,
    wlan_tx: FfiWlanTx,
    wlan_softmac_bridge_client_handle: zx::sys::zx_handle_t,
    activity_governor_client_handle: zx::sys::zx_handle_t,
) -> zx::sys::zx_status_t {
    // The Fuchsia syslog must not be initialized from Rust more than once per process. In the case
    // of MLME, that means we can only call it once for both the client and ap modules. Ensure this
    // by using a shared `Once::call_once()`.
    LOGGER_ONCE.call_once(|| {
        if log::log_enabled!(log::Level::Info) {
            // Assuming logger is already initialized if log level is enabled.
            return;
        }
        // Initialize logging with a tag that can be used to filter for forwarding to console
        driver_diagnostics_log::initialize_sync(
            PublishOptions::default()
                .tags(&["wlan"])
                .enable_metatag(driver_diagnostics_log::Metatag::Target),
        );
    });

    // Wrap both completers and handles immediately so early returns complete and drop them once.
    // SAFETY: Per `start_bridged_wlansoftmac`'s safety contract, `run_start_completer` is a valid,
    // non-null, non-unwinding, thread-safe function pointer and `start_completer` is safe to send
    // to and access/destroy from any thread until invoked once; `Completer` invokes its `FnOnce`
    // closure at most once (via `reply` or on drop).
    let start_completer = unsafe {
        Completer::new_unchecked(move |status| {
            run_start_completer(start_completer, status);
        })
    };

    // SAFETY: Per `start_bridged_wlansoftmac`'s safety contract, `run_shutdown_completer` is a
    // valid, non-null, non-unwinding, thread-safe function pointer and `shutdown_completer` is safe
    // to send to and access/destroy from any thread until invoked once; `Completer` invokes its
    // `FnOnce` closure at most once (via `reply` or on drop).
    let shutdown_completer = unsafe {
        Completer::new_unchecked(move |status| {
            run_shutdown_completer(shutdown_completer, status);
        })
    };

    // SAFETY: Per `start_bridged_wlansoftmac`'s safety contract,
    // `wlan_softmac_bridge_client_handle` is a valid owned channel handle.
    let wlan_softmac_bridge_handle =
        unsafe { fidl::NullableHandle::from_raw(wlan_softmac_bridge_client_handle) };
    // SAFETY: Per `start_bridged_wlansoftmac`'s safety contract,
    // `activity_governor_client_handle` is either `ZX_HANDLE_INVALID` or a valid owned channel
    // handle.
    let activity_governor_handle = unsafe { zx::Handle::from_raw(activity_governor_client_handle) };

    let dispatcher = match DispatcherBuilder::new()
        .name("bridged-wlansoftmac")
        .allow_thread_blocking()
        .shutdown_observer(|_dispatcher| {
            wtrace::duration!("bridged-wlansoftmac dispatcher shutdown_handler");
            info!("Completed bridged-wlansoftmac dispatcher shutdown");
        })
        // Create a released dispatcher to defer destruction until driver
        // shutdown. The framework will shutdown the dispatcher
        // despite its release here because the framework tagged this
        // driver as the owner of the dispatcher upon creation. The
        // framework always automatically shuts down all dispatchers
        // owned by a driver during the driver's shut down.
        .create_released()
    {
        Ok(dispatcher) => dispatcher,
        Err(status) => {
            info!("Failed to create dispatcher for MLME: {}", status);
            start_completer.reply(status.into());
            shutdown_completer.reply(status.into());
            return status.into_raw();
        }
    };

    let ethernet_rx = EthernetRx::new(ethernet_rx);
    let wlan_tx = WlanTx::new(wlan_tx);

    let task = dispatcher.post_task_sync(move |status| {
        wtrace::duration!("Rust MLME dispatcher");
        if let Err(status) = Result::from(status) {
            error!("Rust MLME dispatcher failed to start: {status}");
            return;
        }

        let mut executor = LocalExecutor::default();

        let wlan_softmac_bridge_proxy = {
            let channel = fidl::Channel::from(wlan_softmac_bridge_handle);
            let channel = fidl::AsyncChannel::from_channel(channel);
            fidl_softmac::WlanSoftmacBridgeProxy::new(channel)
        };
        let device = Device::new(wlan_softmac_bridge_proxy, ethernet_rx, wlan_tx);
        let activity_governor_proxy = activity_governor_handle.map(|handle| {
            fidl_fuchsia_power_system::ActivityGovernorSynchronousProxy::new(fidl::Channel::from(
                handle,
            ))
        });
        let power_manager = std::sync::Arc::new(wlan_power_manager::DeviceSyncPowerManager::new(
            activity_governor_proxy,
        ));

        let result = executor.run_singlethreaded(wlansoftmac_rust::start_and_serve(
            start_completer,
            device,
            power_manager,
        ));
        shutdown_completer.reply(result);
    });

    zx::Status::result_into_raw(task)
}
