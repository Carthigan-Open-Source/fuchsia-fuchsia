// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/elf_utils.h"

#include <gtest/gtest.h>

#if defined(__Fuchsia__)
#include "src/developer/debug/debug_agent/zircon_process_handle.h"
#endif

#include "src/developer/debug/ipc/records.h"

namespace debug_agent {

namespace {

#if defined(__Fuchsia__)

void ValidateModules(const std::vector<debug_ipc::Module>& modules) {
  // It should contain at least libc, libfdio, vdso and the main executable.
  EXPECT_GT(modules.size(), 4u);

  bool has_libc = false;
  for (const auto& module : modules) {
    if (module.name == "libc.so") {
      has_libc = true;
      EXPECT_FALSE(module.build_id.empty());
    }
  }
  EXPECT_TRUE(has_libc);
}

TEST(ElfUtils, GetElfModulesForProcess) {
  zx::process handle;
  zx::process::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &handle);
  ZirconProcessHandle self(std::move(handle));

  uintptr_t dl_debug_addr;
  ASSERT_EQ(ZX_OK, zx::process::self()->get_property(ZX_PROP_PROCESS_DEBUG_ADDR, &dl_debug_addr,
                                                     sizeof(dl_debug_addr)));

  ValidateModules(GetElfModulesForProcess(self, dl_debug_addr));
}

TEST(ElfUtils, GetElfModulesForProcessNoDebugAddr) {
  zx::process handle;
  zx::process::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &handle);
  ZirconProcessHandle self(std::move(handle));

  ValidateModules(GetElfModulesForProcess(self, 0));
}

#endif

TEST(ElfUtils, MergeMmapedModules) {
  const char kBinaryName[] = "/home/me/a.out";
  const char kLibCName[] = "/lib/libc.so.6";
  const char kLibFooName[] = "/home/me/libfoo.so";

  constexpr uint64_t kBase1 = 0x1000000;
  constexpr uint64_t kBase2 = 0x2000000;
  constexpr uint64_t kBase3 = 0x3000000;

  std::vector<debug_ipc::Module> modules;
  modules.push_back(debug_ipc::Module{.name = kBinaryName, .base = kBase1, .build_id = "1234"});
  modules.push_back(debug_ipc::Module{.name = kLibCName, .base = kBase2, .build_id = "2345"});

  std::vector<debug_ipc::AddressRegion> maps;
  // A duplicate region for the existing map of a.out.
  maps.push_back(
      debug_ipc::AddressRegion{.name = kBinaryName, .base = kBase1, .size = 0x1000, .read = true});
  maps.push_back(debug_ipc::AddressRegion{
      .name = kBinaryName, .base = kBase1 + 0x1000, .size = 0x1000, .read = true});

  std::vector<elflib::Elf64_Phdr> a_segs{
      {.p_type = elflib::PT_LOAD, .p_vaddr = 0, .p_memsz = 0x1000},
      {.p_type = elflib::PT_LOAD, .p_vaddr = 0x1000, .p_memsz = 0x1000}};

  // Non-readable and writable sections shouldn't be probed for ELF headers.
  maps.push_back(debug_ipc::AddressRegion{.name = "/unreadable", .base = kBase2, .size = 0x1000});
  maps.push_back(debug_ipc::AddressRegion{
      .name = "/writable", .base = kBase2 + 0x1000, .size = 0x1000, .read = true, .write = true});

  // This region should be merged in.
  maps.push_back(
      debug_ipc::AddressRegion{.name = kLibFooName, .base = kBase3, .size = 0x1000, .read = true});
  maps.push_back(debug_ipc::AddressRegion{
      .name = kLibFooName, .base = kBase3 + 0x1000, .size = 0x1000, .read = true});

  std::vector<elflib::Elf64_Phdr> foo_segs{
      {.p_type = elflib::PT_LOAD, .p_vaddr = 0, .p_memsz = 0x1000},
      {.p_type = elflib::PT_LOAD, .p_vaddr = 0x1000, .p_memsz = 0x1000}};

  auto get_elf_info = [&](uint64_t base) -> std::optional<internal::ElfSegInfo> {
    switch (base) {
      case kBase1: {
        return internal::ElfSegInfo{
            .segment_headers = a_segs, .so_name = kBinaryName, .build_id = "1234"};
      }
      case kBase3: {
        return internal::ElfSegInfo{
            .segment_headers = foo_segs, .so_name = kLibFooName, .build_id = "abcd"};
      }
      default:
        ADD_FAILURE() << "Got address 0x" << std::hex << base;
        return {};
    }
  };

  internal::MergeMmapedModules(modules, maps, get_elf_info);

  ASSERT_EQ(3u, modules.size());
  EXPECT_EQ(modules[0].name, kBinaryName);
  EXPECT_EQ(modules[0].base, kBase1);
  EXPECT_EQ(modules[1].name, kLibCName);
  EXPECT_EQ(modules[1].base, kBase2);
  EXPECT_EQ(modules[2].name, kLibFooName);
  EXPECT_EQ(modules[2].base, kBase3);
}

