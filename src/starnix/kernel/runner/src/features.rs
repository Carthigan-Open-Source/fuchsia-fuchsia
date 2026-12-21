// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::ContainerStartInfo;
use anyhow::{Error, anyhow};
use starnix_container_structured_config::Config as ContainerStructuredConfig;
use starnix_core::fs::tmpfs::register_selinux_test_suite_ramfs;
use starnix_core::mm::MlockPinFlavor;
use starnix_core::task::{Kernel, KernelFeatures, OomWatermarksMb, SystemLimits};
use starnix_features::{Feature, FeatureAndArgs};
use starnix_modules::{Framebuffer, ModuleRegistry, Modules};
use starnix_uapi::error;
use starnix_uapi::errors::Errno;
use std::sync::Arc;

/// A collection of parsed features, and their arguments.
#[derive(Default, Debug)]
pub struct Features {
    /// Features that must be available to the kernel after initialization.
    pub kernel: KernelFeatures,

    /// SELinux configuration.
    pub selinux: SELinuxFeature,

    /// Limits value passed to the kernel during the initialization.
    pub system_limits: SystemLimits,

    /// Include the /container directory in the root file system.
    pub container: bool,

    /// Include the /test_data directory in the root file system.
    pub test_data: bool,

    /// Include the /custom_artifacts directory in the root file system.
    pub custom_artifacts: bool,

    /// Whether to provide android with a serial number.
    pub android_serialno: bool,

    /// Whether to allow the root filesystem to be read/write.
    pub rootfs_rw: bool,

    pub enable_utc_time_adjustment: bool,

    /// Whether to add android bootreason to kernel cmdline.
    pub android_bootreason: bool,

    pub additional_mounts: Option<Vec<String>>,

    /// Whether to initialize unified tracing with a Fuchsia trace observer.
    pub unified_tracing: bool,
}

#[derive(Default, Debug, PartialEq)]
pub struct SELinuxFeature {
    /// True if SELinux should be enabled in the container.
    pub enabled: bool,

    /// Optional set of options to pass to the SELinux module.
    pub options: String,
}

