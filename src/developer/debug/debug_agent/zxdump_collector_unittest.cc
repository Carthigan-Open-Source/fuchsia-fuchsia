// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/zxdump_collector.h"

#include <elf.h>
#include <lib/fdio/spawn.h>
#include <lib/zx/event.h>
#include <lib/zx/job.h>
#include <lib/zx/process.h>
#include <lib/zx/socket.h>
#include <lib/zxdump/elf-search.h>
#include <lib/zxdump/task.h>
#include <sys/mman.h>
#include <unistd.h>
#include <zircon/status.h>
#include <zircon/syscalls/object.h>

#include <array>
#include <cerrno>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <iterator>
#include <string>
#include <string_view>
#include <thread>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <zstd/zstd.h>

#include "src/developer/debug/debug_agent/zircon_utils.h"
#include "src/developer/debug/debug_agent/zxdump_suspender.h"
#include "src/lib/fsl/socket/strings.h"

namespace debug_agent {

namespace {

constexpr const char* kChildPath = "/pkg/bin/zxdump_test_child";
constexpr uint64_t kMagic = 0x12345678DEADBEEFull;

// Decompresses a zstd stream into a memfd and returns a rewound fd.
fbl::unique_fd WriteToTempFile(std::string_view compressed) {
  fbl::unique_fd fd(memfd_create("zxdump_test", 0));
  if (!fd) {
    ADD_FAILURE() << "memfd_create failed: " << strerror(errno);
    return {};
  }

  ZSTD_DCtx* dctx = ZSTD_createDCtx();
  std::vector<uint8_t> out_buf(64zu * 1024);
  ZSTD_inBuffer input = {.src = compressed.data(), .size = compressed.size(), .pos = 0};
  size_t last_ret = 1;
  while (input.pos < input.size) {
    ZSTD_outBuffer output = {.dst = out_buf.data(), .size = out_buf.size(), .pos = 0};
    do {
      output.pos = 0;
      last_ret = ZSTD_decompressStream(dctx, &output, &input);
      if (ZSTD_isError(last_ret)) {
        ADD_FAILURE() << "ZSTD_decompressStream: " << ZSTD_getErrorName(last_ret);
        ZSTD_freeDCtx(dctx);
        return {};
      }
      if (output.pos > 0) {
        EXPECT_EQ(static_cast<ssize_t>(output.pos), write(fd.get(), out_buf.data(), output.pos));
      }
    } while (last_ret > 0 && output.pos == output.size);
  }
  ZSTD_freeDCtx(dctx);
  EXPECT_EQ(0u, last_ret) << "zstd stream ended with an incomplete frame";
  lseek(fd.get(), 0, SEEK_SET);
  return fd;
}

bool ParseHexLine(std::string_view line, std::string_view prefix, uint64_t* out) {
  if (!line.starts_with(prefix)) {
    return false;
  }
  const char* start = line.data() + prefix.size();
  char* end = nullptr;
  uint64_t value = std::strtoull(start, &end, 16);
  if (end == start) {
    return false;
  }
  *out = value;
  return true;
}

// Spawns /pkg/bin/zxdump_test_child inside |parent_job| and waits for its ready lines on stdout.
struct ScopedTestChild {
  zx::process process;
  zx_koid_t koid = ZX_KOID_INVALID;
  uint64_t magic_addr = 0;
  uint64_t readonly_addr = 0;
  uint64_t unpopulated_addr = 0;
  fbl::unique_fd stdin_write;
  FILE* stdout_fp = nullptr;

