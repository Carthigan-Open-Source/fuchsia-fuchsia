// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <string_view>

#include <aidl/test/pkg/ITestService.h>
#include <test/base/BaseData.h>
#include <test/pkg/BnTestService.h>
#include <test/pkg/ChildParcelable.h>
#include <test/pkg/ITestService.h>

#ifndef BINDER_STABILITY_SUPPORT
#error "BINDER_STABILITY_SUPPORT must be defined for aidl_ndk targets"
#endif

int main() {
  if (test::base::BaseDataMarker() != 42) {
    return 1;
  }
  if (test::pkg::ChildParcelableMarker() != 42 || test::pkg::ITestServiceMarker() != 42) {
    return 2;
  }
  if (aidl::test::pkg::ITestServiceMarker() != 42) {
    return 3;
  }
  if (std::string_view(aidl::test::pkg::kITestServiceVersion) != "2" ||
      std::string_view(aidl::test::pkg::kITestServiceHash) !=
          "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef" ||
      std::string_view(aidl::test::pkg::kITestServiceStability) != "vintf" ||
      !aidl::test::pkg::kITestServiceStructured) {
    return 4;
  }
  if (stub_binder_ping() != 7) {
    return 5;
  }
  return 0;
}
