// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fuchsia_async as fasync;
use std::sync::Arc;
use std::time::Duration;

mod fake_power_backend;
mod puppet;

use fake_power_backend::{FakePowerBackend, FaultMode};
use puppet::PuppetInstance;

const DEVFREQ_DIR: &str = "/sys/class/devfreq/34f00000.gpu0";
const PLATFORM_POWER_CONTROL: &str = "/sys/devices/platform/34f00000.gpu0/power/control";
const GENPD_POWER_CONTROL: &str = "/sys/devices/genpd:0:34f00000.gpu0/power/control";
const GENPD_RUNTIME_STATUS: &str = "/sys/devices/genpd:0:34f00000.gpu0/power/runtime_status";

async fn start_bound_puppet() -> (PuppetInstance, Arc<FakePowerBackend>) {
    let backend = FakePowerBackend::new();
    let mut puppet = PuppetInstance::new(Arc::clone(&backend)).await;
    backend.wait_power_goals_ready().await;

    // Wait until Starnix finishes installing `PowerElementProvider` before running tests that
    // depend on backend calls rather than offline vote recording.
    loop {
        puppet.write_sysfs(PLATFORM_POWER_CONTROL, "on").await.expect("power/control on");
        if backend.lease_calls().iter().any(|n| n == "starnix-gpu-power-on") {
            assert_eq!(backend.live_lease_count(), 1);
            puppet.write_sysfs(PLATFORM_POWER_CONTROL, "auto").await.expect("power/control auto");
            assert_eq!(backend.live_lease_count(), 0);
            backend.clear_lease_calls();
            break;
        }
        puppet.write_sysfs(PLATFORM_POWER_CONTROL, "auto").await.expect("power/control auto");
        fasync::Timer::new(Duration::from_millis(10)).await;
    }

    assert_eq!(backend.power_goals_calls(), 1);
    (puppet, backend)
}

#[fuchsia::test]
async fn test_sysfs_layout_defaults_and_polling_interval() {
    let (mut puppet, _backend) = start_bound_puppet().await;

    assert!(
        puppet
            .read_sysfs(&format!("{DEVFREQ_DIR}/available_frequencies"))
            .await
            .unwrap()
            .contains("396000000")
    );
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/cur_freq")).await.unwrap(), "396000000");
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/min_freq")).await.unwrap(), "0");
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/max_freq")).await.unwrap(), "1094000000");
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/polling_interval")).await.unwrap(), "20");

    puppet.write_sysfs(&format!("{DEVFREQ_DIR}/polling_interval"), "50").await.unwrap();
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/polling_interval")).await.unwrap(), "50");

    puppet.exit_clean().await;
}

#[fuchsia::test]
async fn test_invalid_writes_return_einval() {
    let (mut puppet, backend) = start_bound_puppet().await;

    assert_eq!(puppet.write_sysfs(GENPD_POWER_CONTROL, "invalid").await, Err(libc::EINVAL));
    assert_eq!(
        puppet.write_sysfs(&format!("{DEVFREQ_DIR}/min_freq"), "not_a_number").await,
        Err(libc::EINVAL)
    );
    assert_eq!(
        puppet.write_sysfs(&format!("{DEVFREQ_DIR}/max_freq"), "not_a_number").await,
        Err(libc::EINVAL)
    );
    assert_eq!(
        puppet.write_sysfs(&format!("{DEVFREQ_DIR}/polling_interval"), "invalid").await,
        Err(libc::EINVAL)
    );
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/polling_interval")).await.unwrap(), "20");
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/min_freq")).await.unwrap(), "0");
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/max_freq")).await.unwrap(), "1094000000");
    assert_eq!(puppet.read_sysfs(PLATFORM_POWER_CONTROL).await.unwrap(), "auto");
    assert!(backend.lease_calls().is_empty());
    assert!(backend.clock_speed_calls().is_empty());
    assert!(backend.clock_limit_calls().is_empty());

    puppet.exit_clean().await;
}