impl Features {
    pub fn record_inspect(&self, parent_node: &fuchsia_inspect::Node) {
        parent_node.record_child("features", |inspect_node| match self {
            Features {
                kernel:
                    KernelFeatures {
                        bpf_v2,
                        devtmpfs,
                        enable_suid,
                        io_uring,
                        error_on_failed_reboot,
                        default_uid,
                        default_seclabel,
                        selinux_test_suite,
                        default_ns_mount_options,
                        mlock_always_onfault,
                        mlock_pin_flavor,
                        crash_report_throttling,
                        wifi,
                        cached_zx_map_info_bytes,
                        dirent_cache_size,
                        fake_ion,
                        remotevol_in_process,
                        log_sysfs_lookup_misses,
                        oom_watermarks_mb,
                        stop_last_on_shutdown,
                        enable_visual_debugging,
                        initial_view_id_annotation,
                    },
                system_limits,
                selinux,
                container,
                test_data,
                custom_artifacts,
                android_serialno,
                rootfs_rw,
                enable_utc_time_adjustment,
                android_bootreason,
                additional_mounts,
                unified_tracing,
            } => {
                inspect_node.record_bool("selinux", selinux.enabled);
                inspect_node.record_bool("unified_tracing", *unified_tracing);
                inspect_node.record_string(
                    "initial_view_id_annotation",
                    initial_view_id_annotation.as_str(),
                );
                inspect_node.record_bool("container", *container);
                inspect_node.record_bool("test_data", *test_data);
                inspect_node.record_bool("custom_artifacts", *custom_artifacts);
                inspect_node.record_bool("android_serialno", *android_serialno);
                inspect_node.record_bool("rootfs_rw", *rootfs_rw);
                inspect_node.record_bool("android_bootreason", *android_bootreason);
                inspect_node.record_string("ping_group_range", {
                    let range = system_limits.socket.icmp_ping_gids.lock();
                    std::format!("{},{}", range.start, range.end - 1)
                });

                inspect_node.record_child("kernel", |kernel_node| {
                    kernel_node.record_bool("bpf_v2", *bpf_v2);
                    kernel_node.record_bool("devtmpfs", *devtmpfs);
                    kernel_node.record_bool("enable_suid", *enable_suid);
                    kernel_node.record_bool("io_uring", *io_uring);
                    kernel_node.record_bool("error_on_failed_reboot", *error_on_failed_reboot);
                    kernel_node.record_bool("enable_visual_debugging", *enable_visual_debugging);
                    kernel_node.record_int("default_uid", (*default_uid).into());
                    kernel_node.record_string(
                        "default_seclabel",
                        default_seclabel.as_deref().unwrap_or_default(),
                    );
                    kernel_node.record_bool("selinux_test_suite", *selinux_test_suite);
                    kernel_node.record_bool("crash_report_throttling", *crash_report_throttling);
                    kernel_node
                        .record_uint("cached_zx_map_info_bytes", *cached_zx_map_info_bytes as u64);
                    kernel_node.record_bool("log_sysfs_lookup_misses", *log_sysfs_lookup_misses);
                    if let Some(OomWatermarksMb { out_of_memory_mb, critical_mb, warning_mb }) =
                        oom_watermarks_mb
                    {
                        kernel_node.record_uint("out_of_memory_mb", *out_of_memory_mb as u64);
                        kernel_node.record_uint("critical_mb", *critical_mb as u64);
                        kernel_node.record_uint("warning_mb", *warning_mb as u64);
                    }
                    inspect_node.record_string(
                        "default_ns_mount_options",
                        format!("{:?}", default_ns_mount_options),
                    );
                    inspect_node
                        .record_bool("enable_utc_time_adjustment", *enable_utc_time_adjustment);
                    inspect_node.record_bool("mlock_always_onfault", *mlock_always_onfault);
                    inspect_node
                        .record_string("mlock_pin_flavor", format!("{:?}", mlock_pin_flavor));
                    inspect_node.record_bool("wifi", *wifi);
                    inspect_node
                        .record_string("additional_mounts", format!("{:?}", additional_mounts));
                    inspect_node.record_uint("dirent_cache_size", *dirent_cache_size as u64);
                    inspect_node.record_bool("fake_ion", *fake_ion);
                    inspect_node.record_bool("remotevol_in_process", *remotevol_in_process);
                    kernel_node.record_string(
                        "stop_last_on_shutdown",
                        format!("{:?}", stop_last_on_shutdown),
                    );
                });
            }
        });
    }
}

