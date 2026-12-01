// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <leaf_shlib/leaf_shlib.h>
#include <mid_shlib/mid_shlib.h>

__attribute__((visibility("default"))) int MidSharedValue() { return LeafSharedValue() + 4; }
