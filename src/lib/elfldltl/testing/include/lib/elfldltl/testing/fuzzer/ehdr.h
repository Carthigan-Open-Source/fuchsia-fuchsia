// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_EHDR_H_
#define SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_EHDR_H_

#include <lib/elfldltl/constants.h>
#include <lib/elfldltl/layout.h>

#include <cstddef>
#include <cstring>
#include <span>
#include <vector>

namespace elfldltl::testing {

// Generic Ehdr identification normalizer helper for empty-corpus fuzzing
template <class Elf>
std::vector<std::byte> EnsureEhdr(std::span<const std::byte> image) {
  using Ehdr = typename Elf::Ehdr;
  using Phdr = typename Elf::Phdr;

  if (image.size() >= sizeof(Ehdr)) {
    Ehdr ehdr;
    std::memcpy(&ehdr, image.data(), sizeof(Ehdr));
    if (!ehdr.Loadable()) {
      ehdr.magic = Ehdr::kMagic;
      ehdr.elfclass = Elf::kClass;
      ehdr.elfdata = Elf::kData;
      ehdr.ident_version = elfldltl::ElfVersion::kCurrent;
      ehdr.type = elfldltl::ElfType::kDyn;
      ehdr.machine = elfldltl::ElfMachine::kNative;
      ehdr.version = elfldltl::ElfVersion::kCurrent;
      ehdr.ehsize = sizeof(Ehdr);
      ehdr.phentsize = sizeof(Phdr);
      if (ehdr.phoff == 0) {
        ehdr.phoff = sizeof(Ehdr);
      }
      std::vector<std::byte> normalized(image.begin(), image.end());
      std::memcpy(normalized.data(), &ehdr, sizeof(Ehdr));
      return normalized;
    }
  }
  return std::vector<std::byte>(image.begin(), image.end());
}

}  // namespace elfldltl::testing

#endif  // SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_EHDR_H_