  bool Start(const zx::job& parent_job) {
    int in_pipe[2] = {-1, -1};
    int out_pipe[2] = {-1, -1};
    if (pipe(in_pipe) != 0) {
      return false;
    }
    if (pipe(out_pipe) != 0) {
      close(in_pipe[0]);
      close(in_pipe[1]);
      return false;
    }
    stdin_write.reset(in_pipe[1]);
    fbl::unique_fd read_pipe(out_pipe[0]);

    fdio_spawn_action_t actions[] = {
        {
            .action = FDIO_SPAWN_ACTION_TRANSFER_FD,
            .fd = {.local_fd = in_pipe[0], .target_fd = STDIN_FILENO},
        },
        {
            .action = FDIO_SPAWN_ACTION_TRANSFER_FD,
            .fd = {.local_fd = out_pipe[1], .target_fd = STDOUT_FILENO},
        },
        {
            .action = FDIO_SPAWN_ACTION_CLONE_FD,
            .fd = {.local_fd = STDERR_FILENO, .target_fd = STDERR_FILENO},
        },
    };
    const char* argv[] = {kChildPath, nullptr};
    char err_msg[FDIO_SPAWN_ERR_MSG_MAX_LENGTH] = "";
    if (fdio_spawn_etc(parent_job.get(), FDIO_SPAWN_CLONE_ALL & ~FDIO_SPAWN_CLONE_STDIO, kChildPath,
                       argv, nullptr, std::size(actions), actions, process.reset_and_get_address(),
                       err_msg) != ZX_OK) {
      return false;
    }

    zx_info_handle_basic_t basic = {};
    if (process.get_info(ZX_INFO_HANDLE_BASIC, &basic, sizeof(basic), nullptr, nullptr) != ZX_OK) {
      return false;
    }
    koid = basic.koid;

    stdout_fp = fdopen(read_pipe.release(), "r");
    if (!stdout_fp) {
      return false;
    }
    char line[256];
    bool ready = false;
    while (fgets(line, sizeof(line), stdout_fp)) {
      std::string_view sv(line);
      if (ParseHexLine(sv, "zxdump_test_child: readonly_addr=", &readonly_addr)) {
        continue;
      }
      if (ParseHexLine(sv, "zxdump_test_child: unpopulated_addr=", &unpopulated_addr)) {
        continue;
      }
      if (ParseHexLine(sv, "zxdump_test_child: magic_addr=", &magic_addr)) {
        ready = true;
        break;
      }
    }
    return ready;
  }

  // Writes a byte to the child's stdin and waits for it to echo back on stdout, proving the
  // child is actively running after a dump completes.
  bool Ping() const {
    if (!stdin_write || !stdout_fp) {
      return false;
    }
    const char req = 'p';
    if (write(stdin_write.get(), &req, 1) != 1) {
      return false;
    }
    return fgetc(stdout_fp) == req;
  }

  ~ScopedTestChild() {
    stdin_write.reset();
    if (stdout_fp) {
      fclose(stdout_fp);
    }
    if (process.is_valid()) {
      process.kill();
    }
  }
};

}  // namespace

TEST(ZxdumpCollector, RejectsInvalidAndUnsupportedHandles) {
  zx::socket local, remote;
  ASSERT_EQ(ZX_OK, zx::socket::create(0, &local, &remote));
  EXPECT_EQ(ZX_ERR_BAD_HANDLE, StreamZxdump(zx::handle(), std::move(remote)));

  zx::process self;
  ASSERT_EQ(ZX_OK, zx::process::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &self));
  EXPECT_EQ(ZX_ERR_BAD_HANDLE, StreamZxdump(zx::handle(self.release()), zx::socket()));

  ASSERT_EQ(ZX_OK, zx::socket::create(0, &local, &remote));
  zx::event event;
  ASSERT_EQ(ZX_OK, zx::event::create(0, &event));
  EXPECT_EQ(ZX_ERR_WRONG_TYPE, StreamZxdump(zx::handle(event.release()), std::move(remote)));

  ASSERT_EQ(ZX_OK, zx::socket::create(0, &local, &remote));
  ASSERT_EQ(ZX_OK, zx::process::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &self));
  EXPECT_EQ(ZX_ERR_NOT_SUPPORTED, StreamZxdump(zx::handle(self.release()), std::move(remote)));
}

