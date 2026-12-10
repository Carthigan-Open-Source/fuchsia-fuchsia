// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "third_party/android/platform/bionic/libc/kernel/uapi/linux/bpf.h"

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/mman.h>
#include <syscall.h>

#include <string>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

constexpr char kContextLackingLockPermission[] = "test_u:test_r:test_bpf_map_read_write_t:s0";

int bpf(int cmd, union bpf_attr* attr) { return (int)syscall(__NR_bpf, cmd, attr, sizeof(*attr)); }

std::string MakeLabel(const std::string& short_domain) {
  return "test_u:test_r:test_bpf_map_" + short_domain + "_t:s0";
}

std::string ProtToString(int prot) {
  switch (prot) {
    case PROT_NONE:
      return "NONE";
    case PROT_READ:
      return "RO";
    case PROT_WRITE:
      return "WO";
    case PROT_READ | PROT_WRITE:
      return "RW";
    default:
      abort();
  }
}

std::string MakePinLabel(const std::string& short_domain) {
  return "test_u:test_r:test_bpf_pin_" + short_domain + "_t:s0";
}

std::string BpfFlagsToString(uint32_t flags) {
  switch (flags) {
    case BPF_F_RDONLY:
      return "RO";
    case BPF_F_WRONLY:
      return "WO";
    case 0:
      return "RW";
    default:
      abort();
  }
}

int BpfGetMapId(const int fd) {
  struct bpf_map_info info = {};
  union bpf_attr attr;
  memset(&attr, 0, sizeof(attr));
  attr.info.bpf_fd = static_cast<uint32_t>(fd);
  attr.info.info_len = sizeof(info);
  attr.info.info = reinterpret_cast<uint64_t>(&info);
  int rv = bpf(BPF_OBJ_GET_INFO_BY_FD, &attr);
  if (rv) {
    return rv;
  }
  if (attr.info.info_len < offsetof(bpf_map_info, id) + sizeof(info.id)) {
    errno = EOPNOTSUPP;
    return -1;
  }
  return info.id;
}

fbl::unique_fd CreateArrayMap(uint32_t extra_flags = 0) {
  bpf_attr attr;
  memset(&attr, 0, sizeof(attr));
  attr.map_type = BPF_MAP_TYPE_ARRAY;
  attr.key_size = sizeof(int);
  attr.value_size = static_cast<uint32_t>(getpagesize());
  attr.max_entries = 1;
  attr.map_flags = BPF_F_MMAPABLE | extra_flags;

  return fbl::unique_fd(bpf(BPF_MAP_CREATE, &attr));
}

#define BPF_MOV_IMM(reg, value)                                                    \
  bpf_insn {                                                                       \
    .code = BPF_ALU64 | BPF_MOV | BPF_IMM, .dst_reg = reg, .src_reg = 0, .off = 0, \
    .imm = static_cast<int32_t>(value),                                            \
  }
#define BPF_RETURN() \
  bpf_insn { .code = BPF_JMP | BPF_EXIT, .dst_reg = 0, .src_reg = 0, .off = 0, .imm = 0, }

fbl::unique_fd LoadProgram() {
  bpf_insn program[] = {
      // r0 <- 1
      BPF_MOV_IMM(0, 1),
      // exit
      BPF_RETURN(),
  };

  char buffer[4096] = {};
  union bpf_attr attr;
  memset(&attr, 0, sizeof(attr));

  attr.prog_type = BPF_PROG_TYPE_SOCKET_FILTER;
  attr.expected_attach_type = 0;
  attr.insns = reinterpret_cast<uint64_t>(program);
  attr.insn_cnt = static_cast<uint32_t>(sizeof(program) / sizeof(program[0]));
  attr.license = reinterpret_cast<uint64_t>("N/A");
  attr.log_buf = reinterpret_cast<uint64_t>(buffer);
  attr.log_size = sizeof(buffer);
  attr.log_level = 1;

  return fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr));
}

struct BpfMapTestParam {
  const char* short_domain;
  int map_flags;
  bool should_succeed;

