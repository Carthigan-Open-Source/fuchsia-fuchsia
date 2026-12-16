// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/layout.h>
#include <lib/elfldltl/link.h>
#include <lib/elfldltl/memory.h>
#include <lib/elfldltl/relocation.h>
#include <lib/elfldltl/symbol.h>
#include <lib/elfldltl/testing/fuzzer.h>
#include <lib/elfldltl/testing/fuzzer/diagnostics.h>
#include <lib/elfldltl/testing/fuzzer/symbol.h>
#include <zircon/assert.h>

#include <vector>

namespace {

template <class Elf>
struct RelocationFuzzer {
  using RelocInfo = elfldltl::RelocationInfo<Elf>;
  using size_type = typename RelocInfo::size_type;

  template <typename Jmprel>
  using FuzzerInputs = elfldltl::testing::FuzzerInput<
      // Five separate inputs, ...
      sizeof(typename RelocInfo::Addr),  // ... each aligned to address size:
      typename RelocInfo::Rel,           // 1. DT_REL
      typename RelocInfo::Rela,          // 2. DT_RELA
      typename RelocInfo::Addr,          // 3. DT_RELR
      Jmprel,                            // 4. DT_JMPREL
      typename Elf::Sym>;                // 5. SYMTAB

  using InputsRela = FuzzerInputs<typename RelocInfo::Rela>;
  using InputsRel = FuzzerInputs<typename RelocInfo::Rel>;

  int operator()(FuzzedDataProvider& provider) const {
    // Collect a few bits from the provider first.
    bool jmprel_is_rela = provider.ConsumeBool();
    size_type relcount = provider.ConsumeIntegral<size_type>();
    size_type relacount = provider.ConsumeIntegral<size_type>();
    size_type bias = provider.ConsumeIntegral<size_type>();

    // Give some memory to DirectMemory to test bounds checking.
    // Constrain the maximum size so the fuzzer doesn't run out of memory.
    size_t memory_size = provider.ConsumeIntegralInRange<size_t>(0, 65536);
    std::vector<std::byte> memory_buffer(memory_size);
    // The buffer is aligned, so an aligned base address keeps every address
    // that's aligned in the ELF file's terms aligned in memory too.
    size_type memory_base = provider.ConsumeIntegral<size_type>();
    memory_base &= ~size_type{alignof(typename RelocInfo::Addr) - 1};

    // This will get data blobs that exhaust the provider.
    auto fuzz = [&](auto rel, auto rela, auto relr, auto jmprel, auto symtab) -> bool {
      RelocInfo info;
      info.set_rel(rel, relcount).set_rela(rela, relacount).set_relr(relr).set_jmprel(jmprel);
      // These walks never fail for any "bad data" reasons, they should just
      // call the visitor.  It never fails, so the walks should never fail.
      auto visitor = [](auto&& reloc) -> bool { return true; };
      ZX_ASSERT(info.VisitRelative(visitor) && info.VisitSymbolic(visitor));

      elfldltl::DirectMemory memory(memory_buffer, memory_base);

      auto diag = elfldltl::testing::FuzzerDiagnostics();

      // Perform relative relocation.
      elfldltl::RelocateRelative(diag, memory, info, bias);

      elfldltl::SymbolInfo<Elf> symbol_info;
      symbol_info.set_symtab(symtab);
      auto resolve = [&](const auto& ref, elfldltl::RelocateTls tls)
          -> fit::result<bool, elfldltl::testing::StubSymbolDefinition<Elf>> {
        return fit::ok(elfldltl::testing::StubSymbolDefinition<Elf>{&ref});
      };

      // Perform symbolic relocation.
      elfldltl::RelocateSymbolic<elfldltl::ElfMachine::kNone>(memory, diag, info, symbol_info, bias,
                                                              resolve);
      return true;
    };

    // Consume all remaining data with input blobs, the last of whichever type.
    bool ok = jmprel_is_rela ? std::apply(fuzz, InputsRela(provider).inputs())
                             : std::apply(fuzz, InputsRel(provider).inputs());
    return ok ? 0 : 1;
  }
};

using Fuzzer = elfldltl::testing::ElfFuzzer<RelocationFuzzer>;

}  // namespace

extern "C" int LLVMFuzzerTestOneInput(const uint8_t* data, size_t size) {
  FuzzedDataProvider provider(data, size);
  return Fuzzer{}(provider);
}
