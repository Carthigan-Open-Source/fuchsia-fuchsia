// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/diagnostics-ostream.h>
#include <lib/elfldltl/diagnostics.h>
#include <lib/elfldltl/fidl.h>
#include <lib/elfldltl/testing/diagnostics.h>

#include <array>
#include <cstdio>
#include <sstream>
#include <string>
#include <string_view>
#include <utility>

#include <gtest/gtest.h>

#ifdef __Fuchsia__
#include <fidl/fuchsia.ldsvc/cpp/markers.h>
#endif

namespace {

using elfldltl::testing::ExpectedSingleError;

struct MockDiscoverableProtocol {
  static constexpr char kDiscoverableName[] = "fuchsia.example.Mock";
};

struct NotDiscoverableProtocol {};

struct RuntimeNameProtocol {
  static inline const char* kDiscoverableName = "runtime";
};

struct NullNameProtocol {
  static constexpr const char* kDiscoverableName = nullptr;
};

static_assert(elfldltl::FidlDiscoverableProtocol<MockDiscoverableProtocol>);
static_assert(!elfldltl::FidlDiscoverableProtocol<NotDiscoverableProtocol>);
static_assert(!elfldltl::FidlDiscoverableProtocol<RuntimeNameProtocol>);
static_assert(!elfldltl::FidlDiscoverableProtocol<NullNameProtocol>);
static_assert(!elfldltl::FidlDiscoverableProtocol<int>);

static_assert(elfldltl::ConstexprStringMaker<elfldltl::FidlProtocol<MockDiscoverableProtocol>>);
static_assert(elfldltl::FidlProtocol<MockDiscoverableProtocol>::kName == "fuchsia.example.Mock");
static_assert(elfldltl::FidlProtocolName<MockDiscoverableProtocol>() == "fuchsia.example.Mock");
static_assert(elfldltl::FidlMethodName<MockDiscoverableProtocol>("DoThing") ==
              "fuchsia.example.Mock/DoThing");

#ifdef __Fuchsia__
static_assert(elfldltl::FidlDiscoverableProtocol<fuchsia_ldsvc::Loader>);
static_assert(elfldltl::ConstexprStringMaker<elfldltl::FidlProtocol<fuchsia_ldsvc::Loader>>);
static_assert(elfldltl::FidlProtocol<fuchsia_ldsvc::Loader>::kName == "fuchsia.ldsvc.Loader");
static_assert(elfldltl::FidlProtocolName<fuchsia_ldsvc::Loader>() == "fuchsia.ldsvc.Loader");
static_assert(elfldltl::FidlMethodName<fuchsia_ldsvc::Loader>("LoadObject") ==
              "fuchsia.ldsvc.Loader/LoadObject");
#endif

template <elfldltl::FidlDiscoverableProtocol Protocol>
void TestProtocolDiagnostics(std::string_view expected_name) {
  // Single-argument lambda composed with FidlProtocolName.
  {
    const std::string expected_msg = "no " + std::string{expected_name} + " channel";
    ExpectedSingleError expected(expected_msg);
    expected.SystemError(
        [] { return "no " + elfldltl::FidlProtocolName<Protocol>() + " channel"; });
  }

  // Composed with FidlMethodName and folded into PrintfDiagnosticsReport with
  // zero extra string arguments.
  {
    std::string observed_format;
    size_t observed_argc = 0;
    std::array<char, 128> buffer{};
    auto printer = [&](const char* format, auto&&... args) {
      observed_format = format;
      observed_argc = sizeof...(args);
      snprintf(buffer.data(), buffer.size(), format, std::forward<decltype(args)>(args)...);
    };

    auto diag = elfldltl::Diagnostics(elfldltl::PrintfDiagnosticsReport(printer));
    EXPECT_FALSE(diag.SystemError(
        [] { return elfldltl::FidlMethodName<Protocol>("LoadObject") + " failed:"; }, 42u));
    EXPECT_EQ(observed_format, std::string{expected_name} + "/LoadObject failed: %u");
    EXPECT_EQ(observed_argc, 1u);
    EXPECT_EQ(std::string_view{buffer.data()},
              std::string{expected_name} + "/LoadObject failed: 42");
  }

  // Direct FidlProtocol<Protocol>{} functor without a lambda wrapper (in both
  // prefix and argument positions).
  {
    std::stringstream sstr;
    auto diag = elfldltl::OstreamDiagnostics(sstr, {.multiple_errors = true},
                                             elfldltl::FidlProtocol<Protocol>{}, ": ");
    EXPECT_TRUE(diag.SystemError("cannot send ", elfldltl::FidlProtocol<Protocol>{}, " request"));
    EXPECT_EQ(sstr.str(), std::string{expected_name} + ": cannot send " +
                              std::string{expected_name} + " request\n");
  }
}

TEST(ElfldltlFidlTests, MockProtocol) {
  TestProtocolDiagnostics<MockDiscoverableProtocol>("fuchsia.example.Mock");
}

#ifdef __Fuchsia__
TEST(ElfldltlFidlTests, FuchsiaLdsvcLoader) {
  TestProtocolDiagnostics<fuchsia_ldsvc::Loader>("fuchsia.ldsvc.Loader");
}
#endif

}  // namespace
