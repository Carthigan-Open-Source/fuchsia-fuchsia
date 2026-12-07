// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/testing/ehdr.h>
#include <lib/elfldltl/testing/note.h>
#include <lib/zxdump/task.h>
#include <lib/zxdump/types.h>
#include <unistd.h>
#include <zircon/syscalls/debug.h>
#include <zircon/syscalls/object.h>

#ifdef __Fuchsia__
#include <lib/fit/defer.h>
#include <lib/zx/job.h>
#include <lib/zx/process.h>
#endif

#include <cstdio>
#include <cstring>
#include <limits>
#include <span>
#include <string>
#include <string_view>
#include <vector>

#include <gtest/gtest.h>

#include "core.h"
#include "job-archive.h"
#include "test-file.h"

namespace {

using namespace std::literals;

void AppendBytes(std::vector<std::byte>& out, std::span<const std::byte> data) {
  out.insert(out.end(), data.begin(), data.end());
}

struct SyntheticThread {
  zx_koid_t koid;
  uint32_t state_topic = 0;
  std::vector<std::byte> state_bytes;
};

std::vector<std::byte> MakeProcessCore(zx_koid_t koid, std::span<const SyntheticThread> threads,
                                       elfldltl::ElfMachine machine = elfldltl::ElfMachine::kX86_64,
                                       uint64_t page_size = 4096) {
  std::vector<std::byte> notes;
  const zx_info_handle_basic_t process_basic = {
      .koid = koid,
      .type = ZX_OBJ_TYPE_PROCESS,
  };
  elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kProcessInfoNoteName,
                                             ZX_INFO_HANDLE_BASIC,
                                             std::as_bytes(std::span{&process_basic, 1}));

  std::vector<zx_koid_t> thread_koids;
  thread_koids.reserve(threads.size());
  for (const auto& t : threads) {
    thread_koids.push_back(t.koid);
  }
  if (!thread_koids.empty()) {
    elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kProcessInfoNoteName,
                                               ZX_INFO_PROCESS_THREADS,
                                               std::as_bytes(std::span{thread_koids}));
  }

  for (const auto& t : threads) {
    const zx_info_handle_basic_t thread_basic = {
        .koid = t.koid,
        .type = ZX_OBJ_TYPE_THREAD,
    };
    elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kThreadInfoNoteName,
                                               ZX_INFO_HANDLE_BASIC,
                                               std::as_bytes(std::span{&thread_basic, 1}));
    if (!t.state_bytes.empty()) {
      elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kThreadStateNoteName, t.state_topic,
                                                 t.state_bytes);
    }
  }

  const bool has_load = page_size > 1;
  const uint16_t phnum = has_load ? 2 : 1;
  const zxdump::Elf::Ehdr ehdr =
      elfldltl::testing::MakeEhdr<zxdump::Elf>(elfldltl::ElfType::kCore, machine, phnum);

  const size_t note_offset = sizeof(ehdr) + (phnum * sizeof(zxdump::Elf::Phdr));
  const zxdump::Elf::Phdr note_phdr = {
      .type = elfldltl::ElfPhdrType::kNote,
      .offset = note_offset,
      .filesz = notes.size(),
      .align = zxdump::NoteAlign(),
  };

  std::vector<std::byte> out;
  AppendBytes(out, std::as_bytes(std::span{&ehdr, 1}));
  AppendBytes(out, std::as_bytes(std::span{&note_phdr, 1}));
  if (has_load) {
    const zxdump::Elf::Phdr load_phdr = {
        .type = elfldltl::ElfPhdrType::kLoad,
        .flags = zxdump::Elf::Phdr::kRead,
        .offset = 0,
        .vaddr = page_size,
        .filesz = 0,
        .memsz = page_size,
        .align = page_size,
    };
    AppendBytes(out, std::as_bytes(std::span{&load_phdr, 1}));
  }
  AppendBytes(out, notes);
  return out;
}

struct ArchiveMember {
  std::string name;
  std::vector<std::byte> data;
  time_t date = 0;
};

std::span<const std::byte> ArchiveMagicBytes() {
  return std::as_bytes(std::span{zxdump::kArchiveMagic.data(), zxdump::kArchiveMagic.size()});
}

zxdump::ar_hdr MakeArHeader(std::string_view name, size_t size, time_t date = 0) {
  zxdump::ar_hdr hdr;
  constexpr auto fill = [](std::span<char> field, std::string_view value) {
    std::memset(field.data(), ' ', field.size());
    value.copy(field.data(), field.size());
  };
  fill(hdr.ar_name, name);
  fill(hdr.ar_date, std::to_string(date));
  fill(hdr.ar_uid, "0");
  fill(hdr.ar_gid, "0");
  fill(hdr.ar_mode, "400");
  fill(hdr.ar_size, std::to_string(size));
  fill(hdr.ar_fmag, zxdump::ar_hdr::kMagic);
  return hdr;
}

std::vector<std::byte> MakeArchive(std::span<const ArchiveMember> members) {
  std::string name_table;
  std::vector<std::string> encoded_names;
  encoded_names.reserve(members.size());

  for (const auto& member : members) {
    if (member.name.size() <= sizeof(zxdump::ar_hdr::ar_name)) {
      encoded_names.push_back(member.name);
    } else {
      encoded_names.push_back("/" + std::to_string(name_table.size()));
      name_table += member.name;
      name_table += zxdump::ar_hdr::kNameTableTerminator;
    }
  }

  std::vector<std::byte> out;
  AppendBytes(out, ArchiveMagicBytes());

  auto append_member = [&](std::string_view encoded_name, std::span<const std::byte> data,
                           time_t date = 0) {
    const zxdump::ar_hdr hdr = MakeArHeader(encoded_name, data.size(), date);
    AppendBytes(out, std::as_bytes(std::span{&hdr, 1}));
    AppendBytes(out, data);
    if (data.size() % 2 != 0) {
      out.push_back(std::byte{'\n'});
    }
  };

  if (!name_table.empty()) {
    append_member(zxdump::ar_hdr::kNameTableName,
                  std::as_bytes(std::span{name_table.data(), name_table.size()}));
  }

  for (size_t i = 0; i < members.size(); ++i) {
    append_member(encoded_names[i], members[i].data, members[i].date);
  }
  return out;
}

std::vector<std::byte> MakeJobArchive(zx_koid_t koid, std::span<const zx_koid_t> child_jobs,
                                      std::span<const zx_koid_t> processes,
                                      std::span<const ArchiveMember> extra_members = {}) {
  std::vector<ArchiveMember> members;

  const zx_info_handle_basic_t basic = {
      .koid = koid,
      .type = ZX_OBJ_TYPE_JOB,
  };
  auto basic_bytes = std::as_bytes(std::span{&basic, 1});
  members.push_back({
      .name = std::string(zxdump::kJobInfoName) + "." + std::to_string(ZX_INFO_HANDLE_BASIC),
      .data = {basic_bytes.begin(), basic_bytes.end()},
  });

  if (!child_jobs.empty()) {
    auto bytes = std::as_bytes(child_jobs);
    members.push_back({
        .name = std::string(zxdump::kJobInfoName) + "." + std::to_string(ZX_INFO_JOB_CHILDREN),
        .data = {bytes.begin(), bytes.end()},
    });
  }

  if (!processes.empty()) {
    auto bytes = std::as_bytes(processes);
    members.push_back({
        .name = std::string(zxdump::kJobInfoName) + "." + std::to_string(ZX_INFO_JOB_PROCESSES),
        .data = {bytes.begin(), bytes.end()},
    });
  }

  for (const auto& extra : extra_members) {
    members.push_back(extra);
  }

  return MakeArchive(members);
}

fit::result<zxdump::Error> InsertBytes(zxdump::TaskHolder& holder,
                                       std::span<const std::byte> bytes) {
  zxdump::testing::TestFile file;
  if (fwrite(bytes.data(), 1, bytes.size(), file.stdio()) != bytes.size() ||
      fflush(file.stdio()) != 0) {
    return fit::error{zxdump::Error{.op_ = "fwrite", .status_ = ZX_ERR_IO}};
  }
  return holder.Insert(file.RewoundFd());
}

fit::result<zxdump::Error> InsertPipe(zxdump::TaskHolder& holder,
                                      std::span<const std::byte> bytes) {
  int pipefd[2] = {-1, -1};
  if (pipe(pipefd) != 0) {
    return fit::error{zxdump::Error{.op_ = "pipe", .status_ = ZX_ERR_IO}};
  }
  fbl::unique_fd read_fd{pipefd[0]};
  fbl::unique_fd write_fd{pipefd[1]};
  if (write(write_fd.get(), bytes.data(), bytes.size()) != static_cast<ssize_t>(bytes.size())) {
    return fit::error{zxdump::Error{.op_ = "write", .status_ = ZX_ERR_IO}};
  }
  write_fd.reset();
  return holder.Insert(std::move(read_fd));
}