TEST(ZxdumpCollector, DumpsSingleProcess) {
  zx::job child_job;
  ASSERT_EQ(ZX_OK, zx::job::create(*zx::job::default_job(), 0, &child_job));

  ScopedTestChild target;
  ASSERT_TRUE(target.Start(child_job));
  ASSERT_NE(0u, target.readonly_addr);
  ASSERT_NE(0u, target.unpopulated_addr);

  zx::process dup;
  ASSERT_EQ(ZX_OK, target.process.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup));

  zx::socket local, remote;
  ASSERT_EQ(ZX_OK, zx::socket::create(0, &local, &remote));
  // Match the exact rights enforced by fuchsia.debugger/DebugAgent.Dump.
  ASSERT_EQ(ZX_OK, remote.replace(ZX_RIGHT_WRITE | ZX_RIGHT_WAIT | ZX_RIGHT_INSPECT, &remote));

  std::string compressed;
  bool read_ok = false;
  std::thread reader([&compressed, &read_ok, local = std::move(local)] mutable {
    read_ok = fsl::BlockingCopyToString(std::move(local), &compressed);
  });

  EXPECT_EQ(ZX_OK, StreamZxdump(zx::handle(dup.release()), std::move(remote)));
  reader.join();
  ASSERT_TRUE(read_ok);
  ASSERT_FALSE(compressed.empty());

  // Child must have resumed after StreamZxdump returned.
  EXPECT_TRUE(target.Ping());

  fbl::unique_fd fd = WriteToTempFile(compressed);
  ASSERT_TRUE(fd);

  zxdump::TaskHolder holder;
  ASSERT_TRUE(holder.Insert(std::move(fd)).is_ok());
  auto procs = holder.root_job().processes();
  ASSERT_TRUE(procs.is_ok());
  auto found = procs->get().find(target.koid);
  ASSERT_NE(found, procs->get().end());
  zxdump::Process& dumped = found->second;

  // Writable memory is preserved.
  auto magic = dumped.read_memory<uint64_t>(target.magic_addr);
  ASSERT_TRUE(magic.is_ok());
  EXPECT_EQ(kMagic, *magic);

  // Threads are collected.
  auto threads = dumped.threads();
  ASSERT_TRUE(threads.is_ok());
  EXPECT_FALSE(threads->get().empty());

  // Non-ELF read-only and unpopulated writable mappings are pruned (p_filesz == 0 -> NO_MEMORY).
  auto ro = dumped.read_memory<uint64_t>(target.readonly_addr);
  ASSERT_TRUE(ro.is_error());
  EXPECT_EQ(ZX_ERR_NO_MEMORY, ro.error_value().status_);

  auto unpop = dumped.read_memory<uint64_t>(target.unpopulated_addr);
  ASSERT_TRUE(unpop.is_error());
  EXPECT_EQ(ZX_ERR_NO_MEMORY, unpop.error_value().status_);

  // Leading pages of read-only ELF mappings preserve their GNU build-ID note.
  auto maps = dumped.get_info<ZX_INFO_PROCESS_MAPS>();
  ASSERT_TRUE(maps.is_ok());
  bool found_build_id = false;
  for (const zx_info_maps_t& mapping : *maps) {
    if (!zxdump::IsLikelyElfMapping(mapping)) {
      continue;
    }
    // TODO(https://fxbug.dev/591014760): Remove this precheck once zxdump::DetectElf handles
    // empty buffers returned for elided (p_filesz == 0) segments.
    auto hdr = dumped.read_memory<std::array<char, SELFMAG>>(mapping.base);
    if (hdr.is_error() ||
        std::string_view(hdr->data(), hdr->size()) != std::string_view(ELFMAG, SELFMAG)) {
      continue;
    }
    auto phdrs = zxdump::DetectElf(dumped, mapping);
    if (phdrs.is_error() || phdrs->empty()) {
      continue;
    }
    auto identity = zxdump::DetectElfIdentity(dumped, mapping, *phdrs);
    if (identity.is_ok() && identity->build_id.size > 0) {
      found_build_id = true;
      break;
    }
  }
  EXPECT_TRUE(found_build_id);
}

