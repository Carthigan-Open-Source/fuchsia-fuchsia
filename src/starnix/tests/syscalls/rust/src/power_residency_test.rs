// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Tests for the Starnix power residency sysfs files, as seen from userspace.

use std::collections::HashSet;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Linux `ERANGE` (`asm-generic/errno-base.h`), returned by `kstrtoul` on integer overflow.
const ERANGE: i32 = 34;

const RESIDENCY_DEVICE: &str = "powerdashboard";
const CAP_SYSFS_DEVICE: &str = "cap_sysfs";

/// Each device and the files expected under it, in sorted order.
const DEVICES: [(&str, &[&str]); 2] = [
    (
        RESIDENCY_DEVICE,
        &[
            "blockers_deep_sleep",
            "lpcm_get_stats_calls",
            "lpcm_gmc0",
            "platform_power_residency",
            "pwrblk_dpu",
        ],
    ),
    (CAP_SYSFS_DEVICE, &["dvfs_stats_clk_dsu", "dvfs_stats_clk_lit", "power_state_stats"]),
];

/// The DSU's devfreq device, which is added along with its DVFS stats file.
const DSU_DEVFREQ_DEVICE: &str = "200c0780.dsufreq";

/// Cluster domain idle device added along with the DSU's DVFS stats file.
const GS_DOMAIN_IDLE_DEVICE: &str = "gs_domain_idle";

/// Expected state subdirectories under [`GS_DOMAIN_IDLE_DEVICE`], in sorted order.
const GS_DOMAIN_IDLE_STATES: [&str; 3] = [
    "power-domain-cluster-1-state-0",
    "power-domain-cluster-2-state-0",
    "power-domain-top-cluster-state-0",
];

/// How long to wait for a device to be added before failing.
const DEVICE_TIMEOUT: Duration = Duration::from_secs(10);

fn bus_device_link(device: &str) -> PathBuf {
    Path::new("/sys/bus/platform/devices").join(device)
}

