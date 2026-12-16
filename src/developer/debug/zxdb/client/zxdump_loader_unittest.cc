// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/client/zxdump_loader.h"

#include <lib/elfldltl/layout.h>
#include <zircon/syscalls/object.h>

#include <cstdio>
#include <cstring>
#include <fstream>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/developer/debug/zxdb/common/scoped_temp_file.h"
#include "src/lib/files/file.h"

namespace zxdb {

namespace {

debug_ipc::ProcessTreeRecord Process(uint64_t koid) {
  debug_ipc::ProcessTreeRecord record;
  record.type = debug_ipc::TaskType::kProcess;
  record.koid = koid;
  return record;
}

debug_ipc::ProcessTreeRecord Job(uint64_t koid, std::vector<debug_ipc::ProcessTreeRecord> kids) {
  debug_ipc::ProcessTreeRecord record;
  record.type = debug_ipc::TaskType::kJob;
  record.koid = koid;
  record.children = std::move(kids);
  return record;
}

TEST(ZxdumpLoader, DefaultAttachKoid) {
  // A single process dump: the fake root job holds one process.
  EXPECT_EQ(std::optional<uint64_t>(1234), DefaultAttachKoid(Job(0, {Process(1234)})));

  // A job archive: a real root job, even with one process.
  EXPECT_EQ(std::nullopt, DefaultAttachKoid(Job(10, {Process(1234)})));
  EXPECT_EQ(std::nullopt, DefaultAttachKoid(Job(10, {Process(1), Process(2)})));

  // Several roots under the fake root job.
  EXPECT_EQ(std::nullopt, DefaultAttachKoid(Job(0, {Process(1), Process(2)})));
  EXPECT_EQ(std::nullopt, DefaultAttachKoid(Job(0, {Job(5, {Process(1)})})));

  // Nothing, or an invalid koid.
  EXPECT_EQ(std::nullopt, DefaultAttachKoid(Job(0, {})));
  EXPECT_EQ(std::nullopt, DefaultAttachKoid(Job(0, {Process(0)})));
  EXPECT_EQ(std::nullopt, DefaultAttachKoid(Process(1)));
}

TEST(ZxdumpLoader, OpenFailures) {
  ScopedTempFile bad_core;
  EXPECT_TRUE(OpenDump(bad_core.name() + ".missing").has_error());

  // ELF core magic but no valid contents.
  std::string core(64, '\0');
  core[0] = 0x7f;
  core[1] = 'E';
  core[2] = 'L';
  core[3] = 'F';
  core[5] = 1;
  core[16] = 4;
  std::ofstream(bad_core.name(), std::ios::binary | std::ios::trunc) << core;
  EXPECT_TRUE(OpenDump(bad_core.name()).has_error());
}

struct CoreSegment {
  uint64_t vaddr = 0;
  uint64_t memsz = 0;
  std::string data;
};

template <typename T>
std::string AsBytes(const T& value) {
  return std::string(reinterpret_cast<const char*>(&value), sizeof(value));
}

void AppendNote(std::string& out, std::string_view name, uint32_t type, std::string_view desc) {
  using Nhdr = elfldltl::Elf64<elfldltl::ElfData::k2Lsb>::Nhdr;
  Nhdr nhdr{};
  nhdr.namesz = static_cast<uint32_t>(name.size() + 1);
  nhdr.descsz = static_cast<uint32_t>(desc.size());
  nhdr.type = type;
  out += AsBytes(nhdr);
  out.append(name.data(), name.size());
  out.push_back('\0');
  out.resize((out.size() + 3) & ~size_t{3}, '\0');
  out.append(desc.data(), desc.size());
  out.resize((out.size() + 3) & ~size_t{3}, '\0');
}

std::string BuildFakeCore(uint64_t koid, std::span<const zx_info_maps_t> maps,
                          std::span<const CoreSegment> segments) {
  using Elf = elfldltl::Elf64<elfldltl::ElfData::k2Lsb>;
  using Ehdr = Elf::Ehdr;
  using Phdr = Elf::Phdr;

  zx_info_handle_basic_t basic{};
  basic.koid = koid;
  basic.type = ZX_OBJ_TYPE_PROCESS;

  std::string notes;
  AppendNote(notes, "ZirconProcessInfo", ZX_INFO_HANDLE_BASIC, AsBytes(basic));
  AppendNote(notes, "ZirconProcessInfo", ZX_INFO_PROCESS_MAPS,
             std::string_view(reinterpret_cast<const char*>(maps.data()), maps.size_bytes()));

  const size_t phnum = 1 + segments.size();
  Ehdr ehdr = {
      .magic = Ehdr::kMagic,
      .elfclass = elfldltl::ElfClass::k64,
      .elfdata = elfldltl::ElfData::k2Lsb,
      .ident_version = elfldltl::ElfVersion::kCurrent,
      .type = elfldltl::ElfType::kCore,
      .machine = elfldltl::ElfMachine::kAarch64,
      .version = elfldltl::ElfVersion::kCurrent,
      .phoff = sizeof(Ehdr),
      .ehsize = sizeof(Ehdr),
      .phentsize = sizeof(Phdr),
      .phnum = static_cast<uint16_t>(phnum),
  };

  std::string core = AsBytes(ehdr) + std::string(phnum * sizeof(Phdr), '\0');
  std::vector<Phdr> phdrs(phnum);
  phdrs[0].type = elfldltl::ElfPhdrType::kNote;
  phdrs[0].offset = core.size();
  phdrs[0].filesz = notes.size();
  phdrs[0].align = 4;
  core += notes;
  core.resize((core.size() + 0xfff) & ~size_t{0xfff}, '\0');

  for (size_t i = 0; i < segments.size(); ++i) {
    const CoreSegment& seg = segments[i];
    Phdr& phdr = phdrs[1 + i];
    phdr.type = elfldltl::ElfPhdrType::kLoad;
    phdr.flags = Phdr::kRead | Phdr::kWrite;
    phdr.offset = seg.data.empty() ? 0 : core.size();
    phdr.vaddr = seg.vaddr;
    phdr.filesz = seg.data.size();
    phdr.memsz = seg.memsz;
    phdr.align = 0x1000;
    core += seg.data;
    core.resize((core.size() + 0xfff) & ~size_t{0xfff}, '\0');
  }
  memcpy(core.data() + sizeof(Ehdr), phdrs.data(), phdrs.size() * sizeof(Phdr));
  return core;
}

std::string BuildJobArchive(
    std::span<const std::pair<std::string_view, std::string_view>> members) {
  std::string ar = "!<arch>\n";
  for (const auto& [name, data] : members) {
    char header[61];
    std::snprintf(header, sizeof(header), "%-16.*s%-12d%-6d%-6d%-8o%-10zu`\n",
                  static_cast<int>(name.size()), name.data(), 0, 0, 0, 0100644, data.size());
    ar.append(header, 60);
    ar.append(data.data(), data.size());
    if ((data.size() & 1u) != 0) {
      ar.push_back('\n');
    }
  }
  return ar;
}

// Builds a minimal two-page ELF64 shared library image mapped at [0, 0x2000):
//   page 0 [0x0000, 0x1000): Ehdr, Phdrs (PT_LOAD R, PT_LOAD RX, PT_NOTE, PT_DYNAMIC), GNU
//                            build-id note, and PT_DYNAMIC pointing DT_STRTAB/DT_SONAME into
//                            page 1.
//   page 1 [0x1000, 0x2000): .dynstr containing |soname| at offset 1.
std::pair<std::string, std::string> BuildModuleImage(std::string_view build_id_bytes,
                                                     std::string_view soname) {
  using Elf = elfldltl::Elf64<elfldltl::ElfData::k2Lsb>;
  using Ehdr = Elf::Ehdr;
  using Phdr = Elf::Phdr;
  using Dyn = Elf::Dyn;

  std::string page0(0x1000, '\0');
  std::string page1(0x1000, '\0');

  // Put .dynstr at page 1 (vaddr 0x1000), with soname at string table offset 1.
  page1[0] = '\0';
  memcpy(page1.data() + 1, soname.data(), soname.size());
  page1[1 + soname.size()] = '\0';
  const uint64_t strsz = 1 + soname.size() + 1;

  // Build GNU build-id note at offset 0x200 in page 0.
  std::string note;
  AppendNote(note, "GNU", 3 /* NT_GNU_BUILD_ID */, build_id_bytes);
  constexpr uint64_t kNoteOff = 0x200;
  memcpy(page0.data() + kNoteOff, note.data(), note.size());

  // Build PT_DYNAMIC at offset 0x300 in page 0.
  constexpr uint64_t kDynOff = 0x300;
  Dyn dyn[4] = {};
  dyn[0].tag = elfldltl::ElfDynTag::kStrTab;
  dyn[0].val = 0x1000;
  dyn[1].tag = elfldltl::ElfDynTag::kStrSz;
  dyn[1].val = strsz;
  dyn[2].tag = elfldltl::ElfDynTag::kSoname;
  dyn[2].val = 1;
  dyn[3].tag = elfldltl::ElfDynTag::kNull;
  dyn[3].val = 0;
  memcpy(page0.data() + kDynOff, dyn, sizeof(dyn));

  Phdr phdrs[4] = {};
  // PT_LOAD 0 (read-only headers + note + dynamic): [0x0000, 0x1000).
  phdrs[0].type = elfldltl::ElfPhdrType::kLoad;
  phdrs[0].flags = Phdr::kRead;
  phdrs[0].offset = 0;
  phdrs[0].vaddr = 0;
  phdrs[0].filesz = 0x1000;
  phdrs[0].memsz = 0x1000;
  phdrs[0].align = 0x1000;

  // PT_LOAD 1 (executable .text + .dynstr): [0x1000, 0x2000).
  phdrs[1].type = elfldltl::ElfPhdrType::kLoad;
  phdrs[1].flags = Phdr::kRead | Phdr::kExecute;
  phdrs[1].offset = 0x1000;
  phdrs[1].vaddr = 0x1000;
  phdrs[1].filesz = 0x1000;
  phdrs[1].memsz = 0x1000;
  phdrs[1].align = 0x1000;

  // PT_NOTE.
  phdrs[2].type = elfldltl::ElfPhdrType::kNote;
  phdrs[2].flags = Phdr::kRead;
  phdrs[2].offset = kNoteOff;
  phdrs[2].vaddr = kNoteOff;
  phdrs[2].filesz = note.size();
  phdrs[2].memsz = note.size();
  phdrs[2].align = 4;

  // PT_DYNAMIC.
  phdrs[3].type = elfldltl::ElfPhdrType::kDynamic;
  phdrs[3].flags = Phdr::kRead;
  phdrs[3].offset = kDynOff;
  phdrs[3].vaddr = kDynOff;
  phdrs[3].filesz = sizeof(dyn);
  phdrs[3].memsz = sizeof(dyn);
  phdrs[3].align = 8;

  Ehdr ehdr = {
      .magic = Ehdr::kMagic,
      .elfclass = elfldltl::ElfClass::k64,
      .elfdata = elfldltl::ElfData::k2Lsb,
      .ident_version = elfldltl::ElfVersion::kCurrent,
      .type = elfldltl::ElfType::kDyn,
      .machine = elfldltl::ElfMachine::kAarch64,
      .version = elfldltl::ElfVersion::kCurrent,
      .phoff = sizeof(Ehdr),
      .ehsize = sizeof(Ehdr),
      .phentsize = sizeof(Phdr),
      .phnum = 4,
  };

  memcpy(page0.data(), &ehdr, sizeof(ehdr));
  memcpy(page0.data() + sizeof(Ehdr), phdrs, sizeof(phdrs));
  return {std::move(page0), std::move(page1)};
}

TEST(ZxdumpLoader, OpenDumpSharedAspaceEndToEnd) {
  constexpr uint64_t kUserBase = 0x10000;
  constexpr uint64_t kUserSize = 0x70000;
  constexpr uint64_t kSharedBase = 0x80000;
  constexpr uint64_t kSharedSize = 0x40000;
  constexpr uint64_t kPrivateAddr = 0x20000;
  constexpr uint64_t kSharedDataAddr = 0x90000;
  constexpr uint64_t kSharedModAddr = 0xA0000;

  const std::string kBuildIdBytes = "\xde\xad\xbe\xef";
  auto [mod_page0, mod_page1] = BuildModuleImage(kBuildIdBytes, "libshared.so");

  // Owner process (single ASPACE at kSharedBase) holds dumped shared data + shared ELF module.
  zx_info_maps_t owner_maps[4] = {};
  owner_maps[0].base = kSharedBase;
  owner_maps[0].size = kSharedSize;
  owner_maps[0].depth = 0;
  owner_maps[0].type = ZX_INFO_MAPS_TYPE_ASPACE;

  owner_maps[1].base = kSharedDataAddr;
  owner_maps[1].size = 0x1000;
  owner_maps[1].depth = 2;
  owner_maps[1].type = ZX_INFO_MAPS_TYPE_MAPPING;
  owner_maps[1].u.mapping.mmu_flags = ZX_VM_PERM_READ | ZX_VM_PERM_WRITE;
  owner_maps[1].u.mapping.vmo_koid = 42;

  owner_maps[2].base = kSharedModAddr;
  owner_maps[2].size = 0x1000;
  owner_maps[2].depth = 2;
  owner_maps[2].type = ZX_INFO_MAPS_TYPE_MAPPING;
  owner_maps[2].u.mapping.mmu_flags = ZX_VM_PERM_READ;
  owner_maps[2].u.mapping.vmo_koid = 43;
  strncpy(owner_maps[2].name, "shared-map-name", sizeof(owner_maps[2].name) - 1);

  owner_maps[3].base = kSharedModAddr + 0x1000;
  owner_maps[3].size = 0x1000;
  owner_maps[3].depth = 2;
  owner_maps[3].type = ZX_INFO_MAPS_TYPE_MAPPING;
  owner_maps[3].u.mapping.mmu_flags = ZX_VM_PERM_READ | ZX_VM_PERM_EXECUTE;
  owner_maps[3].u.mapping.vmo_koid = 43;
  owner_maps[3].u.mapping.vmo_offset = 0x1000;

  std::string shared_data(0x1000, 'S');
  CoreSegment owner_segs[] = {
      {.vaddr = kSharedDataAddr, .memsz = 0x1000, .data = shared_data},
      {.vaddr = kSharedModAddr, .memsz = 0x1000, .data = mod_page0},
      {.vaddr = kSharedModAddr + 0x1000, .memsz = 0x1000, .data = mod_page1},
  };
  std::string owner_core = BuildFakeCore(6001, owner_maps, owner_segs);

  // Child process (two ASPACEs) has private data and deduplicated (p_filesz == 0) shared mappings.
  zx_info_maps_t child_maps[6] = {};
  child_maps[0].base = kUserBase;
  child_maps[0].size = kUserSize;
  child_maps[0].depth = 0;
  child_maps[0].type = ZX_INFO_MAPS_TYPE_ASPACE;

  child_maps[1].base = kPrivateAddr;
  child_maps[1].size = 0x1000;
  child_maps[1].depth = 2;
  child_maps[1].type = ZX_INFO_MAPS_TYPE_MAPPING;
  child_maps[1].u.mapping.mmu_flags = ZX_VM_PERM_READ | ZX_VM_PERM_WRITE;
  child_maps[1].u.mapping.vmo_koid = 10;

  child_maps[2] = owner_maps[0];
  child_maps[3] = owner_maps[1];
  child_maps[4] = owner_maps[2];
  child_maps[5] = owner_maps[3];

  std::string private_data(0x1000, 'P');
  CoreSegment child_segs[] = {
      {.vaddr = kPrivateAddr, .memsz = 0x1000, .data = private_data},
      {.vaddr = kSharedDataAddr, .memsz = 0x1000, .data = {}},
      {.vaddr = kSharedModAddr, .memsz = 0x2000, .data = {}},
  };
  std::string child_core = BuildFakeCore(6002, child_maps, child_segs);

  std::pair<std::string_view, std::string_view> members[] = {
      {"core.6001", owner_core},
      {"core.6002", child_core},
  };
  ScopedTempFile archive_file;
  ASSERT_TRUE(files::WriteFile(archive_file.name(), BuildJobArchive(members)));

  auto dump = OpenDump(archive_file.name());
  ASSERT_TRUE(dump.ok()) << dump.err().msg();
  DumpProcess* child = dump.value()->GetProcess(6002);
  ASSERT_NE(child, nullptr);

  // Private memory reads from child.
  auto priv_blocks = child->ReadMemory(kPrivateAddr, 0x1000);
  ASSERT_EQ(1u, priv_blocks.size());
  EXPECT_TRUE(priv_blocks[0].valid);
  EXPECT_EQ(std::string(priv_blocks[0].data.begin(), priv_blocks[0].data.end()), private_data);

  // Deduplicated shared memory reads from owner via Dump::Impl::GetProcess wiring.
  auto shared_blocks = child->ReadMemory(kSharedDataAddr, 0x1000);
  ASSERT_EQ(1u, shared_blocks.size());
  EXPECT_TRUE(shared_blocks[0].valid);
  EXPECT_EQ(std::string(shared_blocks[0].data.begin(), shared_blocks[0].data.end()), shared_data);

  // Deduplicated shared ELF module is discovered via owner fallback (Ehdr, build ID, DT_SONAME).
  auto modules = child->GetModules();
  ASSERT_EQ(1u, modules.size());
  EXPECT_EQ(modules[0].base, kSharedModAddr);
  EXPECT_EQ(modules[0].build_id, "deadbeef");
  EXPECT_EQ(modules[0].name, "libshared.so");
}

TEST(ZxdumpLoader, FindModulesEmptySonameFallsBackToMappingName) {
  constexpr uint64_t kModAddr = 0x20000;
  auto [mod_page0, mod_page1] = BuildModuleImage("\x12\x34\x56\x78", "libelided.so");

  zx_info_maps_t maps[3] = {};
  maps[0].base = 0x10000;
  maps[0].size = 0x40000;
  maps[0].depth = 0;
  maps[0].type = ZX_INFO_MAPS_TYPE_ASPACE;

  maps[1].base = kModAddr;
  maps[1].size = 0x1000;
  maps[1].depth = 2;
  maps[1].type = ZX_INFO_MAPS_TYPE_MAPPING;
  maps[1].u.mapping.mmu_flags = ZX_VM_PERM_READ;
  maps[1].u.mapping.vmo_koid = 55;
  strncpy(maps[1].name, "fallback-map-name", sizeof(maps[1].name) - 1);

  maps[2].base = kModAddr + 0x1000;
  maps[2].size = 0x1000;
  maps[2].depth = 2;
  maps[2].type = ZX_INFO_MAPS_TYPE_MAPPING;
  maps[2].u.mapping.mmu_flags = ZX_VM_PERM_READ | ZX_VM_PERM_EXECUTE;
  maps[2].u.mapping.vmo_koid = 55;
  maps[2].u.mapping.vmo_offset = 0x1000;

  // Dump page 0 (Ehdr + Phdrs + PT_NOTE + PT_DYNAMIC) but elide page 1 (.dynstr, p_filesz == 0).
  CoreSegment segs[] = {
      {.vaddr = kModAddr, .memsz = 0x1000, .data = mod_page0},
      {.vaddr = kModAddr + 0x1000, .memsz = 0x1000, .data = {}},
  };
  ScopedTempFile core_file;
  ASSERT_TRUE(files::WriteFile(core_file.name(), BuildFakeCore(7001, maps, segs)));

  auto dump = OpenDump(core_file.name());
  ASSERT_TRUE(dump.ok()) << dump.err().msg();
  DumpProcess* proc = dump.value()->GetProcess(7001);
  ASSERT_NE(proc, nullptr);

  auto modules = proc->GetModules();
  ASSERT_EQ(1u, modules.size());
  EXPECT_EQ(modules[0].base, kModAddr);
  EXPECT_EQ(modules[0].build_id, "12345678");
  EXPECT_EQ(modules[0].name, "fallback-map-name");
}

}  // namespace
}  // namespace zxdb