void CheckHierarchy(zxdump::TaskHolder& holder) {
  // Root job (10) has child jobs 20 and 21.
  // Job 20 has grandchild job 30 -> process 40 -> thread 41.
  // Job 21 has process 50 -> thread 51.
  zxdump::Job& root = holder.root_job();
  EXPECT_EQ(root.koid(), 10u);
  EXPECT_EQ(root.type(), ZX_OBJ_TYPE_JOB);

  auto find_task = [](zxdump::Job& scope, zx_koid_t koid, zx_obj_type_t expected_type) {
    auto result = scope.find(koid);
    EXPECT_TRUE(result.is_ok()) << "koid " << koid << ": " << result.error_value();
    if (result.is_ok()) {
      EXPECT_EQ(result->get().koid(), koid);
      EXPECT_EQ(result->get().type(), expected_type);
    }
    return result;
  };

  ASSERT_TRUE(find_task(root, 10, ZX_OBJ_TYPE_JOB).is_ok());
  auto job20_res = find_task(root, 20, ZX_OBJ_TYPE_JOB);
  ASSERT_TRUE(job20_res.is_ok());
  ASSERT_EQ(job20_res->get().type(), ZX_OBJ_TYPE_JOB);
  auto job21_res = find_task(root, 21, ZX_OBJ_TYPE_JOB);
  ASSERT_TRUE(job21_res.is_ok());
  ASSERT_EQ(job21_res->get().type(), ZX_OBJ_TYPE_JOB);
  auto job30_res = find_task(root, 30, ZX_OBJ_TYPE_JOB);
  ASSERT_TRUE(job30_res.is_ok());
  ASSERT_EQ(job30_res->get().type(), ZX_OBJ_TYPE_JOB);
  ASSERT_TRUE(find_task(root, 40, ZX_OBJ_TYPE_PROCESS).is_ok());
  ASSERT_TRUE(find_task(root, 41, ZX_OBJ_TYPE_THREAD).is_ok());
  ASSERT_TRUE(find_task(root, 50, ZX_OBJ_TYPE_PROCESS).is_ok());
  ASSERT_TRUE(find_task(root, 51, ZX_OBJ_TYPE_THREAD).is_ok());

  auto& job20 = static_cast<zxdump::Job&>(job20_res->get());
  auto& job21 = static_cast<zxdump::Job&>(job21_res->get());
  auto& job30 = static_cast<zxdump::Job&>(job30_res->get());

  // Subtree lookups must succeed for descendants...
  ASSERT_TRUE(find_task(job20, 30, ZX_OBJ_TYPE_JOB).is_ok());
  ASSERT_TRUE(find_task(job20, 40, ZX_OBJ_TYPE_PROCESS).is_ok());
  ASSERT_TRUE(find_task(job20, 41, ZX_OBJ_TYPE_THREAD).is_ok());
  ASSERT_TRUE(find_task(job30, 40, ZX_OBJ_TYPE_PROCESS).is_ok());
  ASSERT_TRUE(find_task(job30, 41, ZX_OBJ_TYPE_THREAD).is_ok());
  ASSERT_TRUE(find_task(job21, 50, ZX_OBJ_TYPE_PROCESS).is_ok());
  ASSERT_TRUE(find_task(job21, 51, ZX_OBJ_TYPE_THREAD).is_ok());

  // ...and must NOT leak tasks from sibling or ancestor subtrees.
  for (zx_koid_t outside : {10u, 21u, 50u, 51u, 999u}) {
    auto res = job20.find(outside);
    ASSERT_TRUE(res.is_error()) << "job20 unexpectedly found " << outside;
    EXPECT_EQ(res.error_value().status_, ZX_ERR_NOT_FOUND);
  }
  for (zx_koid_t outside : {10u, 20u, 30u, 40u, 41u, 999u}) {
    auto res = job21.find(outside);
    ASSERT_TRUE(res.is_error()) << "job21 unexpectedly found " << outside;
    EXPECT_EQ(res.error_value().status_, ZX_ERR_NOT_FOUND);
  }
}

TEST(ZxdumpTests, ReadJobArchiveTopDown) {
  const SyntheticThread t41[] = {{.koid = 41}};
  const SyntheticThread t51[] = {{.koid = 51}};
  auto proc40 = MakeProcessCore(40, t41);
  auto proc50 = MakeProcessCore(50, t51);

  const zx_koid_t job30_procs[] = {40, 99};  // 99 is a dangling (undumped) KOID.
  const ArchiveMember job30_members[] = {{.name = "core.40", .data = proc40}};
  auto job30 = MakeJobArchive(30, {}, job30_procs, job30_members);

  const zx_koid_t job20_children[] = {30};
  const ArchiveMember job20_members[] = {{.name = "core.30.a", .data = job30}};
  auto job20 = MakeJobArchive(20, job20_children, {}, job20_members);

  const zx_koid_t job21_procs[] = {50};
  const ArchiveMember job21_members[] = {{.name = "core.50", .data = proc50}};
  auto job21 = MakeJobArchive(21, {}, job21_procs, job21_members);

  const zx_koid_t root_children[] = {20, 21};
  const ArchiveMember root_members[] = {
      {.name = "core.20.a", .data = job20},
      {.name = "core.21.a", .data = job21},
  };
  auto root_archive = MakeJobArchive(10, root_children, {}, root_members);

  zxdump::TaskHolder holder;
  auto result = InsertBytes(holder, root_archive);
  ASSERT_TRUE(result.is_ok()) << result.error_value();

  ASSERT_NO_FATAL_FAILURE(CheckHierarchy(holder));

  // Dangling child KOID listed in job 30 must report NOT_FOUND.
  auto dangling = holder.root_job().find(99);
  ASSERT_TRUE(dangling.is_error());
  EXPECT_EQ(dangling.error_value().status_, ZX_ERR_NOT_FOUND);
}

TEST(ZxdumpTests, ReadJobArchiveBottomUp) {
  const SyntheticThread t41[] = {{.koid = 41}};
  const SyntheticThread t51[] = {{.koid = 51}};
  auto proc40 = MakeProcessCore(40, t41);
  auto proc50 = MakeProcessCore(50, t51);

  const zx_koid_t job30_procs[] = {40};
  auto job30 = MakeJobArchive(30, {}, job30_procs);

  const zx_koid_t job20_children[] = {30};
  auto job20 = MakeJobArchive(20, job20_children, {});

  const zx_koid_t job21_procs[] = {50};
  auto job21 = MakeJobArchive(21, {}, job21_procs);

  const zx_koid_t root_children[] = {20, 21};
  auto root_job = MakeJobArchive(10, root_children, {});

  // Flat archive with children appearing before their parents.
  const ArchiveMember flat_members[] = {
      {.name = "core.40", .data = proc40},  {.name = "core.50", .data = proc50},
      {.name = "core.30.a", .data = job30}, {.name = "core.20.a", .data = job20},
      {.name = "core.21.a", .data = job21}, {.name = "core.10.a", .data = root_job},
  };
  auto flat_archive = MakeArchive(flat_members);

  zxdump::TaskHolder holder;
  auto result = InsertBytes(holder, flat_archive);
  ASSERT_TRUE(result.is_ok()) << result.error_value();

  ASSERT_NO_FATAL_FAILURE(CheckHierarchy(holder));
}

TEST(ZxdumpTests, ReadObjectFindAndGetChildOnSuperroot) {
  const SyntheticThread t12[] = {{.koid = 12}};
  const SyntheticThread t22[] = {{.koid = 22}};
  const zx_koid_t j10_procs[] = {11};
  const zx_koid_t j20_procs[] = {21};
  const ArchiveMember j10_members[] = {{.name = "core.11", .data = MakeProcessCore(11, t12)}};
  const ArchiveMember j20_members[] = {{.name = "core.21", .data = MakeProcessCore(21, t22)}};

  zxdump::TaskHolder holder;
  ASSERT_TRUE(InsertBytes(holder, MakeJobArchive(10, {}, j10_procs, j10_members)).is_ok());
  ASSERT_TRUE(InsertBytes(holder, MakeJobArchive(20, {}, j20_procs, j20_members)).is_ok());

  // Two sibling top-level jobs keep root_job() on the synthetic superroot.
  ASSERT_EQ(holder.root_job().koid(), ZX_KOID_INVALID);
  ASSERT_EQ(holder.root_job().type(), ZX_OBJ_TYPE_NONE);

  zxdump::Object& root_obj = holder.root_job();
  auto child10 = root_obj.get_child(10);
  ASSERT_TRUE(child10.is_ok()) << child10.error_value();
  EXPECT_EQ(child10->get().koid(), 10u);
  EXPECT_EQ(child10->get().type(), ZX_OBJ_TYPE_JOB);

  auto found12 = root_obj.find(12);
  ASSERT_TRUE(found12.is_ok()) << found12.error_value();
  EXPECT_EQ(found12->get().koid(), 12u);
  EXPECT_EQ(found12->get().type(), ZX_OBJ_TYPE_THREAD);

  auto found22 = root_obj.find(22);
  ASSERT_TRUE(found22.is_ok()) << found22.error_value();
  EXPECT_EQ(found22->get().koid(), 22u);
  EXPECT_EQ(found22->get().type(), ZX_OBJ_TYPE_THREAD);

  // info_resource() also has ZX_OBJ_TYPE_NONE when empty and must NOT act as superroot.
  zxdump::Object& resource_obj = holder.info_resource();
  EXPECT_TRUE(resource_obj.get_child(10).is_error());
  EXPECT_TRUE(resource_obj.find(10).is_error());
}

