// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::sys_net::{
    PingGroupRangeFile, ProcSysNetIpv4Conf, ProcSysNetIpv4Neigh, ProcSysNetIpv6Conf,
    ProcSysNetIpv6Neigh, RmemMaxFile, TcpRmemFile, TcpWmemFile, WmemMaxFile,
};
use crate::sysctl_directory::{SysctlDirectory, SysctlDirectoryMutator};
use starnix_core::mm::DumpPolicy;
use starnix_core::security;
use starnix_core::task::{CurrentTask, SeccompAction};
use starnix_core::vfs::pseudo::simple_directory::SimpleDirectory;
use starnix_core::vfs::pseudo::simple_file::{
    BytesFile, BytesFileOps, SimpleFileNode, parse_unsigned_file,
};
use starnix_core::vfs::pseudo::stub_bytes_file::StubBytesFile;
use starnix_core::vfs::{
    FileObject, FileOps, FileSystemHandle, FsNodeHandle, FsNodeOps, InputBuffer, OutputBuffer,
    SeekTarget, default_seek, fileops_impl_noop_sync,
};
use starnix_logging::{bug_ref, track_stub};
use starnix_uapi::auth::{CAP_LAST_CAP, CAP_SYS_ADMIN, CAP_SYS_RESOURCE, Capabilities};
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::mode;
use starnix_uapi::resource_limits::default_threads_max;
use starnix_uapi::restricted_aspace::RESTRICTED_ASPACE_BASE;
use starnix_uapi::version::{KERNEL_RELEASE, KERNEL_VERSION};
use starnix_uapi::{errno, error, off_t, uapi};
use std::borrow::Cow;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use uuid::Uuid;

