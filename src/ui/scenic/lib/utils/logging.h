// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_UTILS_LOGGING_H_
#define SRC_UI_SCENIC_LIB_UTILS_LOGGING_H_

#include <lib/syslog/cpp/macros.h>

// Flatland verbose logging emits high-volume per-frame and per-transform diagnostics at TRACE
// severity (e.g. `ffx log --set-severity scenic#TRACE`) in non-release (`!NDEBUG`) builds, and is
// compiled out completely in release (`NDEBUG`) builds to avoid runtime overhead.
#define FLATLAND_VERBOSE_LOG_SEVERITY TRACE
#define FLATLAND_VERBOSE_LOG_EXPAND(macro, severity) macro(severity)
#define FLATLAND_VERBOSE_LOG FLATLAND_VERBOSE_LOG_EXPAND(FX_DLOGS, FLATLAND_VERBOSE_LOG_SEVERITY)

namespace utils {

// Returns whether `FLATLAND_VERBOSE_LOG` is currently enabled, so callers can guard expensive
// formatting or multi-line dumps. Always returns `false` in release (`NDEBUG`) builds, matching
// `FLATLAND_VERBOSE_LOG`.
inline bool IsFlatlandVerboseLoggingEnabled() {
#ifndef NDEBUG
  return FLATLAND_VERBOSE_LOG_EXPAND(FX_LOG_IS_ON, FLATLAND_VERBOSE_LOG_SEVERITY);
#else
  return false;
#endif
}

}  // namespace utils

#endif  // SRC_UI_SCENIC_LIB_UTILS_LOGGING_H_
