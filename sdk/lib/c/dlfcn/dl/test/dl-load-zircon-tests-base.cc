// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "dl-load-zircon-tests-base.h"

#include <fidl/fuchsia.ldsvc/cpp/wire.h>
#include <lib/ld/testing/vdso.h>

namespace dl::testing {

void DlLoadZirconTestsBase::FileCheck(std::string_view filename) {
  Base::FileCheck(filename);
  EXPECT_NE(filename, ld::testing::GetVdsoSoname().str());
}

fit::result<bool, DlLoadZirconTestsBase::File> DlLoadZirconTestsBase::FetchRoot(  //
    Diagnostics& diag, Soname name) {
  FileCheck(name.str());

  // Borrow the client channel handle to the mock loader service and make a
  // fuchsia.ldsvc/Loader.LoadObject request to it.
  fidl::Arena arena;
  auto result = fidl::WireCall(mock_.client())->LoadObject({arena, name.str()});
  EXPECT_TRUE(result.ok());
  auto load_result = result.Unwrap();
  if (load_result->rv == ZX_OK) {
    return fit::ok(File{std::move(load_result->object), diag});
  }

  if (load_result->rv == ZX_ERR_NOT_FOUND) {
    return fit::error{true};
  }

  return fit::error{
      diag.SystemError("fuchsia.ldsvc.Loader/LoadObject(\"", name.str(),
                       "\": ", elfldltl::ZirconError{load_result->rv}),
  };
}

fit::result<bool, DlLoadZirconTestsBase::File> DlLoadZirconTestsBase::Fetch(  //
    Diagnostics& diag, Soname soname) {
  auto result = FetchRoot(diag, soname);
  if (result.is_ok()) {
    return result;
  }
  if (result.error_value()) {  // Expected "not found" case.
    return fit::error{diag.MissingDependency(soname.str())};
  }
  return fit::error{false};  // FetchRoot already diagnosed the unusual error.
}

}  // namespace dl::testing