pub fn sysctl_directory(fs: &FileSystemHandle) -> FsNodeHandle {
    let mode = mode!(IFREG, 0o644);
    let root_dir = SysctlDirectory::<{ uapi::CAP_SYS_ADMIN }>::new();
    let dir = SysctlDirectoryMutator::new(fs.clone(), &root_dir);
    dir.subdir("abi", 0o555, |_dir| {
        #[cfg(target_arch = "aarch64")]
        _dir.entry("swp", StubBytesFile::new_node(bug_ref!("https://fxbug.dev/452096300")), mode);
        #[cfg(target_arch = "aarch64")]
        _dir.entry(
            "tagged_addr_disabled",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/408554469")),
            mode,
        );
    });
    dir.subdir("crypto", 0o555, |dir| {
        dir.entry("fips_enabled", BytesFile::new_node(b"0\n".to_vec()), mode!(IFREG, 0o444));
        dir.entry(
            "fips_name",
            BytesFile::new_node(b"Linux Kernel Cryptographic API\n".to_vec()),
            mode!(IFREG, 0o444),
        );
        dir.entry(
            "fips_version",
            BytesFile::new_node(|| Ok(format!("{}\n", KERNEL_VERSION))),
            mode!(IFREG, 0o444),
        );
    });
    dir.subdir("debug", 0o555, |dir| {
        dir.entry(
            "exception-trace",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/452096300")),
            mode,
        );
    });
    dir.subdir("kernel", 0o555, |dir| {
        dir.entry(
            "cap_last_cap",
            BytesFile::new_node(|| Ok(format!("{}\n", CAP_LAST_CAP))),
            mode!(IFREG, 0o444),
        );
        dir.entry(
            "core_pattern",
            // TODO(https://fxbug.dev/322873960): Use the core pattern when generating a core dump.
            BytesFile::new_node(b"core".to_vec()),
            mode,
        );
        dir.entry(
            "core_pipe_limit",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322873721")),
            mode,
        );
        dir.entry(
            "domainname",
            StubBytesFile::new_node_with_data(bug_ref!("https://fxbug.dev/322873722"), "(none)"),
            mode,
        );
        dir.entry(
            "hostname",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322873462")),
            mode,
        );
        dir.entry(
            "hung_task_check_count",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322873962")),
            mode,
        );
        dir.entry(
            "hung_task_panic",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322873962")),
            mode,
        );
        dir.entry(
            "hung_task_timeout_secs",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322873962")),
            mode,
        );
        dir.entry(
            "hung_task_warnings",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322873962")),
            mode,
        );
        dir.entry("io_uring_disabled", SystemLimitFile::<IoUringDisabled>::new_node(), mode);
        dir.entry("io_uring_group", SystemLimitFile::<IoUringGroup>::new_node(), mode);
        dir.entry(
            "modprobe",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874334")),
            mode,
        );
        dir.entry(
            "modules_disabled",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874489")),
            mode,
        );
        dir.entry("ngroups_max", BytesFile::new_node(b"65536\n".to_vec()), mode!(IFREG, 0o444));
        dir.entry(
            "panic_on_oops",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874296")),
            mode,
        );
        dir.entry(
            "perf_cpu_time_max_percent",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322873262")),
            mode,
        );
        dir.entry(
            "perf_event_max_sample_rate",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874604")),
            mode,
        );
        dir.entry(
            "perf_event_mlock_kb",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322873800")),
            mode,
        );
        dir.entry("perf_event_paranoid", PerfEventParanoid::new_node(), mode);
        dir.entry(
            "randomize_va_space",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322873202")),
            mode,
        );
        dir.entry(
            "sched_child_runs_first",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874709")),
            mode,
        );
        dir.entry(
            "sched_latency_ns",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874319")),
            mode,
        );
        dir.entry(
            "sched_rt_period_us",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874785")),
            mode,
        );
        dir.entry(
            "sched_rt_runtime_us",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874726")),
            mode,
        );
        dir.entry(
            "sched_schedstats",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874584")),
            mode,
        );
        dir.entry(
            "sched_tunable_scaling",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874666")),
            mode,
        );
        dir.entry(
            "sched_wakeup_granularity_ns",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874525")),
            mode,
        );
        dir.entry("sysrq", StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874375")), mode);
        dir.entry(
            "sched_lib_mask",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/452096300")),
            mode,
        );
        dir.entry(
            "sched_lib_name",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/452096300")),
            mode,
        );
        dir.entry("unprivileged_bpf_disabled", UnprivilegedBpfDisabled::new_node(), mode);
        dir.entry("dmesg_restrict", DmesgRestrict::new_node(), mode);
        dir.entry("kptr_restrict", KptrRestrictFile::new_node(), mode);
        dir.entry(
            "osrelease",
            BytesFile::new_node(|| Ok(format!("{}\n", KERNEL_RELEASE))),
            mode!(IFREG, 0o444),
        );
        dir.entry("ostype", BytesFile::new_node(b"Linux\n".to_vec()), mode!(IFREG, 0o444));
        dir.entry("overflowuid", BytesFile::new_node(b"65534".to_vec()), mode);
        dir.entry("overflowgid", BytesFile::new_node(b"65534".to_vec()), mode);
        dir.entry("printk", BytesFile::new_node(b"4\t4\t1\t7\n".to_vec()), mode);
        dir.entry("pid_max", BytesFile::new_node(b"4194304".to_vec()), mode);
        dir.entry(
            "threads-max",
            BytesFile::new_node(
                format!("{}\n", default_threads_max(zx::system_get_physmem())).into_bytes(),
            ),
            mode,
        );
        dir.subdir("random", 0o555, |dir| {
            // Generate random UUID
            let boot_id = Uuid::new_v4().hyphenated().to_string();
            dir.entry(
                "boot_id",
                BytesFile::new_node(boot_id.as_bytes().to_vec()),
                mode!(IFREG, 0o444),
            );
            dir.entry(
                "uuid",
                BytesFile::new_node(|| Ok(format!("{}\n", Uuid::new_v4().hyphenated()))),
                mode!(IFREG, 0o444),
            );
            dir.entry("entropy_avail", BytesFile::new_node(b"256".to_vec()), mode!(IFREG, 0o444));
        });
        dir.entry("tainted", KernelTaintedFile::new_node(), mode);
        dir.subdir("seccomp", 0o555, |dir| {
            dir.entry(
                "actions_avail",
                BytesFile::new_node(SeccompAction::get_actions_avail_file()),
                mode!(IFREG, 0o444),
            );
            dir.entry("actions_logged", SeccompActionsLogged::new_node(), mode);
        });
        dir.subdir("yama", 0o555, |dir| {
            dir.entry("ptrace_scope", security::yama::PtraceScopeFile::new_node(), mode);
        });
    });
    dir.subdir("lsm", 0o555, |dir| {
        dir.entry(
            "image_init",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/452096300")),
            mode,
        );
    });
    dir.subdir_with_capability::<{ uapi::CAP_NET_ADMIN }>("net", 0o555, sysctl_net_directory);
    dir.entry(
        "version",
        BytesFile::new_node(|| Ok(format!("{}\n", KERNEL_VERSION))),
        mode!(IFREG, 0o444),
    );
    dir.subdir("vm", 0o555, |dir| {
        dir.entry(
            "dirty_background_ratio",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874492")),
            mode,
        );
        dir.entry(
            "dirty_expire_centisecs",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874237")),
            mode,
        );
        dir.entry("drop_caches", DropCachesFile::new_node(), mode!(IFREG, 0o200));
        dir.entry(
            "extra_free_kbytes",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322873761")),
            mode,
        );
        dir.entry(
            "max_map_count",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874684")),
            mode,
        );
        dir.entry(
            "mmap_min_addr",
            StubBytesFile::new_node_with_data(
                bug_ref!("https://fxbug.dev/322874526"),
                format!("{}\n", RESTRICTED_ASPACE_BASE),
            ),
            mode,
        );
        dir.entry(
            "mmap_rnd_bits",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874505")),
            mode,
        );
        dir.entry(
            "mmap_rnd_compat_bits",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874685")),
            mode,
        );
        dir.entry(
            "overcommit_memory",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874159")),
            mode,
        );
        dir.entry(
            "page-cluster",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874302")),
            mode,
        );
        dir.entry("swappiness", SwappinessFile::new_node(), mode);
        dir.entry(
            "watermark_scale_factor",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874321")),
            mode,
        );
    });
    dir.subdir("user", 0o555, |dir| {
        dir.entry(
            "max_user_namespaces",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/452096300")),
            mode,
        );
    });
    dir.subdir("fs", 0o555, |dir| {
        dir.subdir("inotify", 0o555, |dir| {
            dir.entry(
                "max_queued_events",
                SystemLimitFile::<InotifyMaxQueuedEvents>::new_node(),
                mode,
            );
            dir.entry(
                "max_user_instances",
                SystemLimitFile::<InotifyMaxUserInstances>::new_node(),
                mode,
            );
            dir.entry(
                "max_user_watches",
                SystemLimitFile::<InotifyMaxUserWatches>::new_node(),
                mode,
            );
        });
        dir.entry("pipe-max-size", SystemLimitFile::<PipeMaxSize>::new_node(), mode);
        dir.entry("protected_hardlinks", SystemLimitFile::<ProtectedHardlinks>::new_node(), mode);
        dir.entry(
            "protected_symlinks",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874764")),
            mode,
        );
        dir.entry("suid_dumpable", SystemLimitFile::<SuidDumpable>::new_node(), mode);
        dir.subdir("selinux", 0o555, |_dir| {});
        dir.subdir("verity", 0o555, |dir| {
            dir.entry("require_signatures", VerityRequireSignaturesFile::new_node(), mode);
        });
    });
    dir.subdir("security", 0o555, |dir| {
        dir.entry(
            "lsm_policy",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/452096300")),
            mode,
        );
    });
    root_dir.into_node(fs, 0o555)
}

struct VerityRequireSignaturesFile;

impl VerityRequireSignaturesFile {
    fn new_node() -> impl FsNodeOps {
        BytesFile::new_node(Self)
    }
}

impl BytesFileOps for VerityRequireSignaturesFile {
    fn write(&self, _current_task: &CurrentTask, data: Vec<u8>) -> Result<(), Errno> {
        let state_str = std::str::from_utf8(&data).map_err(|_| errno!(EINVAL))?;
        let clean_state_str = state_str.split('\n').next().unwrap_or("");
        if clean_state_str != "0" {
            return error!(EINVAL);
        }
        Ok(())
    }
    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        Ok(Cow::Borrowed(&b"0\n"[..]))
    }
}

