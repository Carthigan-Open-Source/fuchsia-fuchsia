// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_SYMBOL_H_
#define SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_SYMBOL_H_

#include <lib/elfldltl/constants.h>
#include <lib/elfldltl/layout.h>
#include <lib/fit/result.h>

namespace elfldltl::testing {

// Stub symbol definition that resolves every symbolic reference to the
// referring symbol itself, so relocation can proceed on arbitrary input.
// Machine must match the RelocateSymbolic<Machine> instantiation it's used
// with.
template <class Elf, elfldltl::ElfMachine Machine = elfldltl::ElfMachine::kNone>
struct StubSymbolDefinition {
  using size_type = typename Elf::size_type;
  using Sym = typename Elf::Sym;
  using TlsDescGot = typename Elf::template TlsDescGot<Machine>;

  const Sym* sym = nullptr;

  constexpr bool undefined_weak() const { return false; }
  constexpr size_type bias() const { return 0; }
  constexpr const Sym& symbol() const { return *sym; }
  constexpr size_type tls_module_id() const { return 1; }
  constexpr size_type static_tls_bias() const { return 0; }

  constexpr TlsDescGot tls_desc_undefined_weak() const { return {}; }
  template <class Diagnostics>
  constexpr fit::result<bool, TlsDescGot> tls_desc(Diagnostics& diag) const {
    return fit::ok(TlsDescGot{});
  }
};

}  // namespace elfldltl::testing

#endif  // SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_SYMBOL_H_
