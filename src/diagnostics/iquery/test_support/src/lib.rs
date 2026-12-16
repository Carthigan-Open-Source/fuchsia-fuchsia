// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(not(target_os = "fuchsia"))]
extern crate fidl_fuchsia_component_decl_common as fidl_fuchsia_component_decl;

mod test_support;
pub use test_support::*;
