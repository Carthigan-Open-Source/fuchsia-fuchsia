// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Increase recursion limit because LTO causes overflow.
#![recursion_limit = "256"]

mod soc;

use anyhow::{Context, Error};
use bstr::BString;
use fidl_fuchsia_ui_composition as fuicomposition;
use fidl_fuchsia_ui_input as fuiinput;
use fidl_fuchsia_ui_input3 as fuiinput3;
use fidl_fuchsia_ui_policy as fuipolicy;
use fidl_fuchsia_ui_views as fuiviews;
use starnix_consent_sync::init as consent_sync_init;
use starnix_core::bpf::fs::BpfFs;
use starnix_core::device::kobject::DeviceMetadata;
use starnix_core::device::mem::{DevRandom, mem_device_init};
use starnix_core::device::{DeviceMode, simple_device_ops};
use starnix_core::fs::devtmpfs::dev_tmp_fs;
use starnix_core::fs::fuchsia::{new_remote_fs, new_remote_vol};
use starnix_core::fs::sysfs::sys_fs;
use starnix_core::fs::tmpfs::tmp_fs;
use starnix_core::task::{Kernel, ThreadLockupDetector};
use starnix_core::vfs::fs_registry::FsRegistry;
use starnix_core::vfs::pipe::register_pipe_fs;
use starnix_core::vfs::socket::{SocketDomain, SocketDomainRegistry};
use starnix_cpu_class::register_cpu_devices;
use starnix_dma_heap::dma_heap_device_register_system;
use starnix_logging::log_error;
pub use starnix_module_registry::{FnModule, ModuleRegistry, Modules, StarnixModule};
use starnix_modules_android_usb::usb_device_init;
use starnix_modules_ashmem::ashmem_device_init;
use starnix_modules_battery_manager::battery_manager_device_init;
use starnix_modules_binderfs::BinderFs;
use starnix_modules_cgroupfs::{CgroupV1Fs, CgroupV2Fs};
use starnix_modules_debugfs::DebugFs;
use starnix_modules_device_mapper::{create_device_mapper, device_mapper_init};
pub use starnix_modules_devpts::create_main_and_replica;
use starnix_modules_devpts::{dev_pts_fs, tty_device_init};
use starnix_modules_ext4::ExtFilesystem;
use starnix_modules_f2fs::F2fsFileSystem;
use starnix_modules_fastrpc::fastrpc_device_init;
pub use starnix_modules_framebuffer::Framebuffer;
use starnix_modules_functionfs::FunctionFs;
use starnix_modules_fuse::{new_fuse_fs, new_fusectl_fs, open_fuse_device};
use starnix_modules_generic_netlink::generic_netlink_init;
use starnix_modules_goog_chip_info::goog_chip_info_device_init;
use starnix_modules_gpu::gpu_device_init;
use starnix_modules_gralloc::gralloc_device_init;
use starnix_modules_hvdcp_opti::hvdcp_opti_init;
use starnix_modules_inotify::inotify::inotify_init;
pub use starnix_modules_input::serve_input_device_registry;
use starnix_modules_input::uinput::register_uinput_device;
use starnix_modules_input::{
    EventProxyMode, StartRelaysArgs, get_or_init_direct_input_with_lid_gate, new_input_relay,
    parse_lid_touch_gate_args,
};
use starnix_modules_kgsl::kgsl_device_init;
pub use starnix_modules_layeredfs::{LayeredFsBuilder, LayeredFsMounts};
use starnix_modules_loop::{create_loop_control_device, loop_device_init};
use starnix_modules_mmcblk_stub::mmcblk_stub_device_init;
use starnix_modules_nanohub::nanohub_device_init;
use starnix_modules_nmfs::nmfs_init;
use starnix_modules_odpm::odpm_device_init;
pub use starnix_modules_overlayfs::OverlayStack;
use starnix_modules_overlayfs::new_overlay_fs;
use starnix_modules_power_residency::init_power_residency_device;
use starnix_modules_procfs::proc_fs;
use starnix_modules_pstore::PstoreFs;
pub use starnix_modules_remote_block_device::{
    RemoteBlockDeviceRegistry, remote_block_device_init,
};
pub use starnix_modules_remote_bundle::RemoteBundle;
use starnix_modules_rtc::rtc_device_init;
use starnix_modules_selinuxfs::selinux_fs;
use starnix_modules_socket_qipcrtr::new_qipcrtr_socket;
pub use starnix_modules_socket_vsock::VsockSocket;
use starnix_modules_socket_vsock::new_vsock_socket;
use starnix_modules_system_mode::init_system_mode;
use starnix_modules_touch_power_policy::TouchPowerPolicyDevice;
use starnix_modules_tracefs::TraceFs;
use starnix_modules_tun::DevTun;
use starnix_modules_usbfs::usbfs_init;
use starnix_modules_wakeup_test::register_wakeup_test_device;
use starnix_modules_zram::zram_device_init;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::Errno;
use starnix_uapi::fs_type::FileSystemTypeFlags;
use std::sync::Arc;

