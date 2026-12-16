// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::iio_file::{
    build_battery_power_supply_directory, build_bms_power_supply_directory, build_iio0_directory,
    build_iio3_directory, build_usb_power_supply_directory,
};
use super::qbg_battery_file::create_battery_profile_device;
use super::qbg_file::create_qbg_device;
use super::utils::ReadWriteBytesFile;
use anyhow::Context as _;
use fidl_fuchsia_hardware_qcom_hvdcpopti as fhvdcpopti;
use starnix_core::device::DeviceMode;
use starnix_core::device::kobject::{Class, Device, DeviceMetadata};
use starnix_core::device::service_watcher::{ServiceBindingScope, ServiceWatcher};
use starnix_core::fs::sysfs::build_device_directory;
use starnix_core::task::{CurrentTask, Kernel};
use starnix_core::vfs::NamespaceNode;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::mode;
use starnix_uapi::open_flags::OpenFlags;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub fn hvdcp_opti_init(kernel: &Kernel) {
    let qbg_class = kernel.device_registry.objects.class_with_dir("qbg".into(), |dir| {
        dir.entry("qbg_context", ReadWriteBytesFile::new_node(), mode!(IFREG, 0o666));
    });
    let bound = Arc::new(AtomicBool::new(false));
    ServiceWatcher::register(
        kernel,
        fhvdcpopti::ServiceMarker,
        move |current_task, service_proxy, scope| {
            if bound.load(Ordering::Acquire) {
                return Err(anyhow::anyhow!("hvdcp_opti devices already bound"));
            }
            register_hvdcp_opti_devices(current_task, &qbg_class, service_proxy, scope)?;
            bound.store(true, Ordering::Release);
            let bound_for_disconnect = bound.clone();
            scope.on_disconnect(move |_| {
                bound_for_disconnect.store(false, Ordering::Release);
            });
            Ok(())
        },
    );
}

fn register_hvdcp_opti_devices(
    current_task: &CurrentTask,
    qbg_class: &Class,
    service_proxy: Arc<fhvdcpopti::ServiceProxy>,
    scope: &mut ServiceBindingScope,
) -> Result<(), anyhow::Error> {
    let proxy = Arc::new(
        service_proxy
            .connect_to_iio_sync()
            .context("could not connect to hvdcp_opti IIO protocol")?,
    );

    let kernel = current_task.kernel();
    let registry = &kernel.device_registry;
    let objects = &registry.objects;
    let qbg_battery_class = objects.get_or_create_class("qbg_battery".into());
    let soc = objects.soc_device();
    let platform_bus = objects.platform_bus();
    let spmi_bus = objects.get_or_create_bus("spmi".into());
    let iio = objects.get_or_create_bus("iio".into());
    let power_supply = objects.power_supply_class();

    let mut register =
        |res: Result<Device, Errno>| res.map(|device| scope.add_scoped_device(device));

    let spmi = register(registry.add_bus_device(
        "1c40000.qcom,spmi".into(),
        Some(soc),
        platform_bus.clone(),
        build_device_directory,
    ))?;
    let spmi_0 = register(registry.add_bus_device(
        "spmi-0".into(),
        Some(spmi),
        spmi_bus.clone(),
        build_device_directory,
    ))?;
    let spmi_0_00 = register(registry.add_bus_device(
        "0-00".into(),
        Some(spmi_0),
        spmi_bus,
        build_device_directory,
    ))?;
    let smblite = register(registry.add_bus_device(
        "1c40000.qcom,spmi:qcom,pm5100@0:qcom,qpnp-smblite".into(),
        Some(spmi_0_00.clone()),
        platform_bus.clone(),
        build_device_directory,
    ))?;
    let qbg = register(registry.add_bus_device(
        "1c40000.qcom,spmi:qcom,pm5100@0:qpnp,qbg@4f00".into(),
        Some(spmi_0_00),
        platform_bus,
        build_device_directory,
    ))?;

    // /sys/bus/iio/devices/iio:device{0,3}
    register(registry.add_bus_device(
        "iio:device0".into(),
        Some(smblite.clone()),
        iio.clone(),
        |device, dir| build_iio0_directory(device, &proxy, dir),
    ))?;

    register(registry.add_bus_device(
        "iio:device3".into(),
        Some(qbg.clone()),
        iio,
        |device, dir| build_iio3_directory(device, &proxy, dir),
    ))?;

    // /sys/class/power_supply/usb
    register(registry.add_numberless_device(
        "usb".into(),
        Some(smblite.clone()),
        power_supply.clone(),
        |device, dir| build_usb_power_supply_directory(device, &proxy, dir),
    ))?;

    // /sys/class/power_supply/battery
    register(registry.add_numberless_device(
        "battery".into(),
        Some(smblite),
        power_supply.clone(),
        |device, dir| build_battery_power_supply_directory(device, &proxy, dir),
    ))?;

    // /sys/class/power_supply/bms
    register(registry.add_numberless_device(
        "bms".into(),
        Some(qbg),
        power_supply,
        build_bms_power_supply_directory,
    ))?;

    // Register /dev/qbg and /dev/qbg_battery after the bus, IIO, and power_supply sysfs nodes exist,
    // because the userspace hvdcp_opti daemon waits on /dev/qbg and immediately accesses those
    // sysfs paths.
    // /dev/qbg
    let qbg_service = service_proxy.clone();
    register(registry.add_device(
        kernel,
        "qbg".into(),
        DeviceMetadata::new("qbg".into(), DeviceId::new(484, 0), DeviceMode::Char),
        qbg_class.clone(),
        move |_current_task: &CurrentTask,
              _id: DeviceId,
              _node: &NamespaceNode,
              _flags: OpenFlags| create_qbg_device(&qbg_service),
    ))?;

    // /dev/qbg_battery
    let battery_service = service_proxy;
    register(registry.add_device(
        kernel,
        "qbg_battery".into(),
        DeviceMetadata::new("qbg_battery".into(), DeviceId::new(485, 0), DeviceMode::Char),
        qbg_battery_class,
        move |_current_task: &CurrentTask,
              _id: DeviceId,
              _node: &NamespaceNode,
              _flags: OpenFlags| create_battery_profile_device(&battery_service),
    ))?;

    scope.monitor_channel(proxy);
    Ok(())
}