  BpfMapTestParam(const char* short_domain, int map_flags, bool should_succeed)
      : short_domain(short_domain), map_flags(map_flags), should_succeed(should_succeed) {}
};

struct BpfMapCreateTestParam {
  const char* short_domain;
  bool should_succeed;

  BpfMapCreateTestParam(const char* short_domain, bool should_succeed)
      : short_domain(short_domain), should_succeed(should_succeed) {}
};

class BpfMapCreateTest : public ::testing::TestWithParam<BpfMapCreateTestParam> {};

TEST_P(BpfMapCreateTest, Create) {
  auto [short_domain, should_succeed] = GetParam();
  auto enforce = ScopedEnforcement::SetEnforcing();

  std::string label = MakeLabel(short_domain);

  ASSERT_TRUE(RunSubprocessAs(label.c_str(), [&] {
    fbl::unique_fd fd = CreateArrayMap();
    EXPECT_THAT(fd.get(), SyscallSucceedsOrFailsWithErrno(should_succeed, EACCES));
  }));
}

INSTANTIATE_TEST_SUITE_P(BpfMapCreateTestSuite, BpfMapCreateTest,
                         ::testing::Values(BpfMapCreateTestParam("create", true),
                                           BpfMapCreateTestParam("none", false)),
                         [](const ::testing::TestParamInfo<BpfMapCreateTestParam>& info) {
                           return std::string(info.param.short_domain);
                         });

struct BpfProgLoadTestParam {
  const char* test_name;
  const char* label;
  bool should_succeed;

  BpfProgLoadTestParam(const char* test_name, const char* label, bool should_succeed)
      : test_name(test_name), label(label), should_succeed(should_succeed) {}
};

class BpfProgLoadTest : public ::testing::TestWithParam<BpfProgLoadTestParam> {};

TEST_P(BpfProgLoadTest, Load) {
  auto [test_name, label, should_succeed] = GetParam();
  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(label, [&] {
    fbl::unique_fd fd = LoadProgram();
    EXPECT_THAT(fd.get(), SyscallSucceedsOrFailsWithErrno(should_succeed, EACCES));
  }));
}

INSTANTIATE_TEST_SUITE_P(
    BpfProgLoadTestSuite, BpfProgLoadTest,
    ::testing::Values(BpfProgLoadTestParam("load", "test_u:test_r:test_bpf_prog_load_t:s0", true),
                      BpfProgLoadTestParam("no_prog_load",
                                           "test_u:test_r:test_bpf_no_prog_load_t:s0", false)),
    [](const ::testing::TestParamInfo<BpfProgLoadTestParam>& info) {
      return std::string(info.param.test_name);
    });

fbl::unique_fd CreateLruHashMap() {
  bpf_attr attr;
  memset(&attr, 0, sizeof(attr));
  attr.map_type = BPF_MAP_TYPE_LRU_HASH;
  attr.key_size = sizeof(int);
  attr.value_size = sizeof(int);
  attr.max_entries = 10;

  return fbl::unique_fd(bpf(BPF_MAP_CREATE, &attr));
}

struct BpfCapabilityAuditTestParam {
  const char* test_name;
  const char* label;
  bool should_succeed;

  BpfCapabilityAuditTestParam(const char* test_name, const char* label, bool should_succeed)
      : test_name(test_name), label(label), should_succeed(should_succeed) {}
};

class BpfCapabilityAuditTest : public ::testing::TestWithParam<BpfCapabilityAuditTestParam> {};

TEST_P(BpfCapabilityAuditTest, MapCreate) {
  auto [test_name, label, should_succeed] = GetParam();
  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(label, [&] {
    fbl::unique_fd fd = CreateLruHashMap();
    EXPECT_THAT(fd.get(), SyscallSucceedsOrFailsWithErrno(should_succeed, EPERM));
  }));
}

