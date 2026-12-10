// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/soname.h>
#include <lib/zx/channel.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/syscalls/object.h>
#include <zircon/types.h>

#include <array>
#include <cstdint>
#include <string>
#include <string_view>

#include "debugdata-tests.h"
#include "load-tests.h"

namespace ld::testing {
namespace {

using namespace std::literals;

TYPED_TEST(LdLoadTests, LdsvcConfig) {
  constexpr elfldltl::Soname<> kExecutableName{"ldsvc-config"};
  constexpr std::string_view kConfig = "test-libprefix";
  constexpr int64_t kReturnValue = 17;

  if constexpr (!TestFixture::kRunsLdStartup) {
    GTEST_SKIP() << "test only applies to startup dynamic linker";
  }

  ASSERT_NO_FATAL_FAILURE(this->Init());

  // To prime the mock with a dependency VMO we must discern the actual
  // libprefix for how the test was built to match up where the dependency has
  // been packaged.  The usual test fixture machinery would find that via the
  // PT_INTERP prefix, but that's overridden to match kConfig for the test.
  // Instead, use the build-time record from the dependency.
  ASSERT_NO_FATAL_FAILURE(this->NeededViaLoadSet(  //
      kExecutableName, {"libld-dep-a.so"}));

  // The executable doesn't do anything interesting.  It's redundant with the
  // LdLoadTests.Basic test, except that its PT_INTERP has a prefix so the
  // startup dynamic linker should send the Config() FIDL request.  Load()
  // checks PT_INTERP against kConfig and primes the mock to expect Config().
  ASSERT_NO_FATAL_FAILURE(this->Load(kExecutableName.str(), kConfig));

  EXPECT_EQ(this->Run(), kReturnValue);

  this->ExpectLog("");
}

TYPED_TEST(LdLoadTests, LdsvcConfigNoDeps) {
  constexpr elfldltl::Soname<> kExecutableName{"ldsvc-config-no-deps"};
  constexpr std::string_view kConfig = "test-libprefix";
  constexpr int64_t kReturnValue = 17;

  if constexpr (!TestFixture::kRunsLdStartup) {
    GTEST_SKIP() << "test only applies to startup dynamic linker";
  }

  ASSERT_NO_FATAL_FAILURE(this->Init());

  // This executable has a prefixed PT_INTERP like ldsvc-config, but has no
  // DT_NEEDED dependencies that aren't preloaded.  Load() checks PT_INTERP
  // against kConfig without expecting Config().  Most fixtures then pass no
  // loader service channel at all, so the test verifies that the startup
  // dynamic linker doesn't require one.
  ASSERT_NO_FATAL_FAILURE(this->Load(kExecutableName.str(), kConfig));

  EXPECT_EQ(this->Run(), kReturnValue);

  this->ExpectLog("");
}

TYPED_TEST(LdLoadTests, LdsvcConfigNoDepsWithChannel) {
  constexpr elfldltl::Soname<> kExecutableName{"ldsvc-config-no-deps"};
  constexpr std::string_view kConfig = "test-libprefix";
  constexpr int64_t kReturnValue = 17;

  if constexpr (!TestFixture::kRunsLdStartup) {
    GTEST_SKIP() << "test only applies to startup dynamic linker";
  }

  ASSERT_NO_FATAL_FAILURE(this->Init());

  // Prime a live strict mock loader service with no expectations so any
  // unexpected Config() message will fail the test.
  ASSERT_NO_FATAL_FAILURE(this->LdsvcInit());

  ASSERT_NO_FATAL_FAILURE(this->Load(kExecutableName.str(), kConfig));

  EXPECT_EQ(this->Run(), kReturnValue);

  this->ExpectLog("");
}

TYPED_TEST(LdLoadTests, LdsvcClientEnd) {
  const ::testing::TestInfo* const test_info =
      ::testing::UnitTest::GetInstance()->current_test_info();

  if constexpr (!TestFixture::kRunsLdStartup) {
    GTEST_SKIP() << "test only applies to startup dynamic linker";
  }

  if constexpr (!requires { this->RunWithCustomBootstrap(); }) {
    GTEST_SKIP() << test_info->test_suite_name()
                 << ": custom bootstrap protocol handling not available";
  } else {
    ASSERT_NO_FATAL_FAILURE(this->Init());

    // Fetch the KOID of the (mock) loader service channel the test will get.
    zx_koid_t ldsvc_koid = ZX_KOID_INVALID;
    ASSERT_NO_FATAL_FAILURE(GetKoid(*this->BorrowLdsvc(), ldsvc_koid));
    EXPECT_NE(ldsvc_koid, ZX_KOID_INVALID);

    ASSERT_NO_FATAL_FAILURE(this->Load("ldsvc-client"));

    auto [exit_code, bootstrap_sender] = this->RunWithCustomBootstrap();

    this->ExpectLog("");

    auto describe_exit_code = [exit_code] {
      if (exit_code == ZX_TASK_RETCODE_EXCEPTION_KILL) {
        return "CRASHED"s;
      }
      if (exit_code > 0) {
        return std::to_string(exit_code);
      }
      return std::string(zx_status_get_string(static_cast<zx_status_t>(exit_code)));
    };

    EXPECT_EQ(exit_code, 0) << test_info->test_suite_name() << ": " << describe_exit_code();

    // On successful exit, the test has written a message back on the bootstrap
    // channel.
    std::array<char, 64> buffer;
    zx::channel test_ldsvc_client_end;
    uint32_t actual_bytes, actual_handles;
    zx_status_t status = bootstrap_sender.read(
        0, buffer.data(), test_ldsvc_client_end.reset_and_get_address(),
        static_cast<uint32_t>(buffer.size()), 1, &actual_bytes, &actual_handles);
    ASSERT_EQ(status, ZX_OK) << test_info->test_suite_name() << ": "
                             << zx_status_get_string(status);

    std::string_view bootstrap_reply_text(buffer.data(), actual_bytes);
    EXPECT_EQ(bootstrap_reply_text, "ldsvc-client"sv);

    ASSERT_EQ(actual_handles, 1u);
    ASSERT_TRUE(test_ldsvc_client_end.is_valid());

    // It transferred back the channel it received, should be the same one.
    zx_koid_t test_koid = ZX_KOID_INVALID;
    ASSERT_NO_FATAL_FAILURE(GetKoid(test_ldsvc_client_end, test_koid));
    EXPECT_EQ(test_koid, ldsvc_koid);
  }
}

}  // namespace
}  // namespace ld::testing
