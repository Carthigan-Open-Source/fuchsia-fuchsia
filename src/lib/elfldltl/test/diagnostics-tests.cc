// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/diagnostics.h>
#include <lib/elfldltl/layout.h>
#include <lib/elfldltl/posix.h>
#include <lib/elfldltl/testing/diagnostics.h>
#include <lib/fit/defer.h>

#ifdef __Fuchsia__
#include <lib/elfldltl/zircon.h>
#endif

#include <array>
#include <sstream>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

namespace {

using namespace std::literals;

using elfldltl::testing::ExpectedErrorList;
using elfldltl::testing::ExpectedSingleError;
using elfldltl::testing::ExpectReport;

std::string_view RuntimeOnlyString() { return "runtime"; }

struct StaticConstevalFunctor {
  static consteval std::string_view operator()() { return "functor"; }
};

struct NonConstexprFunctor {
  std::string_view operator()() const { return "runtime"; }
};

struct ConvertibleToSv {
  explicit(false) constexpr operator std::string_view() const { return "custom"; }
};

constexpr auto kLongStdString = [] {
  return "a compile-time string that is definitely longer than short string optimization!"s;
};
constexpr auto kConstevalStdString = [] consteval {
  return "consteval "s + "std::string exceeding SSO buffer length 1234567890"s;
};
constexpr auto kStaticLambda = [] static { return "static lambda"sv; };
constexpr auto kCStringLambda = [] { return "cstr"; };
constexpr auto kCustomSvLambda = [] { return ConvertibleToSv{}; };
constexpr auto kRuntimeLambda = [] { return RuntimeOnlyString(); };
constexpr auto kIntLambda = [] { return 42; };
constexpr auto kNullLambda = [] -> const char* { return nullptr; };

static_assert(elfldltl::ConstexprStringMaker<decltype(kLongStdString)>);
static_assert(elfldltl::ConstexprStringMaker<decltype(kConstevalStdString)>);
static_assert(elfldltl::ConstexprStringMaker<decltype(kStaticLambda)>);
static_assert(elfldltl::ConstexprStringMaker<decltype(kCStringLambda)>);
static_assert(elfldltl::ConstexprStringMaker<decltype(kCustomSvLambda)>);
static_assert(elfldltl::ConstexprStringMaker<StaticConstevalFunctor>);

static_assert(!elfldltl::ConstexprStringMaker<decltype(kRuntimeLambda)>);
static_assert(!elfldltl::ConstexprStringMaker<decltype(kIntLambda)>);
static_assert(!elfldltl::ConstexprStringMaker<decltype(kNullLambda)>);
static_assert(!elfldltl::ConstexprStringMaker<NonConstexprFunctor>);
static_assert(!elfldltl::ConstexprStringMaker<std::string_view>);
static_assert(!elfldltl::ConstexprStringMaker<const char*>);
static_assert(!elfldltl::ConstexprStringMaker<const char (&)[5]>);
static_assert(!elfldltl::ConstexprStringMaker<int>);

TEST(ElfldltlDiagnosticsTests, PrintfDiagnosticsReport) {
  char* buffer = nullptr;
  auto cleanup = fit::defer([&buffer]() { free(buffer); });
  auto printer = [&buffer](const char* format, auto&&... args) {
    asprintf(&buffer, format, std::forward<decltype(args)>(args)...);
  };

  constexpr uint32_t kPrefixValue = 42;
  constexpr std::string_view kPrefixStringView = ": ";
  auto report =
      elfldltl::PrintfDiagnosticsReport(printer, "prefix", kPrefixValue, kPrefixStringView);

  constexpr std::string_view kStringViewArg = "foo";
  constexpr uint32_t kValue32 = 123;
  constexpr uint64_t kValue64 = 456;
  constexpr uint32_t kOffset32 = 0x123;
  constexpr uint64_t kOffset64 = 0x456;
  constexpr uint32_t kAddress32 = 0x1234;
  constexpr uint64_t kAddress64 = 0x4567;
  constexpr int32_t kSigned32 = -123;
  constexpr int64_t kSigned64 = -456;
  decltype(auto) retval = report(  //
      kStringViewArg, kValue32, "bar", kValue64, elfldltl::FileOffset{kOffset32},
      elfldltl::FileOffset{kOffset64}, elfldltl::FileAddress{kAddress32},
      elfldltl::FileAddress{kAddress64}, " field32", elfldltl::Elf32<>::Addr{kValue32}, " field64",
      elfldltl::Elf64<>::Addr{kValue64}, " signed32", kSigned32, " signed64", kSigned64,
      " sfield32", elfldltl::Elf32<>::Addend{kSigned32}, " sfield64",
      elfldltl::Elf64<>::Addend{kSigned64});

  static_assert(std::is_same_v<decltype(retval), bool>);
  EXPECT_TRUE(retval);

  EXPECT_STREQ(
      "prefix 42: foo 123bar 456"
      " at file offset 0x123 at file offset 0x456"
      " at relative address 0x1234 at relative address 0x4567"
      " field32 123 field64 456"
      " signed32 -123 signed64 -456"
      " sfield32 -123 sfield64 -456",
      buffer);
}

// clang-format off
// clang-format is all confused for some reason
TEST(ElfldltlDiagnosticsTests, PrintfDiagnosticsReportSystemErrors) {
  {
    std::array<char, 50> buffer{};
    auto printer = [&buffer](const char* format, auto&&... args) {
      snprintf(buffer.data(), buffer.size(), format, std::forward<decltype(args)>(args)...);
    };

    auto report = elfldltl::PrintfDiagnosticsReport(printer);
    ASSERT_TRUE(report(elfldltl::PosixError{EPERM}));

    ASSERT_EQ(buffer.back(), '\0');
    EXPECT_STREQ(strerror(EPERM), buffer.data());
  }
#ifdef __Fuchsia__
  {
    std::array<char, 50> buffer{};
    auto printer = [&buffer](const char* format, auto&&... args) {
      snprintf(buffer.data(), buffer.size(), format, std::forward<decltype(args)>(args)...);
    };

    auto report = elfldltl::PrintfDiagnosticsReport(printer);
    ASSERT_TRUE(report(elfldltl::ZirconError{ZX_ERR_NOT_SUPPORTED}));

    ASSERT_EQ(buffer.back(), '\0');
    EXPECT_STREQ(zx_status_get_string(ZX_ERR_NOT_SUPPORTED), buffer.data());
  }
#endif
}
// clang-format on

TEST(ElfldltlDiagnosticsTests, Trap) {
  auto diag = elfldltl::TrapDiagnostics();

  EXPECT_EQ(1u, diag.errors());
  ASSERT_DEATH(diag.FormatError("errors are fatal"), "");

  EXPECT_EQ(1u, diag.warnings());
  ASSERT_DEATH(diag.FormatWarning("warnings are fatal"), "");
}

TEST(ElfldltlDiagnosticsTests, OneString) {
  std::string error = "no error";
  auto diag = elfldltl::OneStringDiagnostics(error);

  EXPECT_FALSE(diag.FormatError("first error"));
  EXPECT_EQ(error, "first error");
  EXPECT_EQ(1u, diag.errors());

  EXPECT_FALSE(diag.FormatError("second error"));
  EXPECT_EQ(error, "second error");
  EXPECT_EQ(2u, diag.errors());

  EXPECT_FALSE(diag.FormatWarning("warning"));
  EXPECT_EQ(error, "warning");
  EXPECT_EQ(1u, diag.warnings());
  EXPECT_EQ(2u, diag.errors());
}

TEST(ElfldltlDiagnosticsTests, CollectStrings) {
  std::vector<std::string> errors;
  const elfldltl::DiagnosticsFlags flags = {.multiple_errors = true};
  auto diag = elfldltl::CollectStringsDiagnostics(errors, flags);

  EXPECT_EQ(0u, diag.errors());
  EXPECT_EQ(0u, diag.warnings());

  EXPECT_TRUE(diag.FormatError("first error"));
  EXPECT_EQ(1u, errors.size());
  EXPECT_EQ(0u, diag.warnings());
  EXPECT_EQ(1u, diag.errors());

  EXPECT_TRUE(diag.FormatError("second error"));
  EXPECT_EQ(2u, errors.size());
  EXPECT_EQ(0u, diag.warnings());
  EXPECT_EQ(2u, diag.errors());

  EXPECT_TRUE(diag.FormatWarning("warning"));
  EXPECT_EQ(3u, errors.size());
  EXPECT_EQ(1u, diag.warnings());
  EXPECT_EQ(2u, diag.errors());

  ASSERT_GE(errors.size(), 3u);
  EXPECT_EQ(errors[0], "first error");
  EXPECT_EQ(errors[1], "second error");
  EXPECT_EQ(errors[2], "warning");
}

TEST(ElfldltlDiagnosticsTests, Ostream) {
  std::stringstream sstr;
  const elfldltl::DiagnosticsFlags flags = {.multiple_errors = true};
  auto diag = elfldltl::OstreamDiagnostics(sstr, flags, 'a', 1, ":");

  EXPECT_EQ(0u, diag.errors());
  EXPECT_EQ(0u, diag.warnings());

  EXPECT_TRUE(diag.FormatError("first error"));
  EXPECT_EQ(1u, diag.errors());

  EXPECT_TRUE(diag.FormatError("second error"));
  EXPECT_EQ(2u, diag.errors());

  EXPECT_TRUE(diag.FormatWarning("warning"));
  EXPECT_EQ(1u, diag.warnings());
  EXPECT_EQ(2u, diag.errors());

  EXPECT_EQ(sstr.str(),
            "a1:first error\n"
            "a1:second error\n"
            "a1:warning\n");
}

template <size_t... Args>
constexpr auto CreateExpect(std::index_sequence<Args...>) {
  return ExpectedSingleError{"error ", Args...};
}

template <typename Diag, size_t... Args>
constexpr auto CreateError(Diag& diag, std::index_sequence<Args...>) {
  diag.FormatError("error ", Args...);
}

TEST(ElfldltlDiagnosticsTests, FormatErrorVariadic) {
  {
    ExpectedSingleError expected("abc ", 123ull, " --- ", 45678910);
    expected.FormatError("abc ", 123ull, " --- ", 45678910);
  }
  {
    auto expected = CreateExpect(std::make_index_sequence<20>{});
    CreateError(expected, std::make_index_sequence<20>{});
  }
}

TEST(ElfldltlDiagnosticsTests, ResourceLimit) {
  {
    ExpectedSingleError expected("error", ": maximum 501 < requested ", 723);
    expected.ResourceLimit<501>("error", 723);
  }
}

TEST(ElfldltlDiagnosticsTests, SystemError) {
  {
    ExpectedSingleError expected("error", elfldltl::PosixError{EPERM});
    expected.SystemError("error", elfldltl::PosixError{EPERM});
  }
#ifdef __Fuchsia__
  {
    ExpectedSingleError expected("error", elfldltl::ZirconError{ZX_ERR_NOT_SUPPORTED});
    expected.SystemError("error", elfldltl::ZirconError{ZX_ERR_NOT_SUPPORTED});
  }
#endif
}

TEST(ElfldltlDiagnosticsTests, ExpectedErrorList) {
  ExpectedErrorList expected{
      ExpectReport{"abc ", 123},
      ExpectReport{"def ", 456},
  };
  expected.FormatError("abc ", 123);
  expected.FormatError("def ", 456);
}

TEST(ElfldltlDiagnosticsTests, OutOfMemory) {
  {
    ExpectedSingleError expected("cannot allocate ", 723, " bytes for ", "test");
    expected.OutOfMemory("test", 723);
  }
}

TEST(ElfldltlDiagnosticsTests, ConstexprStringMaker) {
  // A lambda with captures is not an empty type, so it can't be a maker.
  int x = 1;
  auto capturing = [x] { return x ? "a" : "b"; };
  static_assert(!elfldltl::ConstexprStringMaker<decltype(capturing)>);

  // Verify PrintfDiagnosticsReport folds ConstexprStringMaker into the format
  // string with zero extra runtime arguments (and escapes '%').
  {
    std::string observed_format;
    size_t observed_argc = 0;
    std::array<char, 128> buffer{};
    auto printer = [&](const char* format, auto&&... args) {
      observed_format = format;
      observed_argc = sizeof...(args);
      snprintf(buffer.data(), buffer.size(), format, std::forward<decltype(args)>(args)...);
    };

    auto diag =
        elfldltl::Diagnostics(elfldltl::PrintfDiagnosticsReport(printer, [] { return "pre: "s; }));

    EXPECT_FALSE(diag.FormatError([] { return "hello "s + "world"; }, 42u));
    EXPECT_EQ(observed_format, "pre: hello world %u");
    EXPECT_EQ(observed_argc, 1u);
    EXPECT_STREQ(buffer.data(), "pre: hello world 42");

    EXPECT_FALSE(diag.FormatError([] { return "100% done"; }, 7u));
    EXPECT_EQ(observed_format, "pre: 100%% done %u");
    EXPECT_EQ(observed_argc, 1u);
    EXPECT_STREQ(buffer.data(), "pre: 100% done 7");

    // Zero runtime arguments total: passed as ("%s", literal) without doubling
    // '%' so snprintf/fprintf wrappers stay -Wformat-security clean.
    EXPECT_FALSE(diag.SystemError([] consteval { return "100% literal only"s; }));
    EXPECT_EQ(observed_format, "%s");
    EXPECT_EQ(observed_argc, 1u);
    EXPECT_STREQ(buffer.data(), "pre: 100% literal only");

    // Mixed string_view first arg + ConstexprStringMaker variadic arg.
    EXPECT_FALSE(diag.FormatError("value ", [] static { return "is 50%"sv; }, 9u));
    EXPECT_EQ(observed_format, "pre: %.*sis 50%% %u");
    EXPECT_EQ(observed_argc, 3u);
    EXPECT_STREQ(buffer.data(), "pre: value is 50% 9");

    // A maker passed straight to the report callable, without Diagnostics
    // normalizing it first, is folded the same way whatever its
    // cv-qualification and value category.
    constexpr auto kDirect = [] { return "direct 100%"s; };
    auto report = elfldltl::PrintfDiagnosticsReport(printer, [] { return "pre: "s; });
    EXPECT_TRUE(report(static_cast<decltype(kDirect)&&>(kDirect), 5u));
    EXPECT_EQ(observed_format, "pre: direct 100%% %u");
    EXPECT_EQ(observed_argc, 1u);
    EXPECT_STREQ(buffer.data(), "pre: direct 100% 5");
    EXPECT_TRUE(report(kDirect));
    EXPECT_EQ(observed_format, "%s");
    EXPECT_EQ(observed_argc, 1u);
    EXPECT_STREQ(buffer.data(), "pre: direct 100%");

    // Ensure FprintfDiagnosticsReport compiles cleanly with zero runtime args.
    if (elfldltl::testing::ReportTypeCheck::guard_call()) {
      auto fdiag = elfldltl::Diagnostics(elfldltl::FprintfDiagnosticsReport(stderr));
      fdiag.SystemError([] { return "compile check"s; });
    }
  }

  // OstreamDiagnostics with prefix, first-arg, and variadic lambdas.
  {
    std::stringstream sstr;
    const elfldltl::DiagnosticsFlags flags = {.multiple_errors = true};
    auto diag = elfldltl::OstreamDiagnostics(sstr, flags, [] { return "tag: "s; });

    EXPECT_TRUE(diag.FormatError([] { return "first "s + "error"; }));
    EXPECT_TRUE(diag.FormatWarning([] { return "warn: "s; }, [] { return "detail"sv; }));
    EXPECT_EQ(sstr.str(),
              "tag: first error\n"
              "tag: warn: detail\n");

    // The report callable itself also takes a maker as its first argument,
    // when it's called directly rather than via Diagnostics.
    std::stringstream direct;
    auto report = elfldltl::OstreamDiagnosticsReport(direct, [] { return "tag: "s; });
    EXPECT_TRUE(report([] { return "direct "s; }, [] { return "report"sv; }));
    EXPECT_EQ(direct.str(), "tag: direct report\n");
  }

  // OneStringDiagnostics and CollectStringsDiagnostics.
  {
    std::string error;
    auto diag = elfldltl::OneStringDiagnostics(error);
    EXPECT_FALSE(diag.SystemError([] { return "one "s + "string"; }));
    EXPECT_EQ(error, "one string");
  }
  {
    std::vector<std::string> errors;
    const elfldltl::DiagnosticsFlags flags = {.multiple_errors = true};
    auto diag = elfldltl::CollectStringsDiagnostics(errors, flags);
    EXPECT_TRUE(diag.FormatError([] { return "collected "s + "one"; }));
    EXPECT_TRUE(diag.FormatWarning([] { return "collected "s + "two"; }));
    ASSERT_EQ(errors.size(), 2u);
    EXPECT_EQ(errors[0], "collected one");
    EXPECT_EQ(errors[1], "collected two");
  }

  // ExpectReport / ExpectedSingleError / ResourceLimit / OutOfMemory.
  {
    ExpectedSingleError expected("computed error ", 123);
    expected.FormatError([] { return "computed "s + "error "; }, 123);
  }
  {
    ExpectedSingleError expected([] { return "computed "s + "warning"; });
    expected.FormatWarning("computed warning");
  }
  {
    ExpectedSingleError expected("limit", ": maximum 501 < requested ", 723);
    expected.ResourceLimit<501>([] { return "lim"s + "it"; }, 723);
  }
  {
    ExpectedSingleError expected("dyn", ": maximum", 10u, " < requested", 20u);
    expected.ResourceLimit(10u, [] { return "d"s + "yn"; }, 20u);
  }
  {
    ExpectedSingleError expected("cannot allocate ", 723, " bytes for ", "buffer");
    expected.OutOfMemory([] { return "buf"s + "fer"; }, 723);
  }

  // ExpectReport called directly as a Report callable, without Diagnostics
  // normalizing the arguments first.  A maker works in any position.
  {
    ExpectReport expected{"direct ", "report"};
    EXPECT_TRUE(expected([] { return "dir"s + "ect "; }, [] { return "rep"s + "ort"; }));
  }
}

}  // namespace