#[cfg(test)]
#[allow(clippy::disallowed_types)]
mod tests {
    use super::*;
    use fidl::endpoints::{MemberOpener, ServiceProxy as _};
    use fuchsia_async as fasync;
    use futures::StreamExt as _;
    use futures::channel::mpsc;
    use starnix_core::device::kobject::{Device, UEventAction, UEventContext};
    use starnix_core::device::mem::DevNull;
    use starnix_core::device::{DeviceListenerKey, simple_device_ops};
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_sync::Mutex;
    use starnix_uapi::error;
    use vfs::directory::helper::DirectlyMutable as _;
    use vfs::directory::immutable::Simple;

    struct NoopMemberOpener;

    impl MemberOpener for NoopMemberOpener {
        fn open_member(&self, _member: &str, _server_end: zx::Channel) -> Result<(), fidl::Error> {
            Ok(())
        }

        fn instance_name(&self) -> &str {
            "default"
        }
    }

    #[::fuchsia::test]
    async fn register_hvdcp_opti_devices_registers_sysfs_before_dev_nodes() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let qbg_class = kernel.device_registry.objects.class_with_dir("qbg".into(), |dir| {
                dir.entry("qbg_context", ReadWriteBytesFile::new_node(), mode!(IFREG, 0o666));
            });
            let events = Arc::new(Mutex::new(Vec::new()));
            let listener_events = events.clone();
            let key = kernel.device_registry.register_listener(
                move |action: UEventAction, device: Device, _context: UEventContext| {
                    listener_events.lock().push((action, device.path_from_depth(0)));
                },
            );

            let service_proxy =
                Arc::new(fhvdcpopti::ServiceProxy::from_member_opener(Box::new(NoopMemberOpener)));
            let mut scope = ServiceBindingScope::default();
            register_hvdcp_opti_devices(current_task, &qbg_class, service_proxy, &mut scope)
                .expect("register_hvdcp_opti_devices");

            kernel.device_registry.unregister_listener(&key);

