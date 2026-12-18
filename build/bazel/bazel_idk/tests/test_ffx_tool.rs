// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// ffx embeds and extracts build version information in the `.ffx_build` link
// section (injected into the versioned binary by `ffx_apply_version`).
#[used]
#[unsafe(no_mangle)]
#[cfg_attr(target_os = "macos", unsafe(link_section = ".FFX_BUILD,.ffx_build"))]
#[cfg_attr(not(target_os = "macos"), unsafe(link_section = ".ffx_build"))]
static BUILD_VERSION: [u8; 64] = [b'v'; 64];

fn main() {}