/// Parses container features and modules from `start_info` and `kernel_extra_features` against
/// `module_registry`.
pub fn parse_features(
    start_info: &ContainerStartInfo,
    kernel_extra_features: &[String],
    module_registry: Arc<ModuleRegistry>,
) -> Result<(Features, Modules), Error> {
    let ContainerStructuredConfig {
        crash_report_throttling,
        enable_utc_time_adjustment,
        extra_features,
        cached_zx_map_info_bytes,
        mlock_always_onfault,
        mlock_pin_flavor,
        ui_visual_debugging_level,
        additional_mounts,
        dirent_cache_size,
        initial_view_id_annotation,
    } = &start_info.config;

    let mut features = Features::default();
    let mut modules = Modules::new(module_registry);

    for entry in start_info
        .program
        .features
        .iter()
        .chain(kernel_extra_features.iter())
        .chain(extra_features.iter())
    {
        let FeatureAndArgs { feature, raw_args } = FeatureAndArgs::try_parse(entry)?;
        match (feature, raw_args) {
            (Feature::AndroidSerialno, _) => features.android_serialno = true,
            (Feature::AndroidBootreason, _) => features.android_bootreason = true,
            (Feature::Container, _) => features.container = true,
            (Feature::CustomArtifacts, _) => features.custom_artifacts = true,
            (Feature::Devtmpfs, _) => features.kernel.devtmpfs = true,
            (Feature::Framebuffer | Feature::NetworkManager | Feature::WakeupTest, _) => {
                modules.enable(&feature.to_string())
            }
            (Feature::UnifiedTracing, _) => features.unified_tracing = true,
            (Feature::Bpf, Some(version)) => features.kernel.bpf_v2 = version == "v2",
            (Feature::Bpf, None) => {
                return Err(anyhow!("bpf feature must have an argument (e.g. \"bpf:v2\")"));
            }
            (Feature::EnableSuid, _) => features.kernel.enable_suid = true,
            (Feature::IoUring, _) => features.kernel.io_uring = true,
            (Feature::ErrorOnFailedReboot, _) => features.kernel.error_on_failed_reboot = true,
            (Feature::PingGroupRange, Some(arg)) => {
                let mut args = arg.split(',');
                let (min, max) = (|| {
                    let min = args.next()?.trim_ascii().parse::<u32>().ok()?;
                    let max = args.next()?.trim_ascii().parse::<u32>().ok()?.checked_add(1)?;
                    if args.next().is_some() {
                        return None;
                    }
                    Some((min, max))
                })()
                .ok_or_else(|| anyhow!("Feature format must be: ping_group_range:0,100"))?;
                *features.system_limits.socket.icmp_ping_gids.lock() = min..max;
            }
            (Feature::PingGroupRange, None) => {
                return Err(anyhow!("Feature format must be: ping_group_range:0,100"));
            }
            (Feature::RootfsRw, _) => features.rootfs_rw = true,
            (Feature::Selinux, arg) => {
                features.selinux =
                    SELinuxFeature { enabled: true, options: arg.unwrap_or_default() };
            }
            (Feature::SelinuxTestSuite, _) => features.kernel.selinux_test_suite = true,
            (Feature::TestData, _) => features.test_data = true,
            (Feature::Wifi, _) => features.kernel.wifi = true,
            (Feature::AdditionalMounts, _) => {
                features.additional_mounts = Some(additional_mounts.clone())
            }
            (Feature::FakeIon, _) => features.kernel.fake_ion = true,
            (Feature::RemotevolInProcess, _) => features.kernel.remotevol_in_process = true,
            (Feature::LogSysfsLookupMisses, _) => features.kernel.log_sysfs_lookup_misses = true,
        };
    }

    for spec in &start_info.program.modules {
        modules.add_spec(spec)?;
    }

    modules.validate()?;

    if *ui_visual_debugging_level > 0 {
        features.kernel.enable_visual_debugging = true;
    }
    features.enable_utc_time_adjustment = *enable_utc_time_adjustment;

    features.kernel.default_uid = start_info.program.default_uid.0;
    features.kernel.default_seclabel = start_info.program.default_seclabel.clone();
    features.kernel.stop_last_on_shutdown =
        start_info.program.stop_last_on_shutdown.iter().map(|path| path.as_str().into()).collect();
    features.kernel.default_ns_mount_options =
        if let Some(mount_options) = &start_info.program.default_ns_mount_options {
            let options = mount_options
                .iter()
                .map(|item| {
                    let mut splitter = item.splitn(2, ":");
                    let key = splitter.next().expect("Failed to parse mount options");
                    let value = splitter.next().expect("Failed to parse mount options");
                    (key.to_string(), value.to_string())
                })
                .collect();
            Some(options)
        } else {
            None
        };

    features.kernel.mlock_always_onfault = *mlock_always_onfault;
    features.kernel.mlock_pin_flavor = MlockPinFlavor::parse(mlock_pin_flavor.as_str())?;
    features.kernel.crash_report_throttling = *crash_report_throttling;
    features.kernel.cached_zx_map_info_bytes = *cached_zx_map_info_bytes;
    features.kernel.dirent_cache_size = *dirent_cache_size;
    features.kernel.initial_view_id_annotation = initial_view_id_annotation.clone();

    Ok((features, modules))
}

