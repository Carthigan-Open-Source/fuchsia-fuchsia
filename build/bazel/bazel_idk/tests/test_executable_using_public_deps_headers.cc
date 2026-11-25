// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// dependency.h is only available via the public `deps` of the library.
#include <dependency.h>
// platform_dependent_header.h includes headers from `hdrs_for_internal_use`.
#include <lib/test_lib/platform_dependent_header.h>
#include <lib/test_lib/test_header.h>

int main() { return SomeFunction() + GetPlatformSpecificValue(); }
