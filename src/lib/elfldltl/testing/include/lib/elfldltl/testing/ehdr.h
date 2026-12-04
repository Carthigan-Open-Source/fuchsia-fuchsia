// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_EHDR_H_
#define SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_EHDR_H_

#include <lib/elfldltl/constants.h>
#include <lib/elfldltl/layout.h>

#include <cstdint>

namespace elfldltl::testing {

// Construct a valid ELF file header with standard identity and header size
// fields populated for Elf.  When phnum is non-zero, phoff is set to
// sizeof(Ehdr).
template <class Elf>
constexpr Elf::Ehdr MakeEhdr(elfldltl::ElfType type = elfldltl::ElfType::kDyn,
                             elfldltl::ElfMachine machine = elfldltl::ElfMachine::kNative,
                             uint16_t phnum = 0) {
  using Ehdr = Elf::Ehdr;
  using Phdr = Elf::Phdr;
  return Ehdr{
      .magic = Ehdr::kMagic,
      .elfclass = Elf::kClass,
      .elfdata = Elf::kData,
      .ident_version = elfldltl::ElfVersion::kCurrent,
      .type = type,
      .machine = machine,
      .version = elfldltl::ElfVersion::kCurrent,
      .phoff = phnum != 0 ? sizeof(Ehdr) : 0,
      .ehsize = sizeof(Ehdr),
      .phentsize = sizeof(Phdr),
      .phnum = phnum,
  };
}

}  // namespace elfldltl::testing

#endif  // SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_EHDR_H_
