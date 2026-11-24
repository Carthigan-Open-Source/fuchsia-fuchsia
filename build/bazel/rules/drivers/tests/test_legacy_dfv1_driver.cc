// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef DFV1_DRIVER
#error "deprecated_do_not_use_legacy_dfv1_cc_driver must define DFV1_DRIVER"
#endif

extern "C" {
// NOLINTNEXTLINE(bugprone-reserved-identifier)
extern __attribute__((visibility("default"))) const char __zircon_driver_rec__[] = "legacy_dfv1";
// NOLINTNEXTLINE(bugprone-reserved-identifier)
extern __attribute__((visibility("default"))) const char __zircon_driver_note__[] =
    "legacy_dfv1_note";
}