pub fn net_directory(fs: &FileSystemHandle) -> FsNodeHandle {
    let dir = SimpleDirectory::new();
    dir.edit(fs, |dir| {
        dir.entry("dev", crate::net_dev::ProcNetDev::new_node(), mode!(IFREG, 0o444));
        dir.entry(
            "fib_trie",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322873635")),
            mode!(IFREG, 0o400),
        );
        dir.entry(
            "if_inet6",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874669")),
            mode!(IFREG, 0o444),
        );
        dir.entry(
            "ip_tables_names",
            BytesFile::new_node(b"nat\nfilter\nmangle\nraw\n".to_vec()),
            mode!(IFREG, 0o644),
        );
        dir.entry(
            "ip6_tables_names",
            BytesFile::new_node(b"filter\nmangle\nraw\n".to_vec()),
            mode!(IFREG, 0o644),
        );
        dir.entry(
            "psched",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874710")),
            mode!(IFREG, 0o444),
        );
        dir.entry(
            "xt_qtaguid",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874322")),
            mode!(IFREG, 0o644),
        );
        dir.subdir("xt_quota", 0o555, |dir| {
            dir.entry(
                "globalAlert",
                StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322873636")),
                mode!(IFREG, 0o444),
            );
        });
    });
    dir.into_node(fs, 0o555)
}

struct KernelTaintedFile;

impl KernelTaintedFile {
    fn new_node() -> impl FsNodeOps {
        BytesFile::new_node(Self)
    }
}

impl BytesFileOps for KernelTaintedFile {
    fn write(&self, current_task: &CurrentTask, _data: Vec<u8>) -> Result<(), Errno> {
        security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
        Ok(())
    }
    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        Ok(Cow::Borrowed(&b"0\n"[..]))
    }
}

fn sysctl_net_directory(dir: &SysctlDirectoryMutator<'_, { uapi::CAP_NET_ADMIN }>) {
    let file_mode = mode!(IFREG, 0o644);
    let dir_mode = mode!(IFDIR, 0o555);

    dir.subdir("core", 0o555, |dir| {
        dir.entry(
            "bpf_jit_enable",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874627")),
            file_mode,
        );
        dir.entry(
            "bpf_jit_kallsyms",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874163")),
            file_mode,
        );
        dir.entry("rmem_max", RmemMaxFile::new_node(), file_mode);
        dir.entry("somaxconn", SystemLimitFile::<SoMaxConn>::new_node(), file_mode);
        dir.entry("wmem_max", WmemMaxFile::new_node(), file_mode);
        dir.entry(
            "xfrm_acq_expires",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322907718")),
            file_mode,
        );
    });
    dir.subdir("ipv4", 0o555, |dir| {
        dir.entry("conf", ProcSysNetIpv4Conf, dir_mode);
        dir.entry(
            "fwmark_reflect",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874495")),
            file_mode,
        );
        dir.entry(
            "ip_forward",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874452")),
            file_mode,
        );
        dir.entry("neigh", ProcSysNetIpv4Neigh, dir_mode);
        dir.entry("ping_group_range", PingGroupRangeFile::new_node(), file_mode);
        dir.entry(
            "tcp_default_init_rwnd",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874199")),
            file_mode,
        );
        dir.entry(
            "tcp_fwmark_accept",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874120")),
            file_mode,
        );
        dir.entry("tcp_rmem", TcpRmemFile::new_node(), file_mode);
        dir.entry("tcp_wmem", TcpWmemFile::new_node(), file_mode);
    });
    dir.subdir("ipv6", 0o555, |dir| {
        dir.entry("conf", ProcSysNetIpv6Conf, dir_mode);
        dir.entry(
            "fwmark_reflect",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874711")),
            file_mode,
        );
        dir.entry("neigh", ProcSysNetIpv6Neigh, dir_mode);
    });
    dir.subdir("unix", 0o555, |dir| {
        dir.entry(
            "max_dgram_qlen",
            StubBytesFile::new_node(bug_ref!("https://fxbug.dev/322874454")),
            file_mode,
        );
    });
}

