// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <top_shlib/top_shlib.h>

int main() { return (TopSharedValue() + TopInlineValue()) == 17 ? 0 : 1; }
