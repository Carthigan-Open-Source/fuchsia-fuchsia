// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <zx_lib/public.h>

int zx_consumer_call() {
  return zx_library_test_call([] { return 0; });
}
