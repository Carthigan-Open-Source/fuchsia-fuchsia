// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::subsystems::prelude::*;
use anyhow::{Context, anyhow};
use assembly_config_capabilities::{Config, ConfigValueType};
use assembly_config_schema::board_config::SerialMode;
use assembly_config_schema::platform_settings::kernel_config::{
    KernelSerialConfig, MemoryReclamationStrategy, OOMBehavior, OOMRebootTimeout,
    PagetableEvictionPolicy, PlatformKernelConfig,
};
use assembly_constants::{BoardFeature, BootfsDestination, FileEntry, KernelArg};
use camino::Utf8Path;
use serde_json::Value;
use std::fs::File;
pub(crate) struct KernelSubsystem;

impl DefineSubsystemConfiguration<PlatformKernelConfig> for KernelSubsystem {
    fn define_configuration(
        context: &ConfigurationContext<'_>,
        kernel_config: &PlatformKernelConfig,
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
        // Include `kernel-args-forwarder` on all standalone feature set levels,
        // and on `embeddable` only when explicitly enabled so minimal
        // embeddable products (like microfuchsia) do not incur its footprint or
        // forwarded boot args unless requested.
        if kernel_config.include_args_forwarder {
            context.ensure_feature_set_level(
                &[FeatureSetLevel::Embeddable],
                "kernel.include_args_forwarder",
            )?;
            builder.platform_bundle("kernel_args_forwarder")?;
        } else if !matches!(context.feature_set_level, FeatureSetLevel::Embeddable) {
            builder.platform_bundle("kernel_args_forwarder")?;
        }

        match (&context.build_type, &kernel_config.oom.behavior) {
            (_, OOMBehavior::Reboot { timeout: OOMRebootTimeout::Normal }) => {}
            (&BuildType::Eng, OOMBehavior::Reboot { timeout: OOMRebootTimeout::Low }) => {
                builder.platform_bundle("kernel_oom_reboot_timeout_low")?
            }
            (&BuildType::Eng, OOMBehavior::JobKill) => {
                builder.platform_bundle("kernel_oom_behavior_jobkill")?
            }
            (&BuildType::Eng, OOMBehavior::Disable) => {
                builder.platform_bundle("kernel_oom_behavior_disable")?
            }
            (&BuildType::UserDebug | &BuildType::User, _) => {
                anyhow::bail!("'kernel.oom.behavior' can only be set on 'build_type=\"eng\"");
            }
        }
        if let Some(eviction_delay_ms) = kernel_config.oom.eviction_delay_ms {
            builder.kernel_arg(KernelArg::OomEvictionDelayMs(eviction_delay_ms));
        }
        if !kernel_config.oom.evict_with_min_target {
            // the default is true
            builder.kernel_arg(KernelArg::OomEvictWithMinTarget(false));
        }
        if let Some(eviction_delta_at_oom_mb) = kernel_config.oom.eviction_delta_at_oom_mb {
            builder.kernel_arg(KernelArg::OomEvictionDeltaAtOomMib(eviction_delta_at_oom_mb));
        }
        if kernel_config.oom.evict_at_warning {
            builder.kernel_arg(KernelArg::OomEvictAtWarning(true));
        }
        if kernel_config.oom.evict_continuous {
            builder.kernel_arg(KernelArg::OomEvictContinuous(true));
        }
        if let Some(outofmemory_mb) = kernel_config.oom.out_of_memory_mb {
            builder.kernel_arg(KernelArg::OomOutOfMemoryMib(outofmemory_mb));
        }
        if let Some(critical_mb) = kernel_config.oom.critical_mb {
            builder.kernel_arg(KernelArg::OomCriticalMib(critical_mb));
        }
        if let Some(warning_mb) = kernel_config.oom.warning_mb {
            builder.kernel_arg(KernelArg::OomWarningMib(warning_mb));
        }
        if let Some(imminent_oom_delta_mb) = kernel_config.oom.imminent_oom_delta_mb {
            builder.kernel_arg(KernelArg::OomImminentOomDeltaMib(imminent_oom_delta_mb));
        }
        let oom_capability = |val: Option<u32>| match val {
            Some(mb) => Config::new(ConfigValueType::Uint32, mb.into()),
            None => Config::new_void(),
        };
        builder.set_config_capability(
            "fuchsia.kernel.oom.OutOfMemoryMb",
            oom_capability(kernel_config.oom.out_of_memory_mb),
        )?;
        builder.set_config_capability(
            "fuchsia.kernel.oom.CriticalMb",
            oom_capability(kernel_config.oom.critical_mb),
        )?;
        builder.set_config_capability(
            "fuchsia.kernel.oom.WarningMb",
            oom_capability(kernel_config.oom.warning_mb),
        )?;
        builder.set_config_capability(
            "fuchsia.kernel.oom.ImminentOomDeltaMb",
            oom_capability(kernel_config.oom.imminent_oom_delta_mb),
        )?;
        if let Some(debounce_mb) = kernel_config.oom.debounce_mb {
            builder.kernel_arg(KernelArg::OomDebounceMib(debounce_mb));
        }
        if let Some(hysteresis_sec) = kernel_config.oom.hysteresis_seconds {
            builder.kernel_arg(KernelArg::OomHysteresisSeconds(hysteresis_sec));
        }
        if kernel_config.oom.experimental_expand_memory_stall {
            builder.kernel_arg(KernelArg::OomExperimentalExpandMemoryStall(true));
        }
        match kernel_config.serial {
            // The product turns the kernel's serial console off, whatever the board and build
            // type would choose, so that the kernel doesn't own the debug UART.
            KernelSerialConfig::Disabled => {
                builder.kernel_arg(KernelArg::Serial("none".to_string()))
            }
            KernelSerialConfig::Default => Self::configure_board_serial(context, builder)?,
        }

        if kernel_config.lru_memory_compression && !kernel_config.memory_compression {
            anyhow::bail!("'lru_memory_compression' can only be enabled with 'memory_compression'");
        }
        if kernel_config.memory_compression {
            builder.platform_bundle("kernel_anonymous_memory_compression")?;
        }
        if kernel_config.lru_memory_compression {
            builder.platform_bundle("kernel_anonymous_memory_compression_eager_lru")?;
        }

        // If the board supports the PMM checker, and this is an eng build-type
        // build, enable the pmm checker.
        if context.board_config.provides_feature(BoardFeature::PmmChecker)
            && context.board_config.provides_feature(BoardFeature::PmmCheckerAuto)
        {
            anyhow::bail!(
                "Board provides conflicting features of 'fuchsia::pmm_checker' and 'fuchsia::pmm_checker_auto'"
            );
        }
        if context.board_config.provides_feature(BoardFeature::PmmChecker)
            && context.build_type == &BuildType::Eng
        {
            builder.platform_bundle("kernel_pmm_checker_enabled")?;
        } else if context.board_config.provides_feature(BoardFeature::PmmCheckerAuto)
            && context.build_type == &BuildType::Eng
        {
            builder.platform_bundle("kernel_pmm_checker_enabled_auto")?;
        }

        if context.board_config.kernel.contiguous_physical_pages {
            builder.platform_bundle("kernel_contiguous_physical_pages")?;
        }

        if context.board_config.kernel.scheduler_prefer_little_cpus {
            builder.kernel_arg(KernelArg::SchedulerPreferLittleCpus(true));
        }

        if kernel_config.scheduler_enable_new_wakeup_accounting {
            builder.kernel_arg(KernelArg::SchedulerEnableNewWakeupAccounting(true));
        }

        if !context.board_config.kernel.arm64_event_stream_enable {
            builder.platform_bundle("kernel_arm64_event_stream_disable")?;
        }

        // A board configuration is shared by every build type, and this argument is not allowed
        // in user images, so a user build of a board that asks for it leaves it off.
        if context.board_config.kernel.arm64_enable_amu && context.build_type != &BuildType::User {
            builder.kernel_arg(KernelArg::Arm64EnableAmu(true));
        }

        if context.board_config.kernel.quiet_early_boot {
            anyhow::ensure!(
                context.build_type == &BuildType::Eng,
                "'quiet_early_boot' can only be enabled in 'eng' builds"
            );
            builder.kernel_arg(KernelArg::PhysVerbose(false))
        }

        match kernel_config.memory_reclamation_strategy {
            MemoryReclamationStrategy::Balanced => {
                // Use the kernel defaults.
            }
            MemoryReclamationStrategy::Eager => {
                builder.platform_bundle("kernel_page_scanner_aging_fast")?;
            }
        }

        if context.board_config.kernel.halt_on_panic {
            anyhow::ensure!(
                context.build_type == &BuildType::Eng,
                "'kernel.halt-on-panic' can only be enabled in 'eng' builds"
            );
            builder.kernel_arg(KernelArg::HaltOnPanic(true))
        }

        if let Some(fair_starvation) = &context.board_config.kernel.fair_starvation_detection {
            builder.kernel_arg(KernelArg::LockupDetectorFairStarvationThresholdMs(
                fair_starvation.threshold_ms.get(),
            ));
            if fair_starvation.raise_exception {
                builder.kernel_arg(KernelArg::LockupDetectorFairStarvationException(true));
            }
            if let Some(relief_ms) = fair_starvation.relief_ms {
                builder
                    .kernel_arg(KernelArg::LockupDetectorFairStarvationReliefMs(relief_ms.get()));
            }
            if let Some(window_ms) = fair_starvation.relief_window_ms {
                anyhow::ensure!(
                    fair_starvation.relief_ms.is_some(),
                    "'fair_starvation_detection.relief_window_ms' has no effect without \
                     'relief_ms'"
                );
                builder.kernel_arg(KernelArg::LockupDetectorFairStarvationReliefWindowMs(
                    window_ms.get(),
                ));
            }
        }

        if let Some(page_scanner) = &kernel_config.page_scanner {
            match page_scanner.page_table_eviction_policy {
                PagetableEvictionPolicy::Never => {
                    builder.platform_bundle("kernel_page_table_eviction_never")?
                }
                PagetableEvictionPolicy::OnRequest => {
                    builder.platform_bundle("kernel_page_table_eviction_on_request")?
                }
                PagetableEvictionPolicy::Always => {}
            }

            if page_scanner.disable_at_boot {
                builder.kernel_arg(KernelArg::PageScannerStartAtBoot(false));
            }

            if page_scanner.disable_eviction {
                builder.kernel_arg(KernelArg::PageScannerEnableEviction(false));
            }

            builder.kernel_arg(KernelArg::PageScannerZeroPageScanCount(
                page_scanner.zero_page_scans_per_second.clone(),
            ));
        }

        if let Some(aslr_entropy_bits) = kernel_config.aslr_entropy_bits {
            builder.kernel_arg(KernelArg::AslrEntropyBits(aslr_entropy_bits));
        }

        if kernel_config.cprng.seed_require_jitterentropy {
            builder.kernel_arg(KernelArg::CprngSeedRequireJitterEntropy(true))
        }

        if kernel_config.cprng.seed_require_cmdline {
            builder.kernel_arg(KernelArg::CprngSeedRequireCmdline(true))
        }

        if kernel_config.cprng.reseed_require_jitterentropy {
            builder.kernel_arg(KernelArg::CprngReseedRequireJitterEntropy(true))
        }

        if let Some(memory_limit_mb) = kernel_config.memory_limit_mb {
            builder.kernel_arg(KernelArg::MemoryLimitMib(memory_limit_mb));
        }

        if let Some(ktrace_bufsize) = kernel_config.ktrace.bufsize {
            builder.kernel_arg(KernelArg::KtraceBufsize(ktrace_bufsize));
        }

        if let Some(bs) = kernel_config.jitterentropy_bs {
            builder.kernel_arg(KernelArg::JitterentropyBs(bs));
        }

        if let Some(bc) = kernel_config.jitterentropy_bc {
            builder.kernel_arg(KernelArg::JitterentropyBc(bc));
        }

        if let Some(ml) = kernel_config.jitterentropy_ml {
            builder.kernel_arg(KernelArg::JitterentropyMl(ml));
        }

        if let Some(ll) = kernel_config.jitterentropy_ll {
            builder.kernel_arg(KernelArg::JitterentropyLl(ll));
        }

        if let Some(entropy_per_1000_bytes) = kernel_config.jitterentropy_entropy_per_1000_bytes {
            builder.kernel_arg(KernelArg::JitterentropyEntropyPer1000Bytes(entropy_per_1000_bytes));
        }

        if kernel_config.heap.enable_virtually_managed {
            builder.kernel_arg(KernelArg::EnableVirtualHeap(true));
        }

        if let Some(max_size_mb) = kernel_config.heap.max_size_mb {
            builder.kernel_arg(KernelArg::HeapMaxSizeMib(max_size_mb));
        }

        // Read a thread roles file as JSON5 and write it as JSON to avoid build time errors.
        let gendir = context.get_gendir().context("Getting gendir for kernel subsystem")?;
        for thread_roles_file in &context.board_config.configuration.thread_roles {
            let file = File::open(thread_roles_file).with_context(|| {
                format!("Failed to open thread roles file: {thread_roles_file}")
            })?;
            let json_value: Value = serde_json5::from_reader(&file).with_context(|| {
                format!("Thread roles file is not a json5 file: {thread_roles_file}")
            })?;
            let filename = thread_roles_file.file_name().ok_or_else(|| {
                anyhow!("Thread roles file doesn't have a filename: {}", thread_roles_file)
            })?;
            let json_filename = Utf8Path::new(filename).with_extension("profiles");
            let json_path = gendir.join(&json_filename);
            let json_file = File::create(&json_path)
                .with_context(|| format!("Failed to create new thread roles file: {json_path}"))?;
            serde_json::to_writer(json_file, &json_value).with_context(|| {
                format!("Failed to write to new thread roles file: {json_path}")
            })?;
            builder
                .bootfs()
                .file(FileEntry {
                    source: json_path,
                    destination: BootfsDestination::ThreadRoles(json_filename.to_string()),
                })
                .with_context(|| format!("Adding thread roles file: {thread_roles_file}"))?;
        }

        Ok(())
    }
}

