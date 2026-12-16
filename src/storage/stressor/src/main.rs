// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use serde::{Deserialize, Serialize};
use std::io::BufReader;
use stressor_lib::aggressive::Stressor as Aggressive;
use stressor_lib::gentle::Stressor as Gentle;
use stressor_lib::mobile::{
    Config as MobileConfig, DEFAULT_COLD_BYTES_PERCENT, DEFAULT_TARGET_FILL_PERCENT,
    Stressor as Mobile,
};

#[derive(Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct AggressiveOptions {
    /// bytes to try to keep free in aggressive mode
    target_free_bytes: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct MobileOptions {
    /// Target percentage of volume capacity to fill (e.g. 20, 60, 85).
    target_fill_percent: u64,
    /// Percentage of target used bytes held by cold immutable anchor files.
    cold_bytes_percent: u64,
}

impl Default for MobileOptions {
    fn default() -> Self {
        Self {
            target_fill_percent: DEFAULT_TARGET_FILL_PERCENT,
            cold_bytes_percent: DEFAULT_COLD_BYTES_PERCENT,
        }
    }
}

/// The mode in which to run the stressor.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Mode {
    Gentle,
    Aggressive(AggressiveOptions),
    Mobile(MobileOptions),
}

fn main() {
    diagnostics_log::initialize_sync(diagnostics_log::PublishOptions::default());

    // Attempt to load configuration from file.
    let mode = if let Ok(file) = std::fs::File::open("/data/config.json") {
        log::info!("Reading config from json file.");
        serde_json::from_reader(BufReader::new(file)).unwrap()
    } else {
        Mode::Gentle
    };

    log::info!("Config: {mode:?}");

    // Give the system some time to start.
    std::thread::sleep(std::time::Duration::from_secs(10));

    match mode {
        Mode::Aggressive(options) => {
            Aggressive::new("/data", options.target_free_bytes).run(8);
        }
        Mode::Mobile(options) => {
            let config = MobileConfig {
                target_fill_percent: options.target_fill_percent,
                cold_bytes_percent: options.cold_bytes_percent,
                ..Default::default()
            };
            Mobile::new(config).run(8);
        }
        Mode::Gentle => {
            Gentle::new().run(8);
        }
    }
}