struct MagmaModule;

impl StarnixModule for MagmaModule {
    fn name(&self) -> &str {
        "magma"
    }

    fn validate_args(&self, args: &[&str]) -> Result<(), Error> {
        starnix_modules_magma::validate_args(args)
    }

    fn init(&self, kernel: &Arc<Kernel>, args: &[&str]) -> Result<(), Error> {
        starnix_modules_magma::module_init(kernel, args)
    }

    fn extra_cmdline_params(&self, args: &[&str]) -> Result<Option<BString>, Error> {
        Ok(Some(starnix_modules_magma::cmdline_params(args)?))
    }
}

/// Registers all public Starnix kernel modules, default-enabled module settings, and cross-module
/// conflicts into `registry`.
pub fn register_default_modules(registry: &mut ModuleRegistry) {
    registry
        .register(FnModule::no_args("android_usb", |kernel| {
            usb_device_init(kernel).context("Failed to add android usb device nodes")?;
            Ok(())
        }))
        .register(FnModule::no_args("ashmem", |kernel| {
            ashmem_device_init(kernel);
            Ok(())
        }))
        .register(FnModule::no_args("battery_manager", |kernel| {
            battery_manager_device_init(kernel)?;
            Ok(())
        }))
        .register(FnModule::with_args(
            "boot_notifier",
            starnix_modules_boot::validate_args,
            |kernel, args| starnix_modules_boot::module_init(kernel, args),
        ))
        .register(FnModule::no_args("data_collection_consent_sync", |kernel| {
            consent_sync_init(kernel);
            Ok(())
        }))
        .register_default(FnModule::no_args("device_mapper", |kernel| {
            let device_registry = &kernel.device_registry;
            device_registry.add_device(
                kernel,
                "device-mapper".into(),
                DeviceMetadata::new(
                    "mapper/control".into(),
                    DeviceId::DEVICE_MAPPER,
                    DeviceMode::Char,
                ),
                device_registry.objects.misc_class(),
                create_device_mapper,
            )?;
            device_mapper_init(kernel)?;
            Ok(())
        }))
        .register(FnModule::no_args("dma_heap", |kernel| {
            dma_heap_device_register_system(kernel)?;
            Ok(())
        }))
        .register(FnModule::no_args("fastrpc", |kernel| {
            fastrpc_device_init(kernel);
            Ok(())
        }))
        .register(FnModule::with_args(
            "framebuffer",
            validate_framebuffer_module_args,
            |kernel, args| {
                init_framebuffer_module(
                    kernel,
                    args,
                    kernel.features.enable_visual_debugging,
                    &kernel.features.initial_view_id_annotation,
                )
            },
        ))
        .register(FnModule::no_args("gfxstream", |kernel| {
            gpu_device_init(kernel);
            Ok(())
        }))
        .register(FnModule::no_args("goog_chip_info", |kernel| {
            goog_chip_info_device_init(kernel)?;
            Ok(())
        }))
        // Note: `google_odpm` and `hvdcp_opti` both statically register `iio:device0`;
        // the conflict registered below rejects enabling both simultaneously.
        .register(FnModule::no_args("google_odpm", |kernel| {
            odpm_device_init(kernel)?;
            Ok(())
        }))
        // The virtgralloc0 device allows vulkan_selector to indicate to gralloc whether
        // swiftshader or magma will be used. This is separate from the magma module because
        // the policy choice whether to use magma or swiftshader is in vulkan_selector, and it
        // can potentially choose swiftshader for testing purposes even when magma0 is present.
        // Also, it's nice to indicate swiftshader the same way regardless of whether the magma
        // module is enabled or disabled.
        .register(FnModule::no_args("gralloc", |kernel| {
            gralloc_device_init(kernel);
            Ok(())
        }))
        .register(FnModule::no_args("hvdcp_opti", |kernel| {
            hvdcp_opti_init(kernel);
            Ok(())
        }))
        .register_default(FnModule::no_args("hw_random", |kernel| {
            let device_registry = &kernel.device_registry;
            device_registry.add_device(
                kernel,
                "hw_random".into(),
                DeviceMetadata::new("hwrng".into(), DeviceId::HW_RANDOM, DeviceMode::Char),
                device_registry.objects.misc_class(),
                simple_device_ops::<DevRandom>,
            )?;
            Ok(())
        }))
        .register(FnModule::no_args("kgsl", |kernel| {
            kgsl_device_init(kernel);
            Ok(())
        }))
        .register_default(FnModule::no_args("loop", |kernel| {
            let device_registry = &kernel.device_registry;
            device_registry.add_device(
                kernel,
                "loop-control".into(),
                DeviceMetadata::new(
                    "loop-control".into(),
                    DeviceId::LOOP_CONTROL,
                    DeviceMode::Char,
                ),
                device_registry.objects.misc_class(),
                create_loop_control_device,
            )?;
            loop_device_init(kernel)?;
            Ok(())
        }))
        .register(MagmaModule)
        .register(FnModule::no_args("mmcblk_stub", |kernel| {
            mmcblk_stub_device_init(kernel).context("Failed to add stub mmcblk0 device")?;
            Ok(())
        }))
        .register(FnModule::no_args("nanohub", |kernel| {
            nanohub_device_init(kernel);
            Ok(())
        }))
        .register(FnModule::no_args("network_manager", |kernel| {
            if let Err(e) = nmfs_init(kernel) {
                log_error!("Network manager initialization failed: ({e:?})");
            }
            Ok(())
        }))
        .register(FnModule::with_args(
            "perfetto",
            starnix_modules_perfetto_consumer::validate_args,
            |kernel, args| starnix_modules_perfetto_consumer::module_init(kernel, args),
        ))
        .register(FnModule::no_args("power_residency", |kernel| {
            init_power_residency_device(kernel);
            Ok(())
        }))
        .register_default(FnModule::no_args("rtc", |kernel| {
            rtc_device_init(kernel)?;
            Ok(())
        }))
        .register(FnModule::with_args("soc", soc::validate_args, |kernel, args| {
            soc::module_init(kernel, args)
        }))
        .register(FnModule::no_args("system_mode", |kernel| {
            init_system_mode(kernel);
            Ok(())
        }))
        .register(FnModule::with_args(
            "thermal",
            starnix_modules_thermal::validate_args,
            |kernel, args| starnix_modules_thermal::module_init(kernel, args),
        ))
        .register_default(FnModule::no_args("tun", |kernel| {
            let device_registry = &kernel.device_registry;
            device_registry.add_device(
                kernel,
                "tun".into(),
                DeviceMetadata::new("tun".into(), DeviceId::TUN, DeviceMode::Char),
                device_registry.objects.misc_class(),
                simple_device_ops::<DevTun>,
            )?;
            Ok(())
        }))
        .register(FnModule::no_args("usbfs", |kernel| {
            usbfs_init(kernel).context("Failed to initialize usbfs")?;
            Ok(())
        }))
        .register(FnModule::no_args("wakeup_test", |kernel| {
            register_wakeup_test_device(kernel)?;
            Ok(())
        }))
        .register_default(FnModule::no_args("zram", |kernel| {
            zram_device_init(kernel)?;
            Ok(())
        }))
        .register_conflict("battery_manager", "hvdcp_opti")
        .register_conflict("dma_heap", "fastrpc")
        .register_conflict("google_odpm", "hvdcp_opti");
}