TEST(ZxdumpCollector, DumpsJobInSinglePass) {
  zx::job root_job;
  ASSERT_EQ(ZX_OK, zx::job::create(*zx::job::default_job(), 0, &root_job));

  ScopedTestChild proc1;
  ScopedTestChild proc2;
  ASSERT_TRUE(proc1.Start(root_job));
  ASSERT_TRUE(proc2.Start(root_job));

  zx::job dup_job;
  ASSERT_EQ(ZX_OK, root_job.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup_job));

  zx::socket local, remote;
  ASSERT_EQ(ZX_OK, zx::socket::create(0, &local, &remote));
  ASSERT_EQ(ZX_OK, remote.replace(ZX_RIGHT_WRITE | ZX_RIGHT_WAIT | ZX_RIGHT_INSPECT, &remote));

  std::string compressed;
  bool read_ok = false;
  std::thread reader([&compressed, &read_ok, local = std::move(local)] mutable {
    read_ok = fsl::BlockingCopyToString(std::move(local), &compressed);
  });

  EXPECT_EQ(ZX_OK, StreamZxdump(zx::handle(dup_job.release()), std::move(remote)));
  reader.join();
  ASSERT_TRUE(read_ok);
  ASSERT_FALSE(compressed.empty());

  // Both children must have resumed after StreamZxdump returned.
  EXPECT_TRUE(proc1.Ping());
  EXPECT_TRUE(proc2.Ping());

  fbl::unique_fd fd = WriteToTempFile(compressed);
  ASSERT_TRUE(fd);

  zxdump::TaskHolder holder;
  ASSERT_TRUE(holder.Insert(std::move(fd)).is_ok());

  auto procs = holder.root_job().processes();
  ASSERT_TRUE(procs.is_ok());
  auto it1 = procs->get().find(proc1.koid);
  auto it2 = procs->get().find(proc2.koid);
  ASSERT_NE(it1, procs->get().end());
  ASSERT_NE(it2, procs->get().end());
  zxdump::Process* dumped1 = &it1->second;
  zxdump::Process* dumped2 = &it2->second;

  auto read1 = dumped1->read_memory<uint64_t>(proc1.magic_addr);
  auto read2 = dumped2->read_memory<uint64_t>(proc2.magic_addr);
  ASSERT_TRUE(read1.is_ok());
  ASSERT_TRUE(read2.is_ok());
  EXPECT_EQ(kMagic, *read1);
  EXPECT_EQ(kMagic, *read2);

  auto threads1 = dumped1->threads();
  auto threads2 = dumped2->threads();
  ASSERT_TRUE(threads1.is_ok());
  ASSERT_TRUE(threads2.is_ok());
  EXPECT_FALSE(threads1->get().empty());
  EXPECT_FALSE(threads2->get().empty());
}

TEST(ZxdumpCollector, SuspendsAndResumesJobProcesses) {
  zx::job child_job;
  ASSERT_EQ(ZX_OK, zx::job::create(*zx::job::default_job(), 0, &child_job));

  ScopedTestChild proc1;
  ScopedTestChild proc2;
  ASSERT_TRUE(proc1.Start(child_job));
  ASSERT_TRUE(proc2.Start(child_job));

  {
    auto suspended = ZxdumpSuspender::SuspendJob(child_job);
    ASSERT_TRUE(suspended.is_ok()) << zx_status_get_string(suspended.status_value());
    ASSERT_EQ(2u, suspended->processes().size());
    for (const SuspendedProcess& proc : suspended->processes()) {
      EXPECT_EQ(AspaceKind::kNormal, proc.layout.kind);
      const zx_koid_t koid = zircon::KoidForObject(proc.handle);
      EXPECT_TRUE(koid == proc1.koid || koid == proc2.koid);
    }
  }

  // Both processes resume when ZxdumpSuspender leaves scope.
  EXPECT_TRUE(proc1.Ping());
  EXPECT_TRUE(proc2.Ping());
}

namespace {

// The shared address space starts above every restricted address space.
constexpr uint64_t kTestUserBase = 0x200000;
constexpr uint64_t kTestSharedBase = 0x400000000000;
constexpr uint64_t kTestSharedSize = 0x100000000;

zx_info_maps_t MakeMapsEntry(zx_info_maps_type_t type, uint64_t base, uint64_t size) {
  zx_info_maps_t entry = {};
  entry.type = type;
  entry.base = base;
  entry.size = size;
  return entry;
}

zx_info_maps_t WritableMapping(uint64_t base, uint64_t populated_bytes,
                               uint64_t committed_private_bytes) {
  zx_info_maps_t mapping = MakeMapsEntry(ZX_INFO_MAPS_TYPE_MAPPING, base, 0x4000);
  mapping.u.mapping.mmu_flags = ZX_VM_PERM_READ | ZX_VM_PERM_WRITE;
  mapping.u.mapping.populated_bytes = populated_bytes;
  mapping.u.mapping.committed_private_bytes = committed_private_bytes;
  return mapping;
}

zx_info_vmo_t VmoWithFlags(uint32_t flags, uint32_t cache_policy = ZX_CACHE_POLICY_CACHED) {
  zx_info_vmo_t vmo = {};
  vmo.flags = flags;
  vmo.cache_policy = cache_policy;
  return vmo;
}

}  // namespace