TEST_P(BpfCapabilityAuditTest, ProgLoadAboveMaxInsns) {
  auto [test_name, label, should_succeed] = GetParam();
  constexpr char kUnprivBpfDisabledPath[] = "/proc/sys/kernel/unprivileged_bpf_disabled";
  auto unpriv_bpf = test_helper::ScopedSysctl::Create(kUnprivBpfDisabledPath, "0");
  ASSERT_THAT(unpriv_bpf, SyscallResultIsOk());
  auto enforce = ScopedEnforcement::SetEnforcing();

  ASSERT_TRUE(RunSubprocessAs(label, [&] {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.prog_type = BPF_PROG_TYPE_SOCKET_FILTER;
    attr.insns = 0;
    attr.insn_cnt = BPF_MAXINSNS + 1;
    attr.license = reinterpret_cast<uint64_t>("N/A");

    // Passing a null `insns` pointer makes privileged callers fail with `EFAULT` on instruction
    // copy before reaching verifier `CAP_PERFMON` checks, while unprivileged callers fail early
    // with `E2BIG` from the capability check alone.
    fbl::unique_fd fd(bpf(BPF_PROG_LOAD, &attr));
    EXPECT_THAT(fd.get(), SyscallFailsWithErrno(should_succeed ? EFAULT : E2BIG));
  }));
}

INSTANTIATE_TEST_SUITE_P(
    BpfCapabilityAuditTestSuite, BpfCapabilityAuditTest,
    ::testing::Values(
        BpfCapabilityAuditTestParam("bpf_only", "test_u:test_r:test_bpf_cap_bpf_only_t:s0", true),
        BpfCapabilityAuditTestParam("sys_admin_only",
                                    "test_u:test_r:test_bpf_cap_sys_admin_only_t:s0", true),
        BpfCapabilityAuditTestParam("both", "test_u:test_r:test_bpf_cap_both_t:s0", true),
        BpfCapabilityAuditTestParam("neither", "test_u:test_r:test_bpf_cap_neither_t:s0", false)),
    [](const ::testing::TestParamInfo<BpfCapabilityAuditTestParam>& info) {
      return std::string(info.param.test_name);
    });

class BpfMapTest : public ::testing::TestWithParam<BpfMapTestParam> {};

TEST_P(BpfMapTest, Map) {
  auto [short_domain, map_flags, should_succeed] = GetParam();
  auto enforce = ScopedEnforcement::SetEnforcing();
  // Create a mappable array map.
  fbl::unique_fd mappable_map_fd = CreateArrayMap();
  ASSERT_TRUE(mappable_map_fd.is_valid()) << strerror(errno);

  std::string label = MakeLabel(short_domain);

  ASSERT_TRUE(RunSubprocessAs(label.c_str(), [&] {
    auto mapping = test_helper::ScopedMMap::MMap(nullptr, getpagesize(), map_flags, MAP_SHARED,
                                                 mappable_map_fd.get(), 0);
    if (should_succeed) {
      EXPECT_THAT(mapping, SyscallResultIsOk());
    } else {
      EXPECT_THAT(mapping, SyscallResultIsErrno(EACCES));
    }
  }));
}

INSTANTIATE_TEST_SUITE_P(BpfMapTestSuite, BpfMapTest,
                         ::testing::Values(BpfMapTestParam("none", PROT_NONE, false),
                                           BpfMapTestParam("none", PROT_READ, false),
                                           BpfMapTestParam("none", PROT_WRITE, false),
                                           BpfMapTestParam("none", PROT_READ | PROT_WRITE, false),
                                           BpfMapTestParam("read", PROT_NONE, false),
                                           BpfMapTestParam("read", PROT_READ, false),
                                           BpfMapTestParam("read", PROT_WRITE, false),
                                           BpfMapTestParam("read", PROT_READ | PROT_WRITE, false),
                                           BpfMapTestParam("write", PROT_NONE, false),
                                           BpfMapTestParam("write", PROT_READ, false),
                                           BpfMapTestParam("write", PROT_WRITE, false),
                                           BpfMapTestParam("write", PROT_READ | PROT_WRITE, false),
                                           BpfMapTestParam("read_write", PROT_NONE, true),
                                           BpfMapTestParam("read_write", PROT_READ, true),
                                           BpfMapTestParam("read_write", PROT_WRITE, true),
                                           BpfMapTestParam("read_write", PROT_READ | PROT_WRITE,
                                                           true)),
                         [](const ::testing::TestParamInfo<BpfMapTestParam>& info) {
                           return std::string(info.param.short_domain) + "_" +
                                  ProtToString(info.param.map_flags);
                         });

