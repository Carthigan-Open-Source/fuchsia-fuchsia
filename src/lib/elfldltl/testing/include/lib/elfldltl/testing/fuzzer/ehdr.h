// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_EHDR_H_
#define SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_EHDR_H_

#include <lib/elfldltl/constants.h>
#include <lib/elfldltl/layout.h>

#include <cstddef>
#include <cstring>
#include <optional>
#include <span>
#include <vector>

namespace elfldltl::testing {

// This normalizes the ELF file header at the start of arbitrary fuzzer input
// so that more inputs get past header validation.  It returns a copy of the
// image, with the header rewritten if it is not already acceptable for a file
// of the given type.  For ET_DYN, acceptable means Loadable() for *machine,
// or for the native machine if machine is std::nullopt.  For other types,
// such as ET_CORE, it means Valid() with that e_type and the right
// e_phentsize, and e_machine equal to *machine if given (any e_machine if
// not).  When the header is rewritten, e_machine is set to *machine if given;
// otherwise it is set to the native machine for ET_DYN and left as it was for
// other types.
template <class Elf>
std::vector<std::byte> EnsureEhdr(std::span<const std::byte> image,
                                  elfldltl::ElfType type = elfldltl::ElfType::kDyn,
                                  std::optional<elfldltl::ElfMachine> machine = std::nullopt) {
  using Ehdr = Elf::Ehdr;
  using Phdr = Elf::Phdr;

  std::vector<std::byte> normalized(image.begin(), image.end());
  if (normalized.size() < sizeof(Ehdr)) {
    return normalized;
  }

  Ehdr ehdr;
  std::memcpy(&ehdr, normalized.data(), sizeof(Ehdr));

  const bool is_dyn = type == elfldltl::ElfType::kDyn;
  const bool acceptable = is_dyn ? ehdr.Loadable(machine.value_or(elfldltl::ElfMachine::kNative))
                                 : ehdr.Valid() && ehdr.type == type &&
                                       ehdr.phentsize() == sizeof(Phdr) &&
                                       (!machine || ehdr.machine == *machine);
  if (!acceptable) {
    ehdr.magic = Ehdr::kMagic;
    ehdr.elfclass = Elf::kClass;
    ehdr.elfdata = Elf::kData;
    ehdr.ident_version = elfldltl::ElfVersion::kCurrent;
    ehdr.type = type;
    if (is_dyn) {
      ehdr.machine = machine.value_or(elfldltl::ElfMachine::kNative);
    } else if (machine) {
      ehdr.machine = *machine;
    }
    ehdr.version = elfldltl::ElfVersion::kCurrent;
    ehdr.ehsize = sizeof(Ehdr);
    ehdr.phentsize = sizeof(Phdr);
    if (ehdr.phoff == 0) {
      ehdr.phoff = sizeof(Ehdr);
    }
    std::memcpy(normalized.data(), &ehdr, sizeof(Ehdr));
  }

  return normalized;
}

}  // namespace elfldltl::testing

#endif  // SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_EHDR_H_