impl KernelSubsystem {
    /// Configures the kernel's serial console from the board configuration and the build type.
    fn configure_board_serial(
        context: &ConfigurationContext<'_>,
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
        match (&context.board_config.kernel.serial_mode, &context.build_type) {
            (SerialMode::NoOutput, &BuildType::User) => {
                builder.kernel_arg(KernelArg::Serial("none".to_string()))
            }
            (SerialMode::Legacy, &BuildType::Eng) => {
                builder.platform_bundle("kernel_serial_legacy")?
            }
            (SerialMode::NoOutput, &BuildType::UserDebug | &BuildType::Eng) => {}
            (SerialMode::Legacy, &BuildType::UserDebug | &BuildType::User) => {}
        }

        if let Some(serial) = &context.board_config.kernel.serial
            && context.build_type == &BuildType::Eng
        {
            builder.kernel_arg(KernelArg::Serial(serial.to_string()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::CompletedConfiguration;
    use crate::subsystems::kernel::KernelSubsystem;
    use crate::subsystems::{ConfigurationBuilderImpl, ConfigurationContext, FeatureSetLevel};
    use assembly_config_schema::board_config::{BoardKernelConfig, FairStarvationDetectionConfig};
    use assembly_config_schema::{BoardConfig, BoardProvidedConfig, BuildType};
    use camino::Utf8PathBuf;
    use std::fs;
    use std::num::NonZeroU64;
    use tempfile::tempdir;

    fn build_with_platform_kernel_config(
        platform_kernel_config: PlatformKernelConfig,
    ) -> CompletedConfiguration {
        build_with_board_info(platform_kernel_config, Default::default())
    }

    fn build_with_board_info(
        platform_kernel_config: PlatformKernelConfig,
        board_config: BoardConfig,
    ) -> CompletedConfiguration {
        build_with_build_type(platform_kernel_config, board_config, &BuildType::Eng)
    }

    fn build_with_build_type(
        platform_kernel_config: PlatformKernelConfig,
        board_config: BoardConfig,
        build_type: &BuildType,
    ) -> CompletedConfiguration {
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type,
            board_config: &board_config,
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };
        let mut builder: ConfigurationBuilderImpl = Default::default();
        let result =
            KernelSubsystem::define_configuration(&context, &platform_kernel_config, &mut builder);
        assert!(result.is_ok());
        builder.build()
    }

    #[test]
    fn test_define_configuration() {
        let completed_config = build_with_platform_kernel_config(Default::default());
        assert!(completed_config.kernel_args.is_empty());
    }

    /// Returns the `kernel.serial` arguments, and whether the legacy serial bundle is included,
    /// for a product with `product_serial` on a board with `serial_mode` and `serial` in a
    /// `build_type` build.
    fn serial_config(
        product_serial: KernelSerialConfig,
        serial_mode: SerialMode,
        serial: Option<&str>,
        build_type: &BuildType,
    ) -> (Vec<String>, bool) {
        let board_config = BoardConfig {
            kernel: BoardKernelConfig {
                serial_mode,
                serial: serial.map(str::to_string),
                ..Default::default()
            },
            ..Default::default()
        };
        let platform_kernel_config =
            PlatformKernelConfig { serial: product_serial, ..Default::default() };
        let completed_config =
            build_with_build_type(platform_kernel_config, board_config, build_type);
        let serial_args = completed_config
            .kernel_args
            .iter()
            .filter(|arg| arg.starts_with("kernel.serial="))
            .cloned()
            .collect();
        (serial_args, completed_config.bundles.contains("kernel_serial_legacy"))
    }

    #[test]
    fn test_board_kernel_serial() {
        let none = vec!["kernel.serial=none".to_string()];
        // User builds turn serial off unless the board asks for legacy serial output.
        assert_eq!(
            serial_config(
                KernelSerialConfig::Default,
                SerialMode::NoOutput,
                None,
                &BuildType::User
            ),
            (none.clone(), false)
        );
        assert_eq!(
            serial_config(KernelSerialConfig::Default, SerialMode::Legacy, None, &BuildType::User),
            (vec![], false)
        );
        // Other build types leave the kernel's serial console on.
        assert_eq!(
            serial_config(
                KernelSerialConfig::Default,
                SerialMode::NoOutput,
                None,
                &BuildType::UserDebug
            ),
            (vec![], false)
        );
        assert_eq!(
            serial_config(KernelSerialConfig::Default, SerialMode::Legacy, None, &BuildType::Eng),
            (vec![], true)
        );
        // Eng builds use the board's `kernel.serial`, and other build types ignore it.
        assert_eq!(
            serial_config(
                KernelSerialConfig::Default,
                SerialMode::NoOutput,
                Some("none"),
                &BuildType::Eng
            ),
            (none, false)
        );
        assert_eq!(
            serial_config(
                KernelSerialConfig::Default,
                SerialMode::NoOutput,
                Some("none"),
                &BuildType::UserDebug
            ),
            (vec![], false)
        );
    }

    #[test]
    fn test_product_disables_kernel_serial() {
        // The product setting wins over the board's serial configuration on every build type, and
        // only one `kernel.serial` argument is added.
        for (serial_mode, serial, build_type) in [
            (SerialMode::NoOutput, None, &BuildType::User),
            (SerialMode::Legacy, None, &BuildType::User),
            (SerialMode::NoOutput, None, &BuildType::UserDebug),
            (SerialMode::Legacy, None, &BuildType::Eng),
            (SerialMode::NoOutput, Some("uart"), &BuildType::Eng),
        ] {
            assert_eq!(
                serial_config(KernelSerialConfig::Disabled, serial_mode, serial, build_type),
                (vec!["kernel.serial=none".to_string()], false),
                "board serial {serial:?}, build type {build_type:?}"
            );
        }
    }

    // Boards that opt in to AMU counters receive the kernel argument on eng builds.
    #[test]
    fn test_board_arm64_enable_amu_eng() {
        let board_config = BoardConfig {
            kernel: BoardKernelConfig { arm64_enable_amu: true, ..Default::default() },
            ..Default::default()
        };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };
        let mut builder = ConfigurationBuilderImpl::default();
        KernelSubsystem::define_configuration(&context, &Default::default(), &mut builder).unwrap();
        let amu_args: Vec<_> = builder
            .build()
            .kernel_args
            .into_iter()
            .filter(|arg| arg.starts_with("kernel.arm64.enable-amu"))
            .collect();
        assert_eq!(amu_args, vec!["kernel.arm64.enable-amu=true"]);
    }

    // Boards that opt in to AMU counters also receive the kernel argument on userdebug builds,
    // where the scrutiny golden allows it.
    #[test]
    fn test_board_arm64_enable_amu_userdebug() {
        let board_config = BoardConfig {
            kernel: BoardKernelConfig { arm64_enable_amu: true, ..Default::default() },
            ..Default::default()
        };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::UserDebug,
            board_config: &board_config,
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };
        let mut builder = ConfigurationBuilderImpl::default();
        KernelSubsystem::define_configuration(&context, &Default::default(), &mut builder).unwrap();
        let amu_args: Vec<_> = builder
            .build()
            .kernel_args
            .into_iter()
            .filter(|arg| arg.starts_with("kernel.arm64.enable-amu"))
            .collect();
        assert_eq!(amu_args, vec!["kernel.arm64.enable-amu=true"]);
    }

    // A board configuration is shared across build types, and `kernel.arm64.enable-amu` is not
    // permitted in user images, so user builds must omit it even when the board sets it.
    #[test]
    fn test_board_arm64_enable_amu_omitted_on_user() {
        let board_config = BoardConfig {
            kernel: BoardKernelConfig { arm64_enable_amu: true, ..Default::default() },
            ..Default::default()
        };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::User,
            board_config: &board_config,
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };
        let mut builder = ConfigurationBuilderImpl::default();
        KernelSubsystem::define_configuration(&context, &Default::default(), &mut builder).unwrap();
        let amu_args: Vec<_> = builder
            .build()
            .kernel_args
            .into_iter()
            .filter(|arg| arg.starts_with("kernel.arm64.enable-amu"))
            .collect();
        assert!(amu_args.is_empty());
    }