/// Runs container-level kernel features enabled in `features`.
pub fn run_container_features(kernel: &Arc<Kernel>, features: &Features) -> Result<(), Error> {
    if features.unified_tracing {
        kernel.trace_event_manager.init_trace_observer(kernel);
    }
    if features.kernel.selinux_test_suite {
        register_selinux_test_suite_ramfs(kernel);
    }
    Ok(())
}

/// Runs features requested by individual components inside the container.
pub fn run_component_features(
    kernel: &Kernel,
    entries: &Vec<String>,
    mut incoming_dir: Option<fidl_fuchsia_io::DirectoryProxy>,
) -> Result<(), Errno> {
    for entry in entries {
        match entry.as_str() {
            "framebuffer" => {
                Framebuffer::get(kernel)?.start_server(kernel, incoming_dir.take());
            }
            feature => {
                return error!(ENOSYS, format!("Unsupported feature: {}", feature));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;
    use bstr::BString;
    use starnix_modules::{FnModule, StarnixModule};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn test_start_info(features: Vec<String>, modules: Vec<String>) -> ContainerStartInfo {
        ContainerStartInfo::new_for_test(
            features,
            modules,
            ContainerStructuredConfig {
                additional_mounts: Vec::new(),
                cached_zx_map_info_bytes: 0,
                crash_report_throttling: false,
                dirent_cache_size: 0,
                enable_utc_time_adjustment: false,
                extra_features: Vec::new(),
                initial_view_id_annotation: String::new(),
                mlock_always_onfault: false,
                mlock_pin_flavor: "noop".to_string(),
                ui_visual_debugging_level: 0,
            },
        )
    }

    fn parse_default_features(
        start_info: &ContainerStartInfo,
        kernel_extra_features: &[String],
    ) -> Result<(Features, Modules), Error> {
        parse_features(
            start_info,
            kernel_extra_features,
            Arc::new(starnix_modules::default_registry()),
        )
    }

    #[fuchsia::test]
    fn parse_program_modules() {
        let start_info = test_start_info(
            vec!["container".to_string()],
            vec![
                "ashmem".to_string(),
                "boot_notifier cpu_boost_secs=60".to_string(),
                "framebuffer aspect_ratio=9:16".to_string(),
                "magma supported_vendors=0x13B5,0x5143,0x8086".to_string(),
                "perfetto socket_path=/dev/socket/traced_consumer".to_string(),
                "soc machine=TestSoC revision=1.0".to_string(),
                "system_mode".to_string(),
                "thermal cooling=cpu,fcc=8".to_string(),
            ],
        );

        let (features, modules) =
            parse_default_features(&start_info, &[]).expect("parse_features should succeed");
        assert!(features.container);
        assert!(modules.is_enabled("ashmem"));
        assert_eq!(modules.args("ashmem"), Some(&[][..]));
        assert!(modules.is_enabled("system_mode"));
        assert_eq!(modules.args("system_mode"), Some(&[][..]));
        assert_eq!(modules.args("boot_notifier"), Some(&["cpu_boost_secs=60".to_string()][..]));
        assert_eq!(modules.args("framebuffer"), Some(&["aspect_ratio=9:16".to_string()][..]));
        assert_eq!(
            modules.args("magma"),
            Some(&["supported_vendors=0x13B5,0x5143,0x8086".to_string()][..])
        );
        assert_eq!(
            modules.args("perfetto"),
            Some(&["socket_path=/dev/socket/traced_consumer".to_string()][..])
        );
        assert_eq!(
            modules.args("soc"),
            Some(&["machine=TestSoC".to_string(), "revision=1.0".to_string()][..])
        );
        assert_eq!(modules.args("thermal"), Some(&["cooling=cpu,fcc=8".to_string()][..]));
    }

    #[fuchsia::test]
    fn parse_extra_features_modules() {
        let start_info = test_start_info(
            vec![
                "framebuffer".to_string(),
                "network_manager".to_string(),
                "wakeup_test".to_string(),
            ],
            Vec::new(),
        );

        let (_features, modules) = parse_default_features(&start_info, &[])
            .expect("extra_features modules should translate");
        assert!(modules.is_enabled("framebuffer"));
        assert!(modules.is_enabled("network_manager"));
        assert!(modules.is_enabled("wakeup_test"));
    }

    #[fuchsia::test]
    fn reject_mutually_exclusive_modules() {
        let default_info = test_start_info(Vec::new(), Vec::new());
        let (_features, default_modules) =
            parse_default_features(&default_info, &[]).expect("default modules should parse");
        assert!(!default_modules.is_enabled("battery_manager"));
        assert!(!default_modules.is_enabled("dma_heap"));
        assert!(!default_modules.is_enabled("goog_chip_info"));
        assert!(!default_modules.is_enabled("power_residency"));

        let odpm_hvdcp_conflict =
            test_start_info(Vec::new(), vec!["google_odpm".to_string(), "hvdcp_opti".to_string()]);
        assert!(parse_default_features(&odpm_hvdcp_conflict, &[]).is_err());

        let battery_hvdcp_conflict = test_start_info(
            Vec::new(),
            vec!["battery_manager".to_string(), "hvdcp_opti".to_string()],
        );
        assert!(parse_default_features(&battery_hvdcp_conflict, &[]).is_err());

        let dma_heap_fastrpc_conflict =
            test_start_info(Vec::new(), vec!["dma_heap".to_string(), "fastrpc".to_string()]);
        assert!(parse_default_features(&dma_heap_fastrpc_conflict, &[]).is_err());
    }

    #[fuchsia::test]
    fn bare_module_does_not_overwrite_module_args() {
        let start_info = test_start_info(
            vec!["framebuffer".to_string()],
            vec![
                "boot_notifier cpu_boost_secs=60".to_string(),
                "boot_notifier".to_string(),
                "framebuffer aspect_ratio=9:16".to_string(),
                "framebuffer".to_string(),
                "magma supported_vendors=0x13B5".to_string(),
                "magma".to_string(),
                "thermal cooling=cpu,fcc=8".to_string(),
                "thermal".to_string(),
            ],
        );

        let (_features, modules) =
            parse_default_features(&start_info, &[]).expect("parse_features should succeed");
        assert_eq!(modules.args("boot_notifier"), Some(&["cpu_boost_secs=60".to_string()][..]));
        assert_eq!(modules.args("framebuffer"), Some(&["aspect_ratio=9:16".to_string()][..]));
        assert_eq!(modules.args("magma"), Some(&["supported_vendors=0x13B5".to_string()][..]));
        assert_eq!(modules.args("thermal"), Some(&["cooling=cpu,fcc=8".to_string()][..]));
    }

    #[fuchsia::test]
    fn reject_empty_module_specification() {
        let start_info = test_start_info(Vec::new(), vec!["   ".to_string()]);
        assert!(parse_default_features(&start_info, &[]).is_err());
    }

    #[fuchsia::test]
    fn disable_default_and_shard_modules() {
        let start_info = test_start_info(
            vec!["framebuffer".to_string()],
            vec![
                "-zram".to_string(),
                "-gfxstream".to_string(),
                "gfxstream".to_string(),
                "ashmem".to_string(),
                "-ashmem".to_string(),
                "-framebuffer".to_string(),
            ],
        );

        let (_features, modules) =
            parse_default_features(&start_info, &[]).expect("parse_features should succeed");
        assert!(modules.is_enabled("device_mapper"));
        assert!(modules.is_enabled("hw_random"));
        assert!(modules.is_enabled("loop"));
        assert!(modules.is_enabled("rtc"));
        assert!(!modules.is_enabled("soc"));
        assert!(modules.is_enabled("tun"));
        assert!(!modules.is_enabled("zram"));
        assert_eq!(modules.args("zram"), None);
        assert!(!modules.is_enabled("gfxstream"));
        assert!(!modules.is_enabled("ashmem"));
        assert!(!modules.is_enabled("framebuffer"));
    }

    #[fuchsia::test]
    fn reject_invalid_disable_module_specifications() {
        for invalid_spec in ["-", "--foo", "-zram --extra-arg", "-unknown_module"] {
            let start_info = test_start_info(Vec::new(), vec![invalid_spec.to_string()]);
            assert!(
                parse_default_features(&start_info, &[]).is_err(),
                "expected '{invalid_spec}' to be rejected"
            );
        }
    }

    #[fuchsia::test]
    fn reject_unknown_modules_and_invalid_module_arguments() {
        for invalid_spec in [
            "unknown_module",
            "ashmem unexpected",
            "ashmem --unexpected",
            "boot_notifier cpu_boost_secs=-1",
            "boot_notifier --cpu-boost-secs=60",
            "boot_notifier cpu-boost-secs=60",
            "boot_notifier unknown_option=1",
            "boot_notifier =60",
            "framebuffer aspect_ratio=0:9",
            "framebuffer aspect_ratio=9:0",
            "framebuffer aspect_ratio=invalid",
            "magma supported_vendors=not_hex",
            "perfetto socket_path=",
            "soc machine=",
            "soc unknown=1",
            "thermal cooling=",
        ] {
            let start_info = test_start_info(Vec::new(), vec![invalid_spec.to_string()]);
            assert!(
                parse_default_features(&start_info, &[]).is_err(),
                "expected '{invalid_spec}' to be rejected"
            );
        }
    }

    #[fuchsia::test]
    async fn init_soc_module_registers_soc0_device() {
        for (soc_spec, has_optional_attrs) in [
            (
                "soc machine=StarnixSoC family=Virtual soc_id=1 revision=2.0 serial_number=1234",
                true,
            ),
            ("soc", false),
        ] {
            starnix_core::testing::spawn_kernel_and_run(async move |current_task| {
                let kernel = current_task.kernel();
                let root = &kernel.device_registry.objects.root;
                assert!(root.lookup("devices/soc0".into()).is_none());

                let start_info = test_start_info(
                    Vec::new(),
                    vec![
                        "-device_mapper".to_string(),
                        "-hw_random".to_string(),
                        "-loop".to_string(),
                        "-rtc".to_string(),
                        "-tun".to_string(),
                        "-zram".to_string(),
                        soc_spec.to_string(),
                    ],
                );
                let (_features, modules) = parse_default_features(&start_info, &[])
                    .expect("parse_features should succeed");
                modules.init_modules(kernel).expect("init_modules should succeed");

                assert!(root.lookup("bus/soc/devices/soc0".into()).is_some());
                assert!(root.lookup("devices/soc0/uevent".into()).is_some());
                assert_eq!(
                    root.lookup("devices/soc0/machine".into()).is_some(),
                    has_optional_attrs
                );
                assert_eq!(root.lookup("devices/soc0/family".into()).is_some(), has_optional_attrs);
                assert_eq!(root.lookup("devices/soc0/soc_id".into()).is_some(), has_optional_attrs);
                assert!(root.lookup("devices/soc0/revision".into()).is_some());
                assert!(root.lookup("devices/soc0/serial_number".into()).is_some());
            })
            .await;
        }
    }

    #[fuchsia::test]
    fn parse_devtmpfs_feature() {
        let mut default_info = test_start_info(Vec::new(), Vec::new());
        default_info.program.mounts.push("/dev:devtmpfs::nosuid,relatime".to_string());
        let (features, _modules) =
            parse_default_features(&default_info, &[]).expect("parse_features should succeed");
        assert!(!features.kernel.devtmpfs);

        let feature_info = test_start_info(vec!["devtmpfs".to_string()], Vec::new());
        let (features, _modules) =
            parse_default_features(&feature_info, &[]).expect("parse_features should succeed");
        assert!(features.kernel.devtmpfs);
    }

    struct CustomTestModule {
        name: &'static str,
        initialized: Arc<AtomicBool>,
        cmdline: Option<&'static str>,
    }

    impl StarnixModule for CustomTestModule {
        fn name(&self) -> &str {
            self.name
        }

        fn validate_args(&self, args: &[&str]) -> Result<(), Error> {
            for &arg in args {
                if !arg.starts_with("mode=") || arg == "mode=" {
                    bail!("invalid {} argument: {arg}", self.name);
                }
            }
            Ok(())
        }

        fn init(&self, _kernel: &Arc<Kernel>, _args: &[&str]) -> Result<(), Error> {
            self.initialized.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn extra_cmdline_params(&self, args: &[&str]) -> Result<Option<BString>, Error> {
            let Some(prefix) = self.cmdline else {
                return Ok(None);
            };
            let suffix = args.first().copied().unwrap_or("mode=default");
            Ok(Some(BString::from(format!("{prefix}.{suffix}"))))
        }
    }

    #[fuchsia::test]
    fn default_registry_default_modules() {
        const EXPECTED_DEFAULT_MODULES: &[&str] =
            &["device_mapper", "hw_random", "loop", "rtc", "tun", "zram"];
        let registry = starnix_modules::default_registry();
        let default_modules: Vec<&str> = registry.default_modules().collect();
        assert_eq!(default_modules, EXPECTED_DEFAULT_MODULES);
    }

    #[fuchsia::test]
    async fn custom_module_registration_validate_cmdline_and_init() {
        let initialized = Arc::new(AtomicBool::new(false));
        let mut registry = starnix_modules::default_registry();
        registry.register(CustomTestModule {
            name: "vendor_custom",
            initialized: Arc::clone(&initialized),
            cmdline: Some("vendor.custom"),
        });
        let registry = Arc::new(registry);

        // Invalid args must be rejected.
        let invalid = test_start_info(Vec::new(), vec!["vendor_custom bad=1".to_string()]);
        assert!(parse_features(&invalid, &[], Arc::clone(&registry)).is_err());

        // Valid args + extra cmdline params + initialization in a live Kernel.
        let mut module_specs: Vec<String> =
            registry.default_modules().map(|m| format!("-{m}")).collect();
        module_specs.push("vendor_custom mode=fast".to_string());
        let start_info = test_start_info(Vec::new(), module_specs);
        let (_features, modules) =
            parse_features(&start_info, &[], Arc::clone(&registry)).expect("custom module parses");
        assert!(modules.is_enabled("vendor_custom"));
        assert_eq!(modules.args("vendor_custom"), Some(&["mode=fast".to_string()][..]));
        assert_eq!(
            modules.extra_cmdline_params().expect("extra_cmdline_params"),
            Some(BString::from("vendor.custom.mode=fast"))
        );

        let init_flag = Arc::clone(&initialized);
        starnix_core::testing::spawn_kernel_and_run(async move |current_task| {
            assert!(!init_flag.load(Ordering::SeqCst));
            modules.init_modules(current_task.kernel()).expect("init_modules should succeed");
            assert!(init_flag.load(Ordering::SeqCst));
        })
        .await;
    }

    #[fuchsia::test]
    fn custom_registry_defaults_conflicts_validators_and_combined_cmdline() {
        let mut registry = ModuleRegistry::new();
        registry
            .register_default(FnModule::no_args("default_mod", |_kernel| Ok(())))
            .register(CustomTestModule {
                name: "alpha",
                initialized: Arc::new(AtomicBool::new(false)),
                cmdline: Some("alpha"),
            })
            .register(CustomTestModule {
                name: "beta",
                initialized: Arc::new(AtomicBool::new(false)),
                cmdline: Some("beta"),
            })
            .register(FnModule::no_args("gamma", |_kernel| Ok(())))
            .register_conflict("alpha", "gamma")
            .add_validator(|modules| {
                if modules.is_enabled("beta") && !modules.is_enabled("default_mod") {
                    bail!("beta requires default_mod");
                }
                Ok(())
            });
        let registry = Arc::new(registry);

        // Default module is enabled unless disabled with `-<name>`.
        let empty = test_start_info(Vec::new(), Vec::new());
        let (_features, modules) =
            parse_features(&empty, &[], Arc::clone(&registry)).expect("default parses");
        assert!(modules.is_enabled("default_mod"));
        assert_eq!(modules.extra_cmdline_params().expect("no cmdline"), None);

        // Multiple modules contributing cmdline params are combined in sorted module order.
        let both = test_start_info(
            Vec::new(),
            vec!["beta mode=two".to_string(), "alpha mode=one".to_string()],
        );
        let (_features, modules) =
            parse_features(&both, &[], Arc::clone(&registry)).expect("alpha and beta parse");
        assert_eq!(
            modules.extra_cmdline_params().expect("combined cmdline"),
            Some(BString::from("alpha.mode=one beta.mode=two"))
        );

        // Registered conflict rejects simultaneous activation.
        let conflict = test_start_info(Vec::new(), vec!["alpha".to_string(), "gamma".to_string()]);
        assert!(parse_features(&conflict, &[], Arc::clone(&registry)).is_err());

        // Custom cross-module validator enforces dependency invariant.
        let missing_dep =
            test_start_info(Vec::new(), vec!["-default_mod".to_string(), "beta".to_string()]);
        assert!(parse_features(&missing_dep, &[], Arc::clone(&registry)).is_err());
    }

    struct FeaturesReaderModule {
        observed: Arc<OnceLock<(bool, String)>>,
    }

    impl StarnixModule for FeaturesReaderModule {
        fn name(&self) -> &str {
            "features_reader"
        }

        fn init(&self, kernel: &Arc<Kernel>, _args: &[&str]) -> Result<(), Error> {
            self.observed
                .set((
                    kernel.features.enable_visual_debugging,
                    kernel.features.initial_view_id_annotation.clone(),
                ))
                .expect("init called once");
            Ok(())
        }
    }

    #[fuchsia::test]
    async fn kernel_features_exposes_framebuffer_config_to_modules() {
        let observed = Arc::new(OnceLock::new());
        let mut registry = ModuleRegistry::new();
        registry.register(FeaturesReaderModule { observed: Arc::clone(&observed) });
        let registry = Arc::new(registry);

        let start_info = ContainerStartInfo::new_for_test(
            Vec::new(),
            vec!["features_reader".to_string()],
            ContainerStructuredConfig {
                additional_mounts: Vec::new(),
                cached_zx_map_info_bytes: 0,
                crash_report_throttling: false,
                dirent_cache_size: 0,
                enable_utc_time_adjustment: false,
                extra_features: Vec::new(),
                initial_view_id_annotation: "test-view-id".to_string(),
                mlock_always_onfault: false,
                mlock_pin_flavor: "noop".to_string(),
                ui_visual_debugging_level: 1,
            },
        );
        let (features, modules) =
            parse_features(&start_info, &[], registry).expect("parse_features should succeed");
        assert!(features.kernel.enable_visual_debugging);
        assert_eq!(features.kernel.initial_view_id_annotation, "test-view-id");

        let observed_clone = Arc::clone(&observed);
        starnix_core::testing::spawn_kernel_with_features_and_run(
            async move |current_task| {
                let kernel = current_task.kernel();
                modules.init_modules(kernel).expect("init_modules should succeed");
                assert_eq!(observed_clone.get(), Some(&(true, "test-view-id".to_string())));
            },
            features.kernel,
        )
        .await;
    }
}