TEST(ZxdumpTests, ReadJobArchiveDuplicateAndCycleHandling) {
  // Duplicate orphan process KOID reports duplicate process, not dangling thread.
  {
    zxdump::TaskHolder holder;
    auto proc = MakeProcessCore(100, {});
    ASSERT_TRUE(InsertBytes(holder, proc).is_ok());
    auto dup = InsertBytes(holder, proc);
    ASSERT_TRUE(dup.is_error());
    EXPECT_EQ(dup.error_value().status_, ZX_ERR_IO_DATA_INTEGRITY);
    EXPECT_EQ(dup.error_value().op_, "duplicate process KOID"sv);
  }

  // Duplicate orphan job KOID reports duplicate job, not dangling thread.
  {
    zxdump::TaskHolder holder;
    auto job = MakeJobArchive(200, {}, {});
    ASSERT_TRUE(InsertBytes(holder, job).is_ok());
    auto dup = InsertBytes(holder, job);
    ASSERT_TRUE(dup.is_error());
    EXPECT_EQ(dup.error_value().status_, ZX_ERR_IO_DATA_INTEGRITY);
    EXPECT_EQ(dup.error_value().op_, "duplicate job KOID"sv);
  }

  // Cross-type duplicate KOID (job then process with same KOID) is rejected.
  {
    zxdump::TaskHolder holder;
    ASSERT_TRUE(InsertBytes(holder, MakeJobArchive(300, {}, {})).is_ok());
    auto dup = InsertBytes(holder, MakeProcessCore(300, {}));
    ASSERT_TRUE(dup.is_error());
    EXPECT_EQ(dup.error_value().status_, ZX_ERR_IO_DATA_INTEGRITY);
  }

  // Cyclic and self-parenting job metadata must not hang, crash, or detach subtrees.
  {
    zxdump::TaskHolder holder;
    const zx_koid_t a_children[] = {20};
    const zx_koid_t b_children[] = {10};
    const zx_koid_t c_children[] = {30};
    ASSERT_TRUE(InsertBytes(holder, MakeJobArchive(10, a_children, {})).is_ok());
    ASSERT_TRUE(InsertBytes(holder, MakeJobArchive(20, b_children, {})).is_ok());
    ASSERT_TRUE(InsertBytes(holder, MakeJobArchive(30, c_children, {})).is_ok());

    auto found10 = holder.root_job().find(10);
    ASSERT_TRUE(found10.is_ok()) << found10.error_value();
    auto found20 = holder.root_job().find(20);
    ASSERT_TRUE(found20.is_ok()) << found20.error_value();
    auto found30 = holder.root_job().find(30);
    ASSERT_TRUE(found30.is_ok()) << found30.error_value();
    EXPECT_TRUE(holder.root_job().find(999).is_error());
  }
}

TEST(ZxdumpTests, ReadCrossArchCoreDumps) {
  zx_arm64_thread_state_general_regs_t arm64_regs = {};
  arm64_regs.r[0] = 0x1122334455667788u;
  auto arm64_bytes = std::as_bytes(std::span{&arm64_regs, 1});
  const SyntheticThread arm64_threads[] = {
      {
          .koid = 1001,
          .state_topic = ZX_THREAD_STATE_GENERAL_REGS,
          .state_bytes = {arm64_bytes.begin(), arm64_bytes.end()},
      },
  };

  zx_x86_64_thread_state_general_regs_t x64_regs = {};
  x64_regs.rax = 0x8877665544332211u;
  auto x64_bytes = std::as_bytes(std::span{&x64_regs, 1});
  const SyntheticThread x64_threads[] = {
      {
          .koid = 2001,
          .state_topic = ZX_THREAD_STATE_GENERAL_REGS,
          .state_bytes = {x64_bytes.begin(), x64_bytes.end()},
      },
  };

  zx_riscv64_thread_state_general_regs_t riscv_regs = {};
  riscv_regs.a0 = 0xdeadbeefcafebabeu;
  auto riscv_bytes = std::as_bytes(std::span{&riscv_regs, 1});
  const SyntheticThread riscv_threads[] = {
      {
          .koid = 3001,
          .state_topic = ZX_THREAD_STATE_GENERAL_REGS,
          .state_bytes = {riscv_bytes.begin(), riscv_bytes.end()},
      },
  };

  zxdump::TaskHolder holder;
  ASSERT_TRUE(InsertBytes(holder, MakeProcessCore(1000, arm64_threads,
                                                  elfldltl::ElfMachine::kAarch64, 16384))
                  .is_ok());
  ASSERT_TRUE(
      InsertBytes(holder, MakeProcessCore(2000, x64_threads, elfldltl::ElfMachine::kX86_64, 4096))
          .is_ok());
  ASSERT_TRUE(
      InsertBytes(holder, MakeProcessCore(3000, riscv_threads, elfldltl::ElfMachine::kRiscv, 8192))
          .is_ok());

  {
    auto res = holder.root_job().find(1000);
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    ASSERT_EQ(res->get().type(), ZX_OBJ_TYPE_PROCESS);
    auto& proc = static_cast<zxdump::Process&>(res->get());
    EXPECT_EQ(proc.dump_machine(), elfldltl::ElfMachine::kAarch64);
    EXPECT_EQ(proc.dump_page_size(), 16384u);
    auto t = proc.get_child(1001);
    ASSERT_TRUE(t.is_ok()) << t.error_value();
    auto regs = t->get().read_state<zx_arm64_thread_state_general_regs_t>();
    ASSERT_TRUE(regs.is_ok()) << regs.error_value();
    EXPECT_EQ(regs->r[0], arm64_regs.r[0]);
    auto wrong_arch = t->get().read_state<zx_x86_64_thread_state_general_regs_t>();
    ASSERT_TRUE(wrong_arch.is_error());
    EXPECT_EQ(wrong_arch.error_value().status_, ZX_ERR_INVALID_ARGS);
  }
  {
    auto res = holder.root_job().find(2000);
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    ASSERT_EQ(res->get().type(), ZX_OBJ_TYPE_PROCESS);
    auto& proc = static_cast<zxdump::Process&>(res->get());
    EXPECT_EQ(proc.dump_machine(), elfldltl::ElfMachine::kX86_64);
    EXPECT_EQ(proc.dump_page_size(), 4096u);
    auto t = proc.get_child(2001);
    ASSERT_TRUE(t.is_ok()) << t.error_value();
    auto regs = t->get().read_state<zx_x86_64_thread_state_general_regs_t>();
    ASSERT_TRUE(regs.is_ok()) << regs.error_value();
    EXPECT_EQ(regs->rax, x64_regs.rax);
  }
  {
    auto res = holder.root_job().find(3000);
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    ASSERT_EQ(res->get().type(), ZX_OBJ_TYPE_PROCESS);
    auto& proc = static_cast<zxdump::Process&>(res->get());
    EXPECT_EQ(proc.dump_machine(), elfldltl::ElfMachine::kRiscv);
    EXPECT_EQ(proc.dump_page_size(), 8192u);
    auto t = proc.get_child(3001);
    ASSERT_TRUE(t.is_ok()) << t.error_value();
    auto regs = t->get().read_state<zx_riscv64_thread_state_general_regs_t>();
    ASSERT_TRUE(regs.is_ok()) << regs.error_value();
    EXPECT_EQ(regs->a0, riscv_regs.a0);
  }
}

#ifdef __Fuchsia__

zx_koid_t GetHandleKoid(const zx::object_base& handle) {
  zx_info_handle_basic_t info{};
  zx_status_t status = handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr);
  EXPECT_EQ(status, ZX_OK);
  return info.koid;
}

std::vector<std::byte> MakeNamedProcessCore(zx_koid_t koid, std::string_view name) {
  std::vector<std::byte> notes;
  const zx_info_handle_basic_t basic = {
      .koid = koid,
      .type = ZX_OBJ_TYPE_PROCESS,
  };
  elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kProcessInfoNoteName,
                                             ZX_INFO_HANDLE_BASIC,
                                             std::as_bytes(std::span{&basic, 1}));
  char prop[ZX_MAX_NAME_LEN]{};
  name.copy(prop, sizeof(prop) - 1);
  elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kProcessPropertyNoteName, ZX_PROP_NAME,
                                             std::as_bytes(std::span{prop}));

  const zxdump::Elf::Ehdr ehdr = elfldltl::testing::MakeEhdr<zxdump::Elf>(
      elfldltl::ElfType::kCore, elfldltl::ElfMachine::kNative, 1);
  const zxdump::Elf::Phdr note_phdr = {
      .type = elfldltl::ElfPhdrType::kNote,
      .offset = sizeof(ehdr) + sizeof(zxdump::Elf::Phdr),
      .filesz = notes.size(),
      .align = zxdump::NoteAlign(),
  };
  std::vector<std::byte> out;
  AppendBytes(out, std::as_bytes(std::span{&ehdr, 1}));
  AppendBytes(out, std::as_bytes(std::span{&note_phdr, 1}));
  AppendBytes(out, notes);
  return out;
}

fit::result<zxdump::Error, std::string> GetTaskName(zxdump::Task& task) {
  auto name = task.get_property<ZX_PROP_NAME>();
  if (name.is_error()) {
    return name.take_error();
  }
  std::string_view sv(name->data(), name->size());
  sv = sv.substr(0, sv.find('\0'));
  return fit::ok(std::string(sv));
}