/// Returns the directory for `device`, waiting up to [`DEVICE_TIMEOUT`] for it to be added.
///
/// Each device is only added once the kernel has queried the power stats provider, which happens
/// in the background after the container starts. The bus link is added after the device
/// directory has been populated, so waiting for it ensures that all of the files are present.
fn device_dir(device: &str) -> PathBuf {
    let bus_link = bus_device_link(device);
    let deadline = Instant::now() + DEVICE_TIMEOUT;
    while !bus_link.exists() {
        assert!(
            Instant::now() < deadline,
            "{} was not added within {DEVICE_TIMEOUT:?}; is the power stats provider running?",
            bus_link.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    Path::new("/sys/devices/platform").join(device)
}

fn read(device: &str, file: &str) -> String {
    std::fs::read_to_string(device_dir(device).join(file))
        .unwrap_or_else(|e| panic!("failed to read {device}/{file}: {e}"))
}

fn sorted_entries(dir: &Path) -> Vec<String> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
        .map(|entry| entry.expect("failed to read entry").file_name().into_string().unwrap())
        .filter(|name| name != "uevent" && name != "subsystem")
        .collect();
    entries.sort();
    entries
}

#[test]
fn devices_are_on_platform_bus() {
    for device in DEVICES
        .into_iter()
        .map(|(device, _)| device)
        .chain([DSU_DEVFREQ_DEVICE, GS_DOMAIN_IDLE_DEVICE])
    {
        let dir = device_dir(device);
        let linked =
            std::fs::canonicalize(bus_device_link(device)).expect("failed to resolve bus link");
        assert_eq!(linked, dir, "{device}");
        let subsystem_link = dir.join("subsystem");
        assert_eq!(
            std::fs::read_link(&subsystem_link).expect("failed to read subsystem link"),
            Path::new("../../../bus/platform"),
            "{device}"
        );
        let subsystem =
            std::fs::canonicalize(&subsystem_link).expect("failed to resolve subsystem link");
        assert_eq!(subsystem, Path::new("/sys/bus/platform"), "{device}");
    }
}

#[test]
fn perf_state_residency_is_reported() {
    assert_eq!(
        read(RESIDENCY_DEVICE, "lpcm_gmc0"),
        "num_pf_states: 2\n\
         pf_state: 0\npf_entry_count: 11\npf_time_in_state: 2200000 (us)\n\n\
         pf_state: 1\npf_entry_count: 4\npf_time_in_state: 7000 (us)\n\n"
    );
}

/// Returns the number of `GetStats` calls the fake provider had served when it sent the reply that
/// this read was served from.
fn get_stats_calls() -> u32 {
    let contents = read(RESIDENCY_DEVICE, "lpcm_get_stats_calls");
    contents
        .lines()
        .find_map(|line| line.strip_prefix("pf_entry_count: "))
        .and_then(|count| count.parse().ok())
        .unwrap_or_else(|| panic!("no entry count in {contents:?}"))
}

#[test]
fn back_to_back_reads_share_get_stats_replies() {
    let calls: HashSet<_> = (0..10).map(|_| get_stats_calls()).collect();
    assert!(calls.len() < 10, "each read was served from its own GetStats reply: {calls:?}");
}

#[test]
fn reads_refresh_after_cached_reply_expires() {
    let before = get_stats_calls();
    // Wait well past the kernel's 50 ms reuse window for a `GetStats` reply.
    std::thread::sleep(Duration::from_millis(200));
    assert!(get_stats_calls() > before);
}

#[test]
fn power_domain_residency_is_reported() {
    assert_eq!(
        read(RESIDENCY_DEVICE, "pwrblk_dpu"),
        "\nSSWRP lpb\n\n\
         power_state: STATE_OFF\nentry_count: 3\ntime_in_state: 12000 (us)\n\
         last_entry_timestamp: 5000\nlast_exit_timestamp: 0\n\
         power_state: STATE_ON\nentry_count: 4\ntime_in_state: 7000 (us)\n\
         last_entry_timestamp: 9000\nlast_exit_timestamp: 0\n\n"
    );
}

#[test]
fn platform_power_residency_is_reported() {
    assert_eq!(
        read(RESIDENCY_DEVICE, "platform_power_residency"),
        "power_state: ACTIVE\nentry_count: 2\ntime_in_state_ms: 100\n\
         last_entry_timestamp_ticks: 38400\nlast_exit_timestamp_ticks: 0\n\n\
         power_state: IDLE\nentry_count: 0\ntime_in_state_ms: 0\n\
         last_entry_timestamp_ticks: 0\nlast_exit_timestamp_ticks: 0\n\n"
    );
}

#[test]
fn power_state_blockers_are_reported() {
    assert_eq!(
        read(RESIDENCY_DEVICE, "blockers_deep_sleep"),
        "\n[DEEP_SLEEP]\n\n\
         Blocker: Kernel blocker\nBlocked Count: 5\n\
         Last Blocked Timestamp (ticks): 76800\nBlocked Time (ms): 0\n\n\
         Blocker: Hardware blocker\nBlocked Count: 4\n\
         Last Blocked Timestamp (ticks): 115200\nBlocked Time (ms): 120\n\n"
    );
}

#[test]
fn power_state_stats_are_reported() {
    assert_eq!(
        read(CAP_SYSFS_DEVICE, "power_state_stats"),
        "---\nstate: Cluster 0 off\nlast_entry_ts_ticks: 76800\nlast_exit_ts_ticks: 0\n\
         total_state_residency_ms: 250\nlast_state_entry_counts: 6\n\
         ---\nstate: Suspend\nlast_entry_ts_ticks: 0\nlast_exit_ts_ticks: 0\n\
         total_state_residency_ms: 10\nlast_state_entry_counts: 1\n"
    );
}

#[test]
fn dvfs_stats_are_reported() {
    assert_eq!(
        read(CAP_SYSFS_DEVICE, "dvfs_stats_clk_lit"),
        "---\nclock_domain: clk_lit\nper_op_level_stats: \n\
         \x20 - oplevel: 0\n    entry_count: 7\n    total_residency_ms: 120\n\
         \x20   last_entry_timestamp_ticks: 115200\n\
         \x20 - oplevel: 1\n    entry_count: 0\n    total_residency_ms: 0\n\
         \x20   last_entry_timestamp_ticks: 0\n"
    );
}

#[test]
fn dsu_available_frequencies_are_reported() {
    let devfreq_dir = device_dir(DSU_DEVFREQ_DEVICE).join("devfreq").join(DSU_DEVFREQ_DEVICE);
    let path = devfreq_dir.join("available_frequencies");
    // The devfreq device is added right after its platform device, so wait for it as well.
    let deadline = Instant::now() + DEVICE_TIMEOUT;
    while !path.exists() {
        assert!(Instant::now() < deadline, "{} was not added", path.display());
        std::thread::sleep(Duration::from_millis(10));
    }
    let subsystem_link = devfreq_dir.join("subsystem");
    assert_eq!(
        std::fs::read_link(&subsystem_link).expect("failed to read devfreq subsystem link"),
        Path::new("../../../../../class/devfreq")
    );
    assert_eq!(
        std::fs::canonicalize(&subsystem_link).expect("failed to resolve devfreq subsystem link"),
        Path::new("/sys/class/devfreq")
    );
    assert_eq!(
        std::fs::read_to_string(&path).expect("failed to read available_frequencies"),
        "115000000 268000000 400000000 537000000 691000000 768000000 844000000 960000000 \
         1056000000 1132000000 1228000000 1324000000 1420000000 1516000000 1612000000 \
         1728000000 1843000000 1920000000 1996000000 2092000000 2188000000\n"
    );
    assert!(
        Path::new("/sys/class/devfreq").join(DSU_DEVFREQ_DEVICE).exists(),
        "the DSU's devfreq device is not in its class"
    );
}

#[test]
fn only_residency_entities_are_served() {
    for (device, expected_files) in DEVICES {
        assert_eq!(sorted_entries(&device_dir(device)), expected_files, "{device}");
    }
}

#[test]
fn residency_files_are_read_only() {
    for (device, files) in DEVICES {
        let dir = device_dir(device);
        for &file in files {
            let path = dir.join(file);
            let metadata = std::fs::metadata(&path)
                .unwrap_or_else(|e| panic!("failed to get metadata for {device}/{file}: {e}"));
            assert_eq!(metadata.permissions().mode() & 0o777, 0o444, "{device}/{file}");
            // The test runs as root, which bypasses the mode bits, so also check that the files
            // cannot be written.
            assert!(std::fs::write(&path, "test").is_err(), "{device}/{file} is writable");
        }
    }
}

#[test]
fn gs_domain_idle_min_residency_is_served() {
    let dir = device_dir(GS_DOMAIN_IDLE_DEVICE);
    assert_eq!(sorted_entries(&dir), GS_DOMAIN_IDLE_STATES);

    for state in GS_DOMAIN_IDLE_STATES {
        let state_dir = dir.join(state);
        assert_eq!(sorted_entries(&state_dir), ["min-residency-us"], "{state}");

        let path = state_dir.join("min-residency-us");
        let metadata = std::fs::metadata(&path)
            .unwrap_or_else(|e| panic!("failed to get metadata for {state}/min-residency-us: {e}"));
        assert_eq!(metadata.permissions().mode() & 0o777, 0o644, "{state}/min-residency-us");
        assert_eq!(
            std::fs::read_to_string(&path).expect("failed to read min-residency-us"),
            "10000\n",
            "{state}"
        );

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("failed to open min-residency-us for write");
        assert_eq!(file.write(&[]).expect("0-byte write should succeed"), 0, "{state}");

        for valid in [&b"10000\n"[..], b"10000", b"+10000\n", b"0x2710\n", b"023420\n", b"10000\0"]
        {
            std::fs::write(&path, valid)
                .unwrap_or_else(|e| panic!("writing {valid:?} to {state} failed: {e}"));
        }

        for invalid in
            [&b"\0"[..], b"\n", b"0\n", b"010000\n", b"500000\n", b"-10000\n", b"invalid\n"]
        {
            let err = std::fs::write(&path, invalid)
                .expect_err("writing invalid min-residency-us should fail");
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::InvalidInput,
                "{state} ({invalid:?}): {err}"
            );
        }

        for out_of_range in ["18446744073709551616\n", "0x10000000000000000\n"] {
            let err = std::fs::write(&path, out_of_range)
                .expect_err("writing out-of-range min-residency-us should fail");
            assert_eq!(err.raw_os_error(), Some(ERANGE), "{state} ({out_of_range:?}): {err}");
        }

        assert_eq!(
            std::fs::read_to_string(&path).expect("failed to read min-residency-us after writes"),
            "10000\n",
            "{state}"
        );
    }
}
