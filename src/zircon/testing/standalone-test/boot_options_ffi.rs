// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! C ABI for parsing `boot-options.txt` via the Rust `boot_options` crate in
//! `standalone-test`.

use std::{fmt, str};

use boot_options::{BootOptions, RamReservation};
use boot_options_ffi_bindings::StandaloneBootOptionsFfi;
use zr::slice_from_raw_parts_mut;

struct NoopWriter;

impl fmt::Write for NoopWriter {
    fn write_str(&mut self, _s: &str) -> fmt::Result {
        Ok(())
    }
}

/// Parses `cmdline` via [`BootOptions::set`] and writes the extracted subset of
/// fields to `out`.
///
/// # Safety
///
/// If `cmdline_len > 0`, `cmdline` must be valid for reads and writes of
/// `cmdline_len` bytes for the duration of this call and must not alias `out`.
/// `out` must be either null or properly aligned and valid for writing a
/// `StandaloneBootOptionsFfi`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_standalone_parse_boot_options(
    cmdline: *mut u8,
    cmdline_len: usize,
    out: *mut StandaloneBootOptionsFfi,
) -> bool {
    if out.is_null() || (cmdline_len > 0 && cmdline.is_null()) {
        return false;
    }

    // SAFETY: If `cmdline_len > 0`, `cmdline` is non-null and the caller
    // guarantees it is valid for reads and writes of `cmdline_len` bytes
    // without aliasing `out`.
    let bytes = unsafe { slice_from_raw_parts_mut(cmdline, cmdline_len) };

    let Ok(cmdline) = str::from_utf8_mut(bytes) else {
        return false;
    };

    let mut options = BootOptions::new();
    options.set(cmdline, &mut NoopWriter);

    let ram: Option<RamReservation> = options.test_ram_reserve.into();
    let (
        has_test_ram_reserve,
        test_ram_reserve_size,
        has_test_ram_reserve_paddr,
        test_ram_reserve_paddr,
    ) = match ram {
        Some(ram) => {
            let paddr: Option<u64> = ram.paddr.into();
            (true, ram.size, paddr.is_some(), paddr.unwrap_or(0))
        }
        None => (false, 0, false, 0),
    };

    let result = StandaloneBootOptionsFfi {
        lockup_detector_heartbeat_period_ms: options.lockup_detector_heartbeat_period_ms,
        lockup_detector_fair_starvation_threshold_ms: options
            .lockup_detector_fair_starvation_threshold_ms,
        lockup_detector_fair_starvation_relief_ms: options
            .lockup_detector_fair_starvation_relief_ms,
        lockup_detector_fair_starvation_relief_window_ms: options
            .lockup_detector_fair_starvation_relief_window_ms,
        test_ram_reserve_size,
        test_ram_reserve_paddr,
        lockup_detector_fair_starvation_relief_percent: options
            .lockup_detector_fair_starvation_relief_percent,
        always_use_next_vdso: options.always_use_next_vdso,
        lockup_detector_fair_starvation_exception: options
            .lockup_detector_fair_starvation_exception,
        has_test_ram_reserve,
        has_test_ram_reserve_paddr,
    };

    // SAFETY: `out` is non-null, and the caller guarantees it is properly
    // aligned and valid for writing a `StandaloneBootOptionsFfi`.
    unsafe { out.write(result) };
    true
}