TEST(ZxdumpTests, LiveJobDisplacesDumpedOrphanProcess) {
  const zx_koid_t self_koid = GetHandleKoid(*zx::process::self());
  const zx_koid_t job_koid = GetHandleKoid(*zx::job::default_job());
  ASSERT_NE(self_koid, ZX_KOID_INVALID);
  ASSERT_NE(job_koid, ZX_KOID_INVALID);

  zxdump::TaskHolder holder;
  ASSERT_TRUE(InsertBytes(holder, MakeNamedProcessCore(self_koid, "stale-dump-name")).is_ok());

  auto old_found = holder.root_job().find(self_koid);
  ASSERT_TRUE(old_found.is_ok()) << old_found.error_value();
  ASSERT_EQ(old_found->get().type(), ZX_OBJ_TYPE_PROCESS);
  zxdump::Process& stale_ref = static_cast<zxdump::Process&>(old_found->get());
  EXPECT_FALSE(stale_ref.is_live());

  zx::job job_dup;
  ASSERT_EQ(zx::job::default_job()->duplicate(ZX_RIGHT_SAME_RIGHTS, &job_dup), ZX_OK);
  auto inserted = holder.Insert(std::move(job_dup));
  ASSERT_TRUE(inserted.is_ok()) << inserted.error_value();

  // ReifyChildren displaced the stale orphan process out of superroot_ so
  // root_job() snaps to the live job and enumerates fresh live processes.
  EXPECT_EQ(holder.root_job().koid(), job_koid);
  EXPECT_TRUE(holder.root_job().is_live());

  auto new_found = holder.root_job().find(self_koid);
  ASSERT_TRUE(new_found.is_ok()) << new_found.error_value();
  ASSERT_EQ(new_found->get().type(), ZX_OBJ_TYPE_PROCESS);
  zxdump::Process& live_ref = static_cast<zxdump::Process&>(new_found->get());
  EXPECT_TRUE(live_ref.is_live());
  EXPECT_NE(&live_ref, &stale_ref);

  auto live_name = GetTaskName(live_ref);
  ASSERT_TRUE(live_name.is_ok()) << live_name.error_value();
  EXPECT_NE(*live_name, "stale-dump-name");

  // The displaced dumped process remains alive for previously held references.
  EXPECT_EQ(stale_ref.koid(), self_koid);
  EXPECT_FALSE(stale_ref.is_live());
  auto stale_name = GetTaskName(stale_ref);
  ASSERT_TRUE(stale_name.is_ok()) << stale_name.error_value();
  EXPECT_EQ(*stale_name, "stale-dump-name");
}

TEST(ZxdumpTests, PlaceLiveChildDisplacesDumpedOrphan) {
  const zx_koid_t default_job_koid = GetHandleKoid(*zx::job::default_job());
  ASSERT_NE(default_job_koid, ZX_KOID_INVALID);

  zxdump::TaskHolder holder;
  zx::job job_dup;
  ASSERT_EQ(zx::job::default_job()->duplicate(ZX_RIGHT_SAME_RIGHTS, &job_dup), ZX_OK);
  auto inserted_job = holder.Insert(std::move(job_dup));
  ASSERT_TRUE(inserted_job.is_ok()) << inserted_job.error_value();
  zxdump::Job& live_parent = static_cast<zxdump::Job&>(inserted_job->get());
  EXPECT_EQ(holder.root_job().koid(), default_job_koid);

  // Create a child job after default_job was inserted so ReifyChildren did not
  // see its KOID yet, then insert a stale dumped orphan with that same KOID.
  zx::job child_job;
  ASSERT_EQ(zx::job::create(*zx::job::default_job(), 0, &child_job), ZX_OK);
  auto kill_child = fit::defer([&child_job] { child_job.kill(); });
  const zx_koid_t child_koid = GetHandleKoid(child_job);
  ASSERT_NE(child_koid, ZX_KOID_INVALID);

  ASSERT_TRUE(InsertBytes(holder, MakeJobArchive(child_koid, {}, {})).is_ok());
  // Superroot now holds both default_job and the dumped orphan child_koid.
  EXPECT_EQ(holder.root_job().koid(), ZX_KOID_INVALID);

  auto stale_found = holder.root_job().find(child_koid);
  ASSERT_TRUE(stale_found.is_ok()) << stale_found.error_value();
  zxdump::Task& stale_ref = stale_found->get();
  EXPECT_FALSE(stale_ref.is_live());

  // Discovering the live child via PlaceLiveChild displaces the stale orphan
  // from superroot_ and reroots back to default_job.
  auto live_child = live_parent.get_child(child_koid);
  ASSERT_TRUE(live_child.is_ok()) << live_child.error_value();
  EXPECT_TRUE(live_child->get().is_live());
  EXPECT_NE(&live_child->get(), &stale_ref);
  EXPECT_EQ(holder.root_job().koid(), default_job_koid);

  // The displaced orphan stays valid for existing references.
  EXPECT_EQ(stale_ref.koid(), child_koid);
  EXPECT_FALSE(stale_ref.is_live());
}

TEST(ZxdumpTests, LiveJobDisplacesDumpedJobSubtree) {
  zx::job sub_job;
  ASSERT_EQ(zx::job::create(*zx::job::default_job(), 0, &sub_job), ZX_OK);
  auto kill_sub = fit::defer([&sub_job] { sub_job.kill(); });
  const zx_koid_t sub_koid = GetHandleKoid(sub_job);
  ASSERT_NE(sub_koid, ZX_KOID_INVALID);

  constexpr zx_koid_t kStaleChildProcKoid = 999999999;
  const zx_koid_t procs[] = {kStaleChildProcKoid};
  const ArchiveMember members[] = {
      {.name = "core.999999999", .data = MakeProcessCore(kStaleChildProcKoid, {})},
  };

  zxdump::TaskHolder holder;
  ASSERT_TRUE(InsertBytes(holder, MakeJobArchive(sub_koid, {}, procs, members)).is_ok());

  auto stale_proc = holder.root_job().find(kStaleChildProcKoid);
  ASSERT_TRUE(stale_proc.is_ok()) << stale_proc.error_value();
  zxdump::Process& dead_ref = static_cast<zxdump::Process&>(stale_proc->get());

  zx::job sub_dup1, sub_dup2;
  ASSERT_EQ(sub_job.duplicate(ZX_RIGHT_SAME_RIGHTS, &sub_dup1), ZX_OK);
  ASSERT_EQ(sub_job.duplicate(ZX_RIGHT_SAME_RIGHTS, &sub_dup2), ZX_OK);
  auto inserted = holder.Insert(std::move(sub_dup1));
  ASSERT_TRUE(inserted.is_ok()) << inserted.error_value();

  EXPECT_EQ(holder.root_job().koid(), sub_koid);
  EXPECT_TRUE(holder.root_job().is_live());

  // The stale dumped child from the displaced subtree is no longer reachable
  // from the task tree, while previously held references stay valid.
  auto missing = holder.root_job().find(kStaleChildProcKoid);
  ASSERT_TRUE(missing.is_error());
  EXPECT_EQ(missing.error_value().status_, ZX_ERR_NOT_FOUND);
  EXPECT_EQ(dead_ref.koid(), kStaleChildProcKoid);

  // Inserting the same live job a second time is still rejected.
  auto dup_live = holder.Insert(std::move(sub_dup2));
  ASSERT_TRUE(dup_live.is_error());
  EXPECT_EQ(dup_live.error_value().status_, ZX_ERR_ALREADY_EXISTS);
}

TEST(ZxdumpTests, LiveJobDisplacementPreservesLiveChild) {
  zx::job parent_job;
  ASSERT_EQ(zx::job::create(*zx::job::default_job(), 0, &parent_job), ZX_OK);
  auto kill_parent = fit::defer([&parent_job] { parent_job.kill(); });
  const zx_koid_t parent_koid = GetHandleKoid(parent_job);
  ASSERT_NE(parent_koid, ZX_KOID_INVALID);

  zx::job child_job;
  ASSERT_EQ(zx::job::create(parent_job, 0, &child_job), ZX_OK);
  auto kill_child = fit::defer([&child_job] { child_job.kill(); });
  const zx_koid_t child_koid = GetHandleKoid(child_job);
  ASSERT_NE(child_koid, ZX_KOID_INVALID);

  // Load a stale dump of parent_job that lists child_koid as a child, then
  // insert the live child_job (which is placed under the stale dumped parent).
  const zx_koid_t children[] = {child_koid};
  zxdump::TaskHolder holder;
  ASSERT_TRUE(InsertBytes(holder, MakeJobArchive(parent_koid, children, {})).is_ok());

  zx::job child_dup;
  ASSERT_EQ(child_job.duplicate(ZX_RIGHT_SAME_RIGHTS, &child_dup), ZX_OK);
  auto inserted_child = holder.Insert(std::move(child_dup));
  ASSERT_TRUE(inserted_child.is_ok()) << inserted_child.error_value();
  zxdump::Task& orig_live_child = static_cast<zxdump::Task&>(inserted_child->get());
  EXPECT_TRUE(orig_live_child.is_live());

  // Now insert the live parent_job: displacing the stale dumped parent must
  // rescue the live child rather than hiding or duplicating it.
  zx::job parent_dup;
  ASSERT_EQ(parent_job.duplicate(ZX_RIGHT_SAME_RIGHTS, &parent_dup), ZX_OK);
  auto inserted_parent = holder.Insert(std::move(parent_dup));
  ASSERT_TRUE(inserted_parent.is_ok()) << inserted_parent.error_value();

  EXPECT_EQ(holder.root_job().koid(), parent_koid);
  EXPECT_TRUE(holder.root_job().is_live());

  auto found_child = holder.root_job().find(child_koid);
  ASSERT_TRUE(found_child.is_ok()) << found_child.error_value();
  EXPECT_TRUE(found_child->get().is_live());
  EXPECT_EQ(&found_child->get(), &orig_live_child);
}

