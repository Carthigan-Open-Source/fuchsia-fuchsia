// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use vx_processargs::{
    PA_DIRECTORY_REQUEST, PA_NS_DIR, ZX_PROCARGS_HEADER_SIZE, ZX_PROCARGS_PROTOCOL,
    ZX_PROCARGS_VERSION, pa_hnd, pa_hnd_arg, pa_hnd_type, validate_header_fields,
};

#[test]
fn pa_hnd_and_header_validation() {
    let h = pa_hnd(PA_NS_DIR, 7);
    assert_eq!(pa_hnd_type(h), PA_NS_DIR);
    assert_eq!(pa_hnd_arg(h), 7);
    assert_eq!(pa_hnd_type(pa_hnd(PA_DIRECTORY_REQUEST, 0)), PA_DIRECTORY_REQUEST);

    assert_eq!(
        validate_header_fields(
            ZX_PROCARGS_PROTOCOL,
            ZX_PROCARGS_VERSION,
            ZX_PROCARGS_HEADER_SIZE,
            64,
            4
        ),
        Some(ZX_PROCARGS_HEADER_SIZE as usize)
    );
    // Bad protocol, bad version, misaligned offset, offset < header size, or out of bounds.
    assert_eq!(
        validate_header_fields(0, ZX_PROCARGS_VERSION, ZX_PROCARGS_HEADER_SIZE, 64, 4),
        None
    );
    assert_eq!(
        validate_header_fields(ZX_PROCARGS_PROTOCOL, 0, ZX_PROCARGS_HEADER_SIZE, 64, 4),
        None
    );
    assert_eq!(validate_header_fields(ZX_PROCARGS_PROTOCOL, ZX_PROCARGS_VERSION, 38, 64, 4), None);
    assert_eq!(validate_header_fields(ZX_PROCARGS_PROTOCOL, ZX_PROCARGS_VERSION, 32, 64, 4), None);
    assert_eq!(validate_header_fields(ZX_PROCARGS_PROTOCOL, ZX_PROCARGS_VERSION, 36, 48, 4), None);
}