TEST(ZxdumpCollector, ClassifiesNormalProcess) {
  // This is also the layout of a Starnix ShadowProcess helper.
  const zx_info_maps_t maps[] = {
      MakeMapsEntry(ZX_INFO_MAPS_TYPE_ASPACE, kTestUserBase, kTestSharedBase - kTestUserBase),
      MakeMapsEntry(ZX_INFO_MAPS_TYPE_VMAR, kTestUserBase, 0x1000),
      MakeMapsEntry(ZX_INFO_MAPS_TYPE_MAPPING, kTestUserBase, 0x1000),
  };
  EXPECT_EQ(AspaceLayout{}, ClassifyAspaces(maps));
  EXPECT_EQ(AspaceLayout{}, ClassifyAspaces({}));
}

TEST(ZxdumpCollector, ClassifiesSharedOwner) {
  const zx_info_maps_t maps[] = {
      MakeMapsEntry(ZX_INFO_MAPS_TYPE_ASPACE, kTestSharedBase, kTestSharedSize),
      MakeMapsEntry(ZX_INFO_MAPS_TYPE_VMAR, kTestSharedBase, 0x1000),
      MakeMapsEntry(ZX_INFO_MAPS_TYPE_MAPPING, kTestSharedBase, 0x1000),
  };
  const AspaceLayout expected = {
      .kind = AspaceKind::kSharedOwner,
      .shared_base = kTestSharedBase,
      .shared_size = kTestSharedSize,
  };
  EXPECT_EQ(expected, ClassifyAspaces(maps));
}

TEST(ZxdumpCollector, ClassifiesSharedChild) {
  const zx_info_maps_t maps[] = {
      MakeMapsEntry(ZX_INFO_MAPS_TYPE_ASPACE, kTestUserBase, kTestSharedBase - kTestUserBase),
      MakeMapsEntry(ZX_INFO_MAPS_TYPE_MAPPING, kTestUserBase, 0x1000),
      MakeMapsEntry(ZX_INFO_MAPS_TYPE_ASPACE, kTestSharedBase, kTestSharedSize),
      MakeMapsEntry(ZX_INFO_MAPS_TYPE_MAPPING, kTestSharedBase, 0x1000),
  };
  const AspaceLayout expected = {
      .kind = AspaceKind::kSharedChild,
      .shared_base = kTestSharedBase,
      .shared_size = kTestSharedSize,
  };
  EXPECT_EQ(expected, ClassifyAspaces(maps));
}

TEST(ZxdumpCollector, DumpsPopulatedWritableMappings) {
  const AspaceLayout normal;
  const zx_info_vmo_t anonymous = VmoWithFlags(ZX_INFO_VMO_TYPE_PAGED);
  const zx_info_vmo_t physical = VmoWithFlags(ZX_INFO_VMO_TYPE_PHYSICAL);
  const zx_info_vmo_t uncached =
      VmoWithFlags(ZX_INFO_VMO_TYPE_PAGED, ZX_CACHE_POLICY_UNCACHED_DEVICE);

  EXPECT_TRUE(
      ShouldDumpWritableMapping(WritableMapping(kTestUserBase, 0x1000, 0x1000), anonymous, normal));
  // A mapping without populated pages has nothing to dump.
  EXPECT_FALSE(ShouldDumpWritableMapping(WritableMapping(kTestUserBase, 0, 0), anonymous, normal));
  // Physical and non-cached VMOs are skipped to avoid reading device memory.
  EXPECT_FALSE(
      ShouldDumpWritableMapping(WritableMapping(kTestUserBase, 0x1000, 0x1000), physical, normal));
  EXPECT_FALSE(
      ShouldDumpWritableMapping(WritableMapping(kTestUserBase, 0x1000, 0x1000), uncached, normal));
}