/// Returns a [`ModuleRegistry`] populated with all public Starnix kernel modules.
pub fn default_registry() -> ModuleRegistry {
    let mut registry = ModuleRegistry::new();
    register_default_modules(&mut registry);
    registry
}

fn validate_framebuffer_module_args(args: &[&str]) -> Result<(), Error> {
    let (_, framebuffer_args) = parse_lid_touch_gate_args(args)?;
    starnix_modules_framebuffer::validate_args(&framebuffer_args)
}

fn init_framebuffer_module(
    kernel: &Kernel,
    args: &[&str],
    enable_visual_debugging: bool,
    initial_view_id_annotation: &str,
) -> Result<(), Error> {
    let (lid_gate_config, framebuffer_args) = parse_lid_touch_gate_args(args)?;
    let framebuffer = Framebuffer::device_init(
        kernel,
        &framebuffer_args,
        enable_visual_debugging,
        initial_view_id_annotation.to_string(),
    )
    .context("initializing framebuffer")?;

    let (touch_source_client, touch_source_server) = fidl::endpoints::create_endpoints();
    let (mouse_source_client, mouse_source_server) = fidl::endpoints::create_endpoints();
    let view_bound_protocols = fuicomposition::ViewBoundProtocols {
        touch_source_v2: Some(touch_source_server),
        mouse_source_v2: Some(mouse_source_server),
        ..Default::default()
    };
    let view_identity = fuiviews::ViewIdentityOnCreation::from(
        fuchsia_scenic::ViewRefPair::new().expect("Failed to create ViewRefPair"),
    );
    let view_ref = fuchsia_scenic::duplicate_view_ref(&view_identity.view_ref)
        .expect("Failed to dup view ref.");
    let direct_input_view_ref = fuchsia_scenic::duplicate_view_ref(&view_identity.view_ref).ok();
    let keyboard =
        fuchsia_component::client::connect_to_protocol_sync::<fuiinput3::KeyboardMarker>()
            .expect("Failed to connect to keyboard");
    let registry_proxy = fuchsia_component::client::connect_to_protocol_sync::<
        fuipolicy::DeviceListenerRegistryMarker,
    >()
    .context("Failed to connect to policy device listener registry")?;
    let device_listener_registry = fuchsia_component::client::connect_to_protocol_sync::<
        fuiinput::DeviceListenerRegistryMarker,
    >()
    .context("Failed to connect to device listener registry")?;

    // `view_identity` and `view_bound_protocols` must be populated before
    // `Framebuffer::start_server` is called.
    *framebuffer.view_identity.lock() = Some(view_identity);
    *framebuffer.view_bound_protocols.lock() = Some(view_bound_protocols);

    let (display_width, display_height) = {
        let framebuffer_info = framebuffer.info.read();
        (framebuffer_info.xres as i32, framebuffer_info.yres as i32)
    };

    let (input_events_relay, input_events_relay_handle) = new_input_relay();
    let direct_input_manager =
        get_or_init_direct_input_with_lid_gate(kernel, direct_input_view_ref, lid_gate_config);
    let input_events_relay = input_events_relay.with_direct_input_manager(direct_input_manager);
    input_events_relay.start_relays(
        kernel,
        StartRelaysArgs {
            event_proxy_mode: EventProxyMode::WakeContainer,
            touch_source_client_end: touch_source_client,
            keyboard_proxy: keyboard,
            mouse_source_client_end: mouse_source_client,
            view_ref,
            registry_proxy,
            device_listener_registry: Some(device_listener_registry),
            display_width,
            display_height,
        },
    );

    register_uinput_device(kernel, input_events_relay_handle)?;

    // Channel we use to inform the relay of changes to `touch_standby`
    let (touch_standby_sender, touch_standby_receiver) =
        ThreadLockupDetector::tracked_channel::<bool>();
    let touch_policy_device = TouchPowerPolicyDevice::new(touch_standby_sender);
    touch_policy_device.clone().register(kernel);
    touch_policy_device.start_relay(kernel, touch_standby_receiver);

    framebuffer.start_server(kernel, /* incoming_dir = */ None);
    Ok(())
}

