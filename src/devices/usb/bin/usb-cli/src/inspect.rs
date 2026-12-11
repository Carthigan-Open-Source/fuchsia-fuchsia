// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Error;
use diagnostics_reader::ArchiveReader;
use usb_diagnostics::{TimestampAnchor, format_inspect_section};

pub async fn print_usb_inspect_diagnostics() -> Result<(), Error> {
    println!("\n=== Device-Side USB Inspect Diagnostics ===");
    let reader = ArchiveReader::inspect();

    // Blank snapshot to fetch everything.
    let results = match reader.snapshot().await {
        Ok(res) => res,
        Err(e) => {
            println!("  Failed to fetch Inspect snapshot: {:?}", e);
            return Ok(());
        }
    };

    if results.is_empty() {
        println!("  No Inspect data found.");
        return Ok(());
    }

    // Sort results alphabetically by moniker segment to ensure deterministic print order.
    let mut sorted_results = results;
    sorted_results.sort_by_cached_key(|result| result.moniker.to_string());

    let anchor = TimestampAnchor::from_boot_now(zx::BootInstant::get().into_nanos());
    let mut printed_monikers = std::collections::HashSet::new();
    let mut found = false;
    for result in sorted_results {
        let moniker = result.moniker.to_string();
        if printed_monikers.contains(&moniker) {
            continue;
        }

        let Some(payload) = &result.payload else {
            continue;
        };

        if let Some(section) = format_inspect_section(&moniker, payload, Some(anchor)) {
            print!("\n{section}");
            printed_monikers.insert(moniker);
            found = true;
        }
    }

    if !found {
        println!("  No USB-related Inspect data discovered on this platform.");
    }
    println!("=== End of Device-Side USB Inspect Diagnostics ===");
    Ok(())
}
