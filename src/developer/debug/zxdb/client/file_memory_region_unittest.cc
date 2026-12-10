// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/client/file_memory_region.h"

#include <unistd.h>

#include <cstdint>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <limits>
#include <memory>
#include <string>
#include <vector>

#include <gtest/gtest.h>

#include "llvm/BinaryFormat/ELF.h"

namespace zxdb {

namespace {

class ScopedTempFile {
 public:
  explicit ScopedTempFile(const std::vector<uint8_t>& bytes) {
    std::string pattern =
        (std::filesystem::temp_directory_path() / "zxdb_fmr_test_XXXXXX").string();
    std::vector<char> buf(pattern.begin(), pattern.end());
    buf.push_back('\0');
    int fd = mkstemp(buf.data());
    EXPECT_GE(fd, 0);
    if (fd >= 0) {
      path_ = buf.data();
      if (!bytes.empty()) {
        ssize_t written = write(fd, bytes.data(), bytes.size());
        EXPECT_EQ(written, static_cast<ssize_t>(bytes.size()));
      }
      close(fd);
    }
  }

  ~ScopedTempFile() {
    if (!path_.empty()) {
      std::error_code ec;
      std::filesystem::remove(path_, ec);
    }
  }

  const std::string& path() const { return path_; }

 private:
  std::string path_;
};

// Builds a minimal little-endian ELF64 image with the given program headers and optional file-level
// payloads written at explicit offsets.
std::vector<uint8_t> BuildElf64(
    const std::vector<llvm::ELF::Elf64_Phdr>& phdrs,
    const std::vector<std::pair<uint64_t, std::vector<uint8_t>>>& data) {
  constexpr uint64_t kPhdrOffset = sizeof(llvm::ELF::Elf64_Ehdr);
  uint64_t total_size = kPhdrOffset + (phdrs.size() * sizeof(llvm::ELF::Elf64_Phdr));
  for (const auto& [offset, bytes] : data) {
    total_size = std::max(total_size, offset + bytes.size());
  }

  std::vector<uint8_t> image(total_size, 0);

  llvm::ELF::Elf64_Ehdr ehdr{};
  std::memcpy(ehdr.e_ident, llvm::ELF::ElfMagic, 4);
  ehdr.e_ident[llvm::ELF::EI_CLASS] = llvm::ELF::ELFCLASS64;
  ehdr.e_ident[llvm::ELF::EI_DATA] = llvm::ELF::ELFDATA2LSB;
  ehdr.e_ident[llvm::ELF::EI_VERSION] = llvm::ELF::EV_CURRENT;
  ehdr.e_type = llvm::ELF::ET_DYN;
  ehdr.e_machine = llvm::ELF::EM_X86_64;
  ehdr.e_version = llvm::ELF::EV_CURRENT;
  ehdr.e_phoff = kPhdrOffset;
  ehdr.e_ehsize = sizeof(llvm::ELF::Elf64_Ehdr);
  ehdr.e_phentsize = sizeof(llvm::ELF::Elf64_Phdr);
  ehdr.e_phnum = static_cast<uint16_t>(phdrs.size());

  std::memcpy(image.data(), &ehdr, sizeof(ehdr));
  if (!phdrs.empty()) {
    std::memcpy(image.data() + kPhdrOffset, phdrs.data(),
                phdrs.size() * sizeof(llvm::ELF::Elf64_Phdr));
  }
  for (const auto& [offset, bytes] : data) {
    if (!bytes.empty()) {
      std::memcpy(image.data() + offset, bytes.data(), bytes.size());
    }
  }
  return image;
}

class FixedMemory : public unwinder::Memory {
 public:
  FixedMemory(uint64_t base, std::vector<uint8_t> data) : base_(base), data_(std::move(data)) {}

  unwinder::Error ReadBytes(uint64_t addr, uint64_t size, void* dst) override {
    if (addr < base_ || addr - base_ > data_.size() || size > data_.size() - (addr - base_)) {
      return unwinder::Error("out of bounds");
    }
    std::memcpy(dst, data_.data() + (addr - base_), size);
    return unwinder::Success();
  }

