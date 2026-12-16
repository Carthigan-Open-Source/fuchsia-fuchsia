// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_C_DLFCN_DL_TEST_DL_LOAD_TESTS_BASE_H_
#define LIB_C_DLFCN_DL_TEST_DL_LOAD_TESTS_BASE_H_

#include <lib/elfldltl/mmap-loader.h>
#include <lib/elfldltl/unique-fd.h>
#include <lib/fit/function.h>

#include <string_view>

#include <fbl/unique_fd.h>

#include "../diagnostics.h"
#include "../runtime-dynamic-linker.h"
#include "dl-tests-base.h"

namespace dl {
namespace testing {

// This is a common base class for test fixture classes and is the active
// base class for non-Fuchsia tests. All Fuchsia-specific test fixtures should
// override this (e.g. via DlLoadZirconTestsBase).
class DlLoadTestsBase : public DlTestsBase {
 public:
  using File = elfldltl::UniqueFdFile<Diagnostics>;
  using Loader = elfldltl::MmapLoader<>;
  using SystemError = elfldltl::PosixError;

  // This is a base class of the Module arguments to the fetch functions.
  using ModuleFetchable = Fetchable<testing::DlLoadTestsBase::Loader>;

  // This owns state necessary for dynamic TLS (__tls_get_addr) to be usable.
  // It gets called with Init on a module just loaded via DlOpen, and its
  // destructor runs when that module is being unloaded.
  struct DynamicTlsHelper {
    void Init(const char* file) {}
  };

  // Track information about a dlopen-ed module in a test so that the test
  // fixture can verify all dlopen-ed modules have a corresponding dlclose.
  struct ModuleInfo {
    std::string name;  // The filename of the module.
    unsigned refcnt;   // The number of times this module was dlopen-ed.
  };

  using ModuleMap = std::unordered_map<void*, ModuleInfo>;

  // The Expect/Needed API checks that the test files exist in test paths as
  // expected, or are missing if the test files are expected to not be found.
  static void ExpectRootModule(std::string_view name);

  static void ExpectMissing(std::string_view name);

  static void Needed(std::initializer_list<std::string_view> names);

  static void Needed(std::initializer_list<std::pair<std::string_view, bool>> name_found_pairs);

  // There are no expectations set on this base class to verify and clear.
  void VerifyAndClearNeeded() {}

  // Check that startup modules are not retrieved from the filesystem.
  static void FileCheck(std::string_view filename);

  constexpr FetchRootApi<Loader> auto fetch_root_function() { return FetchRoot; }
  constexpr auto prefetch_function() { return Prefetch; }
  constexpr auto fetch_function() { return Fetch; }

  // This is called when a test fixture DlOpens a file module.
  void TrackModule(void* module, const char* filename);

  // This is called when a test fixture DlCloses a file module.
  void UntrackModule(void* module);

  // Test fixtures may override this function with the platform-specific
  // dlclose operation
  virtual void CleanUpOpenedFile(void* ptr) = 0;

  constexpr ModuleMap& opened_modules() { return opened_modules_; }

  void PrepareForTlsAccess();

 protected:
  // At the end of the test, check that all files that were dlopened in the
  // test were also dlclosed.
  void TearDown() override;

 private:
  static fit::result<bool, File> FetchRoot(Diagnostics& diag, Soname name);
  static bool Prefetch(Diagnostics& diag, Soname name, ModuleFetchable& module, bool more);
  static fit::result<bool, File> Fetch(Diagnostics& diag, Soname name, ModuleFetchable& module);

  // Track the files that are dlopened and dlclosed by tests.
  ModuleMap opened_modules_;
};

}  // namespace testing

// This fixture has no real need of prefetch.  But instead of just using
// ld::NoPrefetch, it does the real fetch work in the prefetch function as a
// way to validate that the code under test really calls prefetch and fetch in
// sequence properly.
template <>
class Fetchable<testing::DlLoadTestsBase::Loader> {
 public:
  using File = testing::DlLoadTestsBase::File;

  void set_file(File file) {
    ASSERT_FALSE(file_);
    file_.emplace(std::move(file));
  }

  std::optional<File> take_file() { return std::exchange(file_, std::nullopt); }

 private:
  std::optional<File> file_;
};

}  // namespace dl

#endif  // LIB_C_DLFCN_DL_TEST_DL_LOAD_TESTS_BASE_H_