struct DmesgRestrict {}

impl DmesgRestrict {
    fn new_node() -> impl FsNodeOps {
        BytesFile::new_node(Self {})
    }
}

impl BytesFileOps for DmesgRestrict {
    fn write(&self, current_task: &CurrentTask, data: Vec<u8>) -> Result<(), Errno> {
        security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
        let restrict = parse_unsigned_file::<u32>(&data)? != 0;
        current_task.kernel().restrict_dmesg.store(restrict, Ordering::Relaxed);
        Ok(())
    }
    fn read(&self, current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        Ok(format!("{}\n", current_task.kernel().restrict_dmesg.load(Ordering::Relaxed) as u32)
            .into_bytes()
            .into())
    }
}

/// Parses a numeric sysctl payload after trimming ASCII whitespace.
///
/// Linux `/proc/sys` integer handlers reject a leading `'+'` with `EINVAL` for both signed and
/// unsigned values, unlike `FromStr` for Rust integer types.
pub(crate) fn parse_sysctl_int<T: std::str::FromStr>(data: &[u8]) -> Result<T, Errno> {
    let trimmed = data.trim_ascii();
    if trimmed.is_empty() || trimmed.starts_with(b"+") {
        return error!(EINVAL);
    }
    std::str::from_utf8(trimmed).map_err(|_| errno!(EINVAL))?.parse().map_err(|_| errno!(EINVAL))
}

const MAX_KPTR_RESTRICT: u8 = 2;

#[derive(Debug, Default)]
pub struct KptrRestrict(AtomicU8);

impl KptrRestrict {
    pub fn load(&self) -> u8 {
        self.0.load(Ordering::Relaxed)
    }

    pub fn store(&self, value: u8) {
        self.0.store(value, Ordering::Relaxed);
    }
}

struct KptrRestrictFile {}

impl KptrRestrictFile {
    fn new_node() -> impl FsNodeOps {
        BytesFile::new_node(Self {})
    }
}

impl BytesFileOps for KptrRestrictFile {
    fn write(&self, current_task: &CurrentTask, data: Vec<u8>) -> Result<(), Errno> {
        security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
        if data.is_empty() {
            return Ok(());
        }
        let setting: u8 = parse_sysctl_int(&data)?;
        if setting > MAX_KPTR_RESTRICT {
            return error!(EINVAL);
        }
        current_task.kernel().expando.get::<KptrRestrict>().store(setting);
        Ok(())
    }
    fn read(&self, current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        let setting = current_task.kernel().expando.get::<KptrRestrict>().load();
        Ok(format!("{setting}\n").into_bytes().into())
    }
}

struct UnprivilegedBpfDisabled {}

impl UnprivilegedBpfDisabled {
    fn new_node() -> impl FsNodeOps {
        BytesFile::new_node(Self {})
    }
}

impl BytesFileOps for UnprivilegedBpfDisabled {
    fn write(&self, current_task: &CurrentTask, data: Vec<u8>) -> Result<(), Errno> {
        security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
        if current_task.kernel().disable_unprivileged_bpf.load(Ordering::Relaxed) == 1 {
            return error!(EACCES);
        }
        let setting = parse_unsigned_file::<u8>(&data)?;
        current_task.kernel().disable_unprivileged_bpf.store(setting, Ordering::Relaxed);
        Ok(())
    }
    fn read(&self, current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        Ok(format!("{}\n", current_task.kernel().disable_unprivileged_bpf.load(Ordering::Relaxed))
            .into_bytes()
            .into())
    }
}

struct PerfEventParanoid {}

impl PerfEventParanoid {
    fn new_node() -> impl FsNodeOps {
        BytesFile::new_node(Self {})
    }
}

impl BytesFileOps for PerfEventParanoid {
    fn write(&self, current_task: &CurrentTask, data: Vec<u8>) -> Result<(), Errno> {
        security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
        let value: i32 = parse_sysctl_int(&data)?;
        current_task.kernel().perf_event_paranoid.store(value, Ordering::Relaxed);
        Ok(())
    }
    fn read(&self, current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        Ok(format!("{}\n", current_task.kernel().perf_event_paranoid.load(Ordering::Relaxed))
            .into_bytes()
            .into())
    }
}