TEST(ZxdumpTests, FindLiveDescendantUnderDumpedParent) {
  zx::job parent_job;
  ASSERT_EQ(zx::job::create(*zx::job::default_job(), 0, &parent_job), ZX_OK);
  auto kill_parent = fit::defer([&parent_job] { parent_job.kill(); });
  const zx_koid_t parent_koid = GetHandleKoid(parent_job);
  ASSERT_NE(parent_koid, ZX_KOID_INVALID);

  zx::job child_job;
  ASSERT_EQ(zx::job::create(parent_job, 0, &child_job), ZX_OK);
  auto kill_child = fit::defer([&child_job] { child_job.kill(); });
  const zx_koid_t child_koid = GetHandleKoid(child_job);
  ASSERT_NE(child_koid, ZX_KOID_INVALID);

  zx::job grandchild_job;
  ASSERT_EQ(zx::job::create(child_job, 0, &grandchild_job), ZX_OK);
  auto kill_grandchild = fit::defer([&grandchild_job] { grandchild_job.kill(); });
  const zx_koid_t grandchild_koid = GetHandleKoid(grandchild_job);
  ASSERT_NE(grandchild_koid, ZX_KOID_INVALID);

  zx::job great_grandchild_job;
  ASSERT_EQ(zx::job::create(grandchild_job, 0, &great_grandchild_job), ZX_OK);
  auto kill_great_grandchild = fit::defer([&great_grandchild_job] { great_grandchild_job.kill(); });
  const zx_koid_t great_grandchild_koid = GetHandleKoid(great_grandchild_job);
  ASSERT_NE(great_grandchild_koid, ZX_KOID_INVALID);

  // Insert live child_job (its ReifyChildren records grandchild_koid, not
  // great_grandchild_koid), then insert a dumped parent_job that adopts it and
  // becomes root_job().
  zxdump::TaskHolder holder;
  zx::job child_dup;
  ASSERT_EQ(child_job.duplicate(ZX_RIGHT_SAME_RIGHTS, &child_dup), ZX_OK);
  ASSERT_TRUE(holder.Insert(std::move(child_dup)).is_ok());

  const zx_koid_t parent_children[] = {child_koid};
  ASSERT_TRUE(InsertBytes(holder, MakeJobArchive(parent_koid, parent_children, {})).is_ok());
  EXPECT_EQ(holder.root_job().koid(), parent_koid);
  EXPECT_FALSE(holder.root_job().is_live());

  // Searching from the dumped root_job() must descend through its live child
  // to discover un-enumerated live descendants.
  auto found = holder.root_job().find(great_grandchild_koid);
  ASSERT_TRUE(found.is_ok()) << found.error_value();
  EXPECT_EQ(found->get().koid(), great_grandchild_koid);
  EXPECT_TRUE(found->get().is_live());
}

TEST(ZxdumpTests, LiveParentIgnoresStaleDumpedChild) {
  const zx_koid_t self_koid = GetHandleKoid(*zx::process::self());
  const zx_koid_t job_koid = GetHandleKoid(*zx::job::default_job());
  ASSERT_NE(self_koid, ZX_KOID_INVALID);
  ASSERT_NE(job_koid, ZX_KOID_INVALID);

  zxdump::TaskHolder holder;
  zx::job job_dup;
  ASSERT_EQ(zx::job::default_job()->duplicate(ZX_RIGHT_SAME_RIGHTS, &job_dup), ZX_OK);
  ASSERT_TRUE(holder.Insert(std::move(job_dup)).is_ok());
  EXPECT_EQ(holder.root_job().koid(), job_koid);
  EXPECT_TRUE(holder.root_job().is_live());

  // Inserting a stale dumped copy of a child owned by the live parent must not
  // shadow the live child or poison lazy live enumeration.
  ASSERT_TRUE(InsertBytes(holder, MakeNamedProcessCore(self_koid, "stale-after-live")).is_ok());

  auto found = holder.root_job().find(self_koid);
  ASSERT_TRUE(found.is_ok()) << found.error_value();
  EXPECT_TRUE(found->get().is_live());
  auto name = GetTaskName(found->get());
  ASSERT_TRUE(name.is_ok()) << name.error_value();
  EXPECT_NE(*name, "stale-after-live");
}

TEST(ZxdumpTests, LiveParentIgnoresStaleDumpedJobArchiveWithEmbeddedChild) {
  zx::job parent_job;
  ASSERT_EQ(zx::job::create(*zx::job::default_job(), 0, &parent_job), ZX_OK);
  auto kill_parent = fit::defer([&] { parent_job.kill(); });

  zx::job child_job;
  ASSERT_EQ(zx::job::create(parent_job, 0, &child_job), ZX_OK);
  auto kill_child = fit::defer([&] { child_job.kill(); });

  zx::job grandchild_job;
  ASSERT_EQ(zx::job::create(child_job, 0, &grandchild_job), ZX_OK);
  auto kill_grandchild = fit::defer([&] { grandchild_job.kill(); });

  const zx_koid_t parent_koid = GetHandleKoid(parent_job);
  const zx_koid_t child_koid = GetHandleKoid(child_job);
  const zx_koid_t grandchild_koid = GetHandleKoid(grandchild_job);
  ASSERT_NE(parent_koid, ZX_KOID_INVALID);
  ASSERT_NE(child_koid, ZX_KOID_INVALID);
  ASSERT_NE(grandchild_koid, ZX_KOID_INVALID);

  zxdump::TaskHolder holder;
  zx::job parent_dup;
  ASSERT_EQ(parent_job.duplicate(ZX_RIGHT_SAME_RIGHTS, &parent_dup), ZX_OK);
  ASSERT_TRUE(holder.Insert(std::move(parent_dup)).is_ok());
  EXPECT_EQ(holder.root_job().koid(), parent_koid);
  EXPECT_TRUE(holder.root_job().is_live());

  // Insert a stale job archive for `child_job` (already known as a child of
  // live `parent_job`) containing embedded dumped descendants that are not yet
  // in parent_map_.  PlaceDump must discard the embedded stale orphans so
  // root_job() does not switch to superroot_ and live discovery stays intact.
  constexpr zx_koid_t kStaleOnlyProcKoid = 999888;
  const ArchiveMember embedded[] = {
      {.name = "grandchild.a", .data = MakeJobArchive(grandchild_koid, {}, {})},
      {.name = "stale.core", .data = MakeNamedProcessCore(kStaleOnlyProcKoid, "stale-embedded")},
  };
  const zx_koid_t child_jobs[] = {grandchild_koid};
  const zx_koid_t child_procs[] = {kStaleOnlyProcKoid};
  ASSERT_TRUE(
      InsertBytes(holder, MakeJobArchive(child_koid, child_jobs, child_procs, embedded)).is_ok());

  EXPECT_EQ(holder.root_job().koid(), parent_koid);
  EXPECT_TRUE(holder.root_job().is_live());

  auto found_stale = holder.root_job().find(kStaleOnlyProcKoid);
  ASSERT_TRUE(found_stale.is_error());
  EXPECT_EQ(found_stale.error_value().status_, ZX_ERR_NOT_FOUND);

  auto found_grandchild = holder.root_job().find(grandchild_koid);
  ASSERT_TRUE(found_grandchild.is_ok()) << found_grandchild.error_value();
  EXPECT_EQ(found_grandchild->get().type(), ZX_OBJ_TYPE_JOB);
  EXPECT_TRUE(found_grandchild->get().is_live());
}

TEST(ZxdumpTests, LiveJobAdoptingLiveOrphanStillEnumeratesSiblings) {
  zx::job parent_job;
  ASSERT_EQ(zx::job::create(*zx::job::default_job(), 0, &parent_job), ZX_OK);
  auto kill_parent = fit::defer([&] { parent_job.kill(); });

  zx::job child_a;
  ASSERT_EQ(zx::job::create(parent_job, 0, &child_a), ZX_OK);
  auto kill_a = fit::defer([&] { child_a.kill(); });

  zx::job child_b;
  ASSERT_EQ(zx::job::create(parent_job, 0, &child_b), ZX_OK);
  auto kill_b = fit::defer([&] { child_b.kill(); });

  const zx_koid_t child_a_koid = GetHandleKoid(child_a);
  const zx_koid_t child_b_koid = GetHandleKoid(child_b);
  ASSERT_NE(child_a_koid, ZX_KOID_INVALID);
  ASSERT_NE(child_b_koid, ZX_KOID_INVALID);

  zxdump::TaskHolder holder;
  // Insert live child_a first as an orphan under superroot_, then live parent.
  zx::job child_a_dup;
  ASSERT_EQ(child_a.duplicate(ZX_RIGHT_SAME_RIGHTS, &child_a_dup), ZX_OK);
  ASSERT_TRUE(holder.Insert(std::move(child_a_dup)).is_ok());

  zx::job parent_dup;
  ASSERT_EQ(parent_job.duplicate(ZX_RIGHT_SAME_RIGHTS, &parent_dup), ZX_OK);
  ASSERT_TRUE(holder.Insert(std::move(parent_dup)).is_ok());

  // ReifyChildren adopted child_a into parent_job.children_, making the map
  // non-empty; children() must still enumerate un-adopted live sibling child_b.
  auto children = holder.root_job().children();
  ASSERT_TRUE(children.is_ok()) << children.error_value();
  EXPECT_TRUE(children->get().contains(child_a_koid));
  EXPECT_TRUE(children->get().contains(child_b_koid));
}