TEST(BpfMapReadOnlyFdTest, ReadOnlyMmapOnlyRequiresMapRead) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  const size_t page_size = static_cast<size_t>(getpagesize());

  fbl::unique_fd ro_map_fd = CreateArrayMap(BPF_F_RDONLY);
  ASSERT_THAT(ro_map_fd.get(), SyscallSucceeds());

  // On Linux, mapping a BPF_F_RDONLY FD with PROT_READ checks only `bpf:map_read` (not
  // `map_write`) before failing with EINVAL because read-only FDs cannot be shared-mapped.
  EXPECT_TRUE(RunSubprocessAs(MakeLabel("read"), [&] {
    EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_SHARED,
                                              ro_map_fd.get(), 0),
                SyscallResultIsErrno(EINVAL));
  }));

  EXPECT_TRUE(RunSubprocessAs(MakeLabel("write"), [&] {
    EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_SHARED,
                                              ro_map_fd.get(), 0),
                SyscallResultIsErrno(EACCES));
  }));
}

struct BpfPinTestParam {
  const char* short_domain;
  uint32_t flags;
  bool map_should_succeed;
  bool prog_should_succeed;

  BpfPinTestParam(const char* short_domain, uint32_t flags, bool map_should_succeed,
                  bool prog_should_succeed)
      : short_domain(short_domain),
        flags(flags),
        map_should_succeed(map_should_succeed),
        prog_should_succeed(prog_should_succeed) {}
};

const char PIN_PATH[] = "/sys/fs/bpf/foo";

auto ScopedBpfPin(int bpf_fd) {
  bpf_attr attr;
  memset(&attr, 0, sizeof(attr));
  attr.pathname = reinterpret_cast<uintptr_t>(PIN_PATH);
  attr.bpf_fd = static_cast<unsigned>(bpf_fd);
  int result = bpf(BPF_OBJ_PIN, &attr);
  EXPECT_THAT(result, SyscallSucceeds());
  return fit::defer([pinned = (result == 0)]() {
    if (pinned) {
      EXPECT_THAT(unlink(PIN_PATH), SyscallSucceeds());
    }
  });
}

void CheckPinnedBpfObjectAccess(fbl::unique_fd object_fd, std::string_view short_domain,
                                uint32_t flags, bool should_succeed) {
  ASSERT_TRUE(object_fd.is_valid()) << strerror(errno);
  std::string label = MakePinLabel(std::string(short_domain));

  auto pin = ScopedBpfPin(object_fd.get());

  EXPECT_TRUE(RunSubprocessAs(label.c_str(), [&] {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.pathname = reinterpret_cast<uintptr_t>(PIN_PATH);
    attr.file_flags = flags;
    fbl::unique_fd result(bpf(BPF_OBJ_GET, &attr));
    EXPECT_THAT(result.get(), SyscallSucceedsOrFailsWithErrno(should_succeed, EACCES));
  }));
}

class BpfPinTest : public ::testing::TestWithParam<BpfPinTestParam> {};

TEST_P(BpfPinTest, PinnedMap) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  auto [short_domain, flags, map_should_succeed, prog_should_succeed] = GetParam();
  CheckPinnedBpfObjectAccess(CreateArrayMap(), short_domain, flags, map_should_succeed);
}

TEST_P(BpfPinTest, PinnedProg) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  auto [short_domain, flags, map_should_succeed, prog_should_succeed] = GetParam();
  CheckPinnedBpfObjectAccess(LoadProgram(), short_domain, flags, prog_should_succeed);
}

