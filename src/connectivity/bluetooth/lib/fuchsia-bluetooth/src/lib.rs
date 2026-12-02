// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Utilities for Bluetooth development.

#[cfg(not(target_os = "fuchsia"))]
extern crate fidl_fuchsia_bluetooth_bredr_common as fidl_fuchsia_bluetooth_bredr;
#[cfg(not(target_os = "fuchsia"))]
extern crate fidl_fuchsia_bluetooth_common as fidl_fuchsia_bluetooth;
#[cfg(not(target_os = "fuchsia"))]
extern crate fidl_fuchsia_bluetooth_le_common as fidl_fuchsia_bluetooth_le;
#[cfg(not(target_os = "fuchsia"))]
extern crate fidl_fuchsia_bluetooth_sys_common as fidl_fuchsia_bluetooth_sys;
#[cfg(not(target_os = "fuchsia"))]
extern crate fidl_fuchsia_hardware_audio_common as fidl_fuchsia_hardware_audio;

pub mod constants;

/// Lists of Bluetooth SIG assigned numbers and conversion functions
pub mod assigned_numbers;
/// The DetachableMap type
pub mod detachable_map;
/// Bluetooth Error type
pub mod error;
pub use error::Error;

/// Tools for writing asynchronous expectations in tests
#[macro_use]
pub mod expectation;
/// Extension traits and functions for interfacing with the Inspect API
pub mod inspect;
/// Convenience functions and types for working with the BR/EDR Profile API
pub mod profile;
/// Common Bluetooth type extensions
pub mod types;
/// Frequently Used Functions
pub mod util;