TEST(ZxdumpTests, StaleDumpIgnoredWhenLiveTaskExistsUnderSuperroot) {
  const zx_koid_t self_koid = GetHandleKoid(*zx::process::self());
  ASSERT_NE(self_koid, ZX_KOID_INVALID);

  zxdump::TaskHolder holder;
  zx::process self_dup;
  ASSERT_EQ(zx::process::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &self_dup), ZX_OK);
  ASSERT_TRUE(holder.Insert(std::move(self_dup)).is_ok());

  // Inserting a stale dumped copy of a live task already under superroot_ must
  // ignore the stale dump rather than failing with ZX_ERR_IO_DATA_INTEGRITY.
  ASSERT_TRUE(InsertBytes(holder, MakeNamedProcessCore(self_koid, "stale-after-live")).is_ok());

  auto found = holder.root_job().find(self_koid);
  ASSERT_TRUE(found.is_ok()) << found.error_value();
  EXPECT_TRUE(found->get().is_live());
  auto name = GetTaskName(found->get());
  ASSERT_TRUE(name.is_ok()) << name.error_value();
  EXPECT_NE(*name, "stale-after-live");
}

TEST(ZxdumpTests, LiveParentAdoptsLaterSpawnedLiveOrphan) {
  zx::job parent_job;
  ASSERT_EQ(zx::job::create(*zx::job::default_job(), 0, &parent_job), ZX_OK);
  auto kill_parent = fit::defer([&] { parent_job.kill(); });
  const zx_koid_t parent_koid = GetHandleKoid(parent_job);
  ASSERT_NE(parent_koid, ZX_KOID_INVALID);

  zxdump::TaskHolder holder;
  zx::job parent_dup;
  ASSERT_EQ(parent_job.duplicate(ZX_RIGHT_SAME_RIGHTS, &parent_dup), ZX_OK);
  auto inserted_parent = holder.Insert(std::move(parent_dup));
  ASSERT_TRUE(inserted_parent.is_ok()) << inserted_parent.error_value();
  auto& parent_ref = static_cast<zxdump::Job&>(inserted_parent->get());

  // Spawn child_a after parent_job is already inserted, then insert child_a
  // directly so it initially lands as a live orphan under superroot_.
  zx::job child_a;
  ASSERT_EQ(zx::job::create(parent_job, 0, &child_a), ZX_OK);
  auto kill_a = fit::defer([&] { child_a.kill(); });
  const zx_koid_t child_a_koid = GetHandleKoid(child_a);
  ASSERT_NE(child_a_koid, ZX_KOID_INVALID);

  zx::job child_a_dup;
  ASSERT_EQ(child_a.duplicate(ZX_RIGHT_SAME_RIGHTS, &child_a_dup), ZX_OK);
  auto inserted_a = holder.Insert(std::move(child_a_dup));
  ASSERT_TRUE(inserted_a.is_ok()) << inserted_a.error_value();
  const zxdump::Object* child_a_ptr = &inserted_a->get();
  EXPECT_EQ(holder.root_job().koid(), ZX_KOID_INVALID);

  // Discovering child_a via parent.children() adopts it out of superroot_,
  // preserves the original Task object, and reroots holder.root_job() to parent.
  auto children = parent_ref.children();
  ASSERT_TRUE(children.is_ok()) << children.error_value();
  auto it_a = children->get().find(child_a_koid);
  ASSERT_NE(it_a, children->get().end());
  EXPECT_EQ(&it_a->second, child_a_ptr);
  EXPECT_EQ(holder.root_job().koid(), parent_koid);

  // Spawn child_b after parent_job has already enumerated children(), insert
  // child_b as a live orphan under superroot_, and discover it via find().
  zx::job child_b;
  ASSERT_EQ(zx::job::create(parent_job, 0, &child_b), ZX_OK);
  auto kill_b = fit::defer([&] { child_b.kill(); });
  const zx_koid_t child_b_koid = GetHandleKoid(child_b);
  ASSERT_NE(child_b_koid, ZX_KOID_INVALID);

  zx::job child_b_dup;
  ASSERT_EQ(child_b.duplicate(ZX_RIGHT_SAME_RIGHTS, &child_b_dup), ZX_OK);
  auto inserted_b = holder.Insert(std::move(child_b_dup));
  ASSERT_TRUE(inserted_b.is_ok()) << inserted_b.error_value();
  const zxdump::Object* child_b_ptr = &inserted_b->get();
  EXPECT_EQ(holder.root_job().koid(), ZX_KOID_INVALID);

  auto found_b = parent_ref.find(child_b_koid);
  ASSERT_TRUE(found_b.is_ok()) << found_b.error_value();
  EXPECT_EQ(&found_b->get(), child_b_ptr);
  EXPECT_EQ(holder.root_job().koid(), parent_koid);

  // Explicitly inserting an already-inserted live task still fails.
  zx::job child_b_dup2;
  ASSERT_EQ(child_b.duplicate(ZX_RIGHT_SAME_RIGHTS, &child_b_dup2), ZX_OK);
  auto dup_res = holder.Insert(std::move(child_b_dup2));
  ASSERT_TRUE(dup_res.is_error());
  EXPECT_EQ(dup_res.error_value().status_, ZX_ERR_ALREADY_EXISTS);
}

#endif  // __Fuchsia__

TEST(ZxdumpTests, GetSuperrootInfoByteSizeAndCacheInvalidation) {
  zxdump::TaskHolder holder;

  ASSERT_TRUE(InsertBytes(holder, MakeProcessCore(101, {})).is_ok());
  std::span<const zx_koid_t> first_procs;
  {
    auto procs = holder.root_job().get_info<ZX_INFO_JOB_PROCESSES>();
    ASSERT_TRUE(procs.is_ok()) << procs.error_value();
    ASSERT_EQ(procs->size(), 1u);
    EXPECT_EQ((*procs)[0], 101u);
    first_procs = *procs;

    auto children = holder.root_job().get_info<ZX_INFO_JOB_CHILDREN>();
    ASSERT_TRUE(children.is_ok()) << children.error_value();
    EXPECT_TRUE(children->empty());
  }

  // Inserting more orphans while root_job() stays on superroot_ must invalidate
  // the cached KOID arrays instead of over-reading the old allocation, while
  // keeping previously returned spans valid for the lifetime of TaskHolder.
  ASSERT_TRUE(InsertBytes(holder, MakeProcessCore(102, {})).is_ok());
  ASSERT_TRUE(InsertBytes(holder, MakeProcessCore(103, {})).is_ok());
  EXPECT_EQ(first_procs.size(), 1u);
  EXPECT_EQ(first_procs[0], 101u);
  {
    auto procs = holder.root_job().get_info<ZX_INFO_JOB_PROCESSES>();
    ASSERT_TRUE(procs.is_ok()) << procs.error_value();
    ASSERT_EQ(procs->size(), 3u);
    EXPECT_EQ((*procs)[0], 101u);
    EXPECT_EQ((*procs)[1], 102u);
    EXPECT_EQ((*procs)[2], 103u);
  }

  ASSERT_TRUE(InsertBytes(holder, MakeJobArchive(201, {}, {})).is_ok());
  std::span<const zx_koid_t> first_children;
  {
    auto children = holder.root_job().get_info<ZX_INFO_JOB_CHILDREN>();
    ASSERT_TRUE(children.is_ok()) << children.error_value();
    ASSERT_EQ(children->size(), 1u);
    EXPECT_EQ((*children)[0], 201u);
    first_children = *children;
  }

  ASSERT_TRUE(InsertBytes(holder, MakeJobArchive(202, {}, {})).is_ok());
  EXPECT_EQ(first_children.size(), 1u);
  EXPECT_EQ(first_children[0], 201u);
  {
    auto children = holder.root_job().get_info<ZX_INFO_JOB_CHILDREN>();
    ASSERT_TRUE(children.is_ok()) << children.error_value();
    ASSERT_EQ(children->size(), 2u);
    EXPECT_EQ((*children)[0], 201u);
    EXPECT_EQ((*children)[1], 202u);
  }
}

TEST(ZxdumpTests, OrphanProcessAfterJobRerootsToSuperroot) {
  zxdump::TaskHolder holder;

  // Inserting a single job snaps root_job() to that job.
  ASSERT_TRUE(InsertBytes(holder, MakeJobArchive(10, {}, {})).is_ok());
  EXPECT_EQ(holder.root_job().koid(), 10u);

  // Inserting an unrelated orphan process must restore root_job() to superroot_.
  ASSERT_TRUE(InsertBytes(holder, MakeProcessCore(20, {})).is_ok());
  EXPECT_EQ(holder.root_job().koid(), ZX_KOID_INVALID);

  auto found_job = holder.root_job().find(10);
  ASSERT_TRUE(found_job.is_ok()) << found_job.error_value();
  EXPECT_EQ(found_job->get().type(), ZX_OBJ_TYPE_JOB);

  auto found_proc = holder.root_job().find(20);
  ASSERT_TRUE(found_proc.is_ok()) << found_proc.error_value();
  EXPECT_EQ(found_proc->get().type(), ZX_OBJ_TYPE_PROCESS);

  auto children = holder.root_job().get_info<ZX_INFO_JOB_CHILDREN>();
  ASSERT_TRUE(children.is_ok()) << children.error_value();
  ASSERT_EQ(children->size(), 1u);
  EXPECT_EQ((*children)[0], 10u);

  auto procs = holder.root_job().get_info<ZX_INFO_JOB_PROCESSES>();
  ASSERT_TRUE(procs.is_ok()) << procs.error_value();
  ASSERT_EQ(procs->size(), 1u);
  EXPECT_EQ((*procs)[0], 20u);
}