// Pinned maps need map_read and read for readable access, map_write and
// write for writable access. prog_run is not needed.
// Opening a pinned program always requires prog_run. File read and file write are
// needed unless the access is readonly or writeonly.
INSTANTIATE_TEST_SUITE_P(
    BpfPinTestSuite, BpfPinTest,
    ::testing::Values(BpfPinTestParam("no_read", BPF_F_RDONLY, false, false),
                      BpfPinTestParam("no_read", BPF_F_WRONLY, true, true),
                      BpfPinTestParam("no_read", 0, false, false),
                      BpfPinTestParam("no_write", BPF_F_RDONLY, true, true),
                      BpfPinTestParam("no_write", BPF_F_WRONLY, false, false),
                      BpfPinTestParam("no_write", 0, false, false),
                      BpfPinTestParam("no_map_read", BPF_F_RDONLY, false, true),
                      BpfPinTestParam("no_map_read", BPF_F_WRONLY, true, true),
                      BpfPinTestParam("no_map_read", 0, false, true),
                      BpfPinTestParam("no_map_write", BPF_F_RDONLY, true, true),
                      BpfPinTestParam("no_map_write", BPF_F_WRONLY, false, true),
                      BpfPinTestParam("no_map_write", 0, false, true),
                      BpfPinTestParam("no_prog_run", BPF_F_RDONLY, true, false),
                      BpfPinTestParam("no_prog_run", BPF_F_WRONLY, true, false),
                      BpfPinTestParam("no_prog_run", 0, true, false),
                      BpfPinTestParam("all_rights", BPF_F_RDONLY, true, true),
                      BpfPinTestParam("all_rights", BPF_F_WRONLY, true, true),
                      BpfPinTestParam("all_rights", 0, true, true)),
    [](const ::testing::TestParamInfo<BpfPinTestParam>& info) {
      return std::string(info.param.short_domain) + "_" + BpfFlagsToString(info.param.flags);
    });

struct BpfFcntlLockTestParam {
  int cmd;
  short lock_type;  // F_RDLCK or F_WRLCK
};

class BpfFcntlLockTest : public ::testing::TestWithParam<BpfFcntlLockTestParam> {};

TEST_P(BpfFcntlLockTest, DoesNotRequireFileLock) {
  auto [cmd, lock_type] = GetParam();
  auto enforce = ScopedEnforcement::SetEnforcing();

  fbl::unique_fd mappable_map_fd = CreateArrayMap();
  ASSERT_TRUE(mappable_map_fd.is_valid()) << strerror(errno);

  auto pin = ScopedBpfPin(mappable_map_fd.get());

  EXPECT_TRUE(RunSubprocessAs(kContextLackingLockPermission, [&] {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.pathname = reinterpret_cast<uintptr_t>(PIN_PATH);
    attr.file_flags = 0;
    fbl::unique_fd fd(bpf(BPF_OBJ_GET, &attr));
    ASSERT_THAT(fd.get(), SyscallSucceeds());

    int lock_ret = -1;
    if (cmd == F_SETLEASE) {
      lock_ret = fcntl(fd.get(), cmd, lock_type);
    } else {
      off_t start_offset = BpfGetMapId(fd.get());
      ASSERT_GT(start_offset, 0);
      struct flock64 fl = {
          .l_type = lock_type,
          .l_whence = SEEK_SET,
          .l_start = start_offset,
          .l_len = 1,
      };
      lock_ret = fcntl(fd.get(), cmd, &fl);
    }

    EXPECT_THAT(lock_ret, SyscallSucceedsOrFailsWithErrno(cmd != F_SETLEASE, EINVAL));
  }));
}

std::string FcntlCmdToString(int cmd) {
  switch (cmd) {
    case F_OFD_SETLK:
      return "OFD_SETLK";
    case F_SETLK:
      return "SETLK";
    case F_SETLEASE:
      return "SETLEASE";
    default:
      return std::to_string(cmd);
  }
}