#[fuchsia::test]
async fn test_power_control_and_lease_liveness() {
    let (mut puppet, backend) = start_bound_puppet().await;
    let initial_leases = backend.total_lease_count();

    assert_eq!(puppet.read_sysfs(PLATFORM_POWER_CONTROL).await.unwrap(), "auto");
    assert_eq!(puppet.read_sysfs(GENPD_RUNTIME_STATUS).await.unwrap(), "suspended");

    puppet.write_sysfs(PLATFORM_POWER_CONTROL, "on").await.unwrap();
    assert_eq!(puppet.read_sysfs(GENPD_POWER_CONTROL).await.unwrap(), "on");
    assert_eq!(puppet.read_sysfs(GENPD_RUNTIME_STATUS).await.unwrap(), "active");
    assert_eq!(backend.live_lease_count(), 1);
    assert_eq!(backend.total_lease_count(), initial_leases + 1);

    puppet.write_sysfs(GENPD_POWER_CONTROL, "auto").await.unwrap();
    assert_eq!(puppet.read_sysfs(PLATFORM_POWER_CONTROL).await.unwrap(), "auto");
    assert_eq!(puppet.read_sysfs(GENPD_RUNTIME_STATUS).await.unwrap(), "suspended");
    assert_eq!(backend.live_lease_count(), 0);

    puppet.exit_clean().await;
}

#[fuchsia::test]
async fn test_min_freq_aggregation_snapping_and_lease_liveness() {
    let (mut puppet, backend) = start_bound_puppet().await;
    let ph_min = format!("{DEVFREQ_DIR}/vote_manager/powerhint_min_freq");
    let soft_min = format!("{DEVFREQ_DIR}/vote_manager/soft_min_freq");

    puppet.write_sysfs(&ph_min, "576000").await.unwrap();
    assert_eq!(puppet.read_sysfs(&ph_min).await.unwrap(), "576000000");
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/min_freq")).await.unwrap(), "576000000");
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/cur_freq")).await.unwrap(), "576000000");
    assert_eq!(backend.live_lease_count(), 1);

    // Hz input snaps up for min_freq (500_000_000 -> 512_000_000).
    puppet.write_sysfs(&soft_min, "500000000").await.unwrap();
    assert_eq!(puppet.read_sysfs(&soft_min).await.unwrap(), "512000000");
    puppet.write_sysfs(&soft_min, "921000").await.unwrap();
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/min_freq")).await.unwrap(), "921000000");

    // Backend INTERNAL/TIMED_OUT faults propagate without mutating the committed vote.
    backend.set_clock_speed_fault(FaultMode::Internal);
    assert_eq!(puppet.write_sysfs(&soft_min, "806000").await, Err(libc::EIO));
    assert_eq!(puppet.read_sysfs(&soft_min).await.unwrap(), "921000000");
    assert_eq!(backend.live_lease_count(), 1);
    backend.set_clock_speed_fault(FaultMode::TimedOut);
    assert_eq!(puppet.write_sysfs(&soft_min, "864000").await, Err(libc::ETIMEDOUT));
    assert_eq!(puppet.read_sysfs(&soft_min).await.unwrap(), "921000000");
    assert_eq!(backend.live_lease_count(), 1);
    backend.set_clock_speed_fault(FaultMode::None);

    puppet.write_sysfs(&soft_min, "0").await.unwrap();
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/min_freq")).await.unwrap(), "576000000");
    assert_eq!(backend.live_lease_count(), 1);

    puppet.write_sysfs(&ph_min, "0").await.unwrap();
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/min_freq")).await.unwrap(), "0");
    assert_eq!(backend.live_lease_count(), 0);
    assert_eq!(
        backend.clock_speed_calls(),
        vec![576_000_000, 921_000_000, 806_000_000, 864_000_000, 576_000_000]
    );

    puppet.exit_clean().await;
}