TEST(ZxdumpTests, ReadMalformedArchiveBounds) {
  const auto magic = ArchiveMagicBytes();

  // Empty 8-byte archive is valid (regular file).
  {
    zxdump::TaskHolder holder;
    auto res = InsertBytes(holder, magic);
    ASSERT_TRUE(res.is_ok()) << res.error_value();
  }

  // Empty 8-byte archive is valid on a non-seekable pipe.
  {
    zxdump::TaskHolder holder;
    auto res = InsertPipe(holder, magic);
    ASSERT_TRUE(res.is_ok()) << res.error_value();
  }

  // Bounded embedded archive declaring more than kArchiveMagic bytes whose
  // stream hits EOF right after kArchiveMagic must return TruncatedDump.
  {
    std::vector<std::byte> bytes;
    AppendBytes(bytes, magic);
    const zxdump::ar_hdr hdr = MakeArHeader("child.a", magic.size() + 60);
    AppendBytes(bytes, std::as_bytes(std::span{&hdr, 1}));
    AppendBytes(bytes, magic);
    zxdump::TaskHolder holder;
    auto res = InsertPipe(holder, bytes);
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_OUT_OF_RANGE);
  }

  // Bounded embedded archive on a non-seekable pipe that hits EOF after a
  // valid member before reaching its declared size must return TruncatedDump.
  {
    const ArchiveMember inner_members[] = {
        {.name = "ZirconDump.x.txt", .data = {std::byte{'a'}, std::byte{'b'}}},
    };
    const std::vector<std::byte> inner = MakeArchive(inner_members);
    std::vector<std::byte> bytes;
    AppendBytes(bytes, magic);
    const zxdump::ar_hdr hdr = MakeArHeader("child.a", inner.size() + sizeof(zxdump::ar_hdr));
    AppendBytes(bytes, std::as_bytes(std::span{&hdr, 1}));
    AppendBytes(bytes, inner);
    zxdump::TaskHolder holder;
    auto res = InsertPipe(holder, bytes);
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_OUT_OF_RANGE);
  }

  // Small zstd-compressed empty 8-byte archive (< kHeaderProbeSize) succeeds
  // without out-of-bounds subspan access in DumpFile::Zstd::Read.
  {
    // Valid RFC 8878 single-segment zstd frame with an 8-byte raw block
    // containing kArchiveMagic ("!<arch>\n").
    constexpr uint8_t kZstdEmptyArchive[] = {
        0x28, 0xb5, 0x2f, 0xfd,  // Zstandard magic
        0x20,                    // FHD: Single_Segment_flag, 1-byte FCS
        0x08,                    // FCS: 8 bytes
        0x41, 0x00, 0x00,        // Block header: Last=1, Type=Raw(0), Size=8
        '!',  '<',  'a',  'r',  'c', 'h', '>', '\n',
    };
    zxdump::TaskHolder holder;
    auto res = InsertBytes(holder, std::as_bytes(std::span{kZstdEmptyArchive}));
    ASSERT_TRUE(res.is_ok()) << res.error_value();
  }

  // Truncated trailer shorter than sizeof(ar_hdr) returns TruncatedDump instead of asserting.
  {
    std::vector<std::byte> bytes;
    AppendBytes(bytes, magic);
    const std::string remark = "ab";
    const zxdump::ar_hdr hdr = MakeArHeader("ZirconDump.x.txt", remark.size());
    AppendBytes(bytes, std::as_bytes(std::span{&hdr, 1}));
    AppendBytes(bytes, std::as_bytes(std::span{remark.data(), remark.size()}));
    bytes.resize(bytes.size() + 20, std::byte{' '});

    zxdump::TaskHolder holder;
    auto res = InsertBytes(holder, bytes);
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_OUT_OF_RANGE);
  }

  // Odd-sized final member missing its trailing '\n' padding byte returns TruncatedDump.
  {
    std::vector<std::byte> bytes;
    AppendBytes(bytes, magic);
    const zxdump::ar_hdr hdr = MakeArHeader("ZirconDump.x.txt", 1);
    AppendBytes(bytes, std::as_bytes(std::span{&hdr, 1}));
    bytes.push_back(std::byte{'a'});

    zxdump::TaskHolder holder;
    auto res = InsertBytes(holder, bytes);
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_OUT_OF_RANGE);
  }

  // Out-of-bounds long name offset returns CorruptedDump without aborting.
  {
    std::vector<std::byte> bytes;
    AppendBytes(bytes, magic);
    const std::string table = "short/\n";
    const zxdump::ar_hdr table_hdr = MakeArHeader(zxdump::ar_hdr::kNameTableName, table.size());
    AppendBytes(bytes, std::as_bytes(std::span{&table_hdr, 1}));
    AppendBytes(bytes, std::as_bytes(std::span{table.data(), table.size()}));
    bytes.push_back(std::byte{'\n'});
    const zxdump::ar_hdr bad_hdr = MakeArHeader("/99999", 0);
    AppendBytes(bytes, std::as_bytes(std::span{&bad_hdr, 1}));

    zxdump::TaskHolder holder;
    auto res = InsertBytes(holder, bytes);
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_IO_DATA_INTEGRITY);
  }

  // Bare "/" as a non-symbol-table member returns CorruptedDump.
  {
    std::vector<std::byte> bytes;
    AppendBytes(bytes, magic);
    const std::string table = "ZirconDump.a.txt/\n";
    const zxdump::ar_hdr table_hdr = MakeArHeader(zxdump::ar_hdr::kNameTableName, table.size());
    AppendBytes(bytes, std::as_bytes(std::span{&table_hdr, 1}));
    AppendBytes(bytes, std::as_bytes(std::span{table.data(), table.size()}));
    const zxdump::ar_hdr bad_hdr = MakeArHeader("/", 0);
    AppendBytes(bytes, std::as_bytes(std::span{&bad_hdr, 1}));

    zxdump::TaskHolder holder;
    auto res = InsertBytes(holder, bytes);
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_IO_DATA_INTEGRITY);
  }

  // Truncated JSON system note must not read past end in StringViewStream.
  {
    const ArchiveMember members[] = {
        {.name = std::string(zxdump::kSystemNoteName), .data = {std::byte{'{'}}},
    };
    zxdump::TaskHolder holder;
    auto res = InsertBytes(holder, MakeArchive(members));
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    EXPECT_EQ(holder.system_get_page_size(), 0u);
  }
}

TEST(ZxdumpTests, ReadMalformedElfBounds) {
  auto make_ehdr = [](uint16_t phnum) {
    return elfldltl::testing::MakeEhdr<zxdump::Elf>(elfldltl::ElfType::kCore,
                                                    elfldltl::ElfMachine::kX86_64, phnum);
  };

  // Truncated ELF smaller than sizeof(Ehdr).
  {
    const uint32_t magic = zxdump::Elf::Ehdr::kMagic;
    std::vector<std::byte> bytes(16, std::byte{0});
    std::memcpy(bytes.data(), &magic, sizeof(magic));
    zxdump::TaskHolder holder;
    auto res = InsertBytes(holder, bytes);
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_OUT_OF_RANGE);
  }

  // PN_XNUM with shoff past EOF returns TruncatedDump.
  {
    auto ehdr = make_ehdr(zxdump::Elf::Ehdr::kPnXnum);
    ehdr.shoff = 0x10000;
    ehdr.shnum = 1;
    ehdr.shentsize = sizeof(zxdump::Elf::Shdr);
    std::vector<std::byte> bytes;
    AppendBytes(bytes, std::as_bytes(std::span{&ehdr, 1}));
    zxdump::TaskHolder holder;
    auto res = InsertBytes(holder, bytes);
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_OUT_OF_RANGE);
  }

  // phoff + phdrs_size_bytes past EOF (even when both phoff < size and phdrs_size_bytes < size).
  {
    auto ehdr = make_ehdr(1);
    ehdr.phoff = sizeof(ehdr);
    std::vector<std::byte> bytes(sizeof(ehdr) + sizeof(zxdump::Elf::Phdr) - 8, std::byte{0});
    std::memcpy(bytes.data(), &ehdr, sizeof(ehdr));
    zxdump::TaskHolder holder;
    auto res = InsertBytes(holder, bytes);
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_OUT_OF_RANGE);
  }

  // PT_NOTE with p_offset past EOF returns TruncatedDump.
  {
    auto ehdr = make_ehdr(1);
    const zxdump::Elf::Phdr note_phdr = {
        .type = elfldltl::ElfPhdrType::kNote,
        .offset = 0x10000,
        .filesz = 32,
        .align = zxdump::NoteAlign(),
    };
    std::vector<std::byte> bytes;
    AppendBytes(bytes, std::as_bytes(std::span{&ehdr, 1}));
    AppendBytes(bytes, std::as_bytes(std::span{&note_phdr, 1}));
    zxdump::TaskHolder holder;
    auto res = InsertBytes(holder, bytes);
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_OUT_OF_RANGE);
  }

  // 64-byte ELF header over a non-seekable pipe with phoff overlapping the
  // probed header returns TruncatedDump without over-reading ephemeral_buffer_.
  {
    auto ehdr = make_ehdr(1);
    ehdr.phoff = sizeof(ehdr) - 4;
    zxdump::TaskHolder holder;
    auto res = InsertPipe(holder, std::as_bytes(std::span{&ehdr, 1}));
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_OUT_OF_RANGE);
  }

  // 64-byte ELF header with e_phnum == 0 returns CorruptedDump consistently
  // across both regular files (Mmap) and non-seekable pipes (Stdio).
  {
    auto ehdr = make_ehdr(0);
    ehdr.phoff = 0;
    zxdump::TaskHolder file_holder;
    auto file_res = InsertBytes(file_holder, std::as_bytes(std::span{&ehdr, 1}));
    ASSERT_TRUE(file_res.is_error());
    EXPECT_EQ(file_res.error_value().status_, ZX_ERR_IO_DATA_INTEGRITY);

    zxdump::TaskHolder pipe_holder;
    auto pipe_res = InsertPipe(pipe_holder, std::as_bytes(std::span{&ehdr, 1}));
    ASSERT_TRUE(pipe_res.is_error());
    EXPECT_EQ(pipe_res.error_value().status_, ZX_ERR_IO_DATA_INTEGRITY);
  }

  auto expect_bad_load = [](zx_koid_t koid, auto patch_load) {
    auto core = MakeProcessCore(koid, {}, elfldltl::ElfMachine::kX86_64, 4096);
    const size_t load_off = sizeof(zxdump::Elf::Ehdr) + sizeof(zxdump::Elf::Phdr);
    zxdump::Elf::Phdr load_phdr;
    std::memcpy(&load_phdr, core.data() + load_off, sizeof(load_phdr));
    patch_load(load_phdr);
    std::memcpy(core.data() + load_off, &load_phdr, sizeof(load_phdr));
    zxdump::TaskHolder holder;
    auto res = InsertBytes(holder, core);
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value().status_, ZX_ERR_IO_DATA_INTEGRITY);
  };

  // PT_LOAD with non-power-of-two p_align is rejected even on the sole/last PT_LOAD.
  ASSERT_NO_FATAL_FAILURE(expect_bad_load(500, [](zxdump::Elf::Phdr& p) { p.align = 6000; }));

  // PT_LOAD with p_filesz > p_memsz is rejected.
  ASSERT_NO_FATAL_FAILURE(expect_bad_load(501, [](zxdump::Elf::Phdr& p) {
    p.filesz = 8192;
    p.memsz = 4096;
  }));

  // PT_LOAD with vaddr + memsz overflowing uint64_t is rejected.
  ASSERT_NO_FATAL_FAILURE(expect_bad_load(502, [](zxdump::Elf::Phdr& p) {
    p.vaddr = std::numeric_limits<uint64_t>::max() - 0xfff;
    p.memsz = 0x2000;
  }));
}

