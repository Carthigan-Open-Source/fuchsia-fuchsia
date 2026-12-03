// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef PLATFORM_TRACE_H
#define PLATFORM_TRACE_H

#include <lib/trace/event.h>

#include "trace-vthread/event_vthread.h"

#define TRACE_NONCE_DECLARE(x) uint64_t x = TRACE_NONCE()

namespace magma {

class PlatformTrace {
 public:
  // Returns the current time in ticks.
  static uint64_t GetCurrentTicks();
};

}  // namespace magma

#endif  // PLATFORM_TRACE_H