/// Initializes common devices in `Kernel`.
///
/// When `KernelFeatures::devtmpfs` is enabled, adding device nodes to `devtmpfs` dispatches work to
/// `kernel.kthreads`, so this function must be called after `kernel.kthreads` has been initialized.
pub fn init_common_devices(kernel: &Kernel) -> Result<(), Errno> {
    let registry = &kernel.device_registry;
    registry.add_device(
        kernel,
        "fuse".into(),
        DeviceMetadata::new("fuse".into(), DeviceId::FUSE, DeviceMode::Char),
        registry.objects.misc_class(),
        open_fuse_device,
    )?;
    mem_device_init(kernel)?;
    tty_device_init(kernel)?;
    register_cpu_devices(kernel);
    Ok(())
}

pub fn register_common_file_systems(kernel: &Kernel) {
    let registry = kernel.expando.get::<FsRegistry>();
    registry.register(b"binder".into(), FileSystemTypeFlags::empty(), BinderFs::new_fs);
    registry.register(b"bpf".into(), FileSystemTypeFlags::empty(), BpfFs::new_fs);
    registry.register(b"cgroup".into(), FileSystemTypeFlags::empty(), CgroupV1Fs::new_fs);
    registry.register_singleton(
        b"cgroup2".into(),
        FileSystemTypeFlags::empty(),
        CgroupV2Fs::new_fs,
    );
    // Cpusets use the generic cgroup (v1) subsystem.
    // From https://docs.kernel.org/admin-guide/cgroup-v1/cpusets.html
    registry.register(b"cpuset".into(), FileSystemTypeFlags::empty(), CgroupV1Fs::new_fs_cpuset);
    registry.register_singleton(b"debugfs".into(), FileSystemTypeFlags::empty(), DebugFs::new_fs);
    registry.register(b"devpts".into(), FileSystemTypeFlags::empty(), dev_pts_fs);
    if kernel.features.devtmpfs {
        registry.register(b"devtmpfs".into(), FileSystemTypeFlags::empty(), dev_tmp_fs);
    }
    registry.register(b"erofs".into(), FileSystemTypeFlags::empty(), starnix_modules_erofs::new_fs);
    registry.register(b"ext4".into(), FileSystemTypeFlags::REQUIRES_DEV, ExtFilesystem::new_fs);
    registry.register(b"f2fs".into(), FileSystemTypeFlags::REQUIRES_DEV, F2fsFileSystem::new_fs);
    registry.register(b"functionfs".into(), FileSystemTypeFlags::empty(), FunctionFs::new_fs);
    registry.register(b"fuse".into(), FileSystemTypeFlags::empty(), new_fuse_fs);
    registry.register(b"fusectl".into(), FileSystemTypeFlags::empty(), new_fusectl_fs);
    registry.register(b"overlay".into(), FileSystemTypeFlags::empty(), new_overlay_fs);
    register_pipe_fs(registry.as_ref());
    registry.register(b"proc".into(), FileSystemTypeFlags::empty(), proc_fs);
    registry.register_singleton(b"pstore".into(), FileSystemTypeFlags::empty(), PstoreFs::new_fs);
    registry.register(b"remotefs".into(), FileSystemTypeFlags::empty(), new_remote_fs);
    registry.register(b"remotevol".into(), FileSystemTypeFlags::empty(), new_remote_vol);
    registry.register(b"remote_bundle".into(), FileSystemTypeFlags::empty(), RemoteBundle::new_fs);
    registry.register(b"selinuxfs".into(), FileSystemTypeFlags::empty(), selinux_fs);
    registry.register(b"sysfs".into(), FileSystemTypeFlags::empty(), sys_fs);
    registry.register(b"tmpfs".into(), FileSystemTypeFlags::empty(), tmp_fs);
    registry.register_singleton(b"tracefs".into(), FileSystemTypeFlags::empty(), TraceFs::new_fs);
}

pub fn register_common_socket_domains(kernel: &Kernel) {
    let registry = kernel.expando.get::<SocketDomainRegistry>();
    registry.register(SocketDomain::Qipcrtr, new_qipcrtr_socket);
    registry.register(SocketDomain::Vsock, new_vsock_socket);
}

pub fn register_common_netlink_protocols(kernel: &Kernel) {
    generic_netlink_init(kernel);
}

pub fn register_common_syscalls(kernel: &Kernel) {
    inotify_init(kernel);
}