 private:
  uint64_t base_;
  std::vector<uint8_t> data_;
};

TEST(FileMemoryRegion, TranslatesOffsetFiltersSegmentsAndEnforcesUpperBound) {
  std::vector<llvm::ELF::Elf64_Phdr> phdrs;

  // Non-PT_LOAD segment: must be ignored.
  llvm::ELF::Elf64_Phdr note{};
  note.p_type = llvm::ELF::PT_NOTE;
  note.p_flags = llvm::ELF::PF_R;
  note.p_offset = 0x200;
  note.p_vaddr = 0x1000;
  note.p_filesz = 16;
  note.p_memsz = 16;
  phdrs.push_back(note);

  // Read-only PT_LOAD with p_offset != p_vaddr and p_filesz < p_memsz (clamped to p_filesz).
  llvm::ELF::Elf64_Phdr ro_clamped_filesz{};
  ro_clamped_filesz.p_type = llvm::ELF::PT_LOAD;
  ro_clamped_filesz.p_flags = llvm::ELF::PF_R;
  ro_clamped_filesz.p_offset = 0x200;
  ro_clamped_filesz.p_vaddr = 0x2000;
  ro_clamped_filesz.p_filesz = 8;
  ro_clamped_filesz.p_memsz = 32;
  phdrs.push_back(ro_clamped_filesz);

  // Writable PT_LOAD: must be skipped.
  llvm::ELF::Elf64_Phdr rw{};
  rw.p_type = llvm::ELF::PT_LOAD;
  rw.p_flags = llvm::ELF::PF_R | llvm::ELF::PF_W;
  rw.p_offset = 0x280;
  rw.p_vaddr = 0x3000;
  rw.p_filesz = 16;
  rw.p_memsz = 16;
  phdrs.push_back(rw);

  // Read-only PT_LOAD with p_memsz < p_filesz (clamped to p_memsz).
  llvm::ELF::Elf64_Phdr ro_clamped_memsz{};
  ro_clamped_memsz.p_type = llvm::ELF::PT_LOAD;
  ro_clamped_memsz.p_flags = llvm::ELF::PF_R | llvm::ELF::PF_X;
  ro_clamped_memsz.p_offset = 0x300;
  ro_clamped_memsz.p_vaddr = 0x4000;
  ro_clamped_memsz.p_filesz = 16;
  ro_clamped_memsz.p_memsz = 4;
  phdrs.push_back(ro_clamped_memsz);

  // Zero-filesz PT_LOAD: must be skipped.
  llvm::ELF::Elf64_Phdr zero_filesz{};
  zero_filesz.p_type = llvm::ELF::PT_LOAD;
  zero_filesz.p_flags = llvm::ELF::PF_R;
  zero_filesz.p_offset = 0x380;
  zero_filesz.p_vaddr = 0x5000;
  zero_filesz.p_filesz = 0;
  zero_filesz.p_memsz = 16;
  phdrs.push_back(zero_filesz);

  const std::vector<uint8_t> kSeg1Data = {
      0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0xEE, 0xEE, 0xEE, 0xEE,
  };
  const std::vector<uint8_t> kSeg2Data = {0xA0, 0xA1, 0xA2, 0xA3, 0xFF, 0xFF};

  ScopedTempFile elf_file(BuildElf64(phdrs, {{0x200, kSeg1Data}, {0x300, kSeg2Data}}));

  constexpr uint64_t kLoadBase = 0x100000;
  MemoryRegionList regions;
  AppendReadOnlyModuleRegions(kLoadBase, elf_file.path(), &regions);

  ASSERT_EQ(regions.size(), 2u);

  const auto& [start0, end0, mem0] = regions[0];
  EXPECT_EQ(start0, kLoadBase + 0x2000);
  EXPECT_EQ(end0, kLoadBase + 0x2000 + 8);
  ASSERT_NE(mem0, nullptr);

  // Reading inside segment translates p_vaddr -> p_offset.
  std::vector<uint8_t> out(8, 0);
  EXPECT_TRUE(mem0->ReadBytes(start0, 8, out.data()).ok());
  EXPECT_EQ(out, (std::vector<uint8_t>{0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17}));

  // Sub-range inside segment.
  std::vector<uint8_t> sub(4, 0);
  EXPECT_TRUE(mem0->ReadBytes(start0 + 2, 4, sub.data()).ok());
  EXPECT_EQ(sub, (std::vector<uint8_t>{0x12, 0x13, 0x14, 0x15}));

  // Reads before virtual_base_ or past mapped_size_ (even though more bytes exist in the file)
  // must fail.
  std::vector<uint8_t> oob(12, 0);
  EXPECT_TRUE(mem0->ReadBytes(start0 - 1, 1, oob.data()).has_err());
  EXPECT_TRUE(mem0->ReadBytes(start0, 9, oob.data()).has_err());
  EXPECT_TRUE(mem0->ReadBytes(start0 + 6, 4, oob.data()).has_err());
  EXPECT_TRUE(mem0->ReadBytes(end0, 1, oob.data()).has_err());

  const auto& [start1, end1, mem1] = regions[1];
  EXPECT_EQ(start1, kLoadBase + 0x4000);
  EXPECT_EQ(end1, kLoadBase + 0x4000 + 4);
  ASSERT_NE(mem1, nullptr);

  std::vector<uint8_t> out1(4, 0);
  EXPECT_TRUE(mem1->ReadBytes(start1, 4, out1.data()).ok());
  EXPECT_EQ(out1, (std::vector<uint8_t>{0xA0, 0xA1, 0xA2, 0xA3}));
  EXPECT_TRUE(mem1->ReadBytes(start1, 5, oob.data()).has_err());
}

TEST(FileMemoryRegion, RejectsFileOffsetOverflow) {
  std::vector<llvm::ELF::Elf64_Phdr> phdrs;

  llvm::ELF::Elf64_Phdr past_int64{};
  past_int64.p_type = llvm::ELF::PT_LOAD;
  past_int64.p_flags = llvm::ELF::PF_R;
  past_int64.p_offset = static_cast<uint64_t>(std::numeric_limits<int64_t>::max());
  past_int64.p_vaddr = 0x1000;
  past_int64.p_filesz = 16;
  past_int64.p_memsz = 16;
  phdrs.push_back(past_int64);

  llvm::ELF::Elf64_Phdr wrap_uint64{};
  wrap_uint64.p_type = llvm::ELF::PT_LOAD;
  wrap_uint64.p_flags = llvm::ELF::PF_R;
  wrap_uint64.p_offset = std::numeric_limits<uint64_t>::max() - 4;
  wrap_uint64.p_vaddr = 0x2000;
  wrap_uint64.p_filesz = 16;
  wrap_uint64.p_memsz = 16;
  phdrs.push_back(wrap_uint64);

  ScopedTempFile elf_file(BuildElf64(phdrs, {}));

  MemoryRegionList regions;
  AppendReadOnlyModuleRegions(0x10000, elf_file.path(), &regions);
  ASSERT_EQ(regions.size(), 2u);

  uint8_t byte = 0;
  // file_offset_ + 1 > INT64_MAX.
  EXPECT_TRUE(std::get<2>(regions[0])->ReadBytes(0x11001, 1, &byte).has_err());
  // file_offset_ + 8 overflows uint64_t.
  EXPECT_TRUE(std::get<2>(regions[1])->ReadBytes(0x12008, 1, &byte).has_err());
}

TEST(FileMemoryRegion, ModuleFileCacheReusesHandleAndSkipsInvalidFiles) {
  ModuleFileCache cache;
  MemoryRegionList regions;

  // Missing file does not populate cache.
  AppendReadOnlyModuleRegions(0x10000, "/nonexistent/path/to/module.so", &regions, &cache);
  EXPECT_TRUE(regions.empty());
  EXPECT_TRUE(cache.empty());

  // Non-ELF file does not populate cache.
  ScopedTempFile not_elf({0x01, 0x02, 0x03, 0x04});
  AppendReadOnlyModuleRegions(0x10000, not_elf.path(), &regions, &cache);
  EXPECT_TRUE(regions.empty());
  EXPECT_TRUE(cache.empty());

  // Valid ELF with one read-only PT_LOAD segment, added twice at different load bases.
  llvm::ELF::Elf64_Phdr ro{};
  ro.p_type = llvm::ELF::PT_LOAD;
  ro.p_flags = llvm::ELF::PF_R;
  ro.p_offset = 0x200;
  ro.p_vaddr = 0x1000;
  ro.p_filesz = 4;
  ro.p_memsz = 4;
  ScopedTempFile elf_file(BuildElf64({ro}, {{0x200, {0xDE, 0xAD, 0xBE, 0xEF}}}));

  AppendReadOnlyModuleRegions(0x10000, elf_file.path(), &regions, &cache);
  AppendReadOnlyModuleRegions(0x20000, elf_file.path(), &regions, &cache);

  ASSERT_EQ(regions.size(), 2u);
  ASSERT_EQ(cache.size(), 1u);
  // 1 reference in cache + 2 FileMemoryRegion instances sharing the same FILE*.
  EXPECT_EQ(cache.at(elf_file.path()).use_count(), 3);

  std::vector<uint8_t> buf1(4, 0);
  std::vector<uint8_t> buf2(4, 0);
  EXPECT_TRUE(std::get<2>(regions[0])->ReadBytes(0x11000, 4, buf1.data()).ok());
  EXPECT_TRUE(std::get<2>(regions[1])->ReadBytes(0x21000, 4, buf2.data()).ok());
  EXPECT_EQ(buf1, (std::vector<uint8_t>{0xDE, 0xAD, 0xBE, 0xEF}));
  EXPECT_EQ(buf2, (std::vector<uint8_t>{0xDE, 0xAD, 0xBE, 0xEF}));
}

TEST(FileMemoryRegion, ReadMemoryRegionsHandlesNullBackingAndLargeInvalidChunking) {
  MemoryRegionList regions;
  regions.emplace_back(0x1000, 0x1004,
                       std::make_unique<FixedMemory>(0x1000, std::vector<uint8_t>{1, 2, 3, 4}));
  regions.emplace_back(0x1008, 0x100C, nullptr);

  auto blocks = ReadMemoryRegions(regions, 0x0FFC, 0x14);
  ASSERT_EQ(blocks.size(), 5u);

  // Leading gap [0x0FFC, 0x1000).
  EXPECT_EQ(blocks[0].address, 0x0FFCu);
  EXPECT_EQ(blocks[0].size, 4u);
  EXPECT_FALSE(blocks[0].valid);

  // Valid region [0x1000, 0x1004).
  EXPECT_EQ(blocks[1].address, 0x1000u);
  EXPECT_EQ(blocks[1].size, 4u);
  EXPECT_TRUE(blocks[1].valid);
  EXPECT_EQ(blocks[1].data, (std::vector<uint8_t>{1, 2, 3, 4}));

  // Gap between regions [0x1004, 0x1008).
  EXPECT_EQ(blocks[2].address, 0x1004u);
  EXPECT_EQ(blocks[2].size, 4u);
  EXPECT_FALSE(blocks[2].valid);

  // Null backing region [0x1008, 0x100C).
  EXPECT_EQ(blocks[3].address, 0x1008u);
  EXPECT_EQ(blocks[3].size, 4u);
  EXPECT_FALSE(blocks[3].valid);

  // Trailing gap [0x100C, 0x1010).
  EXPECT_EQ(blocks[4].address, 0x100Cu);
  EXPECT_EQ(blocks[4].size, 4u);
  EXPECT_FALSE(blocks[4].valid);

  // Large invalid span (> UINT32_MAX) splits into uint32_t-sized blocks without large allocation.
  constexpr uint64_t kMax32 = std::numeric_limits<uint32_t>::max();
  MemoryRegionList null_huge;
  null_huge.emplace_back(0x1000, 0x1000 + kMax32 + 16, nullptr);

  auto chunked = ReadMemoryRegions(null_huge, 0x1000, kMax32 + 16);
  ASSERT_EQ(chunked.size(), 2u);
  EXPECT_EQ(chunked[0].address, 0x1000u);
  EXPECT_EQ(chunked[0].size, kMax32);
  EXPECT_FALSE(chunked[0].valid);
  EXPECT_EQ(chunked[1].address, 0x1000u + kMax32);
  EXPECT_EQ(chunked[1].size, 16u);
  EXPECT_FALSE(chunked[1].valid);
}

}  // namespace

}  // namespace zxdb