TEST(ZxdumpCollector, DumpsModifiedPagerBackedClones) {
  const AspaceLayout normal;
  const zx_info_vmo_t pager_clone =
      VmoWithFlags(ZX_INFO_VMO_TYPE_PAGED | ZX_INFO_VMO_PAGER_BACKED | ZX_INFO_VMO_IS_COW_CLONE);
  const zx_info_vmo_t pager_file = VmoWithFlags(ZX_INFO_VMO_TYPE_PAGED | ZX_INFO_VMO_PAGER_BACKED);

  // Modified pages that are private to this clone.
  EXPECT_TRUE(ShouldDumpWritableMapping(WritableMapping(kTestUserBase, 0x2000, 0x2000), pager_clone,
                                        normal));
  // Modified pages that a fork relative still shares. They are populated but not private.
  EXPECT_TRUE(
      ShouldDumpWritableMapping(WritableMapping(kTestUserBase, 0x2000, 0), pager_clone, normal));
  // A clone without modified pages holds only file contents.
  EXPECT_FALSE(
      ShouldDumpWritableMapping(WritableMapping(kTestUserBase, 0, 0), pager_clone, normal));
  // A mapping of the file VMO itself holds file contents, also when it is populated.
  EXPECT_FALSE(ShouldDumpWritableMapping(WritableMapping(kTestUserBase, 0x2000, 0x2000), pager_file,
                                         normal));
}

TEST(ZxdumpCollector, SharedChildLeavesOutSharedAddressSpace) {
  const AspaceLayout child = {
      .kind = AspaceKind::kSharedChild,
      .shared_base = kTestSharedBase,
      .shared_size = kTestSharedSize,
  };
  const AspaceLayout owner = {
      .kind = AspaceKind::kSharedOwner,
      .shared_base = kTestSharedBase,
      .shared_size = kTestSharedSize,
  };
  const zx_info_maps_t restricted = MakeMapsEntry(ZX_INFO_MAPS_TYPE_MAPPING, kTestUserBase, 0x4000);
  const zx_info_maps_t shared_first =
      MakeMapsEntry(ZX_INFO_MAPS_TYPE_MAPPING, kTestSharedBase, 0x4000);
  const zx_info_maps_t shared_last =
      MakeMapsEntry(ZX_INFO_MAPS_TYPE_MAPPING, kTestSharedBase + kTestSharedSize - 0x4000, 0x4000);
  const zx_info_maps_t after_shared =
      MakeMapsEntry(ZX_INFO_MAPS_TYPE_MAPPING, kTestSharedBase + kTestSharedSize, 0x4000);

  // A child identifies mappings inside the shared address space so they can be left out.
  EXPECT_FALSE(IsSharedChildMapping(restricted, child));
  EXPECT_TRUE(IsSharedChildMapping(shared_first, child));
  EXPECT_TRUE(IsSharedChildMapping(shared_last, child));
  EXPECT_FALSE(IsSharedChildMapping(after_shared, child));

  // The owner always keeps the shared address space.
  EXPECT_FALSE(IsSharedChildMapping(shared_first, owner));
}

TEST(ZxdumpCollector, FindsSharedOwner) {
  const AspaceLayout normal;
  const AspaceLayout owner = {.kind = AspaceKind::kSharedOwner};
  const AspaceLayout child = {.kind = AspaceKind::kSharedChild};

  // A job without a shared address space has no owner.
  const AspaceLayout only_normal[] = {normal, normal};
  auto result = FindSharedOwner(only_normal);
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(std::nullopt, *result);

  // The owner is found wherever it is in the list.
  const AspaceLayout owner_last[] = {normal, child, child, owner};
  result = FindSharedOwner(owner_last);
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(std::optional<size_t>(3), *result);

  // A child without the owner fails the dump.
  const AspaceLayout no_owner[] = {normal, child};
  result = FindSharedOwner(no_owner);
  ASSERT_TRUE(result.is_error());
  EXPECT_EQ(ZX_ERR_NOT_FOUND, result.status_value());
}

TEST(ZxdumpCollector, PeerClosedSocketReturnsPeerClosed) {
  zx::job child_job;
  ASSERT_EQ(ZX_OK, zx::job::create(*zx::job::default_job(), 0, &child_job));

  ScopedTestChild target;
  ASSERT_TRUE(target.Start(child_job));

  zx::process dup;
  ASSERT_EQ(ZX_OK, target.process.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup));

  zx::socket local, remote;
  ASSERT_EQ(ZX_OK, zx::socket::create(0, &local, &remote));
  local.reset();

  EXPECT_EQ(ZX_ERR_PEER_CLOSED, StreamZxdump(zx::handle(dup.release()), std::move(remote)));
}

}  // namespace debug_agent
