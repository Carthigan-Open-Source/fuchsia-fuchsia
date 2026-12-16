// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Test that we can include headers from //zircon/system/public. The mechanism
// differs for zx libraries depending on whether targeting Fuchsia or not.
#include <zircon/types.h>
zx_handle_t my_handle = ZX_HANDLE_INVALID;

#if !defined(_ALL_SOURCE)
#error "`_ALL_SOURCE` should be defined when not using a Zircon-specific toolchain."
#endif