INSTANTIATE_TEST_SUITE_P(BpfFcntlLockTestSuite, BpfFcntlLockTest,
                         ::testing::Values(BpfFcntlLockTestParam{F_OFD_SETLK, F_WRLCK},
                                           BpfFcntlLockTestParam{F_SETLK, F_WRLCK},
                                           BpfFcntlLockTestParam{F_SETLEASE, F_WRLCK}),
                         [](const testing::TestParamInfo<BpfFcntlLockTestParam>& info) {
                           return FcntlCmdToString(info.param.cmd);
                         });

TEST(BpfFlockTest, DoesNotRequireFileLock) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  fbl::unique_fd mappable_map_fd = CreateArrayMap();
  ASSERT_TRUE(mappable_map_fd.is_valid()) << strerror(errno);

  auto pin = ScopedBpfPin(mappable_map_fd.get());

  EXPECT_TRUE(RunSubprocessAs(kContextLackingLockPermission, [&] {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.pathname = reinterpret_cast<uintptr_t>(PIN_PATH);
    attr.file_flags = 0;
    fbl::unique_fd fd(bpf(BPF_OBJ_GET, &attr));
    ASSERT_THAT(fd.get(), SyscallSucceeds());

    int lock_ret = flock(fd.get(), LOCK_EX);
    EXPECT_THAT(lock_ret, SyscallSucceeds());
  }));
}

TEST(BpfPinAccessEnforcementTest, OpenModeEnforcesSelinuxMapPermissions) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  constexpr char kPinPath[] = "/sys/fs/bpf/pin_access_enforcement";

  int key = 1;
  int value = 42;
  auto map_op = [](int cmd, int fd, int* k, int* v) {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.map_fd = static_cast<uint32_t>(fd);
    attr.key = reinterpret_cast<uint64_t>(k);
    attr.value = reinterpret_cast<uint64_t>(v);
    return bpf(cmd, &attr);
  };
  auto map_get_next_key = [](int fd, int* next_key) {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.map_fd = static_cast<uint32_t>(fd);
    attr.next_key = reinterpret_cast<uint64_t>(next_key);
    return bpf(BPF_MAP_GET_NEXT_KEY, &attr);
  };
  auto map_delete = [](int fd, int* k) {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.map_fd = static_cast<uint32_t>(fd);
    attr.key = reinterpret_cast<uint64_t>(k);
    return bpf(BPF_MAP_DELETE_ELEM, &attr);
  };
  auto map_freeze = [](int fd) {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.map_fd = static_cast<uint32_t>(fd);
    return bpf(BPF_MAP_FREEZE, &attr);
  };

  struct Case {
    const char* short_domain;
    uint32_t file_flags;
    bool allow_read;
    bool allow_write;
  };
  for (const Case& tc : {
           Case{"no_map_write", BPF_F_RDONLY, true, false},
           Case{"no_map_read", BPF_F_WRONLY, false, true},
       }) {
    SCOPED_TRACE(tc.short_domain);

    bpf_attr create_attr;
    memset(&create_attr, 0, sizeof(create_attr));
    create_attr.map_type = BPF_MAP_TYPE_HASH;
    create_attr.key_size = sizeof(int);
    create_attr.value_size = sizeof(int);
    create_attr.max_entries = 10;
    fbl::unique_fd map_fd(bpf(BPF_MAP_CREATE, &create_attr));
    ASSERT_THAT(map_fd.get(), SyscallSucceeds());
    ASSERT_THAT(map_op(BPF_MAP_UPDATE_ELEM, map_fd.get(), &key, &value), SyscallSucceeds());

    unlink(kPinPath);
    bpf_attr pin_attr;
    memset(&pin_attr, 0, sizeof(pin_attr));
    pin_attr.pathname = reinterpret_cast<uint64_t>(kPinPath);
    pin_attr.bpf_fd = static_cast<uint32_t>(map_fd.get());
    ASSERT_THAT(bpf(BPF_OBJ_PIN, &pin_attr), SyscallSucceeds());
    auto cleanup_pin = fit::defer([&]() { EXPECT_THAT(unlink(kPinPath), SyscallSucceeds()); });

    EXPECT_TRUE(RunSubprocessAs(MakePinLabel(tc.short_domain), [&] {
      bpf_attr get_attr;
      memset(&get_attr, 0, sizeof(get_attr));
      get_attr.pathname = reinterpret_cast<uint64_t>(kPinPath);
      get_attr.file_flags = tc.file_flags;
      fbl::unique_fd fd(bpf(BPF_OBJ_GET, &get_attr));
      ASSERT_THAT(fd.get(), SyscallSucceeds());

      int out_val = 0;
      EXPECT_THAT(map_op(BPF_MAP_LOOKUP_ELEM, fd.get(), &key, &out_val),
                  SyscallSucceedsOrFailsWithErrno(tc.allow_read, EPERM));
      int next_key = 0;
      EXPECT_THAT(map_get_next_key(fd.get(), &next_key),
                  SyscallSucceedsOrFailsWithErrno(tc.allow_read, EPERM));
      EXPECT_THAT(map_op(BPF_MAP_UPDATE_ELEM, fd.get(), &key, &value),
                  SyscallSucceedsOrFailsWithErrno(tc.allow_write, EPERM));
      EXPECT_THAT(map_delete(fd.get(), &key),
                  SyscallSucceedsOrFailsWithErrno(tc.allow_write, EPERM));
      EXPECT_THAT(map_freeze(fd.get()), SyscallSucceedsOrFailsWithErrno(tc.allow_write, EPERM));
    }));
  }
}

