// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef BUILD_BAZEL_RULES_FIDL_TESTS_CC_PARTNER_TESTING_USER_H_
#define BUILD_BAZEL_RULES_FIDL_TESTS_CC_PARTNER_TESTING_USER_H_

#include <fidl/fuchsia.sysmem2/cpp/test_base.h>
#include <fidl/fuchsia.sysmem2/cpp/wire_test_base.h>

class FakeSysmemAllocator : public fidl::testing::TestBase<fuchsia_sysmem2::Allocator> {
  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {}
  void handle_unknown_method(::fidl::UnknownMethodMetadata<fuchsia_sysmem2::Allocator> metadata,
                             ::fidl::UnknownMethodCompleter::Sync& completer) override {}
};

class FakeWireSysmemAllocator : public fidl::testing::WireTestBase<fuchsia_sysmem2::Allocator> {
  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {}
  void handle_unknown_method(::fidl::UnknownMethodMetadata<fuchsia_sysmem2::Allocator> metadata,
                             ::fidl::UnknownMethodCompleter::Sync& completer) override {}
};

#endif  // BUILD_BAZEL_RULES_FIDL_TESTS_CC_PARTNER_TESTING_USER_H_