            assert_eq!(
                std::mem::take(&mut *events.lock()),
                vec![
                    (UEventAction::Add, "devices/platform/soc/1c40000.qcom,spmi".into()),
                    (UEventAction::Add, "devices/platform/soc/1c40000.qcom,spmi/spmi-0".into()),
                    (
                        UEventAction::Add,
                        "devices/platform/soc/1c40000.qcom,spmi/spmi-0/0-00".into(),
                    ),
                    (
                        UEventAction::Add,
                        "devices/platform/soc/1c40000.qcom,spmi/spmi-0/0-00/1c40000.qcom,spmi:qcom,pm5100@0:qcom,qpnp-smblite".into(),
                    ),
                    (
                        UEventAction::Add,
                        "devices/platform/soc/1c40000.qcom,spmi/spmi-0/0-00/1c40000.qcom,spmi:qcom,pm5100@0:qpnp,qbg@4f00".into(),
                    ),
                    (
                        UEventAction::Add,
                        "devices/platform/soc/1c40000.qcom,spmi/spmi-0/0-00/1c40000.qcom,spmi:qcom,pm5100@0:qcom,qpnp-smblite/iio:device0".into(),
                    ),
                    (
                        UEventAction::Add,
                        "devices/platform/soc/1c40000.qcom,spmi/spmi-0/0-00/1c40000.qcom,spmi:qcom,pm5100@0:qpnp,qbg@4f00/iio:device3".into(),
                    ),
                    (
                        UEventAction::Add,
                        "devices/platform/soc/1c40000.qcom,spmi/spmi-0/0-00/1c40000.qcom,spmi:qcom,pm5100@0:qcom,qpnp-smblite/power_supply/usb".into(),
                    ),
                    (
                        UEventAction::Add,
                        "devices/platform/soc/1c40000.qcom,spmi/spmi-0/0-00/1c40000.qcom,spmi:qcom,pm5100@0:qcom,qpnp-smblite/power_supply/battery".into(),
                    ),
                    (
                        UEventAction::Add,
                        "devices/platform/soc/1c40000.qcom,spmi/spmi-0/0-00/1c40000.qcom,spmi:qcom,pm5100@0:qpnp,qbg@4f00/power_supply/bms".into(),
                    ),
                    (UEventAction::Add, "devices/virtual/qbg/qbg".into()),
                    (UEventAction::Add, "devices/virtual/qbg_battery/qbg_battery".into()),
                ]
            );
        })
        .await;
    }

    fn add_hvdcp_opti_instance(dir: &Simple, name: &str) -> mpsc::UnboundedReceiver<zx::Channel> {
        let (tx, rx) = mpsc::unbounded();
        let instance_dir = vfs::pseudo_directory! {
            "iio" => vfs::service::endpoint(move |_scope, server_end| {
                let _ = tx.unbounded_send(server_end.into_zx_channel());
            }),
        };
        dir.add_entry_may_overwrite(name, instance_dir, /* overwrite = */ true)
            .expect("add hvdcp_opti service instance");
        rx
    }

    fn watch_spmi_removals(kernel: &Kernel) -> (DeviceListenerKey, mpsc::UnboundedReceiver<()>) {
        let (tx, rx) = mpsc::unbounded();
        let key = kernel.device_registry.register_listener(
            move |action: UEventAction, device: Device, _context: UEventContext| {
                if action == UEventAction::Remove
                    && device.path_from_depth(0) == "devices/platform/soc/1c40000.qcom,spmi"
                {
                    let _ = tx.unbounded_send(());
                }
            },
        );
        (key, rx)
    }

    #[::fuchsia::test]
    async fn hvdcp_opti_service_watcher_rebinds_after_disconnect() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = vfs::directory::immutable::simple();
            ServiceWatcher::watch_dir_for_testing(kernel, fhvdcpopti::ServiceMarker, dir.clone());

            let (listener_key, mut spmi_removed_rx) = watch_spmi_removals(kernel);
            hvdcp_opti_init(kernel);

            // Trailing observer provides deterministic dispatch/teardown barriers.
            let (observer_tx, mut observer_rx) = mpsc::unbounded();
            ServiceWatcher::register(
                kernel,
                fhvdcpopti::ServiceMarker,
                move |_current_task, instance, scope| {
                    let name = instance.instance_name().to_string();
                    let _ = observer_tx.unbounded_send(format!("bind:{name}"));
                    if name == "extra" {
                        let disconnect_tx = observer_tx.clone();
                        scope.on_disconnect(move |_| {
                            let _ = disconnect_tx.unbounded_send("disconnect:extra".to_string());
                        });
                    }
                    Ok(())
                },
            );

            let registry = &kernel.device_registry;
            let spmi_path = "devices/platform/soc/1c40000.qcom,spmi";
            let qbg_devt = DeviceId::new(484, 0);

            let mut first_channels = add_hvdcp_opti_instance(&dir, "first");
            let first_channel = first_channels.next().await.expect("first iio connected");
            assert_eq!(observer_rx.next().await.as_deref(), Some("bind:first"));
            assert!(registry.objects.root.lookup(spmi_path.into()).is_some());
            assert!(registry.get_device(qbg_devt, DeviceMode::Char).is_ok());

            // A coexisting duplicate instance is rejected by `bound` before connecting its `iio`
            // channel and leaves the active first binding intact.
            let mut extra_channels = add_hvdcp_opti_instance(&dir, "extra");
            assert_eq!(observer_rx.next().await.as_deref(), Some("bind:extra"));
            assert!(extra_channels.try_recv().is_err());
            dir.remove_entry("extra", /* must_be_directory = */ false)
                .expect("remove extra hvdcp_opti instance");
            assert_eq!(observer_rx.next().await.as_deref(), Some("disconnect:extra"));
            assert!(registry.objects.root.lookup(spmi_path.into()).is_some());
            assert!(registry.get_device(qbg_devt, DeviceMode::Char).is_ok());

            // Closing the active `iio` channel tears down all scoped devices and clears the
            // singleton guard so a replacement instance can bind cleanly.
            drop(first_channel);
            spmi_removed_rx.next().await.expect("spmi removed on peer close");
            assert!(registry.objects.root.lookup(spmi_path.into()).is_none());
            assert_eq!(registry.get_device(qbg_devt, DeviceMode::Char).map(|_| ()), error!(ENODEV));

            let mut restarted_channels = add_hvdcp_opti_instance(&dir, "restarted");
            let _restarted_channel =
                restarted_channels.next().await.expect("restarted iio connected");
            assert_eq!(observer_rx.next().await.as_deref(), Some("bind:restarted"));
            assert!(extra_channels.try_recv().is_err());
            assert!(registry.objects.root.lookup(spmi_path.into()).is_some());
            assert!(registry.get_device(qbg_devt, DeviceMode::Char).is_ok());

            dir.remove_entry("restarted", /* must_be_directory = */ false)
                .expect("remove restarted hvdcp_opti instance");
            spmi_removed_rx.next().await.expect("spmi removed on dir remove");
            assert!(registry.objects.root.lookup(spmi_path.into()).is_none());
            assert_eq!(registry.get_device(qbg_devt, DeviceMode::Char).map(|_| ()), error!(ENODEV));
            registry.unregister_listener(&listener_key);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn hvdcp_opti_service_watcher_rolls_back_partial_registration() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let dir = vfs::directory::immutable::simple();
            ServiceWatcher::watch_dir_for_testing(kernel, fhvdcpopti::ServiceMarker, dir.clone());

            let (listener_key, mut spmi_removed_rx) = watch_spmi_removals(kernel);
            hvdcp_opti_init(kernel);

            let registry = &kernel.device_registry;
            let spmi_path = "devices/platform/soc/1c40000.qcom,spmi";
            let qbg_devt = DeviceId::new(484, 0);
            let blocker_class = registry.objects.class_with_dir("qbg_blocker".into(), |_| {});
            let blocker = registry
                .add_device(
                    kernel,
                    "qbg_battery_blocker".into(),
                    DeviceMetadata::new(
                        "qbg_battery_blocker".into(),
                        DeviceId::new(485, 0),
                        DeviceMode::Char,
                    ),
                    blocker_class,
                    simple_device_ops::<DevNull>,
                )
                .expect("register colliding char device");

            // Failing on `/dev/qbg_battery` (485:0) must roll back all preceding devices in reverse
            // order, close the `iio` channel, and leave `bound` false.
            let mut failing_channels = add_hvdcp_opti_instance(&dir, "failing");
            let failing_channel = failing_channels.next().await.expect("failing iio opened");
            spmi_removed_rx.next().await.expect("spmi rolled back on partial registration error");
            fasync::OnSignals::new(&failing_channel, zx::Signals::CHANNEL_PEER_CLOSED)
                .await
                .expect("failing iio channel closed on rollback");
            assert!(registry.objects.root.lookup(spmi_path.into()).is_none());
            assert_eq!(registry.get_device(qbg_devt, DeviceMode::Char).map(|_| ()), error!(ENODEV));

            // Removing the colliding device lets a subsequent instance bind cleanly.
            registry.remove_device_with_kernel(kernel, blocker);
            let mut healthy_channels = add_hvdcp_opti_instance(&dir, "healthy");
            let _healthy_channel = healthy_channels.next().await.expect("healthy iio connected");
            assert!(registry.objects.root.lookup(spmi_path.into()).is_some());
            assert!(registry.get_device(qbg_devt, DeviceMode::Char).is_ok());

            dir.remove_entry("healthy", /* must_be_directory = */ false)
                .expect("remove healthy hvdcp_opti instance");
            spmi_removed_rx.next().await.expect("spmi removed on dir remove");
            registry.unregister_listener(&listener_key);
        })
        .await;
    }
}