std::vector<std::byte> MakeCoreFromNotes(std::span<const std::byte> notes) {
  const zxdump::Elf::Ehdr ehdr = elfldltl::testing::MakeEhdr<zxdump::Elf>(
      elfldltl::ElfType::kCore, elfldltl::ElfMachine::kX86_64, 1);
  const zxdump::Elf::Phdr note_phdr = {
      .type = elfldltl::ElfPhdrType::kNote,
      .offset = sizeof(ehdr) + sizeof(zxdump::Elf::Phdr),
      .filesz = notes.size(),
      .align = zxdump::NoteAlign(),
  };
  std::vector<std::byte> core;
  AppendBytes(core, std::as_bytes(std::span{&ehdr, 1}));
  AppendBytes(core, std::as_bytes(std::span{&note_phdr, 1}));
  AppendBytes(core, notes);
  return core;
}

TEST(ZxdumpTests, ReadElfFallbackArchiveDate) {
  constexpr time_t kArchiveDate = 1700000000;
  constexpr time_t kNoteDate = 12345;
  constexpr time_t kZeroNoteDate = 0;

  auto make_dated_core = [](zx_koid_t koid, time_t note_date) {
    std::vector<std::byte> notes;
    const zx_info_handle_basic_t proc_basic = {.koid = koid, .type = ZX_OBJ_TYPE_PROCESS};
    elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kProcessInfoNoteName,
                                               ZX_INFO_HANDLE_BASIC,
                                               std::as_bytes(std::span{&proc_basic, 1}));
    elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kDateNoteName, 0,
                                               std::as_bytes(std::span{&note_date, 1}));
    return MakeCoreFromNotes(notes);
  };

  // Core without a ZirconDumpDate note inherits the archive member's ar_date;
  // cores with an explicit ZirconDumpDate note (including 0 = 1970-01-01)
  // preserve their note date.
  const ArchiveMember members[] = {
      {.name = "core.600", .data = MakeProcessCore(600, {}), .date = kArchiveDate},
      {.name = "core.601", .data = make_dated_core(601, kNoteDate), .date = kArchiveDate},
      {.name = "core.602", .data = make_dated_core(602, kZeroNoteDate), .date = kArchiveDate},
  };

  zxdump::TaskHolder holder;
  auto res = InsertBytes(holder, MakeArchive(members));
  ASSERT_TRUE(res.is_ok()) << res.error_value();

  auto p600 = holder.root_job().find(600);
  ASSERT_TRUE(p600.is_ok()) << p600.error_value();
  EXPECT_EQ(p600->get().date(), kArchiveDate);

  auto p601 = holder.root_job().find(601);
  ASSERT_TRUE(p601.is_ok()) << p601.error_value();
  EXPECT_EQ(p601->get().date(), kNoteDate);

  auto p602 = holder.root_job().find(602);
  ASSERT_TRUE(p602.is_ok()) << p602.error_value();
  EXPECT_EQ(p602->get().date(), kZeroNoteDate);
}

TEST(ZxdumpTests, GetInfoAlignedHandlesEmptyNote) {
  // Querying get_info_aligned on an empty ByteView (including one with a null
  // data pointer, such as an empty superroot KOID list or a zero-length note
  // descriptor) must return early without passing nullptr to std::align.
  {
    zxdump::TaskHolder holder;
    auto children = holder.root_job().get_info<ZX_INFO_JOB_CHILDREN>();
    ASSERT_TRUE(children.is_ok()) << children.error_value();
    EXPECT_TRUE(children->empty());

    auto procs = holder.root_job().get_info<ZX_INFO_JOB_PROCESSES>();
    ASSERT_TRUE(procs.is_ok()) << procs.error_value();
    EXPECT_TRUE(procs->empty());
  }

  // Core dump with an empty ZX_INFO_PROCESS_THREADS note.
  {
    std::vector<std::byte> notes;
    const zx_info_handle_basic_t proc_basic = {.koid = 701, .type = ZX_OBJ_TYPE_PROCESS};
    elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kProcessInfoNoteName,
                                               ZX_INFO_HANDLE_BASIC,
                                               std::as_bytes(std::span{&proc_basic, 1}));
    elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kProcessInfoNoteName,
                                               ZX_INFO_PROCESS_THREADS, {});
    auto core = MakeCoreFromNotes(notes);

    zxdump::TaskHolder holder;
    auto res = InsertBytes(holder, core);
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    auto found = holder.root_job().find(701);
    ASSERT_TRUE(found.is_ok()) << found.error_value();
    ASSERT_EQ(found->get().type(), ZX_OBJ_TYPE_PROCESS);
    auto threads = static_cast<zxdump::Process&>(found->get()).get_info<ZX_INFO_PROCESS_THREADS>();
    ASSERT_TRUE(threads.is_ok()) << threads.error_value();
    EXPECT_TRUE(threads->empty());
  }
}

TEST(ZxdumpTests, GetSystemDataRejectsOutOfRangeNumbers) {
  auto insert_system_json = [](zxdump::TaskHolder& holder, zx_koid_t koid, std::string_view json) {
    std::vector<std::byte> notes;
    const zx_info_handle_basic_t proc_basic = {.koid = koid, .type = ZX_OBJ_TYPE_PROCESS};
    elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kProcessInfoNoteName,
                                               ZX_INFO_HANDLE_BASIC,
                                               std::as_bytes(std::span{&proc_basic, 1}));
    elfldltl::testing::AppendNote<zxdump::Elf>(notes, zxdump::kSystemNoteName, 0,
                                               std::as_bytes(std::span{json.data(), json.size()}));
    return InsertBytes(holder, MakeCoreFromNotes(notes));
  };

  // Out-of-range / negative JSON numbers must return 0 without float-cast UB.
  {
    zxdump::TaskHolder holder;
    auto res = insert_system_json(
        holder, 710,
        R"({"num_cpus":-1,"dcache_line_size":5000000000,"page_size":-4096,"physmem":1e30})");
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    EXPECT_EQ(holder.system_get_num_cpus(), 0u);
    EXPECT_EQ(holder.system_get_dcache_line_size(), 0u);
    EXPECT_EQ(holder.system_get_page_size(), 0u);
    EXPECT_EQ(holder.system_get_physmem(), 0u);
  }

  // Exact 2^64 rounds up from UINT64_MAX in double and must also return 0.
  {
    zxdump::TaskHolder holder;
    auto res = insert_system_json(
        holder, 711,
        R"({"num_cpus":4.0,"dcache_line_size":6.4e1,"page_size":4.096e3,"physmem":18446744073709551616})");
    ASSERT_TRUE(res.is_ok()) << res.error_value();
    EXPECT_EQ(holder.system_get_num_cpus(), 4u);
    EXPECT_EQ(holder.system_get_dcache_line_size(), 64u);
    EXPECT_EQ(holder.system_get_page_size(), 4096u);
    EXPECT_EQ(holder.system_get_physmem(), 0u);
  }
}

}  // namespace
