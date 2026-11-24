// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_LD_FETCH_H_
#define LIB_LD_FETCH_H_

#include <lib/elfldltl/layout.h>
#include <lib/elfldltl/memory.h>
#include <lib/elfldltl/soname.h>

#include "decoded-module-in-memory.h"

// These are concepts used by in-process dynamic linker implementations based
// on ld::DecodedModuleInMemory.  They handle acquiring the File API objects
// for use with Loader API objects when DT_NEEDED dependencies are loaded.

namespace ld {

// The prefetch function is called as bool(Diagnostics&, Soname, Module&).
// This doesn't have to do anything, but it should do whatever is helpful to
// optimize the later fetch function call with the same arguments (except
// needed_count).  It should return the result from Diagnostics::SystemError or
// suchlike, or true if all goes well.  As usual, if it returns false, the link
// will bail out right away.  If it returns true, there is no guarantee that
// the fetch function will actually be called later.  The final argument is
// true if more prefetch calls are likely to be made before the next fetch call.
template <typename T, class Elf, class Diagnostics, class Module>
concept PrefetchApi = elfldltl::InvocableAsR<  //
    T, bool(Diagnostics&, elfldltl::Soname<Elf>, Module&, bool)>;

// The fetch function is called with the same arguments as prefetch, but it
// returns fit::result<bool, File> where File is some type appropriate to pass
// to ld::DecodedModuleInMemory::LoadFromFile.  The error value is the return
// value from the Diagnostics object, saying whether to keep going (attempt to
// load other dependencies before ultimately failing) or bail out immediately.
// The fetch function should call Diagnostics::MissingDependency for a normal
// "not found" failure, or Diagnostics::SystemError et al for another failure.
template <typename T, class Elf, class Diagnostics, class Module, class Loader, class PhdrAllocator>
concept FetchApi = requires(T fetch, Diagnostics& diag,  //
                            elfldltl::Soname<Elf> soname, Module& module) {
  {  // Always called with arguments previously passed to prefetch.
    fetch(diag, soname, module)
  } -> LoaderFileResultApi<Elf, Loader, PhdrAllocator, bool>;
};

// This is the stub PrefetchApi function that does nothing.
constexpr auto NoPrefetch =  //
    []<elfldltl::ElfApi Elf>(auto& diagnostics, elfldltl::Soname<Elf> name, auto& module,
                             size_t needed_count) { return std::true_type{}; };

}  // namespace ld

#endif  // LIB_LD_FETCH_H_
