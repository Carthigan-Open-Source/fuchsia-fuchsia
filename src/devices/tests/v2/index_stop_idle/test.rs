// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Result;
use component_events::events::{EventStream, Started, Stopped};
use component_events::matcher::EventMatcher;
use fidl_fuchsia_driver_development as fdd;
use fidl_fuchsia_driver_framework as fdf;
use fidl_fuchsia_driver_test as fdt;
use fuchsia_component_test::RealmBuilder;
use fuchsia_driver_test::{DriverTestRealmBuilder2, DriverTestRealmInstance2, Options2};

async fn get_driver_info(service: &fdd::ManagerProxy) -> Result<Vec<fdf::DriverInfo>> {
    let (iterator, server) = fidl::endpoints::create_proxy::<fdd::DriverInfoIteratorMarker>();
    service.get_driver_info(&[], server)?;
    let mut infos = Vec::new();
    loop {
        let mut batch = iterator.get_next().await?;
        if batch.is_empty() {
            break;
        }
        infos.append(&mut batch);
    }
    infos.sort_by(|a, b| a.url.cmp(&b.url));
    Ok(infos)
}

#[fuchsia::test]
async fn test_index_stop_on_idle() -> Result<()> {
    let mut event_stream = EventStream::open().await?;

    // Create the RealmBuilder.
    let builder = RealmBuilder::new().await?;
    let args = fdt::RealmArgs { driver_index_stop_timeout_millis: Some(100), ..Default::default() };
    builder.driver_test_realm_setup(Options2::new(), args).await?;
    // Build the Realm.
    let realm = builder.build().await?;
    realm.wait_for_bootup().await?;

    // Disable a driver so driver-index has mutable state to escrow across stop/restart.
    let target_url: String;
    let all_drivers_before =
        {
            let driver_dev: fdd::ManagerProxy = realm.root.connect_to_protocol_at_exposed_dir()?;
            let initial_drivers = get_driver_info(&driver_dev).await?;
            target_url = initial_drivers
                .first()
                .and_then(|d| d.url.clone())
                .ok_or_else(|| anyhow::anyhow!("Expected at least one driver in driver-index"))?;
            driver_dev
                .disable_driver(&target_url, None)
                .await?
                .map_err(|s| anyhow::anyhow!("Failed to disable driver {}: {}", target_url, s))?;
            let drivers = get_driver_info(&driver_dev).await?;
            assert!(
                drivers.iter().any(|d| d.url.as_deref() == Some(target_url.as_str())
                    && d.is_disabled == Some(true))
            );
            drivers
        };

    // Make sure index is started.
    let _started = EventMatcher::ok()
        .moniker_regex(".+driver_index")
        .wait::<Started>(&mut event_stream)
        .await
        .unwrap();

    // Index is now idle and will stop itself after the timeout is reached...

    // Wait for stop event.
    let _stopped = EventMatcher::ok()
        .moniker_regex(".+driver_index")
        .wait::<Stopped>(&mut event_stream)
        .await
        .unwrap();

    // Re-connect to the driver index via GetDriverInfo, which will cause it to start back up
    // and resume from its escrowed state. Verify disabled state persists.
    let all_drivers_after = {
        let driver_dev: fdd::ManagerProxy = realm.root.connect_to_protocol_at_exposed_dir()?;
        get_driver_info(&driver_dev).await?
    };

    assert!(
        all_drivers_after
            .iter()
            .any(|d| d.url.as_deref() == Some(target_url.as_str()) && d.is_disabled == Some(true))
    );
    assert_eq!(all_drivers_before, all_drivers_after);

    // Catch the start event (for when we called into it again earlier).
    let _started = EventMatcher::ok()
        .moniker_regex(".+driver_index")
        .wait::<Started>(&mut event_stream)
        .await
        .unwrap();

    // Wait for it to go back to idle and stop again.
    let _stopped = EventMatcher::ok()
        .moniker_regex(".+driver_index")
        .wait::<Stopped>(&mut event_stream)
        .await
        .unwrap();

    realm.destroy().await?;
    Ok(())
}
