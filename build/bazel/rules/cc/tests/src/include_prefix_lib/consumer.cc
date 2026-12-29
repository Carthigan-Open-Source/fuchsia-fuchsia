// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "test_prefix/checked_in.h"
#include "test_prefix/generated.h"
#include "test_prefix/include/checked_in.h"

int Consumer() { return CheckedIn() + GENERATED_VALUE; }