struct SeccompActionsLogged {}

impl SeccompActionsLogged {
    fn new_node() -> impl FsNodeOps {
        BytesFile::new_node(Self {})
    }
}

impl BytesFileOps for SeccompActionsLogged {
    fn write(&self, current_task: &CurrentTask, data: Vec<u8>) -> Result<(), Errno> {
        security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
        SeccompAction::set_actions_logged(current_task.kernel(), &data)?;
        Ok(())
    }
    fn read(&self, current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        Ok(SeccompAction::get_actions_logged(current_task.kernel()).into())
    }
}

trait AtomicLimit {
    type ValueType: std::str::FromStr + std::fmt::Display;
    const WRITE_CAP: Capabilities = CAP_SYS_RESOURCE;

    fn load(current_task: &CurrentTask) -> Self::ValueType;
    fn store(current_task: &CurrentTask, value: Self::ValueType) -> Result<(), Errno>;
}

struct SystemLimitFile<T: AtomicLimit + Send + Sync + 'static> {
    marker: std::marker::PhantomData<T>,
}

impl<T: AtomicLimit + Send + Sync + 'static> SystemLimitFile<T> {
    pub fn new_node() -> impl FsNodeOps {
        BytesFile::new_node(Self { marker: Default::default() })
    }
}

impl<T: AtomicLimit + Send + Sync + 'static> BytesFileOps for SystemLimitFile<T> {
    fn write(&self, current_task: &CurrentTask, data: Vec<u8>) -> Result<(), Errno> {
        security::check_task_capable(current_task, T::WRITE_CAP)?;
        let value = parse_sysctl_int(&data)?;
        T::store(current_task, value)?;
        Ok(())
    }

    fn read(&self, current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        Ok(T::load(current_task).to_string().into_bytes().into())
    }
}

struct PipeMaxSize;
impl AtomicLimit for PipeMaxSize {
    type ValueType = usize;

    fn load(current_task: &CurrentTask) -> usize {
        current_task.kernel().system_limits.pipe_max_size.load(Ordering::Relaxed)
    }
    fn store(current_task: &CurrentTask, value: usize) -> Result<(), Errno> {
        current_task.kernel().system_limits.pipe_max_size.store(value, Ordering::Relaxed);
        Ok(())
    }
}

struct SuidDumpable;
impl AtomicLimit for SuidDumpable {
    type ValueType = i32;
    const WRITE_CAP: Capabilities = CAP_SYS_ADMIN;

    fn load(current_task: &CurrentTask) -> i32 {
        current_task.kernel().system_limits.suid_dumpable.load().into()
    }
    fn store(current_task: &CurrentTask, value: i32) -> Result<(), Errno> {
        let policy = DumpPolicy::try_from(value)?;
        current_task.kernel().system_limits.suid_dumpable.store(policy);
        Ok(())
    }
}

struct ProtectedHardlinks;
impl AtomicLimit for ProtectedHardlinks {
    type ValueType = i32;
    const WRITE_CAP: Capabilities = CAP_SYS_ADMIN;

    fn load(current_task: &CurrentTask) -> i32 {
        current_task.kernel().system_limits.protected_hardlinks.load(Ordering::Relaxed).into()
    }
    fn store(current_task: &CurrentTask, value: i32) -> Result<(), Errno> {
        let enabled = match value {
            0 => false,
            1 => true,
            _ => return error!(EINVAL),
        };
        current_task.kernel().system_limits.protected_hardlinks.store(enabled, Ordering::Relaxed);
        Ok(())
    }
}

struct SoMaxConn;
impl AtomicLimit for SoMaxConn {
    type ValueType = i32;

    fn load(current_task: &CurrentTask) -> i32 {
        current_task.kernel().system_limits.socket.max_connections.load(Ordering::Relaxed)
    }
    fn store(current_task: &CurrentTask, value: i32) -> Result<(), Errno> {
        current_task.kernel().system_limits.socket.max_connections.store(value, Ordering::Relaxed);
        Ok(())
    }
}

struct IoUringDisabled;
impl AtomicLimit for IoUringDisabled {
    type ValueType = i32;

    fn load(current_task: &CurrentTask) -> i32 {
        current_task.kernel().system_limits.io_uring_disabled.load(Ordering::Relaxed)
    }
    fn store(current_task: &CurrentTask, value: i32) -> Result<(), Errno> {
        if (0..=2).contains(&value) {
            current_task.kernel().system_limits.io_uring_disabled.store(value, Ordering::Relaxed);
            Ok(())
        } else {
            error!(EINVAL)
        }
    }
}

struct IoUringGroup;
impl AtomicLimit for IoUringGroup {
    type ValueType = i32;

    fn load(current_task: &CurrentTask) -> i32 {
        current_task.kernel().system_limits.io_uring_group.load(Ordering::Relaxed)
    }
    fn store(current_task: &CurrentTask, value: i32) -> Result<(), Errno> {
        current_task.kernel().system_limits.io_uring_group.store(value, Ordering::Relaxed);
        Ok(())
    }
}