// This is the same as above, but inserts a module between two segment headers from another module.
TEST(ElfUtils, MergeMmapedModulesWithHole) {
  const char kBinaryName[] = "/home/me/a.out";
  const char kLibCName[] = "/lib/libc.so.6";
  const char kLibFooName[] = "/home/me/libfoo.so";
  const char kLibFillsHoleName[] = "blob-1234";

  constexpr uint64_t kBase1 = 0x1000000;
  constexpr uint64_t kBase2 = 0x2000000;
  constexpr uint64_t kBase3 = 0x3000000;
  // Be very careful to not place the base address of the module that fills the hole precisely at
  // the previous base + size of the first segment.
  constexpr uint64_t kBase4 = 0x3004000;

  std::vector<debug_ipc::Module> modules;
  modules.push_back(debug_ipc::Module{.name = kBinaryName, .base = kBase1, .build_id = "1234"});
  modules.push_back(debug_ipc::Module{.name = kLibCName, .base = kBase2, .build_id = "2345"});
  modules.push_back(debug_ipc::Module{.name = kLibFooName, .base = kBase3, .build_id = "3456"});

  std::vector<debug_ipc::AddressRegion> maps;
  // A duplicate region for the existing map of a.out.
  maps.push_back(
      debug_ipc::AddressRegion{.name = kBinaryName, .base = kBase1, .size = 0x1000, .read = true});
  maps.push_back(debug_ipc::AddressRegion{
      .name = kBinaryName, .base = kBase1 + 0x1000, .size = 0x1000, .read = true});

  std::vector<elflib::Elf64_Phdr> a_segs{
      {.p_type = elflib::PT_LOAD, .p_vaddr = 0, .p_memsz = 0x1000},
      {.p_type = elflib::PT_LOAD, .p_vaddr = 0x1000, .p_memsz = 0x1000}};

  // Non-readable and writable sections shouldn't be probed for ELF headers.
  maps.push_back(debug_ipc::AddressRegion{.name = "/unreadable", .base = kBase2, .size = 0x1000});
  maps.push_back(debug_ipc::AddressRegion{
      .name = "/writable", .base = kBase2 + 0x1000, .size = 0x1000, .read = true, .write = true});

  // This region should be merged in.
  maps.push_back(
      debug_ipc::AddressRegion{.name = kLibFooName, .base = kBase3, .size = 0x1000, .read = true});

  // There will only be one mapping that represents the entire module that fills the hole.
  // Importantly make sure that it is in fact mapped between the two segments of the module at
  // |kBase3|.
  maps.push_back(debug_ipc::AddressRegion{
      .name = kLibFillsHoleName, .base = kBase4, .size = 0x1000, .read = true});

  std::vector<elflib::Elf64_Phdr> hole_segs{
      {.p_type = elflib::PT_LOAD, .p_vaddr = 0, .p_memsz = 0x1000}};

  // This mapping represents the second header that has a large offset from the base address of this
  // module. In between this header and the one above will be the entirety of another module that we
  // must be sure to find.
  maps.push_back(debug_ipc::AddressRegion{
      .name = kLibFooName, .base = kBase3 + 0x10000, .size = 0x1000, .read = true});

  std::vector<elflib::Elf64_Phdr> foo_segs{
      {.p_type = elflib::PT_LOAD, .p_vaddr = 0, .p_memsz = 0x1000},
      {.p_type = elflib::PT_LOAD, .p_vaddr = 0x10000, .p_memsz = 0x1000}};

  auto get_elf_info = [&](uint64_t base) -> std::optional<internal::ElfSegInfo> {
    switch (base) {
      case kBase1: {
        return internal::ElfSegInfo{
            .segment_headers = a_segs, .so_name = kBinaryName, .build_id = "1234"};
      }
      case kBase3 + 0x10000:
        // In practice the headers that are mapped after the "hole" do not contain the ELF headers
        // necessary to do any parsing so they won't be recognized as individual modules separate
        // from the first instance (which should always contain the ELF header).
        return std::nullopt;
      case kBase3: {
        return internal::ElfSegInfo{
            .segment_headers = foo_segs, .so_name = kLibFooName, .build_id = "abcd"};
      }
      case kBase4: {
        return internal::ElfSegInfo{
            .segment_headers = hole_segs, .so_name = kLibFillsHoleName, .build_id = "3456"};
      }
      default:
        ADD_FAILURE() << "Got address 0x" << std::hex << base;
        return {};
    }
  };

  internal::MergeMmapedModules(modules, maps, get_elf_info);

  ASSERT_EQ(4u, modules.size());
  EXPECT_EQ(modules[0].name, kBinaryName);
  EXPECT_EQ(modules[0].base, kBase1);
  EXPECT_EQ(modules[1].name, kLibCName);
  EXPECT_EQ(modules[1].base, kBase2);
  EXPECT_EQ(modules[2].name, kLibFooName);
  EXPECT_EQ(modules[2].base, kBase3);
  EXPECT_EQ(modules[3].name, kLibFillsHoleName);
  EXPECT_EQ(modules[3].base, kBase4);
}