    // Without an explicit board opt-in, the kernel argument is left off so the kernel keeps its
    // default (off).
    #[test]
    fn test_board_arm64_enable_amu_disabled_by_default() {
        let board_config = BoardConfig {
            kernel: BoardKernelConfig { arm64_enable_amu: false, ..Default::default() },
            ..Default::default()
        };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };
        let mut builder = ConfigurationBuilderImpl::default();
        KernelSubsystem::define_configuration(&context, &Default::default(), &mut builder).unwrap();
        let amu_args: Vec<_> = builder
            .build()
            .kernel_args
            .into_iter()
            .filter(|arg| arg.starts_with("kernel.arm64.enable-amu"))
            .collect();
        assert!(amu_args.is_empty());
    }

    // A board that sets only the threshold asks for reports and nothing else. The exception and
    // relief arguments must be left off the command line, so that the kernel's defaults (no
    // exception, no relief) apply rather than values chosen by assembly.
    #[test]
    fn test_board_fair_starvation_detection_threshold_only() {
        let board_config = BoardConfig {
            kernel: BoardKernelConfig {
                fair_starvation_detection: Some(FairStarvationDetectionConfig {
                    threshold_ms: NonZeroU64::new(2000).unwrap(),
                    raise_exception: false,
                    relief_ms: None,
                    relief_window_ms: None,
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let completed_config =
            build_with_build_type(Default::default(), board_config, &BuildType::User);
        let lockup_detector_args: Vec<_> = completed_config
            .kernel_args
            .iter()
            .filter(|arg| arg.starts_with("kernel.lockup-detector."))
            .collect();
        assert_eq!(
            lockup_detector_args,
            vec!["kernel.lockup-detector.fair-starvation-threshold-ms=2000"]
        );
    }

    // Each optional setting has its own kernel argument. This is the path a board takes to turn
    // on the policy exception and relief, and it runs on a user build because the arguments
    // have to be allowed there for the check to be useful on shipping devices.
    #[test]
    fn test_board_fair_starvation_detection_all_settings() {
        let board_config = BoardConfig {
            kernel: BoardKernelConfig {
                fair_starvation_detection: Some(FairStarvationDetectionConfig {
                    threshold_ms: NonZeroU64::new(2000).unwrap(),
                    raise_exception: true,
                    relief_ms: NonZeroU64::new(3000),
                    relief_window_ms: NonZeroU64::new(5),
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let completed_config =
            build_with_build_type(Default::default(), board_config, &BuildType::User);
        let lockup_detector_args: Vec<_> = completed_config
            .kernel_args
            .iter()
            .filter(|arg| arg.starts_with("kernel.lockup-detector."))
            .collect();
        assert_eq!(
            lockup_detector_args,
            vec![
                "kernel.lockup-detector.fair-starvation-exception=true",
                "kernel.lockup-detector.fair-starvation-relief-ms=3000",
                "kernel.lockup-detector.fair-starvation-relief-window-ms=5",
                "kernel.lockup-detector.fair-starvation-threshold-ms=2000",
            ]
        );
    }

    // The kernel ignores the relief window when relief is off. A board that sets the window
    // alone has most likely left out `relief_ms` by mistake, so assembly fails instead of
    // producing an image whose configuration does nothing.
    #[test]
    fn test_board_fair_starvation_detection_relief_window_requires_relief() {
        let board_config = BoardConfig {
            kernel: BoardKernelConfig {
                fair_starvation_detection: Some(FairStarvationDetectionConfig {
                    threshold_ms: NonZeroU64::new(2000).unwrap(),
                    raise_exception: false,
                    relief_ms: None,
                    relief_window_ms: NonZeroU64::new(5),
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };
        let mut builder: ConfigurationBuilderImpl = Default::default();
        let result =
            KernelSubsystem::define_configuration(&context, &Default::default(), &mut builder);
        assert!(result.is_err());
    }

    #[test]
    fn test_define_configuration_aslr() {
        let completed_config = build_with_platform_kernel_config(PlatformKernelConfig {
            aslr_entropy_bits: Some(12),
            ..Default::default()
        });
        assert!(completed_config.kernel_args.contains("aslr.entropy_bits=12"));
    }

    #[test]
    fn test_define_configuration_no_aslr() {
        let completed_config = build_with_platform_kernel_config(Default::default());
        assert!(completed_config.kernel_args.is_empty());
    }

    #[test]
    fn test_define_memory_limit() {
        let completed_config = build_with_platform_kernel_config(PlatformKernelConfig {
            memory_limit_mb: Some(12),
            ..Default::default()
        });
        assert!(completed_config.kernel_args.contains("kernel.memory-limit-mb=12"));
    }

    #[test]
    fn test_thread_roles_valid_path() {
        let temp_dir = tempdir().unwrap();
        let roles_path =
            Utf8PathBuf::from_path_buf(temp_dir.path().join("test_file.json5")).unwrap();
        fs::write(&roles_path, "{ key: 'value', /* comment */ }").unwrap();
        let board_config: BoardConfig = BoardConfig {
            configuration: BoardProvidedConfig {
                thread_roles: vec![roles_path],
                ..Default::default()
            },
            ..Default::default()
        };
        let completed_config = build_with_board_info(Default::default(), board_config);
        assert_eq!(completed_config.bootfs.files.map.entries.len(), 1);
        let file_entry_key = BootfsDestination::ThreadRoles("test_file.profiles".to_string());
        let source_merkle_pair = completed_config
            .bootfs
            .files
            .map
            .entries
            .get(&file_entry_key)
            .expect("File not found in bootfs with the expected destination key.");
        let source_path = &source_merkle_pair.source;
        let file_content = fs::read_to_string(source_path).unwrap();
        let parsed_json: Value = serde_json::from_str(&file_content).unwrap();
        let expected_json: Value = serde_json::from_str(r#"{"key":"value"}"#).unwrap();
        assert_eq!(parsed_json, expected_json);
    }

    #[test]
    fn test_thread_roles_file_not_found() {
        let temp_dir = tempdir().unwrap();
        let roles_path =
            Utf8PathBuf::from_path_buf(temp_dir.path().join("test_file.json5")).unwrap();
        let board_config: BoardConfig = BoardConfig {
            configuration: BoardProvidedConfig {
                thread_roles: vec![roles_path.clone()],
                ..Default::default()
            },
            ..Default::default()
        };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };
        let mut builder: ConfigurationBuilderImpl = Default::default();
        let result =
            KernelSubsystem::define_configuration(&context, &Default::default(), &mut builder);
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(error_message.contains("Failed to open thread roles file"));
        assert!(error_message.contains(roles_path.as_str()));
    }

    #[test]
    fn test_thread_roles_invalid_json5() {
        let temp_dir = tempdir().unwrap();
        let roles_path = Utf8PathBuf::from_path_buf(temp_dir.path().join("invalid.json5")).unwrap();
        fs::write(&roles_path, "{ invalid json file, }").unwrap();
        let board_config: BoardConfig = BoardConfig {
            configuration: BoardProvidedConfig {
                thread_roles: vec![roles_path.clone()],
                ..Default::default()
            },
            ..Default::default()
        };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };
        let mut builder: ConfigurationBuilderImpl = Default::default();
        let result =
            KernelSubsystem::define_configuration(&context, &Default::default(), &mut builder);
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(error_message.contains("Thread roles file is not a json5 file"));
        assert!(error_message.contains(roles_path.as_str()));
    }

    #[test]
    fn test_oom_thresholds_default_void() {
        // Ensures unset OOM watermarks do not emit kernel command-line overrides (preserving
        // kernel defaults) while still providing Void capabilities so optional consumers resolve.
        let completed_config = build_with_platform_kernel_config(Default::default());
        assert!(completed_config.kernel_args.is_empty());
        assert_eq!(
            completed_config.configuration_capabilities["fuchsia.kernel.oom.OutOfMemoryMb"],
            Config::new_void()
        );
        assert_eq!(
            completed_config.configuration_capabilities["fuchsia.kernel.oom.CriticalMb"],
            Config::new_void()
        );
        assert_eq!(
            completed_config.configuration_capabilities["fuchsia.kernel.oom.WarningMb"],
            Config::new_void()
        );
        assert_eq!(
            completed_config.configuration_capabilities["fuchsia.kernel.oom.ImminentOomDeltaMb"],
            Config::new_void()
        );
    }

    #[test]
    fn test_oom_thresholds_configured() {
        use assembly_config_schema::platform_settings::kernel_config::OomConfig;

        // Ensures configured OOM watermarks stay consistent between kernel arguments and the
        // Uint32 capabilities consumed by userspace components.
        let completed_config = build_with_platform_kernel_config(PlatformKernelConfig {
            oom: OomConfig {
                out_of_memory_mb: Some(60),
                critical_mb: Some(180),
                warning_mb: Some(360),
                imminent_oom_delta_mb: Some(20),
                ..Default::default()
            },
            ..Default::default()
        });
        assert!(completed_config.kernel_args.contains("kernel.oom.outofmemory-mb=60"));
        assert!(completed_config.kernel_args.contains("kernel.oom.critical-mb=180"));
        assert!(completed_config.kernel_args.contains("kernel.oom.warning-mb=360"));
        assert!(completed_config.kernel_args.contains("kernel.oom.imminent-oom-delta-mb=20"));
        assert_eq!(
            completed_config.configuration_capabilities["fuchsia.kernel.oom.OutOfMemoryMb"],
            Config::new(ConfigValueType::Uint32, 60.into())
        );
        assert_eq!(
            completed_config.configuration_capabilities["fuchsia.kernel.oom.CriticalMb"],
            Config::new(ConfigValueType::Uint32, 180.into())
        );
        assert_eq!(
            completed_config.configuration_capabilities["fuchsia.kernel.oom.WarningMb"],
            Config::new(ConfigValueType::Uint32, 360.into())
        );
        assert_eq!(
            completed_config.configuration_capabilities["fuchsia.kernel.oom.ImminentOomDeltaMb"],
            Config::new(ConfigValueType::Uint32, 20.into())
        );
    }

    #[test]
    fn test_kernel_args_forwarder() {
        for (feature_set_level, include_args_forwarder, expected) in [
            (FeatureSetLevel::Embeddable, false, Some(false)),
            (FeatureSetLevel::Embeddable, true, Some(true)),
            (FeatureSetLevel::Bootstrap, false, Some(true)),
            (FeatureSetLevel::Bootstrap, true, None),
            (FeatureSetLevel::Utility, false, Some(true)),
            (FeatureSetLevel::Utility, true, None),
            (FeatureSetLevel::Standard, false, Some(true)),
            (FeatureSetLevel::Standard, true, None),
        ] {
            for build_type in [BuildType::User, BuildType::UserDebug, BuildType::Eng] {
                let board_config = BoardConfig::default();
                let context = ConfigurationContext {
                    feature_set_level: &feature_set_level,
                    build_type: &build_type,
                    board_config: &board_config,
                    gendir: Default::default(),
                    resource_dir: Default::default(),
                    developer_only_options: Default::default(),
                };
                let mut builder: ConfigurationBuilderImpl = Default::default();
                let result = KernelSubsystem::define_configuration(
                    &context,
                    &PlatformKernelConfig { include_args_forwarder, ..Default::default() },
                    &mut builder,
                );
                match expected {
                    Some(has_bundle) => {
                        result.unwrap();
                        let config = builder.build();
                        assert_eq!(
                            config.bundles.contains("kernel_args_forwarder"),
                            has_bundle,
                            "{feature_set_level:?}, {build_type:?}, \
                             include_args_forwarder={include_args_forwarder}"
                        );
                    }
                    None => {
                        assert!(
                            result.is_err(),
                            "expected error for {feature_set_level:?}, {build_type:?}, \
                             include_args_forwarder={include_args_forwarder}"
                        );
                    }
                }
            }
        }
    }
}
