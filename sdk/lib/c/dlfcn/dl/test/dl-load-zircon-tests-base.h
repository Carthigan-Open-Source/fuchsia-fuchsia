// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_C_DLFCN_DL_TEST_DL_LOAD_ZIRCON_TESTS_BASE_H_
#define LIB_C_DLFCN_DL_TEST_DL_LOAD_ZIRCON_TESTS_BASE_H_

#include <lib/elfldltl/vmar-loader.h>
#include <lib/elfldltl/vmo.h>
#include <lib/ld/testing/mock-loader-service.h>

#include "../runtime-dynamic-linker.h"
#include "dl-load-tests-base.h"

namespace dl::testing {

// DlLoadZirconTestsBase contains Fuchsia-specific types and logic for running
// tests on Fuchsia. This subclass overrides methods from DlLoadTestsBase as
// needed to test Fuchsia-specific behavior. In particular, this class provides
// a MockLoaderServiceForTest that tests should use in the place of the normal
// system loader service so as to interact with the Expect/Needed API. The
// Expect/Needed API verifies that modules and/or dependencies were loaded by
// the fuchsia.ldsvc.Loader as expected.
class DlLoadZirconTestsBase : public DlLoadTestsBase {
 public:
  static constexpr std::string_view kName = "DlImplLoadZirconTests";

  using Base = DlLoadTestsBase;
  using File = elfldltl::VmoFile<Diagnostics>;
  using Loader = elfldltl::LocalVmarLoader;
  using SystemError = elfldltl::ZirconError;

  // `ExpectRootModule` will prime the mock loader with the root module and
  // register an expectation for it. Usually, `ExpectRootModule` is used for the
  // module that is being `dlopen`-ed and should be called before `Needed` for
  // the mock loader to expect to load the root module before its dependencies.
  constexpr void ExpectRootModule(std::string_view name) { mock_.ExpectRootModule(name); }

  constexpr void ExpectMissing(std::string_view name) { mock_.ExpectMissing(name); }

  // `Needed` registers the ordered set of dependencies the mock loader is
  // expected to load. Likewise, tests must intersperse calls to all
  // Expect*/Needed methods in the order they are expected to be received by
  // the mock loader.
  constexpr void Needed(std::initializer_list<std::string_view> names) { mock_.Needed(names); }

  constexpr void Needed(std::initializer_list<std::pair<std::string_view, bool>> name_found_pairs) {
    mock_.Needed(name_found_pairs);
  }

  void CallWithLdsvcInstalled(fit::closure func) { mock_.CallWithLdsvcInstalled(std::move(func)); }

  void VerifyAndClearNeeded() { mock_.VerifyAndClearExpectations(); }

  constexpr FetchRootApi<Loader> auto fetch_root_function() {
    return [this](Diagnostics& diag, Soname name) { return FetchRoot(diag, name); };
  }

  constexpr auto prefetch_function() { return ld::NoPrefetch; }

  constexpr auto fetch_function() {
    return [this](Diagnostics& diag, Soname soname, auto& module) { return Fetch(diag, soname); };
  }

 private:
  // Calls Base::FileCheck and includes an additional check for
  // Fuchsia-specific startup modules.
  static void FileCheck(std::string_view filename);

  fit::result<bool, File> FetchRoot(Diagnostics& diag, Soname name);
  fit::result<bool, File> Fetch(Diagnostics& diag, Soname name);

  ld::testing::MockLoaderServiceForTest mock_;
};

}  // namespace dl::testing

#endif  // LIB_C_DLFCN_DL_TEST_DL_LOAD_ZIRCON_TESTS_BASE_H_
