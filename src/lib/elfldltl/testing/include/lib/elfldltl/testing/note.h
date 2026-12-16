// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_NOTE_H_
#define SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_NOTE_H_

#include <lib/elfldltl/layout.h>
#include <zircon/assert.h>

#include <cstddef>
#include <cstdint>
#include <limits>
#include <span>
#include <string_view>
#include <vector>

namespace elfldltl::testing {

// This appends one ELF note to out, which holds the contents of a note
// segment or section so far.  The header is in Elf's byte order, and n_namesz
// counts the name's NUL terminator, as the ELF format requires.  Both the
// name and the desc are padded with zero bytes to the alignment, which is
// usually 4; some notes, such as GNU property notes, use 8.  (A note segment
// with 8-byte alignment is not handled by elfldltl::ElfNoteSegment, which
// always uses 4.)
template <class Elf>
inline void AppendNote(std::vector<std::byte>& out, std::string_view name, uint32_t type,
                       std::span<const std::byte> desc, size_t align = 4) {
  ZX_ASSERT(align == 4 || align == 8);
  ZX_ASSERT(out.size() % align == 0);
  ZX_ASSERT(name.size() < std::numeric_limits<uint32_t>::max());
  ZX_ASSERT(desc.size() <= std::numeric_limits<uint32_t>::max());

  typename Elf::Nhdr nhdr{};
  nhdr.namesz = static_cast<uint32_t>(name.size() + 1);
  nhdr.descsz = static_cast<uint32_t>(desc.size());
  nhdr.type = type;

  auto append = [&out](std::span<const std::byte> bytes) {
    out.insert(out.end(), bytes.begin(), bytes.end());
  };
  auto pad = [&out, align] { out.resize((out.size() + align - 1) / align * align); };

  append(std::as_bytes(std::span{&nhdr, 1}));
  append(std::as_bytes(std::span{name}));
  out.push_back(std::byte{});
  pad();
  append(desc);
  pad();
}

}  // namespace elfldltl::testing

#endif  // SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_NOTE_H_