struct InotifyMaxQueuedEvents;
impl AtomicLimit for InotifyMaxQueuedEvents {
    type ValueType = i32;
    const WRITE_CAP: Capabilities = CAP_SYS_ADMIN;

    fn load(current_task: &CurrentTask) -> i32 {
        current_task.kernel().system_limits.inotify.max_queued_events.load(Ordering::Relaxed)
    }
    fn store(current_task: &CurrentTask, value: i32) -> Result<(), Errno> {
        if value < 0 {
            return error!(EINVAL);
        }
        current_task
            .kernel()
            .system_limits
            .inotify
            .max_queued_events
            .store(value, Ordering::Relaxed);
        Ok(())
    }
}

struct InotifyMaxUserInstances;
impl AtomicLimit for InotifyMaxUserInstances {
    type ValueType = i32;
    const WRITE_CAP: Capabilities = CAP_SYS_ADMIN;

    fn load(current_task: &CurrentTask) -> i32 {
        current_task.kernel().system_limits.inotify.max_user_instances.load(Ordering::Relaxed)
    }
    fn store(current_task: &CurrentTask, value: i32) -> Result<(), Errno> {
        if value < 0 {
            return error!(EINVAL);
        }
        current_task
            .kernel()
            .system_limits
            .inotify
            .max_user_instances
            .store(value, Ordering::Relaxed);
        Ok(())
    }
}

struct InotifyMaxUserWatches;
impl AtomicLimit for InotifyMaxUserWatches {
    type ValueType = i32;
    const WRITE_CAP: Capabilities = CAP_SYS_ADMIN;

    fn load(current_task: &CurrentTask) -> i32 {
        current_task.kernel().system_limits.inotify.max_user_watches.load(Ordering::Relaxed)
    }
    fn store(current_task: &CurrentTask, value: i32) -> Result<(), Errno> {
        if value < 0 {
            return error!(EINVAL);
        }
        current_task
            .kernel()
            .system_limits
            .inotify
            .max_user_watches
            .store(value, Ordering::Relaxed);
        Ok(())
    }
}

struct DropCachesFile;

impl DropCachesFile {
    fn new_node() -> impl FsNodeOps {
        SimpleFileNode::new(|_| Ok(Self))
    }
}

impl FileOps for DropCachesFile {
    fileops_impl_noop_sync!();

    // Avoid persistent offsets (unlike `BytesFile`) so `FileObject::write_op` does not hold
    // `FileObjectOffset` or `FsNodeAppend` across `Mounts::drop_caches`, which purges dcaches
    // (acquiring filesystem `DirEntry` children locks such as `FuseDirEntryChildrenLevel`) and
    // drains delayed releases.
    fn has_persistent_offsets(&self) -> bool {
        false
    }

    fn is_seekable(&self) -> bool {
        true
    }

    fn seek(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _current_offset: off_t,
        target: SeekTarget,
    ) -> Result<off_t, Errno> {
        default_seek(0, target, || Ok(0))
    }

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        error!(ENOSYS)
    }

    fn write(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        let data = data.read_all()?;
        security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
        let val = parse_unsigned_file::<u32>(&data)?;
        match val {
            // 1: Frees page cache.
            //
            // Note: On Fuchsia, file data is cached in Zircon pager-backed VMOs whose lifetimes are
            // tied to open file nodes (`FxFile`). Zircon does not support `ZX_VMO_OP_DECOMMIT` on
            // pager-backed VMOs. Dropping dentries/inodes (via `2` or `3`) closes unreferenced
            // `FxFile` nodes so the kernel can reclaim their VMO pages.
            1 => track_stub!(
                TODO("https://fxbug.dev/322874299"),
                "/proc/sys/vm/drop_caches pagecache"
            ),
            // 2: Frees dentries and inodes (and underlying VMO page cache).
            2 => current_task.kernel().mounts.drop_caches(current_task),
            // 3: Frees page cache, dentries, and inodes.
            3 => {
                track_stub!(
                    TODO("https://fxbug.dev/322874299"),
                    "/proc/sys/vm/drop_caches pagecache"
                );
                current_task.kernel().mounts.drop_caches(current_task);
            }
            // 4: Suppresses informational kernel logging of drop_caches; this
            // is a no-op in Starnix.
            4 => {}
            _ => return error!(EINVAL),
        }
        Ok(data.len())
    }
}

/// `/proc/sys/vm/swappiness` holds the relative I/O cost of swapping compared to filesystem
/// paging, as a value between 0 and 200 (see
/// https://docs.kernel.org/admin-guide/sysctl/vm.html#swappiness).
///
/// Starnix does not swap memory, so the value is stored but has no other effect.
struct SwappinessFile {
    value: AtomicU32,
}

impl SwappinessFile {
    const DEFAULT: u32 = 60;
    const MAX: u32 = 200;

    fn new_node() -> impl FsNodeOps {
        BytesFile::new_node(Self { value: AtomicU32::new(Self::DEFAULT) })
    }
}

impl BytesFileOps for SwappinessFile {
    fn write(&self, _current_task: &CurrentTask, data: Vec<u8>) -> Result<(), Errno> {
        let value: u32 = parse_sysctl_int(&data)?;
        if value > Self::MAX {
            return error!(EINVAL);
        }
        self.value.store(value, Ordering::Relaxed);
        Ok(())
    }

    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        Ok(format!("{}\n", self.value.load(Ordering::Relaxed)).into_bytes().into())
    }
}

