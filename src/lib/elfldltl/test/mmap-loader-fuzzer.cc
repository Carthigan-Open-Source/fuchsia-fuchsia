// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/container.h>
#include <lib/elfldltl/load.h>
#include <lib/elfldltl/memory.h>
#include <lib/elfldltl/mmap-loader.h>
#include <lib/elfldltl/phdr.h>
#include <lib/elfldltl/testing/fuzzer.h>
#include <lib/elfldltl/testing/fuzzer/diagnostics.h>
#include <lib/elfldltl/testing/fuzzer/ehdr.h>
#include <lib/elfldltl/testing/fuzzer/file.h>
#include <lib/elfldltl/testing/fuzzer/mmapper.h>
#include <zircon/assert.h>

#include <cstring>
#include <span>
#include <vector>

#include <fuzzer/FuzzedDataProvider.h>

namespace {

template <class Elf>
struct MmapLoaderFuzzer {
  using Phdr = typename Elf::Phdr;

  // Real files have only a handful of program headers.
  static constexpr size_t kMaxPhdrs = 256;

  int operator()(FuzzedDataProvider& provider) const {
    elfldltl::testing::FuzzerInput<alignof(typename Elf::Ehdr), std::byte> input(provider);
    auto [image] = input.inputs();
    auto bytes = elfldltl::testing::EnsureEhdr<Elf>(image);
    if (bytes.size() < sizeof(typename Elf::Ehdr)) {
      return 0;
    }

    auto diag = elfldltl::testing::FuzzerDiagnostics();
    elfldltl::testing::FuzzerFd fd(bytes);
    elfldltl::testing::DirectMemoryFile memory_file{std::span<const std::byte>(bytes)};

    elfldltl::testing::FuzzerAddressSpace address_space(0x1000);
    elfldltl::MmapLoader<elfldltl::testing::FuzzerMmapper<>> loader{
        elfldltl::testing::FuzzerMmapper<>(&address_space)};

    const auto& ehdr = *reinterpret_cast<const typename Elf::Ehdr*>(bytes.data());
    auto phdrs =
        elfldltl::ReadPhdrsFromFile(diag, memory_file, elfldltl::NoArrayFromFile<Phdr>(), ehdr);

    // Read the same headers through the File implementation that copies the
    // data rather than pointing into the image.  When both reads succeed, they
    // must agree.  (The copy is capped at kMaxPhdrs, so it can fail alone.)
    elfldltl::testing::FuzzerFdFile fd_file{elfldltl::testing::FuzzerFd{bytes}, diag};
    elfldltl::BufferArrayFromFile<Phdr, kMaxPhdrs> phdr_buffer;
    auto fd_phdrs = elfldltl::ReadPhdrsFromFile(diag, fd_file, phdr_buffer, ehdr);
    if (phdrs && fd_phdrs) {
      std::span<const Phdr> view = *phdrs;
      std::span<const Phdr> copy = *fd_phdrs;
      ZX_ASSERT(view.size() == copy.size());
      ZX_ASSERT(view.empty() || std::memcmp(view.data(), copy.data(), view.size_bytes()) == 0);
    }

    if (phdrs) {
      elfldltl::LoadInfo<Elf, elfldltl::StdContainer<std::vector>::Container> load_info;
      if (elfldltl::DecodePhdrs(diag, *phdrs, load_info.GetPhdrObserver(0x1000))) {
        [[maybe_unused]] auto result = loader.Load(diag, load_info, fd);
      }
    }
    return 0;
  }
};

}  // namespace

extern "C" int LLVMFuzzerTestOneInput(const uint8_t* data, size_t size) {
  FuzzedDataProvider provider(data, size);
  return elfldltl::testing::ElfFuzzer<MmapLoaderFuzzer>{}(provider);
}
