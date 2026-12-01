// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_LIB_ELFLDLTL_INCLUDE_LIB_ELFLDLTL_FIDL_H_
#define SRC_LIB_ELFLDLTL_INCLUDE_LIB_ELFLDLTL_FIDL_H_

#include <concepts>
#include <cstddef>
#include <string>
#include <string_view>
#include <type_traits>

namespace elfldltl {

// Matches a C++ FIDL protocol marker class for a @discoverable protocol (as
// generated in <fidl/.../cpp/markers.h>), which defines a compile-time string
// constant kDiscoverableName (such as "fuchsia.ldsvc.Loader").  Evaluating
// std::string{...}.size() as a non-type template argument verifies the name is
// a valid non-null constant expression rather than a runtime pointer.
template <typename Protocol>
concept FidlDiscoverableProtocol = requires {
  { Protocol::kDiscoverableName } -> std::convertible_to<std::string_view>;
  typename std::integral_constant<
      size_t, std::string{std::string_view{Protocol::kDiscoverableName}}.size()>;
};

// Returns the @discoverable name of Protocol as a consteval std::string, for
// composing diagnostic messages inside ConstexprStringMaker lambdas without
// needing std::string literal suffixes, e.g.:
//
//   diag.SystemError([] {
//     return "no " + elfldltl::FidlProtocolName<fuchsia_ldsvc::Loader>() + " channel";
//   });
template <FidlDiscoverableProtocol Protocol>
consteval std::string FidlProtocolName() {
  return std::string{Protocol::kDiscoverableName};
}

// Returns "<Protocol>/<method>" (e.g. "fuchsia.ldsvc.Loader/LoadObject") as a
// consteval std::string for composing inside ConstexprStringMaker lambdas.
template <FidlDiscoverableProtocol Protocol>
consteval std::string FidlMethodName(std::string_view method) {
  std::string name{Protocol::kDiscoverableName};
  name.push_back('/');
  name.append(method);
  return name;
}

// An empty ConstexprStringMaker representing Protocol's @discoverable name.
// This can be passed directly to Diagnostics methods or PrintfDiagnosticsReport
// / OstreamDiagnosticsReport prefixes without wrapping in a lambda.
template <FidlDiscoverableProtocol Protocol>
struct FidlProtocol {
  static constexpr std::string_view kName = Protocol::kDiscoverableName;

  static consteval std::string_view operator()() { return kName; }
};

}  // namespace elfldltl

#endif  // SRC_LIB_ELFLDLTL_INCLUDE_LIB_ELFLDLTL_FIDL_H_