#[cfg(test)]
mod tests {
    use super::parse_sysctl_int;
    use crate::testing::{read_sysctl, spawn_kernel_with_procfs, write_sysctl};
    use starnix_core::task::{CurrentTask, KernelFeatures};
    use starnix_core::vfs::{
        CacheConfig, CacheMode, DirEntry, FileObject, FileOps, FileSystem, FileSystemOps,
        FileSystemOptions, FsLockDepType, FsNode, FsNodeHandle, FsNodeInfo, FsNodeOps, FsStr,
        LookupContext, MemoryDirectoryFile, SeekTarget, VecInputBuffer, WhatToMount,
        fs_node_impl_dir_readonly,
    };
    use starnix_types::vfs::default_statfs;
    use starnix_uapi::auth::FsCred;
    use starnix_uapi::errors::Errno;
    use starnix_uapi::mount_flags::MountpointFlags;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::unmount_flags::UnmountFlags;
    use starnix_uapi::{error, mode, statfs};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use test_case::test_case;

    #[derive(Clone)]
    struct DropCachesTestFs {
        lockdep_type: FsLockDepType,
        live_nodes: Arc<AtomicUsize>,
        live_at_drop_caches: Arc<AtomicUsize>,
    }

    impl FileSystemOps for DropCachesTestFs {
        fn fs_lockdep_type(&self) -> FsLockDepType {
            self.lockdep_type
        }

        fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
            Ok(default_statfs(0))
        }

