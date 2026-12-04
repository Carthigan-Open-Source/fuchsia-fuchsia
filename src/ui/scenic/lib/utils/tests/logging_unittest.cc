// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/utils/logging.h"

#include <lib/syslog/cpp/log_level.h>
#include <lib/syslog/cpp/log_settings.h>

#include <gtest/gtest.h>

namespace utils::test {
namespace {

class ScopedMinLogSeverity {
 public:
  explicit ScopedMinLogSeverity(fuchsia_logging::RawLogSeverity severity)
      : previous_(fuchsia_logging::GetMinLogSeverity()) {
    fuchsia_logging::LogSettingsBuilder()
        .WithMinLogSeverity(severity)
        .DisableInterestListener()
        .BuildAndInitialize();
  }

  ~ScopedMinLogSeverity() {
    fuchsia_logging::LogSettingsBuilder()
        .WithMinLogSeverity(previous_)
        .DisableInterestListener()
        .BuildAndInitialize();
  }

 private:
  const fuchsia_logging::RawLogSeverity previous_;
};

TEST(LoggingTest, IsFlatlandVerboseLoggingEnabledTracksSeverityAndBuildMode) {
  {
    ScopedMinLogSeverity guard(fuchsia_logging::LogSeverity::Warn);
    EXPECT_FALSE(IsFlatlandVerboseLoggingEnabled());
  }
  {
    ScopedMinLogSeverity guard(fuchsia_logging::LogSeverity::Info);
    EXPECT_FALSE(IsFlatlandVerboseLoggingEnabled());
  }
  {
    ScopedMinLogSeverity guard(fuchsia_logging::LogSeverity::Debug);
    EXPECT_FALSE(IsFlatlandVerboseLoggingEnabled());
  }
  {
    ScopedMinLogSeverity guard(fuchsia_logging::LogSeverity::Trace);
#ifndef NDEBUG
    EXPECT_TRUE(IsFlatlandVerboseLoggingEnabled());
#else
    EXPECT_FALSE(IsFlatlandVerboseLoggingEnabled());
#endif
  }
}

TEST(LoggingTest, FlatlandVerboseLogEvaluatesStreamLazily) {
  int eval_count = 0;

  {
    ScopedMinLogSeverity guard(fuchsia_logging::LogSeverity::Info);
    FLATLAND_VERBOSE_LOG << (++eval_count);
    EXPECT_EQ(eval_count, 0);
  }
  {
    ScopedMinLogSeverity guard(fuchsia_logging::LogSeverity::Debug);
    FLATLAND_VERBOSE_LOG << (++eval_count);
    EXPECT_EQ(eval_count, 0);
  }
  {
    ScopedMinLogSeverity guard(fuchsia_logging::LogSeverity::Trace);
    FLATLAND_VERBOSE_LOG << (++eval_count);
#ifndef NDEBUG
    EXPECT_EQ(eval_count, 1);
#else
    EXPECT_EQ(eval_count, 0);
#endif
  }
}

}  // namespace
}  // namespace utils::test