#[fuchsia::test]
async fn test_max_freq_aggregation_snapping_and_handle_liveness() {
    let (mut puppet, backend) = start_bound_puppet().await;
    let ph_min = format!("{DEVFREQ_DIR}/vote_manager/powerhint_min_freq");
    let ph_max = format!("{DEVFREQ_DIR}/vote_manager/powerhint_max_freq");
    let therm_max = format!("{DEVFREQ_DIR}/vote_manager/thermal_max_freq");

    puppet.write_sysfs(&ph_max, "921000").await.unwrap();
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/max_freq")).await.unwrap(), "921000000");
    assert_eq!(backend.live_limit_count(), 1);

    puppet.write_sysfs(&ph_min, "576000").await.unwrap();
    puppet.write_sysfs(&therm_max, "500000000").await.unwrap();
    assert_eq!(puppet.read_sysfs(&therm_max).await.unwrap(), "448000000");
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/max_freq")).await.unwrap(), "448000000");
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/cur_freq")).await.unwrap(), "448000000");

    backend.set_clock_limit_fault(FaultMode::Internal);
    assert_eq!(puppet.write_sysfs(&therm_max, "396000").await, Err(libc::EIO));
    assert_eq!(puppet.read_sysfs(&therm_max).await.unwrap(), "448000000");
    assert_eq!(backend.live_limit_count(), 1);
    assert_eq!(backend.live_lease_count(), 1);
    backend.set_clock_limit_fault(FaultMode::TimedOut);
    assert_eq!(puppet.write_sysfs(&therm_max, "396000").await, Err(libc::ETIMEDOUT));
    assert_eq!(puppet.read_sysfs(&therm_max).await.unwrap(), "448000000");
    assert_eq!(backend.live_limit_count(), 1);
    assert_eq!(backend.live_lease_count(), 1);
    backend.set_clock_limit_fault(FaultMode::None);

    puppet.write_sysfs(&therm_max, "0").await.unwrap();
    puppet.write_sysfs(&ph_max, "0").await.unwrap();
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/max_freq")).await.unwrap(), "1094000000");
    assert_eq!(backend.live_limit_count(), 0);
    puppet.write_sysfs(&ph_min, "0").await.unwrap();
    assert_eq!(backend.live_lease_count(), 0);
    assert_eq!(
        backend.clock_limit_calls(),
        vec![921_000_000, 448_000_000, 396_000_000, 396_000_000, 921_000_000]
    );
    assert_eq!(backend.total_limit_count(), 3);

    puppet.exit_clean().await;
}

#[fuchsia::test]
async fn test_not_supported_latches_for_min_and_max() {
    let (mut puppet, backend) = start_bound_puppet().await;
    let ph_min = format!("{DEVFREQ_DIR}/vote_manager/powerhint_min_freq");
    let ph_max = format!("{DEVFREQ_DIR}/vote_manager/powerhint_max_freq");

    puppet.write_sysfs(&ph_min, "576000").await.unwrap();
    assert_eq!(backend.live_lease_count(), 1);
    backend.set_clock_speed_fault(FaultMode::NotSupported);
    puppet.write_sysfs(&ph_min, "448000").await.unwrap();
    assert_eq!(backend.live_lease_count(), 0);
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/min_freq")).await.unwrap(), "448000000");
    backend.set_clock_speed_fault(FaultMode::None);
    puppet.write_sysfs(&ph_min, "512000").await.unwrap();
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/min_freq")).await.unwrap(), "512000000");
    assert!(!backend.clock_speed_calls().contains(&512_000_000));
    puppet.write_sysfs(&ph_min, "0").await.unwrap();

    puppet.write_sysfs(&ph_max, "576000").await.unwrap();
    assert_eq!(backend.live_limit_count(), 1);
    backend.set_clock_limit_fault(FaultMode::NotSupported);
    puppet.write_sysfs(&ph_max, "448000").await.unwrap();
    assert_eq!(backend.live_limit_count(), 0);
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/max_freq")).await.unwrap(), "448000000");
    backend.set_clock_limit_fault(FaultMode::None);
    puppet.write_sysfs(&ph_max, "512000").await.unwrap();
    assert_eq!(puppet.read_sysfs(&format!("{DEVFREQ_DIR}/max_freq")).await.unwrap(), "512000000");
    assert!(!backend.clock_limit_calls().contains(&512_000_000));
    puppet.write_sysfs(&ph_max, "0").await.unwrap();

    puppet.exit_clean().await;
}