        fn name(&self) -> &'static FsStr {
            "drop_caches_test_fs".into()
        }

        fn drop_caches(&self, _fs: &FileSystem) -> Result<(), Errno> {
            self.live_at_drop_caches
                .store(self.live_nodes.load(Ordering::SeqCst), Ordering::SeqCst);
            Ok(())
        }
    }

    impl FsNodeOps for DropCachesTestFs {
        fs_node_impl_dir_readonly!();

        fn create_file_ops(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            Ok(Box::new(MemoryDirectoryFile::new()))
        }

        fn lookup(
            &self,
            entry: &DirEntry,
            _current_task: &CurrentTask,
            name: &FsStr,
        ) -> Result<FsNodeHandle, Errno> {
            if name != "cached_file" {
                return error!(ENOENT);
            }
            self.live_nodes.fetch_add(1, Ordering::SeqCst);
            Ok(entry.node.fs().create_node_and_allocate_node_id(
                self.clone(),
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            ))
        }

        fn forget(
            self: Box<Self>,
            _current_task: &CurrentTask,
            _fs: Option<&FileSystem>,
            info: FsNodeInfo,
        ) -> Result<(), Errno> {
            if info.mode.is_reg() {
                assert!(self.live_nodes.fetch_sub(1, Ordering::SeqCst) > 0);
            }
            Ok(())
        }
    }

    #[test_case(FsLockDepType::Normal; "normal")]
    #[test_case(FsLockDepType::Recursive; "recursive")]
    #[test_case(FsLockDepType::Fuse; "fuse")]
    #[::fuchsia::test]
    async fn test_drop_caches_evicts_dcache_without_lockdep_violation(lockdep_type: FsLockDepType) {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let kernel = current_task.kernel();
            let root = current_task.lookup_path_from_root("/".into()).expect("root");
            let _ =
                root.entry.create_dir_for_testing(current_task, "mnt".into()).expect("mkdir /mnt");

            let ops = DropCachesTestFs {
                lockdep_type,
                live_nodes: Arc::new(AtomicUsize::new(0)),
                live_at_drop_caches: Arc::new(AtomicUsize::new(usize::MAX)),
            };
            let test_fs = FileSystem::new(
                kernel,
                CacheMode::Cached(CacheConfig { capacity: 16 }),
                ops.clone(),
                FileSystemOptions::default(),
            )
            .expect("create test fs");
            let root_ino = test_fs.allocate_ino();
            test_fs.create_root(root_ino, ops.clone());
            let weak_fs = Arc::downgrade(&test_fs);

            {
                let mnt_dir = root
                    .lookup_child(current_task, &mut LookupContext::default(), "mnt".into())
                    .expect("lookup /mnt");
                mnt_dir.mount(WhatToMount::Fs(test_fs), MountpointFlags::empty()).expect("mount");
            }

            let assert_evicts_cached_child =
                |current_task: &CurrentTask,
                 file: &FileObject,
                 offset: Option<usize>,
                 payload: &[u8],
                 label: &str| {
                    let cached = current_task
                        .lookup_path_from_root("/mnt/cached_file".into())
                        .expect("lookup /mnt/cached_file");
                    let weak_entry = Arc::downgrade(&cached.entry);
                    drop(cached);
                    assert!(weak_entry.upgrade().is_some(), "child DirEntry should be in dcache");
                    assert_eq!(ops.live_nodes.load(Ordering::SeqCst), 1);
                    ops.live_at_drop_caches.store(usize::MAX, Ordering::SeqCst);

                    let mut input = VecInputBuffer::from(payload.to_vec());
                    let written = match offset {
                        Some(offset) => file.write_at(current_task, offset, &mut input),
                        None => file.write(current_task, &mut input),
                    };
                    assert_eq!(written, Ok(payload.len()), "{label} should succeed");
                    assert!(weak_entry.upgrade().is_none(), "{label} should evict cached DirEntry");
                    assert_eq!(ops.live_at_drop_caches.load(Ordering::SeqCst), 0);
                    assert_eq!(ops.live_nodes.load(Ordering::SeqCst), 0);
                };

            let file = current_task
                .open_file("/proc/sys/vm/drop_caches".into(), OpenFlags::WRONLY)
                .expect("open drop_caches");
            assert_eq!(file.seek(current_task, SeekTarget::Set(-1)), error!(EINVAL));
            assert_eq!(file.seek(current_task, SeekTarget::Cur(-1)), error!(EINVAL));
            assert_eq!(file.seek(current_task, SeekTarget::End(-1)), error!(EINVAL));
            assert_eq!(file.seek(current_task, SeekTarget::Set(5)), Ok(5));
            assert_eq!(file.seek(current_task, SeekTarget::Set(0)), Ok(0));

            assert_evicts_cached_child(current_task, &file, None, b"2", "write('2')");
            assert_evicts_cached_child(current_task, &file, Some(0), b"3", "write_at('3')");

            let append_file = current_task
                .open_file("/proc/sys/vm/drop_caches".into(), OpenFlags::WRONLY | OpenFlags::APPEND)
                .expect("open drop_caches with O_APPEND");
            assert_evicts_cached_child(
                current_task,
                &append_file,
                None,
                b"2",
                "O_APPEND write('2')",
            );
            assert_evicts_cached_child(
                current_task,
                &append_file,
                Some(0),
                b"2",
                "O_APPEND write_at('2')",
            );

            {
                let mounted_mnt = root
                    .lookup_child(current_task, &mut LookupContext::default(), "mnt".into())
                    .expect("lookup mounted /mnt");
                mounted_mnt.unmount(UnmountFlags::empty()).expect("unmount");
            }
            current_task.trigger_delayed_releaser();
            assert_eq!(weak_fs.strong_count(), 0);
            assert_eq!(ops.live_nodes.load(Ordering::SeqCst), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_parse_sysctl_int() {
        assert_eq!(parse_sysctl_int::<i32>(b"0"), Ok(0));
        assert_eq!(parse_sysctl_int::<i32>(b" 42\n"), Ok(42));
        assert_eq!(parse_sysctl_int::<i32>(b"-1"), Ok(-1));
        assert_eq!(parse_sysctl_int::<i32>(b"\t-2\r\n"), Ok(-2));
        assert_eq!(parse_sysctl_int::<u32>(b" 60\n"), Ok(60));
        assert_eq!(parse_sysctl_int::<usize>(b"65536\n"), Ok(65536));
        assert_eq!(parse_sysctl_int::<u8>(b"2\n"), Ok(2));

        for invalid in [
            &b""[..],
            &b" \t\n"[..],
            &b"+0"[..],
            &b"+1"[..],
            &b"+60"[..],
            &b" +1\n"[..],
            &b"\t+1\r\n"[..],
            &b"\xc2\xa01"[..],
            &b"\xff"[..],
            &b"abc"[..],
        ] {
            assert_eq!(parse_sysctl_int::<i32>(invalid), error!(EINVAL), "{invalid:?}");
            assert_eq!(parse_sysctl_int::<u32>(invalid), error!(EINVAL), "{invalid:?}");
            assert_eq!(parse_sysctl_int::<usize>(invalid), error!(EINVAL), "{invalid:?}");
            assert_eq!(parse_sysctl_int::<u8>(invalid), error!(EINVAL), "{invalid:?}");
        }

        assert_eq!(parse_sysctl_int::<u32>(b"-1"), error!(EINVAL));
        assert_eq!(parse_sysctl_int::<usize>(b"-1"), error!(EINVAL));
        assert_eq!(parse_sysctl_int::<u8>(b"-1"), error!(EINVAL));
    }

    #[::fuchsia::test]
    async fn test_kptr_restrict_rejects_leading_plus() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let path = "/proc/sys/kernel/kptr_restrict";
            assert_eq!(write_sysctl(current_task, path, b" 1\n"), Ok(3));
            assert_eq!(read_sysctl(current_task, path), "1\n");

            for invalid in [&b"+0"[..], &b"+1"[..], &b"+60"[..], &b" +1\n"[..]] {
                assert_eq!(
                    write_sysctl(current_task, path, invalid),
                    error!(EINVAL),
                    "{path} should reject {invalid:?}"
                );
                assert_eq!(
                    read_sysctl(current_task, path),
                    "1\n",
                    "{path} should remain unchanged after rejected {invalid:?}"
                );
            }

            // Preserve zero-length write no-op behavior on kptr_restrict.
            assert_eq!(write_sysctl(current_task, path, b""), Ok(0));
            assert_eq!(read_sysctl(current_task, path), "1\n");
        })
        .await;
    }
}