TEST(ElfUtils, MergeMmapedModulesSkipsNonExecutableRawElfFileMapping) {
  constexpr uint64_t kLoadedBase = 0x54a1a000;
  constexpr uint64_t kRawMmapBase = 0xae65f000;

  // Four PT_LOAD segments matching a typical loaded ELF executable (rodata, text, relro, data).
  std::vector<elflib::Elf64_Phdr> segs{
      {.p_type = elflib::PT_LOAD, .p_flags = elflib::PF_R, .p_vaddr = 0x0, .p_memsz = 0xc000},
      {
          .p_type = elflib::PT_LOAD,
          .p_flags = elflib::PF_R | elflib::PF_X,
          .p_vaddr = 0xc000,
          .p_memsz = 0xe000,
      },
      {
          .p_type = elflib::PT_LOAD,
          .p_flags = elflib::PF_R | elflib::PF_W,
          .p_vaddr = 0x1a000,
          .p_memsz = 0x2000,
      },
      {
          .p_type = elflib::PT_LOAD,
          .p_flags = elflib::PF_R | elflib::PF_W,
          .p_vaddr = 0x1c000,
          .p_memsz = 0x1000,
      },
  };

  std::vector<debug_ipc::AddressRegion> maps{
      // Real loaded executable with an executable .text segment.
      {.name = "blob-48f62ece", .base = kLoadedBase, .size = 0xc000, .read = true},
      {
          .name = "blob-48f62ece",
          .base = kLoadedBase + 0xc000,
          .size = 0xe000,
          .read = true,
          .execute = true,
      },
      {.name = "relro:blob-48f62ece", .base = kLoadedBase + 0x1a000, .size = 0x2000, .read = true},
      {
          .name = "data0:blob-48f62ece",
          .base = kLoadedBase + 0x1c000,
          .size = 0x1000,
          .read = true,
          .write = true,
      },
      // Raw read-only mmap of the same 116 KiB ELF file (no execute permission).
      {.name = "blob-48f62ece", .base = kRawMmapBase, .size = 0x1d000, .read = true},
  };

  auto get_elf_info = [&](uint64_t base) -> std::optional<internal::ElfSegInfo> {
    if (base == kLoadedBase || base == kRawMmapBase) {
      return internal::ElfSegInfo{
          .segment_headers = segs,
          .so_name = "async_rust",
          .build_id = "deadbeef",
      };
    }
    return std::nullopt;
  };

  std::vector<debug_ipc::Module> modules;
  internal::MergeMmapedModules(modules, maps, get_elf_info);

  ASSERT_EQ(1u, modules.size());
  EXPECT_EQ(kLoadedBase, modules[0].base);
  EXPECT_EQ("async_rust", modules[0].name);
}