TEST(BpfAttrSizeTest, ExcessiveAttrSizeRejectedBeforeSelinux) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  const size_t page_size = static_cast<size_t>(getpagesize());
  std::vector<uint8_t> buf(page_size + 1, 0);

  EXPECT_TRUE(RunSubprocessAs(MakeLabel("none"), [&] {
    EXPECT_THAT(fbl::unique_fd(
                    static_cast<int>(syscall(__NR_bpf, BPF_MAP_CREATE, buf.data(), page_size + 1)))
                    .get(),
                SyscallFailsWithErrno(E2BIG));

    buf[page_size - 1] = 1;
    EXPECT_THAT(
        fbl::unique_fd(static_cast<int>(syscall(__NR_bpf, BPF_MAP_CREATE, buf.data(), page_size)))
            .get(),
        SyscallFailsWithErrno(E2BIG));
  }));
}

TEST(BpfPinCreationTest, ObjPinChecksDirAndFileCreatePermissions) {
  auto enforce = ScopedEnforcement::SetEnforcing();
  fbl::unique_fd map_fd = CreateArrayMap();
  ASSERT_THAT(map_fd.get(), SyscallSucceeds());

  const char* created_pin_path = "/sys/fs/bpf/pin_create_test";
  unlink(created_pin_path);

  auto try_pin = [&]() {
    bpf_attr pin_attr;
    memset(&pin_attr, 0, sizeof(pin_attr));
    pin_attr.pathname = reinterpret_cast<uint64_t>(created_pin_path);
    pin_attr.bpf_fd = static_cast<uint32_t>(map_fd.get());
    return bpf(BPF_OBJ_PIN, &pin_attr);
  };

  EXPECT_TRUE(
      RunSubprocessAs(MakePinLabel("create"), [&] { EXPECT_THAT(try_pin(), SyscallSucceeds()); }));
  EXPECT_THAT(unlink(created_pin_path), SyscallSucceeds());

  for (const char* denied_domain : {"no_dir_write", "no_dir_add_name", "no_file_create"}) {
    SCOPED_TRACE(denied_domain);
    auto cleanup_pin = fit::defer([&] { unlink(created_pin_path); });
    EXPECT_TRUE(RunSubprocessAs(MakePinLabel(denied_domain),
                                [&] { EXPECT_THAT(try_pin(), SyscallFailsWithErrno(EACCES)); }));
  }
}

}  // namespace

extern std::string GetTestPolicyName() { return "bpf_policy"; }