TEST(ElfUtils, MergeMmapedModulesAcceptsMergedLoadSegmentsAndRejectsSingleNonExecLoad) {
  constexpr uint64_t kMergedBase = 0x1000000;
  constexpr uint64_t kSingleRawBase = 0x2000000;
  constexpr uint64_t kSingleExecBase = 0x3000000;

  // Two adjacent PT_LOAD segments (rodata + text) covered by one contiguous r-x mapping.
  std::vector<elflib::Elf64_Phdr> merged_segs{
      {.p_type = elflib::PT_LOAD, .p_flags = elflib::PF_R, .p_vaddr = 0x0, .p_memsz = 0x1000},
      {
          .p_type = elflib::PT_LOAD,
          .p_flags = elflib::PF_R | elflib::PF_X,
          .p_vaddr = 0x1000,
          .p_memsz = 0x2000,
      },
  };
  std::vector<elflib::Elf64_Phdr> single_exec_seg{
      {
          .p_type = elflib::PT_LOAD,
          .p_flags = elflib::PF_R | elflib::PF_X,
          .p_vaddr = 0x0,
          .p_memsz = 0x2000,
      },
  };

  std::vector<debug_ipc::AddressRegion> maps{
      {.name = "merged.so", .base = kMergedBase, .size = 0x3000, .read = true, .execute = true},
      {.name = "raw_single.so", .base = kSingleRawBase, .size = 0x2000, .read = true},
      {
          .name = "exec_single.so",
          .base = kSingleExecBase,
          .size = 0x2000,
          .read = true,
          .execute = true,
      },
  };

  auto get_elf_info = [&](uint64_t base) -> std::optional<internal::ElfSegInfo> {
    if (base == kMergedBase) {
      return internal::ElfSegInfo{
          .segment_headers = merged_segs,
          .so_name = "merged.so",
          .build_id = "1111",
      };
    }
    if (base == kSingleRawBase) {
      return internal::ElfSegInfo{
          .segment_headers = single_exec_seg,
          .so_name = "raw_single.so",
          .build_id = "2222",
      };
    }
    if (base == kSingleExecBase) {
      return internal::ElfSegInfo{
          .segment_headers = single_exec_seg,
          .so_name = "exec_single.so",
          .build_id = "3333",
      };
    }
    return std::nullopt;
  };

  std::vector<debug_ipc::Module> modules;
  internal::MergeMmapedModules(modules, maps, get_elf_info);

  ASSERT_EQ(2u, modules.size());
  EXPECT_EQ(kMergedBase, modules[0].base);
  EXPECT_EQ(kSingleExecBase, modules[1].base);
}

}  // namespace

}  // namespace debug_agent
