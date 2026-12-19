// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "third_party/android/platform/bionic/libc/kernel/uapi/linux/bpf.h"

#include <fcntl.h>
#include <lib/fit/defer.h>
#include <lib/fit/result.h>
#include <netinet/in.h>
#include <sys/epoll.h>
#include <sys/file.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/utsname.h>
#include <syscall.h>
#include <unistd.h>

#include <algorithm>
#include <atomic>
#include <climits>
#include <fstream>
#include <optional>
#include <tuple>
#include <utility>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/capability.h>
#include <linux/filter.h>

#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"
#include "third_party/android/platform/bionic/libc/kernel/uapi/linux/btf.h"

#ifndef CAP_PERFMON
#define CAP_PERFMON 38
#endif

#ifndef CAP_BPF
#define CAP_BPF 39
#endif

#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif

#define BPF_LOAD_MAP(reg, value)                               \
  bpf_insn{                                                    \
      .code = BPF_LD | BPF_DW,                                 \
      .dst_reg = reg,                                          \
      .src_reg = 1,                                            \
      .off = 0,                                                \
      .imm = static_cast<int32_t>(value),                      \
  },                                                           \
      bpf_insn {                                               \
    .code = 0, .dst_reg = 0, .src_reg = 0, .off = 0, .imm = 0, \
  }

#define BPF_LOAD_OFFSET(dst, src, offset)                                                       \
  bpf_insn {                                                                                    \
    .code = BPF_LDX | BPF_MEM | BPF_W, .dst_reg = dst, .src_reg = src, .off = offset, .imm = 0, \
  }

#define BPF_MOV_IMM(reg, value)                                                    \
  bpf_insn {                                                                       \
    .code = BPF_ALU64 | BPF_MOV | BPF_IMM, .dst_reg = reg, .src_reg = 0, .off = 0, \
    .imm = static_cast<int32_t>(value),                                            \
  }

#define BPF_MOV_REG(dst, src)                                                                \
  bpf_insn {                                                                                 \
    .code = BPF_ALU64 | BPF_MOV | BPF_X, .dst_reg = dst, .src_reg = src, .off = 0, .imm = 0, \
  }

#define BPF_ADD_IMM(reg, value)                                                  \
  bpf_insn {                                                                     \
    .code = BPF_ALU64 | BPF_ADD | BPF_K, .dst_reg = reg, .src_reg = 0, .off = 0, \
    .imm = static_cast<int32_t>(value),                                          \
  }

#define BPF_CALL_EXTERNAL(function)                                   \
  bpf_insn {                                                          \
    .code = BPF_JMP | BPF_CALL, .dst_reg = 0, .src_reg = 0, .off = 0, \
    .imm = static_cast<int32_t>(function),                            \
  }

#define BPF_STORE_B(ptr, value)                                               \
  bpf_insn {                                                                  \
    .code = BPF_ST | BPF_B | BPF_MEM, .dst_reg = ptr, .src_reg = 0, .off = 0, \
    .imm = static_cast<int32_t>(value),                                       \
  }

#define BPF_STORE_W(ptr, value)                                               \
  bpf_insn {                                                                  \
    .code = BPF_ST | BPF_W | BPF_MEM, .dst_reg = ptr, .src_reg = 0, .off = 0, \
    .imm = static_cast<int32_t>(value),                                       \
  }

#define BPF_RETURN() \
  bpf_insn { .code = BPF_JMP | BPF_EXIT, .dst_reg = 0, .src_reg = 0, .off = 0, .imm = 0, }

#define BPF_JNE_IMM(dst, value, offset)                                             \
  bpf_insn {                                                                        \
    .code = BPF_JMP | BPF_JNE | BPF_K, .dst_reg = dst, .src_reg = 0, .off = offset, \
    .imm = static_cast<int32_t>(value),                                             \
  }

#define BPF_JLT_REG(dst, src, offset)                                                           \
  bpf_insn {                                                                                    \
    .code = BPF_JMP | BPF_JLT | BPF_X, .dst_reg = dst, .src_reg = src, .off = offset, .imm = 0, \
  }

namespace {

TEST(BpfTest, ProgRun) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN}));

  struct bpf_insn prog[] = {
      {BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 42},
      {BPF_JMP | BPF_EXIT, 0, 0, 0, 0},
  };

  union bpf_attr attr = {};
  attr.prog_type = BPF_PROG_TYPE_SOCKET_FILTER;
  attr.insns = reinterpret_cast<uint64_t>(prog);
  attr.insn_cnt = sizeof(prog) / sizeof(prog[0]);
  attr.license = reinterpret_cast<uint64_t>("GPL");

  int prog_fd = static_cast<int>(syscall(__NR_bpf, BPF_PROG_LOAD, &attr, sizeof(attr)));
  ASSERT_GE(prog_fd, 0);

  uint8_t data_in[128] = {0};
  struct __sk_buff ctx_in = {};
  uint8_t data_out[128] = {0};
  struct __sk_buff ctx_out = {};

  union bpf_attr run_attr = {};
  run_attr.test.prog_fd = prog_fd;
  run_attr.test.data_size_in = sizeof(data_in);
  run_attr.test.data_in = reinterpret_cast<uint64_t>(data_in);
  run_attr.test.ctx_size_in = sizeof(ctx_in);
  run_attr.test.ctx_in = reinterpret_cast<uint64_t>(&ctx_in);
  run_attr.test.data_size_out = sizeof(data_out);
  run_attr.test.data_out = reinterpret_cast<uint64_t>(data_out);
  run_attr.test.ctx_size_out = sizeof(ctx_out);
  run_attr.test.ctx_out = reinterpret_cast<uint64_t>(&ctx_out);

  EXPECT_EQ(syscall(__NR_bpf, BPF_PROG_TEST_RUN, &run_attr, sizeof(run_attr)), 0l);
  EXPECT_EQ(run_attr.test.retval, 42u);
  EXPECT_EQ(run_attr.test.data_size_out, sizeof(data_in));
  EXPECT_EQ(run_attr.test.ctx_size_out, sizeof(ctx_out));

  // Verify that omitting ctx_in while providing ctx_out still populates ctx_out.
  run_attr.test.ctx_size_in = 0;
  run_attr.test.ctx_in = 0;
  run_attr.test.ctx_size_out = sizeof(ctx_out);
  EXPECT_EQ(syscall(__NR_bpf, BPF_PROG_TEST_RUN, &run_attr, sizeof(run_attr)), 0l);
  EXPECT_EQ(run_attr.test.retval, 42u);
  EXPECT_EQ(run_attr.test.ctx_size_out, sizeof(ctx_out));

  // Verify that an undersized ctx_out buffer returns ENOSPC and updates ctx_size_out.
  run_attr.test.ctx_size_out = 64;
  EXPECT_EQ(syscall(__NR_bpf, BPF_PROG_TEST_RUN, &run_attr, sizeof(run_attr)), -1l);
  EXPECT_EQ(errno, ENOSPC);
  EXPECT_EQ(run_attr.test.ctx_size_out, sizeof(ctx_out));

  // Verify that an undersized data_out buffer returns ENOSPC and updates data_size_out.
  run_attr.test.data_size_out = 64;
  EXPECT_EQ(syscall(__NR_bpf, BPF_PROG_TEST_RUN, &run_attr, sizeof(run_attr)), -1l);
  EXPECT_EQ(errno, ENOSPC);
  EXPECT_EQ(run_attr.test.data_size_out, sizeof(data_in));

  // Verify that mismatched pointer and size fields return EINVAL.
  run_attr.test.ctx_in = reinterpret_cast<uint64_t>(&ctx_in);
  run_attr.test.ctx_size_in = 0;
  EXPECT_EQ(syscall(__NR_bpf, BPF_PROG_TEST_RUN, &run_attr, sizeof(run_attr)), -1l);
  EXPECT_EQ(errno, EINVAL);

  close(prog_fd);
}

int bpf(int cmd, union bpf_attr* attr) { return (int)syscall(__NR_bpf, cmd, attr, sizeof(*attr)); }

void TestMapCreationFail(uint32_t type, uint32_t key_size, uint32_t value_size,
                         uint32_t max_entries, int expected_errno, uint32_t flags = 0) {
  bpf_attr attr = {
      .map_type = type,
      .key_size = key_size,
      .value_size = value_size,
      .max_entries = max_entries,
      .map_flags = flags,
  };
  int result = bpf(BPF_MAP_CREATE, &attr);
  EXPECT_EQ(result, -1);
  EXPECT_EQ(errno, expected_errno);
}

TEST(BpfTest, ArraySizeOverflow) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN}));
  TestMapCreationFail(BPF_MAP_TYPE_ARRAY, sizeof(int), 1024, INT_MAX / 8, ENOMEM);
}

TEST(BpfTest, ArraySizeZero) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN}));
  TestMapCreationFail(BPF_MAP_TYPE_ARRAY, sizeof(int), 1024, 0, EINVAL);
}

TEST(BpfTest, HashMapSizeZero) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN}));
  TestMapCreationFail(BPF_MAP_TYPE_HASH, 1, 1024, 0, EINVAL);
}

TEST(BpfTest, HashMapZeroKeySize) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN}));
  TestMapCreationFail(BPF_MAP_TYPE_HASH, 0, 1024, 10, EINVAL);
}

TEST(BpfTest, LpmTrieSizeOverflow) {
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN}));
  TestMapCreationFail(BPF_MAP_TYPE_LPM_TRIE, 8, UINT32_MAX, UINT32_MAX, EINVAL, BPF_F_NO_PREALLOC);
  TestMapCreationFail(BPF_MAP_TYPE_LPM_TRIE, 5, 0xffffffd0, 0xfffffff8, EINVAL, BPF_F_NO_PREALLOC);
}

class BpfTestBase : public testing::Test {
 protected:
  void SetUp() override {
    testing::Test::SetUp();

    SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_SYS_ADMIN}));
  }

  fbl::unique_fd LoadProgram(const bpf_insn* program, size_t len, uint32_t prog_type,
                             uint32_t expected_attach_type) {
    char buffer[4096];
    union bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.prog_type = prog_type;
    attr.expected_attach_type = expected_attach_type;
    attr.insns = reinterpret_cast<uint64_t>(program);
    attr.insn_cnt = static_cast<uint32_t>(len);
    attr.license = reinterpret_cast<uint64_t>("N/A");
    attr.log_buf = reinterpret_cast<uint64_t>(buffer);
    attr.log_size = 4096;
    attr.log_level = 1;

    return fbl::unique_fd(SAFE_SYSCALL(bpf(BPF_PROG_LOAD, &attr)));
  }

  fbl::unique_fd TryLoadProgram(const bpf_insn* program, size_t len, uint32_t prog_type,
                                uint32_t expected_attach_type) {
    char buffer[4096];
    union bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.prog_type = prog_type;
    attr.expected_attach_type = expected_attach_type;
    attr.insns = reinterpret_cast<uint64_t>(program);
    attr.insn_cnt = static_cast<uint32_t>(len);
    attr.license = reinterpret_cast<uint64_t>("N/A");
    attr.log_buf = reinterpret_cast<uint64_t>(buffer);
    attr.log_size = 4096;
    attr.log_level = 1;

    return fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr));
  }

  void ExpectUncheckedSkbSkAccessRejected(uint32_t prog_type) {
    // Dereferencing skb->sk without a null check must be rejected by the verifier.
    bpf_insn unchecked_sk_prog[] = {
        bpf_insn{
            .code = BPF_LDX | BPF_MEM | BPF_DW,
            .dst_reg = 1,
            .src_reg = 1,
            .off = static_cast<int16_t>(offsetof(__sk_buff, sk)),
            .imm = 0,
        },
        BPF_LOAD_OFFSET(0, 1, static_cast<int16_t>(offsetof(bpf_sock, family))),
        BPF_MOV_IMM(0, 0),
        BPF_RETURN(),
    };
    fbl::unique_fd prog_fd =
        TryLoadProgram(unchecked_sk_prog, std::size(unchecked_sk_prog), prog_type, 0);
    EXPECT_THAT(prog_fd.get(), SyscallFailsWithErrno(EACCES));
  }

  fbl::unique_fd CreateMap(uint32_t type, uint32_t key_size, uint32_t value_size,
                           uint32_t max_entries, uint32_t flags = 0) {
    auto fd = TryCreateMap(type, key_size, value_size, max_entries, flags);
    if (!fd.is_valid()) {
      ADD_FAILURE() << " failed to create eBPF map: " << strerror(errno) << "(" << errno << ")";
    }
    return fd;
  }

  fbl::unique_fd TryCreateMap(uint32_t type, uint32_t key_size, uint32_t value_size,
                              uint32_t max_entries, uint32_t flags = 0) {
    union bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.map_type = type;
    attr.key_size = key_size;
    attr.value_size = value_size;
    attr.max_entries = max_entries;
    attr.map_flags = flags;

    return fbl::unique_fd(bpf(BPF_MAP_CREATE, &attr));
  }

  fbl::unique_fd LoadIntBtf() {
    struct IntBtf {
      btf_header header;
      btf_type int_type;
      uint32_t int_encoding;
      char str_section[5];
    } __attribute__((packed));

    static constexpr IntBtf kIntBtf = {
        .header = {
            .magic = BTF_MAGIC,
            .version = BTF_VERSION,
            .flags = 0,
            .hdr_len = sizeof(btf_header),
            .type_off = 0,
            .type_len = sizeof(btf_type) + sizeof(uint32_t),
            .str_off = sizeof(btf_type) + sizeof(uint32_t),
            .str_len = sizeof(kIntBtf.str_section),
        },
        .int_type = {
            .name_off = 1,
            .info = static_cast<uint32_t>(BTF_KIND_INT) << 24,
            .size = sizeof(int),
        },
        .int_encoding = (static_cast<uint32_t>(BTF_INT_SIGNED) << 24) | 32u,
        .str_section = {'\0', 'i', 'n', 't', '\0'},
    };

    bpf_attr btf_attr;
    memset(&btf_attr, 0, sizeof(btf_attr));
    btf_attr.btf = reinterpret_cast<uint64_t>(&kIntBtf);
    btf_attr.btf_size = sizeof(kIntBtf);
    return fbl::unique_fd(bpf(BPF_BTF_LOAD, &btf_attr));
  }

  fbl::unique_fd TryCreateSkStorageMap(int btf_fd, uint32_t flags) {
    bpf_attr map_attr;
    memset(&map_attr, 0, sizeof(map_attr));
    map_attr.map_type = BPF_MAP_TYPE_SK_STORAGE;
    map_attr.key_size = sizeof(int);
    map_attr.value_size = sizeof(int);
    map_attr.max_entries = 0;
    map_attr.map_flags = flags;
    map_attr.btf_fd = static_cast<uint32_t>(btf_fd);
    map_attr.btf_key_type_id = 1;
    map_attr.btf_value_type_id = 1;
    return fbl::unique_fd(bpf(BPF_MAP_CREATE, &map_attr));
  }

  fit::result<int, struct bpf_map_info> GetMapInfo(int fd) {
    struct bpf_map_info info = {};
    union bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.info.bpf_fd = static_cast<uint32_t>(fd);
    attr.info.info_len = sizeof(info);
    attr.info.info = reinterpret_cast<uint64_t>(&info);
    if (bpf(BPF_OBJ_GET_INFO_BY_FD, &attr) != 0) {
      return fit::error(errno);
    }
    if (attr.info.info_len < offsetof(bpf_map_info, map_flags) + sizeof(info.map_flags)) {
      return fit::error(EOPNOTSUPP);
    }
    return fit::ok(info);
  }

  int BpfGetMapId(const int fd) {
    auto info = GetMapInfo(fd);
    if (info.is_error()) {
      errno = info.error_value();
      return -1;
    }
    return static_cast<int>(info->id);
  }

  int BpfGetProgId(const int fd) {
    struct bpf_prog_info info = {};
    union bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.info.bpf_fd = static_cast<uint32_t>(fd);
    attr.info.info_len = sizeof(info);
    attr.info.info = reinterpret_cast<uint64_t>(&info);
    int rv = bpf(BPF_OBJ_GET_INFO_BY_FD, &attr);
    if (rv)
      return rv;
    if (attr.info.info_len < offsetof(bpf_prog_info, id) + sizeof(info.id)) {
      errno = EOPNOTSUPP;
      return -1;
    };
    return info.id;
  }

  // Configures `/proc/sys/kernel/unprivileged_bpf_disabled` for `disabled`, returning an RAII
  // restore guard (empty if already disabled and locked at `1`), or `EPERM` when `!disabled` and
  // locked at `1`.
  fit::result<int, test_helper::ScopedSysctl> SetUnprivilegedBpfDisabled(bool disabled) {
    constexpr char kPath[] = "/proc/sys/kernel/unprivileged_bpf_disabled";
    auto res = test_helper::ScopedSysctl::Create(kPath, disabled ? "2" : "0");
    if (res.is_error() && (res.error_value() == EPERM || res.error_value() == EACCES)) {
      std::ifstream file(kPath);
      int current_value = 0;
      if ((file >> current_value) && current_value == 1) {
        if (disabled) {
          return fit::ok(test_helper::ScopedSysctl());
        }
        return fit::error(EPERM);
      }
    }
    return res;
  }

  int MapUpdate(int fd, const void* key, const void* value) {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.map_fd = static_cast<uint32_t>(fd);
    attr.key = reinterpret_cast<uint64_t>(key);
    attr.value = reinterpret_cast<uint64_t>(value);
    return bpf(BPF_MAP_UPDATE_ELEM, &attr);
  }

  int MapLookup(int fd, const void* key, void* value) {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.map_fd = static_cast<uint32_t>(fd);
    attr.key = reinterpret_cast<uint64_t>(key);
    attr.value = reinterpret_cast<uint64_t>(value);
    return bpf(BPF_MAP_LOOKUP_ELEM, &attr);
  }

  int MapDelete(int fd, const void* key) {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.map_fd = static_cast<uint32_t>(fd);
    attr.key = reinterpret_cast<uint64_t>(key);
    return bpf(BPF_MAP_DELETE_ELEM, &attr);
  }

  int MapGetNextKey(int fd, void* next_key) {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.map_fd = static_cast<uint32_t>(fd);
    attr.next_key = reinterpret_cast<uint64_t>(next_key);
    return bpf(BPF_MAP_GET_NEXT_KEY, &attr);
  }

  int MapFreeze(int fd) {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.map_fd = static_cast<uint32_t>(fd);
    return bpf(BPF_MAP_FREEZE, &attr);
  }

  fbl::unique_fd MapGetFdById(uint32_t map_id, uint32_t open_flags = 0) {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.map_id = map_id;
    attr.open_flags = open_flags;
    return fbl::unique_fd(bpf(BPF_MAP_GET_FD_BY_ID, &attr));
  }

  void ExpectReadOnlyMapFd(int ro_fd, int rw_fd, int key) {
    int out_val = 0;
    EXPECT_THAT(MapLookup(ro_fd, &key, &out_val), SyscallSucceeds());
    int next_key = 0;
    EXPECT_THAT(MapGetNextKey(ro_fd, &next_key), SyscallSucceeds());

    int val = 43;
    EXPECT_THAT(MapUpdate(ro_fd, &key, &val), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(MapDelete(ro_fd, &key), SyscallFailsWithErrno(EPERM));
    EXPECT_THAT(MapFreeze(ro_fd), SyscallFailsWithErrno(EPERM));

    // Failed freeze via a read-only FD must leave the map writable via the RW FD.
    EXPECT_THAT(MapUpdate(rw_fd, &key, &val), SyscallSucceeds());
  }

  // Leaves the underlying map frozen.
  void ExpectWriteOnlyMapFd(int wo_fd, int key) {
    int out_val = 0;
    EXPECT_THAT(MapLookup(wo_fd, &key, &out_val), SyscallFailsWithErrno(EPERM));

    int next_key = 0;
    EXPECT_THAT(MapGetNextKey(wo_fd, &next_key), SyscallFailsWithErrno(EPERM));

    int val = 44;
    EXPECT_THAT(MapUpdate(wo_fd, &key, &val), SyscallSucceeds());
    EXPECT_THAT(MapDelete(wo_fd, &key), SyscallSucceeds());
    EXPECT_THAT(MapFreeze(wo_fd), SyscallSucceeds());
  }
};

// Call fcntl syscall directly. It's used instead of `fcntl()` provided by libc
// because `fcntl()` is not consistent between different versions of libc:
//   - glibc expects `struct flock` in `fcntl(F_OFD_SETLK)`. Internally it
//     converts the argument to `flock64` before calling the syscall.
//   - bionic passes the argument to the syscall directly.
// The syscall itself expects always expect `struct flock64`.
int sys_fcntl(int fd, int op, void* arg) {
  const int NR =
#if defined(__LP64__)
      __NR_fcntl;
#else
      __NR_fcntl64;
#endif
  return static_cast<int>(syscall(NR, fd, op, arg));
}

class BpfMapTest : public BpfTestBase {
 protected:
  static constexpr uint32_t kArrayMapValueSize = 1024;

  void SetUp() override {
    BpfTestBase::SetUp();

    if (IsSkipped() || HasFatalFailure()) {
      return;
    }

    array_fd_ = CreateMap(BPF_MAP_TYPE_ARRAY, sizeof(int), kArrayMapValueSize, 10);
    map_fd_ = CreateMap(BPF_MAP_TYPE_HASH, sizeof(int), sizeof(int), 10);
    ringbuf_fd_ = CreateMap(BPF_MAP_TYPE_RINGBUF, 0, 0, static_cast<uint32_t>(getpagesize()));

    CheckMapInfo();
  }

  void CheckMapInfo() { CheckMapInfo(map_fd_.get()); }

  void CheckMapInfo(int map_fd) {
    auto map_info = GetMapInfo(map_fd);
    ASSERT_THAT(map_info, SyscallResultIsOk());
    EXPECT_EQ(map_info->type, BPF_MAP_TYPE_HASH);
    EXPECT_EQ(map_info->key_size, sizeof(int));
    EXPECT_EQ(map_info->value_size, sizeof(int));
    EXPECT_EQ(map_info->max_entries, 10u);
    EXPECT_EQ(map_info->map_flags, 0u);
  }

  int TryPin(int fd, const char* pin_path, uint32_t file_flags = 0, int32_t path_fd = 0) {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.pathname = reinterpret_cast<uintptr_t>(pin_path);
    attr.bpf_fd = static_cast<uint32_t>(fd);
    attr.file_flags = file_flags;
    attr.path_fd = path_fd;
    return bpf(BPF_OBJ_PIN, &attr);
  }

  void Pin(int fd, const char* pin_path) {
    unlink(pin_path);
    ASSERT_EQ(TryPin(fd, pin_path), 0) << strerror(errno);
  }

  fbl::unique_fd BpfLock(fbl::unique_fd fd, short type) {
    if (!fd.is_valid())
      return fd;  // pass any errors straight through
    int map_id = BpfGetMapId(fd.get());
    if (map_id <= 0) {
      EXPECT_GT(map_id, 0);
      return fbl::unique_fd();
    }

    struct flock64 fl = {
        .l_type = type,        // short: F_{RD,WR,UN}LCK
        .l_whence = SEEK_SET,  // short: SEEK_{SET,CUR,END}
        .l_start = map_id,     // off_t: start offset
        .l_len = 1,            // off_t: number of bytes
    };

    int ret = sys_fcntl(fd.get(), F_OFD_SETLK, &fl);
    if (ret != 0) {
      fd.reset();
    }
    return fd;
  }

  fbl::unique_fd BpfFdGet(const char* pathname, uint32_t flag) {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.pathname = reinterpret_cast<uint64_t>(pathname);
    attr.file_flags = flag;
    return fbl::unique_fd(bpf(BPF_OBJ_GET, &attr));
  }

  fbl::unique_fd MapRetrieveLocklessRW(const char* pathname) { return BpfFdGet(pathname, 0); }

  fbl::unique_fd MapRetrieveExclusiveRW(const char* pathname) {
    return BpfLock(MapRetrieveLocklessRW(pathname), F_WRLCK);
  }

  fbl::unique_fd MapRetrieveRW(const char* pathname) {
    return BpfLock(MapRetrieveLocklessRW(pathname), F_RDLCK);
  }

  fbl::unique_fd MapRetrieveRO(const char* pathname) { return BpfFdGet(pathname, BPF_F_RDONLY); }

  // WARNING: it's impossible to grab a shared (ie. read) lock on a write-only fd,
  // so we instead choose to grab an exclusive (ie. write) lock.
  fbl::unique_fd MapRetrieveWO(const char* pathname) {
    return BpfLock(BpfFdGet(pathname, BPF_F_WRONLY), F_WRLCK);
  }

  // Run the given bpf program.
  void Run(const bpf_insn* program, size_t len) {
    fbl::unique_fd prog_fd = LoadProgram(program, len, BPF_PROG_TYPE_SOCKET_FILTER, 0);
    test_helper::ScopedSocketPair sk(SOCK_DGRAM);
    int fd = prog_fd.get();
    SAFE_SYSCALL(setsockopt(sk[1].get(), SOL_SOCKET, SO_ATTACH_BPF, &fd, sizeof(int)));
    SAFE_SYSCALL(write(sk[0].get(), "", 1));
  }

  void WriteToRingBuffer(char v, uint32_t submit_flag = 0) {
    // A bpf program that write a record in the ringbuffer.
    bpf_insn program[] = {
        // r1 <- ringbuf_fd_
        BPF_LOAD_MAP(1, ringbuf_fd()),
        // r2 <- 1
        BPF_MOV_IMM(2, 1),
        // r3 <- 0
        BPF_MOV_IMM(3, 0),
        // Call bpf_ringbuf_reserve
        BPF_CALL_EXTERNAL(BPF_FUNC_ringbuf_reserve),
        // r0 != 0 -> JMP 1
        BPF_JNE_IMM(0, 0, 1),
        // exit
        BPF_RETURN(),
        // *r0 = `v`
        BPF_STORE_B(0, v),
        // r1 <- r0,
        BPF_MOV_REG(1, 0),
        // r2 <- `submit_flag`,
        BPF_MOV_IMM(2, submit_flag),
        // Call bpf_ringbuf_submit
        BPF_CALL_EXTERNAL(BPF_FUNC_ringbuf_submit),
        // r0 <- 0,
        BPF_MOV_IMM(0, 0),
        // exit
        BPF_RETURN(),
    };
    Run(program, sizeof(program) / sizeof(program[0]));
  }

  // Writes a new message with the specified `size`, which must be a multiple
  // of 4. `v` is written throughout the message.
  void WriteToRingBufferLarge(uint32_t v, size_t size, uint32_t submit_flag = 0) {
    ASSERT_TRUE(size % 4 == 0);

    // A bpf program that write a record in the ringbuffer.
    bpf_insn program[] = {
        // r1 <- ringbuf_fd_
        BPF_LOAD_MAP(1, ringbuf_fd()),
        // r2 <- `size`
        BPF_MOV_IMM(2, size),
        // r3 <- 0
        BPF_MOV_IMM(3, 0),
        // Call bpf_ringbuf_reserve
        BPF_CALL_EXTERNAL(BPF_FUNC_ringbuf_reserve),
        // r0 != 0 -> JMP 1
        BPF_JNE_IMM(0, 0, 1),
        // exit
        BPF_RETURN(),
        // r1 <- r0,
        BPF_MOV_REG(1, 0),
        // r2 <- r0,
        BPF_MOV_REG(2, 0),
        // r2 <- r2 + `size`
        BPF_ADD_IMM(2, size),
        // *r0 = `v`
        BPF_STORE_W(0, v),
        // r0 <- r0 + 4
        BPF_ADD_IMM(0, 4),
        // r0 < r2 -> JMP -3
        BPF_JLT_REG(0, 2, -3),
        // r2 <- `submit_flag`,
        BPF_MOV_IMM(2, submit_flag),
        // Call bpf_ringbuf_submit
        BPF_CALL_EXTERNAL(BPF_FUNC_ringbuf_submit),
        // r0 <- 0,
        BPF_MOV_IMM(0, 0),
        // exit
        BPF_RETURN(),
    };
    Run(program, sizeof(program) / sizeof(program[0]));
  }

  void DiscardWriteToRingBuffer() {
    // A bpf program that cancel a write the ringbuffer.
    bpf_insn program[] = {
        // r1 <- ringbuf_fd_
        BPF_LOAD_MAP(1, ringbuf_fd()),
        // r2 <- 1
        BPF_MOV_IMM(2, 1),
        // r3 <- 0
        BPF_MOV_IMM(3, 0),
        // Call bpf_ringbuf_reserve
        BPF_CALL_EXTERNAL(BPF_FUNC_ringbuf_reserve),
        // r0 != 0 -> JMP 1
        BPF_JNE_IMM(0, 0, 1),
        // exit
        BPF_RETURN(),
        // r1 <- r0,
        BPF_MOV_REG(1, 0),
        // r2 <- 0,
        BPF_MOV_IMM(2, 0),
        // Call bpf_ringbuf_discard
        BPF_CALL_EXTERNAL(BPF_FUNC_ringbuf_discard),
        // r0 <- 0,
        BPF_MOV_IMM(0, 0),
        // exit
        BPF_RETURN(),
    };
    Run(program, sizeof(program) / sizeof(program[0]));
  }

  int array_fd() const { return array_fd_.get(); }
  int map_fd() const { return map_fd_.get(); }
  int ringbuf_fd() const { return ringbuf_fd_.get(); }

 protected:
  fbl::unique_fd array_fd_;
  fbl::unique_fd map_fd_;
  fbl::unique_fd ringbuf_fd_;
};

TEST_F(BpfMapTest, Map) {
  const int NUM_VALUES = 2;

  for (int i = 0; i < NUM_VALUES; ++i) {
    int v = i + 1;
    bpf_attr attr = {
        .map_fd = (unsigned)map_fd(),
        .key = (uintptr_t)(&i),
        .value = (uintptr_t)(&v),
    };
    EXPECT_EQ(bpf(BPF_MAP_UPDATE_ELEM, &attr), 0) << strerror(errno);
  }

  std::vector<int> keys;
  int next_key;
  int* last_key = nullptr;
  for (;;) {
    bpf_attr attr = {
        .map_fd = (unsigned)map_fd(),
        .key = (uintptr_t)last_key,
        .next_key = (uintptr_t)&next_key,
    };
    int err = bpf(BPF_MAP_GET_NEXT_KEY, &attr);
    if (err < 0 && errno == ENOENT)
      break;
    ASSERT_GE(err, 0) << strerror(errno);
    keys.push_back(next_key);
    last_key = &next_key;
  }
  ASSERT_EQ(keys.size(), static_cast<size_t>(NUM_VALUES));

  // Querying a non-existent key in a non-empty hash map returns the first key.
  int missing_key = -1;
  next_key = -1;
  bpf_attr next_attr = {
      .map_fd = static_cast<unsigned>(map_fd()),
      .key = reinterpret_cast<uintptr_t>(&missing_key),
      .next_key = reinterpret_cast<uintptr_t>(&next_key),
  };
  ASSERT_THAT(bpf(BPF_MAP_GET_NEXT_KEY, &next_attr), SyscallSucceeds());
  EXPECT_EQ(next_key, keys[0]);

  std::sort(keys.begin(), keys.end());
  for (int i = 0; i < NUM_VALUES; ++i) {
    EXPECT_EQ(keys[i], i);
  }

  for (int i = 0; i < NUM_VALUES; ++i) {
    int v;
    bpf_attr attr = {
        .map_fd = (unsigned)map_fd(),
        .key = (uintptr_t)(&i),
        .value = (uintptr_t)(&v),
    };
    EXPECT_EQ(bpf(BPF_MAP_LOOKUP_ELEM, &attr), 0) << strerror(errno);
    EXPECT_EQ(v, i + 1);
  }

  for (int i = 0; i < NUM_VALUES; ++i) {
    bpf_attr attr = {
        .map_fd = (unsigned)map_fd(),
        .key = (uintptr_t)(&i),
    };
    EXPECT_EQ(bpf(BPF_MAP_DELETE_ELEM, &attr), 0) << strerror(errno);
  }

  for (int i = 0; i < NUM_VALUES; ++i) {
    int v;
    bpf_attr attr = {
        .map_fd = (unsigned)map_fd(),
        .key = (uintptr_t)(&i),
        .value = (uintptr_t)(&v),
    };
    EXPECT_EQ(bpf(BPF_MAP_LOOKUP_ELEM, &attr), -1);
    EXPECT_EQ(errno, ENOENT);
  }

  // Querying an empty hash map returns ENOENT both for nullptr and for a missing key.
  next_attr.key = reinterpret_cast<uintptr_t>(&missing_key);
  EXPECT_THAT(bpf(BPF_MAP_GET_NEXT_KEY, &next_attr), SyscallFailsWithErrno(ENOENT));
  next_attr.key = 0;
  EXPECT_THAT(bpf(BPF_MAP_GET_NEXT_KEY, &next_attr), SyscallFailsWithErrno(ENOENT));

  CheckMapInfo();
}

TEST_F(BpfMapTest, ArrayGetNextKey) {
  uint32_t key = 0;
  uint32_t next_key = 42;

  // A null key returns the first index (0).
  bpf_attr attr = {
      .map_fd = static_cast<unsigned>(array_fd()),
      .key = 0,
      .next_key = reinterpret_cast<uintptr_t>(&next_key),
  };
  EXPECT_THAT(bpf(BPF_MAP_GET_NEXT_KEY, &attr), SyscallSucceeds());
  EXPECT_EQ(next_key, 0u);

  // A valid non-final key returns key + 1.
  key = 0;
  attr.key = reinterpret_cast<uintptr_t>(&key);
  EXPECT_THAT(bpf(BPF_MAP_GET_NEXT_KEY, &attr), SyscallSucceeds());
  EXPECT_EQ(next_key, 1u);

  // The last key (max_entries - 1 = 9) fails with ENOENT.
  key = 9;
  EXPECT_THAT(bpf(BPF_MAP_GET_NEXT_KEY, &attr), SyscallFailsWithErrno(ENOENT));

  // Out-of-bounds keys (not found in the array map), including UINT32_MAX, return the first
  // element's key (0) without overflowing.
  key = 10;
  next_key = 42;
  EXPECT_THAT(bpf(BPF_MAP_GET_NEXT_KEY, &attr), SyscallSucceeds());
  EXPECT_EQ(next_key, 0u);

  key = UINT32_MAX;
  next_key = 42;
  EXPECT_THAT(bpf(BPF_MAP_GET_NEXT_KEY, &attr), SyscallSucceeds());
  EXPECT_EQ(next_key, 0u);
}

TEST_F(BpfMapTest, MapWriteOnly) {
  auto map = CreateMap(BPF_MAP_TYPE_ARRAY, sizeof(int), sizeof(int), 10, BPF_F_WRONLY);
  uint32_t x = 0;
  bpf_attr attr = {
      .map_fd = (unsigned)map.get(),
      .key = (uintptr_t)(&x),
      .value = (uintptr_t)(&x),
  };
  EXPECT_EQ(bpf(BPF_MAP_UPDATE_ELEM, &attr), 0) << strerror(errno);

  // Lookup and GetNextKey should fail.
  EXPECT_EQ(bpf(BPF_MAP_LOOKUP_ELEM, &attr), -1);
  EXPECT_EQ(errno, EPERM);

  uint32_t next_key = 0;
  attr = {
      .map_fd = (unsigned)map.get(),
      .key = 0,
      .next_key = (uintptr_t)&next_key,
  };
  EXPECT_EQ(bpf(BPF_MAP_GET_NEXT_KEY, &attr), -1);
  EXPECT_EQ(errno, EPERM);
}

TEST_F(BpfMapTest, MapReadOnly) {
  auto map = CreateMap(BPF_MAP_TYPE_ARRAY, sizeof(int), sizeof(int), 10, BPF_F_RDONLY);
  uint32_t x = 0;
  bpf_attr attr = {
      .map_fd = (unsigned)map.get(),
      .key = (uintptr_t)(&x),
      .value = (uintptr_t)(&x),
  };

  // Update and Delete should fail.
  EXPECT_EQ(bpf(BPF_MAP_UPDATE_ELEM, &attr), -1);
  EXPECT_EQ(errno, EPERM);

  EXPECT_EQ(bpf(BPF_MAP_DELETE_ELEM, &attr), -1);
  EXPECT_EQ(errno, EPERM);

  // Lookups should still succeed.
  EXPECT_EQ(bpf(BPF_MAP_LOOKUP_ELEM, &attr), 0);
}

TEST_F(BpfMapTest, PinMap) {
  const char* pin_path = "/sys/fs/bpf/foo";
  unlink(pin_path);

  Pin(map_fd(), pin_path);
  EXPECT_EQ(access(pin_path, F_OK), 0) << strerror(errno);

  // Backdate atime so a single BPF_OBJ_GET advances it without racing coarse
  // kernel timer ticks.
  const struct timespec past_times[2] = {
      {.tv_sec = 1, .tv_nsec = 0},
      {.tv_sec = 0, .tv_nsec = UTIME_OMIT},
  };
  ASSERT_THAT(utimensat(AT_FDCWD, pin_path, past_times, 0), SyscallSucceeds());

  struct statx statx1 = {};
  ASSERT_EQ(statx(AT_FDCWD, pin_path, 0, STATX_ATIME, &statx1), 0) << strerror(errno);
  ASSERT_EQ(statx1.stx_atime.tv_sec, 1);
  ASSERT_EQ(statx1.stx_atime.tv_nsec, 0u);

  // Close the map fd.
  map_fd_.reset();

  union bpf_attr attr = {.pathname = (uintptr_t)pin_path};
  fbl::unique_fd pinned_map_fd(bpf(BPF_OBJ_GET, &attr));
  ASSERT_TRUE(pinned_map_fd.is_valid()) << strerror(errno);
  CheckMapInfo(pinned_map_fd.get());

  // The atime should have changed.
  struct statx statx2 = {};
  ASSERT_EQ(statx(AT_FDCWD, pin_path, 0, STATX_ATIME, &statx2), 0) << strerror(errno);
  EXPECT_GT(std::tie(statx2.stx_atime.tv_sec, statx2.stx_atime.tv_nsec),
            std::tie(statx1.stx_atime.tv_sec, statx1.stx_atime.tv_nsec));
  EXPECT_EQ(unlink(pin_path), 0) << strerror(errno);
}

TEST_F(BpfMapTest, FreezeMap) {
  // 1. Write an initial value to the map.
  int key = 0;
  std::vector<char> value(kArrayMapValueSize, 'A');
  bpf_attr attr = {
      .map_fd = static_cast<unsigned>(array_fd()),
      .key = reinterpret_cast<uintptr_t>(&key),
      .value = reinterpret_cast<uintptr_t>(value.data()),
  };
  EXPECT_EQ(bpf(BPF_MAP_UPDATE_ELEM, &attr), 0) << strerror(errno);

  // 2. Freeze the map.
  attr = {.map_fd = static_cast<unsigned>(array_fd())};
  EXPECT_EQ(bpf(BPF_MAP_FREEZE, &attr), 0) << strerror(errno);

  // 3. Attempt to write to the map again (this should fail).
  std::vector<char> new_value(kArrayMapValueSize, 'B');
  attr = {
      .map_fd = static_cast<unsigned>(array_fd()),
      .key = reinterpret_cast<uintptr_t>(&key),
      .value = reinterpret_cast<uintptr_t>(new_value.data()),
  };
  EXPECT_EQ(bpf(BPF_MAP_UPDATE_ELEM, &attr), -1);
  EXPECT_EQ(errno, EPERM);

  // 4. Read the value back to confirm it wasn't changed.
  std::vector<char> read_value(kArrayMapValueSize, 0);
  attr = {
      .map_fd = static_cast<unsigned>(array_fd()),
      .key = reinterpret_cast<uintptr_t>(&key),
      .value = reinterpret_cast<uintptr_t>(read_value.data()),
  };
  EXPECT_EQ(bpf(BPF_MAP_LOOKUP_ELEM, &attr), 0) << strerror(errno);
  EXPECT_EQ(value, read_value);
}

TEST_F(BpfMapTest, FreezeMmapInteraction) {
  // Create a mappable array map.
  fbl::unique_fd mappable_map_fd = CreateMap(
      BPF_MAP_TYPE_ARRAY, sizeof(int), static_cast<uint32_t>(getpagesize()), 1, BPF_F_MMAPABLE);
  ASSERT_TRUE(mappable_map_fd.is_valid());

  // 1. Mmap the map, then try to freeze it. Should fail with EBUSY.
  {
    auto mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, getpagesize(), PROT_READ | PROT_WRITE, MAP_SHARED, mappable_map_fd.get(), 0));

    EXPECT_THAT(MapFreeze(mappable_map_fd.get()), SyscallFailsWithErrno(EBUSY));
  }

  // 2. Now that it is unmapped, freezing should succeed.
  EXPECT_THAT(MapFreeze(mappable_map_fd.get()), SyscallSucceeds());

  // Freezing an already-frozen map should fail with EPERM.
  EXPECT_THAT(MapFreeze(mappable_map_fd.get()), SyscallFailsWithErrno(EPERM));

  // 3. Try to mmap the frozen map. Should fail with EPERM.
  auto mmap_rw_result = test_helper::ScopedMMap::MMap(
      nullptr, getpagesize(), PROT_READ | PROT_WRITE, MAP_SHARED, mappable_map_fd.get(), 0);
  ASSERT_TRUE(mmap_rw_result.is_error());
  EXPECT_EQ(mmap_rw_result.error_value(), EPERM);

  // Read-only mmap on a frozen map should succeed, and upgrading to PROT_WRITE should fail.
  auto mmap_ro_result = test_helper::ScopedMMap::MMap(nullptr, getpagesize(), PROT_READ, MAP_SHARED,
                                                      mappable_map_fd.get(), 0);
  ASSERT_TRUE(mmap_ro_result.is_ok()) << strerror(mmap_ro_result.error_value());
  EXPECT_EQ(mprotect(mmap_ro_result->mapping(), getpagesize(), PROT_READ | PROT_WRITE), -1);
  EXPECT_EQ(errno, EACCES);
}

TEST_F(BpfMapTest, LockTest) {
  const char* m1 = "/sys/fs/bpf/array";
  const char* m2 = "/sys/fs/bpf/map";

  Pin(array_fd(), m1);
  Pin(map_fd(), m2);

  fbl::unique_fd fd0 = MapRetrieveExclusiveRW(m1);
  ASSERT_TRUE(fd0.is_valid());
  fbl::unique_fd fd1 = MapRetrieveExclusiveRW(m2);
  ASSERT_TRUE(fd1.is_valid());  // no conflict with fd0
  fbl::unique_fd fd2 = MapRetrieveExclusiveRW(m2);
  ASSERT_FALSE(fd2.is_valid());  // busy due to fd1
  fbl::unique_fd fd3 = MapRetrieveRO(m2);
  ASSERT_TRUE(fd3.is_valid());  // no lock taken
  fbl::unique_fd fd4 = MapRetrieveRW(m2);
  ASSERT_FALSE(fd4.is_valid());  // busy due to fd1
  fd1.reset();                   // releases exclusive lock
  fbl::unique_fd fd5 = MapRetrieveRO(m2);
  ASSERT_TRUE(fd5.is_valid());  // no lock taken
  fbl::unique_fd fd6 = MapRetrieveRW(m2);
  ASSERT_TRUE(fd6.is_valid());  // now ok
  fbl::unique_fd fd7 = MapRetrieveRO(m2);
  ASSERT_TRUE(fd7.is_valid());  // no lock taken
  fbl::unique_fd fd8 = MapRetrieveExclusiveRW(m2);
  ASSERT_FALSE(fd8.is_valid());  // busy due to fd6
}

// Verify BPF_GET_OBJ behavior on a regular file.
TEST_F(BpfMapTest, GetObjFile) {
  test_helper::ScopedTempDir temp_dir;
  std::string file_name = temp_dir.path() + "/file";
  {
    std::ofstream file(file_name);
    file << "test";
    ASSERT_TRUE(file.is_open());
  }

  fbl::unique_fd file_fd(BpfFdGet(file_name.c_str(), BPF_F_RDONLY));
  ASSERT_FALSE(file_fd.is_valid());
  EXPECT_EQ(errno, EPERM);
}

// Verify that BPF_OBJ_GET checks file permissions.
TEST_F(BpfMapTest, PinAccessCheck) {
  const char* array_path = "/sys/fs/bpf/array_access";
  Pin(array_fd(), array_path);

  const uid_t TEST_UID = 32;

  EXPECT_EQ(chmod(array_path, 0770), 0) << strerror(errno);
  EXPECT_EQ(chown(array_path, TEST_UID, TEST_UID), 0) << strerror(errno);

  EXPECT_EQ(setegid(TEST_UID), 0) << strerror(errno);
  EXPECT_EQ(seteuid(TEST_UID), 0) << strerror(errno);

  fbl::unique_fd map_fd(BpfFdGet(array_path, BPF_F_RDONLY));
  EXPECT_TRUE(map_fd.is_valid()) << strerror(errno);

  // Reset permissions and try opening the same file again. It should fail.
  EXPECT_EQ(chmod(array_path, 0), 0) << strerror(errno);
  map_fd = fbl::unique_fd(BpfFdGet(array_path, BPF_F_RDONLY));
  EXPECT_FALSE(map_fd.is_valid());

  // Restore original uid.
  EXPECT_EQ(setresuid(0, 0, 0), 0) << strerror(errno);
  EXPECT_EQ(setresgid(0, 0, 0), 0) << strerror(errno);
}

TEST_F(BpfMapTest, ArrayEpoll) {
  fbl::unique_fd epollfd(SAFE_SYSCALL(epoll_create(1)));

  struct epoll_event ev;
  ev.events = EPOLLIN | EPOLLET;

  SAFE_SYSCALL(epoll_ctl(epollfd.get(), EPOLL_CTL_ADD, array_fd(), &ev));
  ASSERT_EQ(epoll_wait(epollfd.get(), &ev, 1, 0), 1);
  ASSERT_EQ(ev.events, EPOLLERR);
}

TEST_F(BpfMapTest, ArraySelect) {
  {
    fd_set readfds = {};
    fd_set writefds = {};
    FD_SET(array_fd(), &readfds);
    ASSERT_EQ(select(FD_SETSIZE, &readfds, &writefds, nullptr, nullptr), 1);
    ASSERT_TRUE(FD_ISSET(array_fd(), &readfds));
    ASSERT_FALSE(FD_ISSET(array_fd(), &writefds));
  }

  {
    fd_set readfds = {};
    fd_set writefds = {};
    FD_SET(array_fd(), &readfds);
    FD_SET(array_fd(), &writefds);
    ASSERT_EQ(select(FD_SETSIZE, &readfds, &writefds, nullptr, nullptr), 2);
    ASSERT_TRUE(FD_ISSET(array_fd(), &readfds));
    ASSERT_TRUE(FD_ISSET(array_fd(), &writefds));
  }
}

TEST_F(BpfMapTest, HashMapEpoll) {
  fbl::unique_fd epollfd(SAFE_SYSCALL(epoll_create(1)));

  struct epoll_event ev;
  ev.events = EPOLLIN | EPOLLET;

  SAFE_SYSCALL(epoll_ctl(epollfd.get(), EPOLL_CTL_ADD, map_fd(), &ev));
  ASSERT_EQ(epoll_wait(epollfd.get(), &ev, 1, 0), 1);
  ASSERT_EQ(ev.events, EPOLLERR);
}

TEST_F(BpfMapTest, MMapRingBufTest) {
  // Can map the first page of the ringbuffer R/W
  ASSERT_THAT(test_helper::ScopedMMap::MMap(nullptr, getpagesize(), PROT_READ | PROT_WRITE,
                                            MAP_SHARED, ringbuf_fd(), 0),
              SyscallResultIsOk());
  // Cannot mmap the second page of the ringbuffer R/W
  auto mmap_2nd_page_rw_result = test_helper::ScopedMMap::MMap(
      nullptr, getpagesize(), PROT_READ | PROT_WRITE, MAP_SHARED, ringbuf_fd(), getpagesize());
  ASSERT_THAT(mmap_2nd_page_rw_result, SyscallResultIsErrno(EPERM));
  // Cannot mmap the 3rd or 4th page of the ringbuffer R/W
  auto mmap_3rd_page_rw_result = test_helper::ScopedMMap::MMap(
      nullptr, getpagesize(), PROT_READ | PROT_WRITE, MAP_SHARED, ringbuf_fd(), 2 * getpagesize());
  ASSERT_THAT(mmap_3rd_page_rw_result, SyscallResultIsErrno(EPERM));
  // Cannot mmap multiple pages starting from 0 R/W
  auto mmap_2_pages_rw_result = test_helper::ScopedMMap::MMap(
      nullptr, 2 * getpagesize(), PROT_READ | PROT_WRITE, MAP_SHARED, ringbuf_fd(), 0);
  ASSERT_THAT(mmap_2_pages_rw_result, SyscallResultIsErrno(EPERM));

  // Can mmap the second page, 3rd and 4th page RO
  for (int i = 0; i < 3; ++i) {
    auto mmap_ro = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, getpagesize(), PROT_READ, MAP_SHARED, ringbuf_fd(), (i + 1) * getpagesize()));
    // Cannot elevate permissions of read-only pages to R/W with mprotect
    EXPECT_EQ(mprotect(mmap_ro.mapping(), getpagesize(), PROT_READ | PROT_WRITE), -1);
    EXPECT_EQ(errno, EACCES);
  }

  // The full ringbuffer (consumer + producer + double-mapped data pages) can be
  // mapped read-only. mprotect(PROT_WRITE) is rejected  with EACCES for the
  // entire mapping as well as for individual pages, including page 0.
  auto mmap_4_pages_ro = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, 4 * getpagesize(), PROT_READ, MAP_SHARED, ringbuf_fd(), 0));
  EXPECT_EQ(mprotect(mmap_4_pages_ro.mapping(), getpagesize(), PROT_READ | PROT_WRITE), -1);
  EXPECT_EQ(errno, EACCES);
  EXPECT_EQ(mprotect(mmap_4_pages_ro.mapping(), 4 * getpagesize(), PROT_READ | PROT_WRITE), -1);
  EXPECT_EQ(errno, EACCES);

  // If page 0 is mapped as RO from the start, it cannot be elevated to RW via mprotect.
  auto mmap_page0_ro = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, getpagesize(), PROT_READ, MAP_SHARED, ringbuf_fd(), 0));
  EXPECT_EQ(mprotect(mmap_page0_ro.mapping(), getpagesize(), PROT_READ | PROT_WRITE), -1);
  EXPECT_EQ(errno, EACCES);
  // Cannot mmap 5 pages.
  auto mmap_5_pages_ro_result = test_helper::ScopedMMap::MMap(nullptr, 5 * getpagesize(), PROT_READ,
                                                              MAP_SHARED, ringbuf_fd(), 0);
  ASSERT_THAT(mmap_5_pages_ro_result, SyscallResultIsErrno(EINVAL));
}

TEST_F(BpfMapTest, MMapRingBufPopulate) {
  const size_t page_size = static_cast<size_t>(getpagesize());
  const off_t page_offset = static_cast<off_t>(page_size);

  // Map consumer page R/W with MAP_POPULATE.
  auto pagewr = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE, ringbuf_fd(), 0));
  // Map producer page + mirrored data pages (3 pages at offset page_size) with MAP_POPULATE.
  auto pagero = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, 3 * page_size, PROT_READ, MAP_SHARED | MAP_POPULATE, ringbuf_fd(), page_offset));
  // Map full ring buffer (4 pages at offset 0) with MAP_POPULATE.
  auto full_ro = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, 4 * page_size, PROT_READ, MAP_SHARED | MAP_POPULATE, ringbuf_fd(), 0));
  // Map just the two mirrored data pages (2 pages at offset 2 * page_size) with MAP_POPULATE.
  auto data_ro = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, 2 * page_size, PROT_READ, MAP_SHARED | MAP_POPULATE, ringbuf_fd(), 2 * page_offset));

  // Map producer + mirrored data pages with MAP_FIXED | MAP_POPULATE overwriting an existing
  // anonymous mapping (`SelectedAddress::FixedOverwrite` path).
  auto fixed_ro = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMMap::MMapAnon(3 * page_size, PROT_READ | PROT_WRITE));
  memset(fixed_ro.mapping(), 0xAA, 3 * page_size);
  void* fixed_addr = mmap(fixed_ro.mapping(), 3 * page_size, PROT_READ,
                          MAP_SHARED | MAP_FIXED | MAP_POPULATE, ringbuf_fd(), page_offset);
  ASSERT_EQ(fixed_addr, fixed_ro.mapping()) << strerror(errno);

  // MAP_FIXED_NOREPLACE | MAP_POPULATE at an occupied range must fail with EEXIST.
  EXPECT_THAT(test_helper::ScopedMMap::MMap(fixed_ro.mapping(), 3 * page_size, PROT_READ,
                                            MAP_SHARED | MAP_FIXED_NOREPLACE | MAP_POPULATE,
                                            ringbuf_fd(), page_offset),
              SyscallResultIsErrno(EEXIST));

  // Map producer + mirrored data pages with MAP_FIXED_NOREPLACE | MAP_POPULATE at an unoccupied
  // address (`SelectedAddress::Fixed` path).
  auto noreplace_slot =
      ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMapAnon(3 * page_size, PROT_NONE));
  void* noreplace_target = noreplace_slot.mapping();
  noreplace_slot.Unmap();
  auto noreplace_ro = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      noreplace_target, 3 * page_size, PROT_READ, MAP_SHARED | MAP_FIXED_NOREPLACE | MAP_POPULATE,
      ringbuf_fd(), page_offset));
  ASSERT_EQ(noreplace_ro.mapping(), noreplace_target);

  auto* consumer_pos = pagewr.as<std::atomic<size_t>>();
  auto* full_consumer_pos = full_ro.as<std::atomic<size_t>>();
  auto* producer_pos = pagero.as<std::atomic<size_t>>();
  auto* full_producer_pos = full_ro.at<std::atomic<size_t>>(page_size);
  auto* fixed_producer_pos = fixed_ro.as<std::atomic<size_t>>();
  auto* noreplace_producer_pos = noreplace_ro.as<std::atomic<size_t>>();

  auto* pagero_data1 = pagero.at<uint8_t>(page_size);
  auto* pagero_data2 = pagero.at<uint8_t>(2 * page_size);
  auto* full_data1 = full_ro.at<uint8_t>(2 * page_size);
  auto* full_data2 = full_ro.at<uint8_t>(3 * page_size);
  auto* data_page1 = data_ro.as<uint8_t>();
  auto* data_page2 = data_ro.at<uint8_t>(page_size);
  auto* fixed_data1 = fixed_ro.at<uint8_t>(page_size);
  auto* fixed_data2 = fixed_ro.at<uint8_t>(2 * page_size);
  auto* noreplace_data1 = noreplace_ro.at<uint8_t>(page_size);
  auto* noreplace_data2 = noreplace_ro.at<uint8_t>(2 * page_size);

  ASSERT_EQ(0u, consumer_pos->load(std::memory_order_acquire));
  ASSERT_EQ(0u, producer_pos->load(std::memory_order_acquire));
  ASSERT_EQ(0u, full_producer_pos->load(std::memory_order_acquire));
  ASSERT_EQ(0u, fixed_producer_pos->load(std::memory_order_acquire));
  ASSERT_EQ(0u, noreplace_producer_pos->load(std::memory_order_acquire));
  ASSERT_EQ(memcmp(pagero_data1, pagero_data2, page_size), 0);
  ASSERT_EQ(memcmp(full_data1, full_data2, page_size), 0);
  ASSERT_EQ(memcmp(data_page1, data_page2, page_size), 0);
  ASSERT_EQ(memcmp(fixed_data1, fixed_data2, page_size), 0);
  ASSERT_EQ(memcmp(noreplace_data1, noreplace_data2, page_size), 0);

  WriteToRingBuffer(42);

  ASSERT_EQ(16u, producer_pos->load(std::memory_order_acquire));
  ASSERT_EQ(16u, full_producer_pos->load(std::memory_order_acquire));
  ASSERT_EQ(16u, fixed_producer_pos->load(std::memory_order_acquire));
  ASSERT_EQ(16u, noreplace_producer_pos->load(std::memory_order_acquire));

  uint8_t* const data_pages[] = {
      pagero_data1, pagero_data2, full_data1,  full_data2,      data_page1,
      data_page2,   fixed_data1,  fixed_data2, noreplace_data1, noreplace_data2,
  };

  for (uint8_t* data : data_pages) {
    uint32_t record_length = *reinterpret_cast<uint32_t*>(data);
    EXPECT_EQ(0u, record_length & BPF_RINGBUF_BUSY_BIT);
    EXPECT_EQ(0u, record_length & BPF_RINGBUF_DISCARD_BIT);
    EXPECT_EQ(1u, record_length);
    EXPECT_EQ(42u, *(data + 8));
  }

  // Update consumer_pos through the populated R/W mapping and observe it through the 4-page RO map.
  consumer_pos->store(16u, std::memory_order_release);
  EXPECT_EQ(16u, full_consumer_pos->load(std::memory_order_acquire));

  WriteToRingBuffer(99);
  ASSERT_EQ(32u, producer_pos->load(std::memory_order_acquire));
  ASSERT_EQ(32u, full_producer_pos->load(std::memory_order_acquire));
  ASSERT_EQ(32u, fixed_producer_pos->load(std::memory_order_acquire));
  ASSERT_EQ(32u, noreplace_producer_pos->load(std::memory_order_acquire));
  for (uint8_t* data : data_pages) {
    uint32_t record_length = *reinterpret_cast<uint32_t*>(data + 16);
    EXPECT_EQ(1u, record_length);
    EXPECT_EQ(99u, *(data + 24));
  }
  EXPECT_EQ(memcmp(pagero_data1, pagero_data2, page_size), 0);
  EXPECT_EQ(memcmp(full_data1, full_data2, page_size), 0);
  EXPECT_EQ(memcmp(data_page1, data_page2, page_size), 0);
  EXPECT_EQ(memcmp(fixed_data1, fixed_data2, page_size), 0);
  EXPECT_EQ(memcmp(noreplace_data1, noreplace_data2, page_size), 0);
}

TEST_F(BpfMapTest, MMapPrivateRejected) {
  const size_t page_size = static_cast<size_t>(getpagesize());

  // BPF_MAP_TYPE_RINGBUF rejects MAP_PRIVATE at offset 0 and across mirrored ranges.
  EXPECT_THAT(
      test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_PRIVATE, ringbuf_fd(), 0),
      SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE,
                                            ringbuf_fd(), 0),
              SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ,
                                            MAP_PRIVATE | MAP_POPULATE, ringbuf_fd(), 0),
              SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, 3 * page_size, PROT_READ, MAP_PRIVATE,
                                            ringbuf_fd(), page_size),
              SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, 3 * page_size, PROT_READ,
                                            MAP_PRIVATE | MAP_POPULATE, ringbuf_fd(), page_size),
              SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, 4 * page_size, PROT_READ, MAP_PRIVATE,
                                            ringbuf_fd(), 0),
              SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, 4 * page_size, PROT_READ | PROT_WRITE,
                                            MAP_PRIVATE, ringbuf_fd(), 0),
              SyscallResultIsErrno(EINVAL));

  // BPF_MAP_TYPE_ARRAY with BPF_F_MMAPABLE also rejects MAP_PRIVATE.
  fbl::unique_fd mappable_array_fd = CreateMap(BPF_MAP_TYPE_ARRAY, sizeof(int),
                                               static_cast<uint32_t>(page_size), 1, BPF_F_MMAPABLE);
  ASSERT_TRUE(mappable_array_fd.is_valid());
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_PRIVATE,
                                            mappable_array_fd.get(), 0),
              SyscallResultIsErrno(EINVAL));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE,
                                            mappable_array_fd.get(), 0),
              SyscallResultIsErrno(EINVAL));
}

TEST_F(BpfMapTest, MMapRingBufMremapNoWriteEscalation) {
  // 1. Map the consumer page (offset 0, 1 page) with PROT_READ | PROT_WRITE.
  auto consumer_mmap = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, getpagesize(), PROT_READ | PROT_WRITE, MAP_SHARED, ringbuf_fd(), 0));

  // 2. Also map the full ring buffer read-only to observe the producer position.
  auto ro_mmap = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, 4 * getpagesize(), PROT_READ, MAP_SHARED, ringbuf_fd(), 0));

  // 3. Attempt to mremap the consumer page to grow across the producer page.
  // In Linux and Starnix, expanding a DONT_EXPAND mapping fails with EFAULT.
  void* remapped =
      mremap(consumer_mmap.mapping(), getpagesize(), 2 * getpagesize(), MREMAP_MAYMOVE);
  EXPECT_EQ(remapped, MAP_FAILED);
  EXPECT_EQ(errno, EFAULT);

  // Ensure producer position was not corrupted.
  std::atomic<unsigned long>* producer_pos = reinterpret_cast<std::atomic<unsigned long>*>(
      reinterpret_cast<uintptr_t>(ro_mmap.mapping()) + getpagesize());
  EXPECT_EQ(producer_pos->load(std::memory_order_acquire), 0u);
}

TEST_F(BpfMapTest, MMapArrayMremapFails) {
  auto mappable_map_fd = TryCreateMap(BPF_MAP_TYPE_ARRAY, sizeof(int),
                                      static_cast<uint32_t>(getpagesize()), 1, BPF_F_MMAPABLE);
  ASSERT_THAT(mappable_map_fd.get(), SyscallSucceeds());

  auto mapping = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, getpagesize(), PROT_READ | PROT_WRITE, MAP_SHARED, mappable_map_fd.get(), 0));

  // Attempt to mremap the array map mapping to grow.
  // In Linux and Starnix, expanding a DONT_EXPAND mapping fails with EFAULT.
  void* remapped = mremap(mapping.mapping(), getpagesize(), 2 * getpagesize(), MREMAP_MAYMOVE);
  EXPECT_EQ(remapped, MAP_FAILED);
  EXPECT_EQ(errno, EFAULT);
}

TEST_F(BpfMapTest, WriteRingBufTest) {
  auto pagewr = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, getpagesize(), PROT_READ | PROT_WRITE, MAP_SHARED, ringbuf_fd(), 0));
  auto pagero = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, 3 * getpagesize(), PROT_READ, MAP_SHARED, ringbuf_fd(), getpagesize()));
  std::atomic<unsigned long>* consumer_pos =
      static_cast<std::atomic<unsigned long>*>(pagewr.mapping());
  std::atomic<unsigned long>* producer_pos =
      static_cast<std::atomic<unsigned long>*>(pagero.mapping());
  uint8_t* data = static_cast<uint8_t*>(pagero.mapping()) + getpagesize();
  ASSERT_EQ(0u, consumer_pos->load(std::memory_order_acquire));
  ASSERT_EQ(0u, producer_pos->load(std::memory_order_acquire));

  WriteToRingBuffer(42);

  ASSERT_EQ(0u, consumer_pos->load(std::memory_order_acquire));
  ASSERT_EQ(16u, producer_pos->load(std::memory_order_acquire));

  uint32_t record_length = *reinterpret_cast<uint32_t*>(data);
  ASSERT_EQ(0u, record_length & BPF_RINGBUF_BUSY_BIT);
  ASSERT_EQ(0u, record_length & BPF_RINGBUF_DISCARD_BIT);
  ASSERT_EQ(1u, record_length);

  uint32_t page_offset = *reinterpret_cast<uint32_t*>(data + 4);
  ASSERT_EQ(3u, page_offset);

  uint8_t record_value = *(data + 8);
  ASSERT_EQ(42u, record_value);

  DiscardWriteToRingBuffer();

  ASSERT_EQ(0u, consumer_pos->load(std::memory_order_acquire));
  ASSERT_EQ(32u, producer_pos->load(std::memory_order_acquire));

  record_length = *reinterpret_cast<uint32_t*>(data + 16);
  ASSERT_EQ(0u, record_length & BPF_RINGBUF_BUSY_BIT);
  ASSERT_EQ(BPF_RINGBUF_DISCARD_BIT, record_length & BPF_RINGBUF_DISCARD_BIT);
}

TEST_F(BpfMapTest, IdenticalPagesRingBufTest) {
  // Map the last 2 pages, and check that they are the same after some operations on the buffer.
  auto pages = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, 2 * getpagesize(), PROT_READ, MAP_SHARED, ringbuf_fd(), 2 * getpagesize()));

  uint8_t* page1 = static_cast<uint8_t*>(pages.mapping());
  uint8_t* page2 = page1 + getpagesize();

  // Check that the pages are equal after creating the buffer.
  ASSERT_EQ(memcmp(page1, page2, getpagesize()), 0);

  for (size_t i = 0; i < 256; ++i) {
    WriteToRingBuffer(static_cast<uint8_t>(i));
  }

  // Check that they are still equals after some operations.
  ASSERT_EQ(memcmp(page1, page2, getpagesize()), 0);
}

TEST_F(BpfMapTest, RingBufferWrapAround) {
  auto pagewr = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, getpagesize(), PROT_READ | PROT_WRITE, MAP_SHARED, ringbuf_fd(), 0));
  auto pagero = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, 3 * getpagesize(), PROT_READ, MAP_SHARED, ringbuf_fd(), getpagesize()));
  std::atomic<uint32_t>* consumer_pos = static_cast<std::atomic<uint32_t>*>(pagewr.mapping());
  std::atomic<uint32_t>* producer_pos = static_cast<std::atomic<uint32_t>*>(pagero.mapping());
  uint8_t* data = static_cast<uint8_t*>(pagero.mapping()) + getpagesize();
  ASSERT_EQ(0u, consumer_pos->load(std::memory_order_acquire));
  ASSERT_EQ(0u, producer_pos->load(std::memory_order_acquire));

  struct TestMessage {
    size_t size;
    uint32_t value;
  } messages[] = {
      {
          .size = 3016,
          .value = 0x6143abcd,
      },
      // Wrap-around in the middle of the message blob.
      {
          .size = 2072,
          .value = 0xc23414f2,
      },
      {
          .size = 3072,
          .value = 0x12345678,
      },
      // Wrap-around at the edge between message header and the message itself
      // (8 + 3016 + 8 + 2072 + 8 + 3072 + 8 = 8192).
      {
          .size = 128,
          .value = 0xdeadbeef,
      },
  };

  for (const auto& message : messages) {
    // Queue a message.
    WriteToRingBufferLarge(message.value, message.size);
    uint32_t* msg_ptr =
        reinterpret_cast<uint32_t*>(data + (consumer_pos->load() + 8) % getpagesize());
    for (size_t i = 0; i < message.size / 4; ++i) {
      ASSERT_EQ(msg_ptr[i], message.value);
    }
    // Consume the message.
    uint32_t pos = producer_pos->load(std::memory_order_acquire);
    consumer_pos->store(pos, std::memory_order_release);
  }
}

TEST_F(BpfMapTest, NotificationsRingBufTest) {
  auto pagewr = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, getpagesize(), PROT_READ | PROT_WRITE, MAP_SHARED, ringbuf_fd(), 0));
  auto pagero = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, 3 * getpagesize(), PROT_READ, MAP_SHARED, ringbuf_fd(), getpagesize()));
  std::atomic<unsigned long>* consumer_pos =
      static_cast<std::atomic<unsigned long>*>(pagewr.mapping());
  std::atomic<unsigned long>* producer_pos =
      static_cast<std::atomic<unsigned long>*>(pagero.mapping());

  fbl::unique_fd epollfd(SAFE_SYSCALL(epoll_create(1)));

  struct epoll_event ev;
  ev.events = EPOLLIN | EPOLLET;

  SAFE_SYSCALL(epoll_ctl(epollfd.get(), EPOLL_CTL_ADD, ringbuf_fd(), &ev));

  // First wait should return no result.
  ASSERT_EQ(0, epoll_wait(epollfd.get(), &ev, 1, 0));

  // After a normal write, epoll should return an event.
  WriteToRingBuffer(42);
  ASSERT_EQ(1, epoll_wait(epollfd.get(), &ev, 1, 0));

  // But only once, as this is edge triggered.
  ASSERT_EQ(0, epoll_wait(epollfd.get(), &ev, 1, 0));

  // A new write will not trigger an event, as the reader is late.
  WriteToRingBuffer(42);
  ASSERT_EQ(0, epoll_wait(epollfd.get(), &ev, 1, 0));

  // Unless the event is forced through flags
  WriteToRingBuffer(42, BPF_RB_FORCE_WAKEUP);
  ASSERT_EQ(1, epoll_wait(epollfd.get(), &ev, 1, 0));

  // Let's catch up.
  consumer_pos->store(producer_pos->load(std::memory_order_acquire), std::memory_order_release);

  // Execute a write, preventing an event to run.
  WriteToRingBuffer(42, BPF_RB_NO_WAKEUP);
  ASSERT_EQ(0, epoll_wait(epollfd.get(), &ev, 1, 0));

  // A normal write will now not send an event because the client has not caught
  // up.
  WriteToRingBuffer(42);
  ASSERT_EQ(0, epoll_wait(epollfd.get(), &ev, 1, 0));

  // Let's catch up again.
  consumer_pos->store(producer_pos->load(std::memory_order_acquire), std::memory_order_release);

  // A normal write will now send an event.
  WriteToRingBuffer(42);
  EXPECT_EQ(1, epoll_wait(epollfd.get(), &ev, 1, 0));
}

TEST_F(BpfMapTest, LpmTrieNoFlag) {
  // LPM trie creation without `BPF_F_NO_PREALLOC` should fail.
  auto fd = TryCreateMap(BPF_MAP_TYPE_LPM_TRIE, 20, 4, 10, 0);
  EXPECT_FALSE(fd.is_valid());
  EXPECT_EQ(errno, EINVAL);
}

TEST_F(BpfMapTest, LpmTrie) {
  struct LpmKey {
    uint32_t prefix_len;
    uint32_t data;
  };
  fbl::unique_fd trie_fd =
      CreateMap(BPF_MAP_TYPE_LPM_TRIE, sizeof(LpmKey), sizeof(uint32_t), 10, BPF_F_NO_PREALLOC);

  struct KeyValue {
    LpmKey key;
    uint32_t value;
  };

  KeyValue entries[3] = {
      {
          .key = {
              .prefix_len = 8,
              .data = 0x0000000a,
          },
          .value = 1,
      },
      {
          .key = {
              .prefix_len = 24,
              .data = 0x000a000a,
          },
          .value = 2,
      },

      {
          .key = {
              .prefix_len = 32,
              .data = 0x7b0a000a,
          },
          .value = 3,
      },
  };

  for (const auto& entry : entries) {
    bpf_attr attr = {
        .map_fd = (unsigned)trie_fd.get(),
        .key = (uintptr_t)(&entry.key),
        .value = (uintptr_t)(&entry.value),
    };
    EXPECT_EQ(bpf(BPF_MAP_UPDATE_ELEM, &attr), 0) << strerror(errno);
  }

  KeyValue tests[3] = {
      {
          .key = {
              .prefix_len = 32,
              .data = 0x7b0a000a,
          },
          .value = 3,
      },
      {
          .key = {
              .prefix_len = 32,
              .data = 0xc80a000a,
          },
          .value = 2,
      },
      {
          .key = {
              .prefix_len = 32,
              .data = 0x01000c0a,
          },
          .value = 1,
      },
  };

  for (const auto& test : tests) {
    uint32_t value;
    bpf_attr attr = {
        .map_fd = (unsigned)trie_fd.get(),
        .key = (uintptr_t)(&test.key),
        .value = (uintptr_t)(&value),
    };
    EXPECT_EQ(bpf(BPF_MAP_LOOKUP_ELEM, &attr), 0) << strerror(errno);
    EXPECT_EQ(value, test.value);
  }
}

TEST_F(BpfMapTest, CannotUpdatePinnedMapWithReadOnlyFd) {
  const char* pin_path = "/sys/fs/bpf/my_map_perms";

  // Pin the array map that was created during test setup.
  Pin(array_fd(), pin_path);

  // Get a read-only file descriptor for the pinned map via BPF_OBJ_GET using the BPF_F_RDONLY flag.
  fbl::unique_fd ro_map_fd = MapRetrieveRO(pin_path);
  ASSERT_TRUE(ro_map_fd.is_valid());

  // Try to update an element in the map using the read-only file descriptor. This should fail with
  // EPERM.
  uint32_t key = 0;
  uint32_t value = 42;
  union bpf_attr update_attr = {};
  update_attr.map_fd = static_cast<uint32_t>(ro_map_fd.get());
  update_attr.key = reinterpret_cast<uint64_t>(&key);
  update_attr.value = reinterpret_cast<uint64_t>(&value);
  update_attr.flags = BPF_ANY;

  EXPECT_THAT(bpf(BPF_MAP_UPDATE_ELEM, &update_attr), SyscallFailsWithErrno(EPERM));

  // Clean up.
  EXPECT_THAT(unlink(pin_path), SyscallSucceeds());
}

TEST_F(BpfMapTest, CannotLookUpPinnedMapWithWriteOnlyFd) {
  const char* pin_path = "/sys/fs/bpf/my_map_perms";

  // Pin the array map that was created during test setup.
  Pin(array_fd(), pin_path);

  // Get a write-only file descriptor for the pinned map via BPF_OBJ_GET using the BPF_F_WRONLY
  // flag.
  fbl::unique_fd wo_map_fd = BpfFdGet(pin_path, BPF_F_WRONLY);
  ASSERT_TRUE(wo_map_fd.is_valid());

  // Try to look up an element in the map using the write-only file descriptor. This should fail
  // with EPERM.
  uint32_t key = 0;
  std::vector<uint8_t> value(kArrayMapValueSize);
  union bpf_attr lookup_attr = {};
  lookup_attr.map_fd = static_cast<uint32_t>(wo_map_fd.get());
  lookup_attr.key = reinterpret_cast<uint64_t>(&key);
  lookup_attr.value = reinterpret_cast<uint64_t>(value.data());

  EXPECT_THAT(bpf(BPF_MAP_LOOKUP_ELEM, &lookup_attr), SyscallFailsWithErrno(EPERM));

  // Clean up.
  EXPECT_THAT(unlink(pin_path), SyscallSucceeds());
}

TEST_F(BpfMapTest, PinnedMapRespectsOpenFlags) {
  const char* pin_path = "/sys/fs/bpf/pinned_open_flags";

  int key = 1;
  int value = 42;
  ASSERT_THAT(MapUpdate(map_fd(), &key, &value), SyscallSucceeds());

  ASSERT_NO_FATAL_FAILURE(Pin(map_fd(), pin_path));
  auto cleanup_pin = fit::defer([&]() { EXPECT_THAT(unlink(pin_path), SyscallSucceeds()); });

  {
    SCOPED_TRACE("BPF_F_RDONLY");
    fbl::unique_fd ro_fd = MapRetrieveRO(pin_path);
    ASSERT_THAT(ro_fd.get(), SyscallSucceeds());
    ExpectReadOnlyMapFd(ro_fd.get(), map_fd(), key);
  }

  {
    SCOPED_TRACE("BPF_F_WRONLY");
    fbl::unique_fd wo_fd = BpfFdGet(pin_path, BPF_F_WRONLY);
    ASSERT_THAT(wo_fd.get(), SyscallSucceeds());
    ExpectWriteOnlyMapFd(wo_fd.get(), key);
  }

  // Conflicting or unrecognized file_flags must be rejected with EINVAL.
  EXPECT_THAT(BpfFdGet(pin_path, BPF_F_RDONLY | BPF_F_WRONLY).get(), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(BpfFdGet(pin_path, BPF_F_NO_PREALLOC).get(), SyscallFailsWithErrno(EINVAL));
}

TEST_F(BpfTestBase, CreateMapRespectsOpenFlags) {
  const size_t page_size = static_cast<size_t>(getpagesize());
  EXPECT_THAT(TryCreateMap(BPF_MAP_TYPE_ARRAY, sizeof(int), static_cast<uint32_t>(page_size), 1,
                           BPF_F_RDONLY | BPF_F_WRONLY)
                  .get(),
              SyscallFailsWithErrno(EINVAL));

  fbl::unique_fd ro_map =
      TryCreateMap(BPF_MAP_TYPE_ARRAY, sizeof(int), static_cast<uint32_t>(page_size), 1,
                   BPF_F_MMAPABLE | BPF_F_RDONLY);
  ASSERT_THAT(ro_map.get(), SyscallSucceeds());

  // BPF_F_RDONLY is FD-scoped: it must be stripped from map_flags and must not block writes or
  // mappings on a separately opened read-write descriptor.
  auto ro_info = GetMapInfo(ro_map.get());
  ASSERT_THAT(ro_info, SyscallResultIsOk());
  EXPECT_EQ(ro_info->map_flags, static_cast<uint32_t>(BPF_F_MMAPABLE));

  fbl::unique_fd rw_map = MapGetFdById(ro_info->id);
  ASSERT_THAT(rw_map.get(), SyscallSucceeds());
  int key = 0;
  std::vector<uint8_t> val(page_size, 1);
  EXPECT_THAT(MapUpdate(rw_map.get(), &key, val.data()), SyscallSucceeds());

  // Element operations on the read-only FD allow reads and reject writes with EPERM.
  std::vector<uint8_t> ro_val(page_size, 0);
  EXPECT_THAT(MapLookup(ro_map.get(), &key, ro_val.data()), SyscallSucceeds());
  EXPECT_EQ(ro_val, val);
  int next_key = -1;
  EXPECT_THAT(MapGetNextKey(ro_map.get(), &next_key), SyscallSucceeds());
  EXPECT_EQ(next_key, 0);
  EXPECT_THAT(MapUpdate(ro_map.get(), &key, val.data()), SyscallFailsWithErrno(EPERM));
  EXPECT_THAT(MapDelete(ro_map.get(), &key), SyscallFailsWithErrno(EPERM));

  // The read-write FD can still create a shared read-only mapping of the map.
  EXPECT_THAT(
      test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_SHARED, rw_map.get(), 0),
      SyscallResultIsOk());

  // Linux rejects read-only MAP_SHARED mmaps of read-only BPF map FDs with EINVAL, and rejects
  // writable MAP_SHARED mmaps with EACCES.
  EXPECT_THAT(
      test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_SHARED, ro_map.get(), 0),
      SyscallResultIsErrno(EINVAL));

  // Evaluate inline so any unexpected writable mapping is unmapped before checking freeze.
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED,
                                            ro_map.get(), 0),
              SyscallResultIsErrno(EACCES));
  EXPECT_THAT(MapFreeze(ro_map.get()), SyscallFailsWithErrno(EPERM));

  // Failed freeze via a read-only FD must leave the map writable via the RW FD.
  std::vector<uint8_t> val2(page_size, 2);
  EXPECT_THAT(MapUpdate(rw_map.get(), &key, val2.data()), SyscallSucceeds());

  // BPF_F_WRONLY is FD-scoped: a write-only mappable map FD rejects MAP_SHARED mmaps with EACCES,
  // strips BPF_F_WRONLY from map_flags, does not restrict a separate RW FD, and allows freezing.
  fbl::unique_fd wo_map =
      TryCreateMap(BPF_MAP_TYPE_ARRAY, sizeof(int), static_cast<uint32_t>(page_size), 1,
                   BPF_F_MMAPABLE | BPF_F_WRONLY);
  ASSERT_THAT(wo_map.get(), SyscallSucceeds());
  EXPECT_THAT(
      test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ, MAP_SHARED, wo_map.get(), 0),
      SyscallResultIsErrno(EACCES));
  EXPECT_THAT(test_helper::ScopedMMap::MMap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_SHARED,
                                            wo_map.get(), 0),
              SyscallResultIsErrno(EACCES));

  auto wo_info = GetMapInfo(wo_map.get());
  ASSERT_THAT(wo_info, SyscallResultIsOk());
  EXPECT_EQ(wo_info->map_flags, static_cast<uint32_t>(BPF_F_MMAPABLE));

  fbl::unique_fd wo_rw_map = MapGetFdById(wo_info->id);
  ASSERT_THAT(wo_rw_map.get(), SyscallSucceeds());
  EXPECT_THAT(MapUpdate(wo_map.get(), &key, val.data()), SyscallSucceeds());
  std::vector<uint8_t> out_val(page_size, 0);
  EXPECT_THAT(MapLookup(wo_map.get(), &key, out_val.data()), SyscallFailsWithErrno(EPERM));
  int wo_next_key = -1;
  EXPECT_THAT(MapGetNextKey(wo_map.get(), &wo_next_key), SyscallFailsWithErrno(EPERM));
  EXPECT_THAT(MapLookup(wo_rw_map.get(), &key, out_val.data()), SyscallSucceeds());
  EXPECT_EQ(out_val, val);

  EXPECT_THAT(MapFreeze(wo_map.get()), SyscallSucceeds());
  EXPECT_THAT(MapUpdate(wo_map.get(), &key, val.data()), SyscallFailsWithErrno(EPERM));
  EXPECT_THAT(MapUpdate(wo_rw_map.get(), &key, val.data()), SyscallFailsWithErrno(EPERM));

  // RINGBUF and SK_STORAGE reject FD-scoped open flags on creation.
  for (uint32_t open_flag :
       {static_cast<uint32_t>(BPF_F_RDONLY), static_cast<uint32_t>(BPF_F_WRONLY)}) {
    EXPECT_THAT(
        TryCreateMap(BPF_MAP_TYPE_RINGBUF, 0, 0, static_cast<uint32_t>(page_size), open_flag).get(),
        SyscallFailsWithErrno(EINVAL));
  }
  fbl::unique_fd btf_fd = LoadIntBtf();
  ASSERT_THAT(btf_fd.get(), SyscallSucceeds());
  ASSERT_THAT(TryCreateSkStorageMap(btf_fd.get(), BPF_F_NO_PREALLOC).get(), SyscallSucceeds());
  EXPECT_THAT(TryCreateSkStorageMap(btf_fd.get(), BPF_F_NO_PREALLOC | BPF_F_RDONLY).get(),
              SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(TryCreateSkStorageMap(btf_fd.get(), BPF_F_NO_PREALLOC | BPF_F_WRONLY).get(),
              SyscallFailsWithErrno(EINVAL));
}

TEST_F(BpfTestBase, CreateMapRejectsUnsupportedFlags) {
  const uint32_t page_size = static_cast<uint32_t>(getpagesize());
  for (uint32_t flags : {
           static_cast<uint32_t>(BPF_F_PATH_FD),
           static_cast<uint32_t>(BPF_F_LINK),
           static_cast<uint32_t>(BPF_F_NO_COMMON_LRU),
           static_cast<uint32_t>(BPF_F_MMAPABLE | BPF_F_PATH_FD),
           static_cast<uint32_t>(BPF_F_RDONLY | BPF_F_PATH_FD),
           1u << 31,
       }) {
    EXPECT_THAT(TryCreateMap(BPF_MAP_TYPE_ARRAY, sizeof(int), page_size, 1, flags).get(),
                SyscallFailsWithErrno(EINVAL))
        << "flags=0x" << std::hex << flags;
  }
}

TEST_F(BpfTestBase, NonBpfFdReturnsEinvalAndClosedFdMatchesLinux) {
  fbl::unique_fd non_bpf_fd(open("/dev/null", O_RDWR));
  ASSERT_THAT(non_bpf_fd.get(), SyscallSucceeds());

  fbl::unique_fd opath_fd(open("/dev/null", O_PATH));
  ASSERT_THAT(opath_fd.get(), SyscallSucceeds());

  fbl::unique_fd unix_sock(socket(AF_UNIX, SOCK_DGRAM, 0));
  ASSERT_THAT(unix_sock.get(), SyscallSucceeds());

  fbl::unique_fd inet_sock(socket(AF_INET, SOCK_DGRAM, 0));
  ASSERT_THAT(inet_sock.get(), SyscallSucceeds());

  // Open and close `temp_fd` last so no subsequent setup call reuses `closed_fd`.
  fbl::unique_fd temp_fd(open("/dev/null", O_RDWR));
  ASSERT_THAT(temp_fd.get(), SyscallSucceeds());
  int closed_fd = temp_fd.get();
  temp_fd.reset();

  struct Case {
    const char* name;
    int fd;
    int map_and_prog_errno;
    int get_info_errno;
    int pin_errno;
  };
  for (const Case& tc : {
           Case{"non_bpf_fd", non_bpf_fd.get(), EINVAL, EINVAL, EINVAL},
           Case{"closed_fd", closed_fd, EBADF, EBADFD, EINVAL},
           Case{"opath_fd", opath_fd.get(), EBADF, EBADFD, EINVAL},
       }) {
    SCOPED_TRACE(tc.name);

    int key = 0;
    int value = 1;
    EXPECT_THAT(MapLookup(tc.fd, &key, &value), SyscallFailsWithErrno(tc.map_and_prog_errno));
    EXPECT_THAT(MapUpdate(tc.fd, &key, &value), SyscallFailsWithErrno(tc.map_and_prog_errno));
    EXPECT_THAT(MapDelete(tc.fd, &key), SyscallFailsWithErrno(tc.map_and_prog_errno));
    EXPECT_THAT(MapGetNextKey(tc.fd, &key), SyscallFailsWithErrno(tc.map_and_prog_errno));
    EXPECT_THAT(MapFreeze(tc.fd), SyscallFailsWithErrno(tc.map_and_prog_errno));

    bpf_map_info info = {};
    bpf_attr info_attr;
    memset(&info_attr, 0, sizeof(info_attr));
    info_attr.info.bpf_fd = static_cast<uint32_t>(tc.fd);
    info_attr.info.info_len = sizeof(info);
    info_attr.info.info = reinterpret_cast<uint64_t>(&info);
    EXPECT_THAT(bpf(BPF_OBJ_GET_INFO_BY_FD, &info_attr), SyscallFailsWithErrno(tc.get_info_errno));

    bpf_attr pin_attr;
    memset(&pin_attr, 0, sizeof(pin_attr));
    pin_attr.pathname = reinterpret_cast<uint64_t>("/sys/fs/bpf/non_bpf_pin");
    pin_attr.bpf_fd = static_cast<uint32_t>(tc.fd);
    EXPECT_THAT(bpf(BPF_OBJ_PIN, &pin_attr), SyscallFailsWithErrno(tc.pin_errno));

    bpf_attr run_attr;
    memset(&run_attr, 0, sizeof(run_attr));
    run_attr.test.prog_fd = static_cast<uint32_t>(tc.fd);
    EXPECT_THAT(bpf(BPF_PROG_RUN, &run_attr), SyscallFailsWithErrno(tc.map_and_prog_errno));

    bpf_insn pseudo_map_prog[] = {
        BPF_LOAD_MAP(1, tc.fd),
        BPF_MOV_IMM(0, 0),
        BPF_RETURN(),
    };
    EXPECT_THAT(
        TryLoadProgram(pseudo_map_prog, std::size(pseudo_map_prog), BPF_PROG_TYPE_SOCKET_FILTER, 0)
            .get(),
        SyscallFailsWithErrno(tc.map_and_prog_errno));

    int attach_fd = tc.fd;
    EXPECT_THAT(
        setsockopt(unix_sock.get(), SOL_SOCKET, SO_ATTACH_BPF, &attach_fd, sizeof(attach_fd)),
        SyscallFailsWithErrno(tc.map_and_prog_errno));
    EXPECT_THAT(
        setsockopt(inet_sock.get(), SOL_SOCKET, SO_ATTACH_BPF, &attach_fd, sizeof(attach_fd)),
        SyscallFailsWithErrno(tc.map_and_prog_errno));
  }

  // Mismatched BPF object FDs (and non-pinnable BTF FDs) must fail with EINVAL.
  fbl::unique_fd map_fd = CreateMap(BPF_MAP_TYPE_ARRAY, sizeof(int), sizeof(int), 1);
  ASSERT_THAT(map_fd.get(), SyscallSucceeds());

  bpf_insn simple_prog[] = {
      BPF_MOV_IMM(0, 0),
      BPF_RETURN(),
  };
  fbl::unique_fd prog_fd =
      TryLoadProgram(simple_prog, std::size(simple_prog), BPF_PROG_TYPE_SOCKET_FILTER, 0);
  ASSERT_THAT(prog_fd.get(), SyscallSucceeds());

  fbl::unique_fd btf_fd = LoadIntBtf();
  ASSERT_THAT(btf_fd.get(), SyscallSucceeds());

  {
    int key = 0;
    int value = 1;
    EXPECT_THAT(MapLookup(prog_fd.get(), &key, &value), SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(MapUpdate(prog_fd.get(), &key, &value), SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(MapDelete(prog_fd.get(), &key), SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(MapGetNextKey(prog_fd.get(), &key), SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(MapFreeze(prog_fd.get()), SyscallFailsWithErrno(EINVAL));

    bpf_insn prog_as_map[] = {
        BPF_LOAD_MAP(1, prog_fd.get()),
        BPF_MOV_IMM(0, 0),
        BPF_RETURN(),
    };
    EXPECT_THAT(
        TryLoadProgram(prog_as_map, std::size(prog_as_map), BPF_PROG_TYPE_SOCKET_FILTER, 0).get(),
        SyscallFailsWithErrno(EINVAL));

    bpf_attr run_attr;
    memset(&run_attr, 0, sizeof(run_attr));
    run_attr.test.prog_fd = static_cast<uint32_t>(map_fd.get());
    EXPECT_THAT(bpf(BPF_PROG_RUN, &run_attr), SyscallFailsWithErrno(EINVAL));

    int raw_map_fd = map_fd.get();
    EXPECT_THAT(
        setsockopt(unix_sock.get(), SOL_SOCKET, SO_ATTACH_BPF, &raw_map_fd, sizeof(raw_map_fd)),
        SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(
        setsockopt(inet_sock.get(), SOL_SOCKET, SO_ATTACH_BPF, &raw_map_fd, sizeof(raw_map_fd)),
        SyscallFailsWithErrno(EINVAL));

    bpf_attr pin_attr;
    memset(&pin_attr, 0, sizeof(pin_attr));
    pin_attr.pathname = reinterpret_cast<uint64_t>("/sys/fs/bpf/btf_pin");
    pin_attr.bpf_fd = static_cast<uint32_t>(btf_fd.get());
    EXPECT_THAT(bpf(BPF_OBJ_PIN, &pin_attr), SyscallFailsWithErrno(EINVAL));
    EXPECT_THAT(MapLookup(btf_fd.get(), &key, &value), SyscallFailsWithErrno(EINVAL));
    run_attr.test.prog_fd = static_cast<uint32_t>(btf_fd.get());
    EXPECT_THAT(bpf(BPF_PROG_RUN, &run_attr), SyscallFailsWithErrno(EINVAL));
  }
}

class BpfPinTest : public BpfMapTest {
 protected:
  void SetUp() override {
    BpfMapTest::SetUp();
    if (IsSkipped() || HasFatalFailure()) {
      return;
    }
    auto mount_res = test_helper::ScopedMount::Mount("bpf", bpffs_dir_.path(), "bpf");
    ASSERT_TRUE(mount_res.is_ok()) << strerror(mount_res.error_value());
    bpffs_mount_ = std::move(mount_res.value());
  }

  const std::string& bpffs_path() const { return bpffs_dir_.path(); }

 private:
  // Declare `bpffs_dir_` before `bpffs_mount_` so the mount unmounts before removing the directory.
  test_helper::ScopedTempDir bpffs_dir_;
  test_helper::ScopedMount bpffs_mount_;
};

TEST_F(BpfPinTest, PinOnReadOnlyMountReturnsErofs) {
  std::string existing_pin = bpffs_path() + "/ro_mount_existing";
  ASSERT_NO_FATAL_FAILURE(Pin(map_fd(), existing_pin.c_str()));

  test_helper::ScopedTempDir ro_mount_dir;
  auto ro_mount = ASSERT_RESULT_SUCCESS_AND_RETURN(
      test_helper::ScopedMount::Mount(bpffs_path(), ro_mount_dir.path(), "", MS_BIND));
  ASSERT_THAT(mount(nullptr, ro_mount_dir.path().c_str(), nullptr, MS_REMOUNT | MS_BIND | MS_RDONLY,
                    nullptr),
              SyscallSucceeds());

  std::string new_ro_pin = ro_mount_dir.path() + "/ro_mount_new";
  std::string existing_ro_pin = ro_mount_dir.path() + "/ro_mount_existing";
  EXPECT_THAT(TryPin(map_fd(), new_ro_pin.c_str()), SyscallFailsWithErrno(EROFS));
  EXPECT_THAT(TryPin(map_fd(), existing_ro_pin.c_str()), SyscallFailsWithErrno(EEXIST));
}

TEST_F(BpfPinTest, PinChecksParentDirWritePermission) {
  // Make the mount root 0755 so unprivileged children can traverse it while lacking write
  // permission on it.
  ASSERT_THAT(chmod(bpffs_path().c_str(), 0755), SyscallSucceeds());

  std::string pin_path = bpffs_path() + "/blocked";
  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(1000, 1000));

    EXPECT_THAT(TryPin(map_fd(), pin_path.c_str()), SyscallFailsWithErrno(EACCES));
  });
  ASSERT_TRUE(fork_helper.WaitForChildren());
}

TEST_F(BpfPinTest, PinAppliesUmaskAndInheritsSetgidGroup) {
  ASSERT_THAT(chmod(bpffs_path().c_str(), 0755), SyscallSucceeds());

  std::string dir_path = bpffs_path() + "/pin_sgid_dir";
  std::string pin_path = dir_path + "/child_pin";
  ASSERT_THAT(mkdir(dir_path.c_str(), 0777), SyscallSucceeds());
  ASSERT_THAT(chown(dir_path.c_str(), 0, 2000), SyscallSucceeds());
  ASSERT_THAT(chmod(dir_path.c_str(), 02777), SyscallSucceeds());

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&] {
    ASSERT_TRUE(test_helper::SwitchToUnprivilegedUser(1000, 1000));
    umask(0200);

    ASSERT_THAT(TryPin(map_fd(), pin_path.c_str()), SyscallSucceeds());
  });
  ASSERT_TRUE(fork_helper.WaitForChildren());

  struct stat st = {};
  ASSERT_THAT(stat(pin_path.c_str(), &st), SyscallSucceeds());
  EXPECT_EQ(st.st_uid, 1000u);
  EXPECT_EQ(st.st_gid, 2000u);
  EXPECT_EQ(st.st_mode & 07777, 0400u);
}

TEST_F(BpfPinTest, PinRejectsNonZeroFileFlagsAndPathFd) {
  std::string flags_pin_path = bpffs_path() + "/pin_invalid_flags";
  EXPECT_THAT(TryPin(map_fd(), flags_pin_path.c_str(), BPF_F_RDONLY),
              SyscallFailsWithErrno(EINVAL));

  std::string path_fd_pin_path = bpffs_path() + "/pin_invalid_path_fd";
  EXPECT_THAT(TryPin(map_fd(), path_fd_pin_path.c_str(), /*file_flags=*/0, /*path_fd=*/1),
              SyscallFailsWithErrno(EINVAL));
}

TEST_F(BpfPinTest, PinRejectsInvalidPaths) {
  EXPECT_THAT(TryPin(map_fd(), ""), SyscallFailsWithErrno(ENOENT));

  std::string trailing_slash = bpffs_path() + "/trailing_slash/";
  EXPECT_THAT(TryPin(map_fd(), trailing_slash.c_str()), SyscallFailsWithErrno(ENOENT));

  std::string existing_pin = bpffs_path() + "/existing_file";
  ASSERT_NO_FATAL_FAILURE(Pin(map_fd(), existing_pin.c_str()));
  std::string under_file = existing_pin + "/child";
  EXPECT_THAT(TryPin(map_fd(), under_file.c_str()), SyscallFailsWithErrno(ENOTDIR));
}

TEST_F(BpfMapTest, ObjGetInfoByFdOnlyWritesRequestedSize) {
  // Allocate two pages, and make the second page inaccessible to catch out-of-bounds writes.
  size_t page_size = getpagesize();
  void* mem = mmap(NULL, page_size * 2, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(mem, MAP_FAILED);
  ASSERT_EQ(mprotect((char*)mem + page_size, page_size, PROT_NONE), 0);

  // Create a user struct with byte size 8, smaller than the full info struct.
  // Place it at the very end of the first page.
  struct my_bpf_attr {
    uint32_t bpf_fd;
    uint32_t info_len;
  } __attribute__((aligned(8)));

  if (sizeof(struct my_bpf_attr) >= sizeof(((union bpf_attr*)0)->info)) {
    GTEST_SKIP() << "my_bpf_attr must be smaller than the full info struct to test overflow";
  }

  struct my_bpf_attr* info_attr =
      (struct my_bpf_attr*)((char*)mem + page_size - sizeof(struct my_bpf_attr));
  info_attr->bpf_fd = static_cast<uint32_t>(array_fd());
  info_attr->info_len = 0;  // Don't need to provide an info buffer

  // Call BPF_OBJ_GET_INFO_BY_FD with size 8. Since the struct is placed at the end of the
  // first page and the second page is inaccessible, any access beyond the requested 8 bytes will
  // cause a fault.
  int ret = static_cast<int>(
      syscall(SYS_bpf, BPF_OBJ_GET_INFO_BY_FD, info_attr, sizeof(struct my_bpf_attr)));

  EXPECT_THAT(ret, SyscallSucceeds())
      << "BPF_OBJ_GET_INFO_BY_FD accessed memory beyond the requested size";

  munmap(mem, page_size * 2);
}

TEST_F(BpfTestBase, DivByZeroConstant) {
  const uint8_t kDivByZeroCodes[] = {
      BPF_ALU | BPF_DIV | BPF_K,
      BPF_ALU64 | BPF_DIV | BPF_K,
  };
  for (uint8_t code : kDivByZeroCodes) {
    bpf_insn prog[] = {
        BPF_MOV_IMM(0, 42),
        // r0 /= 0
        bpf_insn{
            .code = code,
            .dst_reg = 0,
            .src_reg = 0,
            .off = 0,
            .imm = 0,
        },
        BPF_RETURN(),
    };
    fbl::unique_fd prog_fd = TryLoadProgram(prog, std::size(prog), BPF_PROG_TYPE_SOCKET_FILTER, 0);
    EXPECT_THAT(prog_fd.get(), SyscallFailsWithErrno(EINVAL));
  }
}

TEST_F(BpfTestBase, ModByZeroConstant) {
  const uint8_t kModByZeroCodes[] = {
      BPF_ALU | BPF_MOD | BPF_K,
      BPF_ALU64 | BPF_MOD | BPF_K,
  };
  for (uint8_t code : kModByZeroCodes) {
    bpf_insn prog[] = {
        BPF_MOV_IMM(0, 42),
        // r0 %= 0
        bpf_insn{
            .code = code,
            .dst_reg = 0,
            .src_reg = 0,
            .off = 0,
            .imm = 0,
        },
        BPF_RETURN(),
    };
    fbl::unique_fd prog_fd = TryLoadProgram(prog, std::size(prog), BPF_PROG_TYPE_SOCKET_FILTER, 0);
    EXPECT_THAT(prog_fd.get(), SyscallFailsWithErrno(EINVAL));
  }
}

TEST_F(BpfTestBase, ShiftOutOfBound) {
  const std::pair<uint8_t, int32_t> kInvalidShifts[] = {
      {BPF_ALU | BPF_LSH | BPF_K, 32},
      {BPF_ALU | BPF_RSH | BPF_K, -1},
      {BPF_ALU64 | BPF_LSH | BPF_K, 64},
      {BPF_ALU64 | BPF_ARSH | BPF_K, -1},
  };
  for (const auto& [code, imm] : kInvalidShifts) {
    bpf_insn prog[] = {
        BPF_MOV_IMM(0, 1),
        bpf_insn{
            .code = code,
            .dst_reg = 0,
            .src_reg = 0,
            .off = 0,
            .imm = imm,
        },
        BPF_RETURN(),
    };
    fbl::unique_fd prog_fd = TryLoadProgram(prog, std::size(prog), BPF_PROG_TYPE_SOCKET_FILTER, 0);
    EXPECT_THAT(prog_fd.get(), SyscallFailsWithErrno(EINVAL));
  }
}

TEST_F(BpfTestBase, ContextUnalignedRead) {
  bpf_insn unaligned_prog[] = {
      // r0 = *(uint32_t*)(r1 + 1) - unaligned read from __sk_buff.
      BPF_LOAD_OFFSET(0, 1, 1),
      BPF_RETURN(),
  };
  fbl::unique_fd prog_fd =
      TryLoadProgram(unaligned_prog, std::size(unaligned_prog), BPF_PROG_TYPE_SOCKET_FILTER, 0);
  EXPECT_THAT(prog_fd.get(), SyscallFailsWithErrno(EACCES));

  // Variable-offset read from __sk_buff must also be rejected, even when aligned and in bounds.
  bpf_insn variable_offset_prog[] = {
      // r2 = *(uint32_t*)(r1 + 0)
      BPF_LOAD_OFFSET(2, 1, 0),
      // r2 &= 4 (so r2 is 0 or 4, both aligned 4-byte __sk_buff fields)
      bpf_insn{
          .code = BPF_ALU64 | BPF_AND | BPF_K,
          .dst_reg = 2,
          .src_reg = 0,
          .off = 0,
          .imm = 4,
      },
      // r1 += r2
      bpf_insn{
          .code = BPF_ALU64 | BPF_ADD | BPF_X,
          .dst_reg = 1,
          .src_reg = 2,
          .off = 0,
          .imm = 0,
      },
      // r0 = *(uint32_t*)(r1 + 0)
      BPF_LOAD_OFFSET(0, 1, 0),
      BPF_RETURN(),
  };
  prog_fd = TryLoadProgram(variable_offset_prog, std::size(variable_offset_prog),
                           BPF_PROG_TYPE_SOCKET_FILTER, 0);
  EXPECT_THAT(prog_fd.get(), SyscallFailsWithErrno(EACCES));
}

TEST_F(BpfTestBase, LdAbsUninitializedR0) {
  bpf_insn prog[] = {
      // r6 = r1 (BPF_LD | BPF_ABS expects skb in r6).
      BPF_MOV_REG(6, 1),
      // r0 = *(uint8_t*)(skb->data + 0) without initializing r0 first.
      bpf_insn{
          .code = BPF_LD | BPF_B | BPF_ABS,
          .dst_reg = 0,
          .src_reg = 0,
          .off = 0,
          .imm = 0,
      },
      BPF_RETURN(),
  };
  fbl::unique_fd prog_fd = TryLoadProgram(prog, std::size(prog), BPF_PROG_TYPE_SOCKET_FILTER, 0);
  EXPECT_THAT(prog_fd.get(), SyscallSucceeds());
}

TEST_F(BpfMapTest, PointerHugeOffset) {
  bpf_insn prog[] = {
      // *(uint32_t*)(r10 - 4) = 0
      bpf_insn{
          .code = BPF_ST | BPF_MEM | BPF_W,
          .dst_reg = 10,
          .src_reg = 0,
          .off = -4,
          .imm = 0,
      },
      BPF_MOV_REG(2, 10),
      BPF_ADD_IMM(2, -4),
      BPF_LOAD_MAP(1, array_fd()),
      BPF_CALL_EXTERNAL(BPF_FUNC_map_lookup_elem),
      bpf_insn{
          .code = BPF_JMP | BPF_JEQ | BPF_K,
          .dst_reg = 0,
          .src_reg = 0,
          .off = 6,
          .imm = 0,
      },
      BPF_MOV_REG(6, 0),
      // r1 = 1ULL << 32 (exceeds the 1 << 29 pointer offset limit)
      bpf_insn{
          .code = BPF_LD | BPF_DW | BPF_IMM,
          .dst_reg = 1,
          .src_reg = 0,
          .off = 0,
          .imm = 0,
      },
      bpf_insn{
          .code = 0,
          .dst_reg = 0,
          .src_reg = 0,
          .off = 0,
          .imm = 1,
      },
      // Add and then subtract `r1` so the pointer returns in bounds before the dereference,
      // verifying that `1 << 29` is enforced at the pointer-arithmetic step itself.
      // r6 += r1
      bpf_insn{
          .code = BPF_ALU64 | BPF_ADD | BPF_X,
          .dst_reg = 6,
          .src_reg = 1,
          .off = 0,
          .imm = 0,
      },
      // r6 -= r1
      bpf_insn{
          .code = BPF_ALU64 | BPF_SUB | BPF_X,
          .dst_reg = 6,
          .src_reg = 1,
          .off = 0,
          .imm = 0,
      },
      // r0 = *(uint32_t*)(r6 + 0)
      BPF_LOAD_OFFSET(0, 6, 0),
      BPF_MOV_IMM(0, 0),
      BPF_RETURN(),
  };
  fbl::unique_fd prog_fd = TryLoadProgram(prog, std::size(prog), BPF_PROG_TYPE_SOCKET_FILTER, 0);
  EXPECT_THAT(prog_fd.get(), SyscallFailsWithErrno(EINVAL));
}

TEST_F(BpfTestBase, PointerLeakByEnd) {
  bpf_insn ptr_swap_prog[] = {
      // r0 = r10 (frame pointer)
      BPF_MOV_REG(0, 10),
      // r0 = htobe64(r0)
      bpf_insn{
          .code = BPF_ALU | BPF_END | BPF_TO_BE,
          .dst_reg = 0,
          .src_reg = 0,
          .off = 0,
          .imm = 64,
      },
      BPF_MOV_IMM(0, 0),
      BPF_RETURN(),
  };

  // Byte-swapping a pointer register is permitted (coercing the register to an unknown scalar)
  // when the caller holds CAP_SYS_ADMIN or CAP_PERFMON.
  fbl::unique_fd prog_fd =
      TryLoadProgram(ptr_swap_prog, std::size(ptr_swap_prog), BPF_PROG_TYPE_SOCKET_FILTER, 0);
  EXPECT_THAT(prog_fd.get(), SyscallSucceeds());

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&]() {
    test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
    fbl::unique_fd prog_fd =
        TryLoadProgram(ptr_swap_prog, std::size(ptr_swap_prog), BPF_PROG_TYPE_SOCKET_FILTER, 0);
    EXPECT_THAT(prog_fd.get(), SyscallSucceeds());
  });
  EXPECT_TRUE(fork_helper.WaitForChildren());

  // Without CAP_SYS_ADMIN or CAP_PERFMON (retaining CAP_BPF to load the program), byte-swapping a
  // pointer register must be rejected with EACCES.
  fork_helper.RunInForkedProcess([&]() {
    test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
    test_helper::UnsetCapabilityEffective(CAP_PERFMON);
    fbl::unique_fd prog_fd =
        TryLoadProgram(ptr_swap_prog, std::size(ptr_swap_prog), BPF_PROG_TYPE_SOCKET_FILTER, 0);
    EXPECT_THAT(prog_fd.get(), SyscallFailsWithErrno(EACCES));
  });
  EXPECT_TRUE(fork_helper.WaitForChildren());

  // Byte-swapping an uninitialized register must always be rejected, even with CAP_SYS_ADMIN.
  bpf_insn uninit_swap_prog[] = {
      // r2 = htobe64(r2) where r2 is uninitialized.
      bpf_insn{
          .code = BPF_ALU | BPF_END | BPF_TO_BE,
          .dst_reg = 2,
          .src_reg = 0,
          .off = 0,
          .imm = 64,
      },
      BPF_MOV_IMM(0, 0),
      BPF_RETURN(),
  };
  prog_fd =
      TryLoadProgram(uninit_swap_prog, std::size(uninit_swap_prog), BPF_PROG_TYPE_SOCKET_FILTER, 0);
  EXPECT_THAT(prog_fd.get(), SyscallFailsWithErrno(EACCES));
}

TEST_F(BpfTestBase, NarrowScalarLoadMasksBounds) {
  constexpr uint32_t kMapValueSize = 65536;
  fbl::unique_fd array_map = CreateMap(BPF_MAP_TYPE_ARRAY, sizeof(uint32_t), kMapValueSize, 1);
  ASSERT_TRUE(array_map.is_valid());

  // Narrow loads (u8, u16, u32) from PtrToMemory (a 64 KiB map value) must constrain the
  // destination register's upper bound to the load width so it can index into the map value
  // without an explicit bounds-check branch (including unshifted 16-bit loads as emitted for
  // tracepoint __data_loc offset addition, b/582666680).
  bpf_insn mem_narrow_prog[] = {
      // r2 = r10 - 4; *(uint32_t*)(r2 + 0) = 0
      BPF_MOV_REG(2, 10),
      BPF_ADD_IMM(2, -4),
      BPF_STORE_W(2, 0),
      // r1 = array_map (2 insns)
      BPF_LOAD_MAP(1, array_map.get()),
      // r0 = bpf_map_lookup_elem(r1, r2)
      BPF_CALL_EXTERNAL(BPF_FUNC_map_lookup_elem),
      // if r0 == 0 goto +14
      bpf_insn{
          .code = BPF_JMP | BPF_JEQ | BPF_K,
          .dst_reg = 0,
          .src_reg = 0,
          .off = 14,
          .imm = 0,
      },
      // r6 = r0 (PtrToMemory, size 65536)
      BPF_MOV_REG(6, 0),
      // u8 load: r2 in [0, 255]
      bpf_insn{
          .code = BPF_LDX | BPF_MEM | BPF_B,
          .dst_reg = 2,
          .src_reg = 6,
          .off = 0,
          .imm = 0,
      },
      BPF_MOV_REG(7, 6),
      bpf_insn{
          .code = BPF_ALU64 | BPF_ADD | BPF_X,
          .dst_reg = 7,
          .src_reg = 2,
          .off = 0,
          .imm = 0,
      },
      bpf_insn{
          .code = BPF_LDX | BPF_MEM | BPF_B,
          .dst_reg = 0,
          .src_reg = 7,
          .off = 0,
          .imm = 0,
      },
      // Unshifted u16 load: r2 in [0, 65535]
      bpf_insn{
          .code = BPF_LDX | BPF_MEM | BPF_H,
          .dst_reg = 2,
          .src_reg = 6,
          .off = 0,
          .imm = 0,
      },
      BPF_MOV_REG(7, 6),
      bpf_insn{
          .code = BPF_ALU64 | BPF_ADD | BPF_X,
          .dst_reg = 7,
          .src_reg = 2,
          .off = 0,
          .imm = 0,
      },
      bpf_insn{
          .code = BPF_LDX | BPF_MEM | BPF_B,
          .dst_reg = 0,
          .src_reg = 7,
          .off = 0,
          .imm = 0,
      },
      // u32 load shifted right by 16: r2 in [0, 65535]
      bpf_insn{
          .code = BPF_LDX | BPF_MEM | BPF_W,
          .dst_reg = 2,
          .src_reg = 6,
          .off = 0,
          .imm = 0,
      },
      bpf_insn{
          .code = BPF_ALU64 | BPF_RSH | BPF_K,
          .dst_reg = 2,
          .src_reg = 0,
          .off = 0,
          .imm = 16,
      },
      BPF_MOV_REG(7, 6),
      bpf_insn{
          .code = BPF_ALU64 | BPF_ADD | BPF_X,
          .dst_reg = 7,
          .src_reg = 2,
          .off = 0,
          .imm = 0,
      },
      bpf_insn{
          .code = BPF_LDX | BPF_MEM | BPF_B,
          .dst_reg = 0,
          .src_reg = 7,
          .off = 0,
          .imm = 0,
      },
      BPF_MOV_IMM(0, 0),
      BPF_RETURN(),
  };
  fbl::unique_fd mem_prog_fd =
      LoadProgram(mem_narrow_prog, std::size(mem_narrow_prog), BPF_PROG_TYPE_SOCKET_FILTER, 0);
  EXPECT_TRUE(mem_prog_fd.is_valid());

  // Narrow loads from PtrToStruct (__sk_buff.len u32 load) must likewise constrain the loaded
  // scalar's bounds.
  bpf_insn struct_narrow_prog[] = {
      // r6 = r1 (__sk_buff*)
      BPF_MOV_REG(6, 1),
      // r2 = r10 - 4; *(uint32_t*)(r2 + 0) = 0
      BPF_MOV_REG(2, 10),
      BPF_ADD_IMM(2, -4),
      BPF_STORE_W(2, 0),
      // r1 = array_map (2 insns)
      BPF_LOAD_MAP(1, array_map.get()),
      // r0 = bpf_map_lookup_elem(r1, r2)
      BPF_CALL_EXTERNAL(BPF_FUNC_map_lookup_elem),
      // if r0 == 0 goto +5
      bpf_insn{
          .code = BPF_JMP | BPF_JEQ | BPF_K,
          .dst_reg = 0,
          .src_reg = 0,
          .off = 5,
          .imm = 0,
      },
      // r7 = r0 (PtrToMemory, size 65536)
      BPF_MOV_REG(7, 0),
      // r2 = *(uint32_t*)(r6 + offsetof(__sk_buff, len))
      BPF_LOAD_OFFSET(2, 6, static_cast<int16_t>(offsetof(__sk_buff, len))),
      // r2 >>= 16 (bounds [0, 0xffffffff] -> [0, 65535])
      bpf_insn{
          .code = BPF_ALU64 | BPF_RSH | BPF_K,
          .dst_reg = 2,
          .src_reg = 0,
          .off = 0,
          .imm = 16,
      },
      bpf_insn{
          .code = BPF_ALU64 | BPF_ADD | BPF_X,
          .dst_reg = 7,
          .src_reg = 2,
          .off = 0,
          .imm = 0,
      },
      bpf_insn{
          .code = BPF_LDX | BPF_MEM | BPF_B,
          .dst_reg = 0,
          .src_reg = 7,
          .off = 0,
          .imm = 0,
      },
      BPF_MOV_IMM(0, 0),
      BPF_RETURN(),
  };
  fbl::unique_fd struct_prog_fd = LoadProgram(struct_narrow_prog, std::size(struct_narrow_prog),
                                              BPF_PROG_TYPE_SOCKET_FILTER, 0);
  EXPECT_TRUE(struct_prog_fd.is_valid());

  // Legacy packet loads (BPF_LD | BPF_ABS | BPF_B) leave r0 as an unbounded scalar on both Linux
  // and Starnix because runtime SKF_AD_* loads do not mask the return value to the instruction
  // width. Masking r0 with 0x1ffff keeps the pointer offset within the 1 << 29 pointer-arithmetic
  // limit (avoiding EINVAL on r7 += r0) while exceeding the 64 KiB map value size unless the u8
  // packet load had constrained r0 to [0, 255], so dereferencing r7 must be rejected with EACCES.
  bpf_insn packet_narrow_prog[] = {
      // r6 = r1 (__sk_buff*)
      BPF_MOV_REG(6, 1),
      // r2 = r10 - 4; *(uint32_t*)(r2 + 0) = 0
      BPF_MOV_REG(2, 10),
      BPF_ADD_IMM(2, -4),
      BPF_STORE_W(2, 0),
      // r1 = array_map (2 insns)
      BPF_LOAD_MAP(1, array_map.get()),
      // r0 = bpf_map_lookup_elem(r1, r2)
      BPF_CALL_EXTERNAL(BPF_FUNC_map_lookup_elem),
      // if r0 == 0 goto +5
      bpf_insn{
          .code = BPF_JMP | BPF_JEQ | BPF_K,
          .dst_reg = 0,
          .src_reg = 0,
          .off = 5,
          .imm = 0,
      },
      // r7 = r0 (PtrToMemory, size 65536)
      BPF_MOV_REG(7, 0),
      // r0 = *(uint8_t*)skb[0] (unbounded scalar)
      bpf_insn{
          .code = BPF_LD | BPF_ABS | BPF_B,
          .dst_reg = 0,
          .src_reg = 0,
          .off = 0,
          .imm = 0,
      },
      // r0 &= 0x1ffff (bounds [0, 131071] if r0 was unbounded, or [0, 255] if masked to u8)
      bpf_insn{
          .code = BPF_ALU64 | BPF_AND | BPF_K,
          .dst_reg = 0,
          .src_reg = 0,
          .off = 0,
          .imm = 0x1ffff,
      },
      bpf_insn{
          .code = BPF_ALU64 | BPF_ADD | BPF_X,
          .dst_reg = 7,
          .src_reg = 0,
          .off = 0,
          .imm = 0,
      },
      bpf_insn{
          .code = BPF_LDX | BPF_MEM | BPF_B,
          .dst_reg = 0,
          .src_reg = 7,
          .off = 0,
          .imm = 0,
      },
      BPF_MOV_IMM(0, 0),
      BPF_RETURN(),
  };
  fbl::unique_fd pkt_prog_fd = TryLoadProgram(packet_narrow_prog, std::size(packet_narrow_prog),
                                              BPF_PROG_TYPE_SOCKET_FILTER, 0);
  EXPECT_THAT(pkt_prog_fd.get(), SyscallFailsWithErrno(EACCES));
}

TEST_F(BpfTestBase, SchedClsAndActSkbSkAccess) {
  bpf_insn sk_prog[] = {
      // r1 = *(uint64_t*)(r1 + offsetof(__sk_buff, sk))
      bpf_insn{
          .code = BPF_LDX | BPF_MEM | BPF_DW,
          .dst_reg = 1,
          .src_reg = 1,
          .off = static_cast<int16_t>(offsetof(__sk_buff, sk)),
          .imm = 0,
      },
      // if r1 == 0 goto +1
      bpf_insn{
          .code = BPF_JMP | BPF_JEQ | BPF_K,
          .dst_reg = 1,
          .src_reg = 0,
          .off = 1,
          .imm = 0,
      },
      // r0 = *(uint32_t*)(r1 + offsetof(bpf_sock, family))
      BPF_LOAD_OFFSET(0, 1, static_cast<int16_t>(offsetof(bpf_sock, family))),
      BPF_MOV_IMM(0, 0),
      BPF_RETURN(),
  };

  for (uint32_t prog_type : {BPF_PROG_TYPE_SCHED_CLS, BPF_PROG_TYPE_SCHED_ACT}) {
    SCOPED_TRACE(prog_type);
    fbl::unique_fd prog_fd = TryLoadProgram(sk_prog, std::size(sk_prog), prog_type, 0);
    ASSERT_THAT(prog_fd.get(), SyscallSucceeds());
    EXPECT_GT(BpfGetProgId(prog_fd.get()), 0);
  }
}

TEST_F(BpfTestBase, SchedActUncheckedSkbSkAccessRejected) {
  ExpectUncheckedSkbSkAccessRejected(BPF_PROG_TYPE_SCHED_ACT);
}

TEST_F(BpfTestBase, SchedClsUncheckedSkbSkAccessRejected) {
  ExpectUncheckedSkbSkAccessRejected(BPF_PROG_TYPE_SCHED_CLS);
}

TEST_F(BpfTestBase, SchedClsAndActSkStorageGet) {
  fbl::unique_fd btf_fd = LoadIntBtf();
  ASSERT_THAT(btf_fd.get(), SyscallSucceeds());

  fbl::unique_fd sk_map = TryCreateSkStorageMap(btf_fd.get(), BPF_F_NO_PREALLOC);
  ASSERT_THAT(sk_map.get(), SyscallSucceeds());

  bpf_insn sk_storage_prog[] = {
      // r2 = *(uint64_t*)(r1 + offsetof(__sk_buff, sk))
      bpf_insn{
          .code = BPF_LDX | BPF_MEM | BPF_DW,
          .dst_reg = 2,
          .src_reg = 1,
          .off = static_cast<int16_t>(offsetof(__sk_buff, sk)),
          .imm = 0,
      },
      // if r2 == 0 goto +5
      bpf_insn{
          .code = BPF_JMP | BPF_JEQ | BPF_K,
          .dst_reg = 2,
          .src_reg = 0,
          .off = 5,
          .imm = 0,
      },
      // r1 = sk_map (2 insns)
      BPF_LOAD_MAP(1, sk_map.get()),
      // r3 = 0 (value = nullptr)
      BPF_MOV_IMM(3, 0),
      // r4 = 0 (flags)
      BPF_MOV_IMM(4, 0),
      // r0 = bpf_sk_storage_get(r1, r2, r3, r4)
      BPF_CALL_EXTERNAL(BPF_FUNC_sk_storage_get),
      BPF_MOV_IMM(0, 0),
      BPF_RETURN(),
  };

  for (uint32_t prog_type : {BPF_PROG_TYPE_SCHED_CLS, BPF_PROG_TYPE_SCHED_ACT}) {
    SCOPED_TRACE(prog_type);
    fbl::unique_fd prog_fd =
        TryLoadProgram(sk_storage_prog, std::size(sk_storage_prog), prog_type, 0);
    ASSERT_THAT(prog_fd.get(), SyscallSucceeds());
    EXPECT_GT(BpfGetProgId(prog_fd.get()), 0);
  }
}

class BpfMapCapabilityTest
    : public BpfTestBase,
      public ::testing::WithParamInterface<std::tuple<uint32_t, bool, bool, bool, bool>> {
 protected:
  void SetUp() override {
    BpfTestBase::SetUp();
    if (IsSkipped() || HasFatalFailure()) {
      return;
    }
    SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_BPF, CAP_NET_ADMIN}));
  }
};

TEST_P(BpfMapCapabilityTest, MapCreation) {
  auto [map_type, unpriv_bpf_disabled, has_bpf, has_net_admin, has_sys_admin] = GetParam();

  bool is_starnix = test_helper::IsStarnix();
  if (!is_starnix) {
    if (map_type == BPF_MAP_TYPE_SK_STORAGE) {
      GTEST_SKIP() << "Linux requires BTF for SK_STORAGE maps";
    }
  }

  auto unpriv_bpf_disabled_sysctl = SetUnprivilegedBpfDisabled(unpriv_bpf_disabled);
  if (unpriv_bpf_disabled_sysctl.is_error() && unpriv_bpf_disabled_sysctl.error_value() == EPERM) {
    GTEST_SKIP() << "/proc/sys/kernel/unprivileged_bpf_disabled is set to 1";
  }
  ASSERT_THAT(unpriv_bpf_disabled_sysctl, SyscallResultIsOk());

  // Determine expected success.
  bool cap_bpf_always = (map_type == BPF_MAP_TYPE_LPM_TRIE || map_type == BPF_MAP_TYPE_LRU_HASH ||
                         map_type == BPF_MAP_TYPE_SK_STORAGE);
  bool requires_bpf = cap_bpf_always || unpriv_bpf_disabled;
  bool has_bpf_req = !requires_bpf || has_bpf || has_sys_admin;

  bool requires_net_admin =
      (map_type == BPF_MAP_TYPE_DEVMAP || map_type == BPF_MAP_TYPE_DEVMAP_HASH);
  bool has_net_admin_req = !requires_net_admin || has_net_admin || has_sys_admin;

  bool expect_success = has_bpf_req && has_net_admin_req;

  // Some maps need specific flags or sizes.
  uint32_t key_size = 4;
  uint32_t value_size = 8;
  uint32_t max_entries = 32;
  uint32_t map_flags = 0;

  if (map_type == BPF_MAP_TYPE_LPM_TRIE) {
    key_size = 8;  // Needs to be at least 8 for LPM_TRIE (prefixlen + key)
    map_flags = BPF_F_NO_PREALLOC;
  } else if (map_type == BPF_MAP_TYPE_RINGBUF) {
    key_size = 0;
    value_size = 0;
    max_entries = 4096;
  } else if (map_type == BPF_MAP_TYPE_SK_STORAGE) {
    key_size = 4;
    max_entries = 0;
    map_flags = BPF_F_NO_PREALLOC;
  }

  // On some versions of Linux SK_STORAGE maps may need CAP_NET_ADMIN even with
  // CAP_SYS_ADMIN.
  bool may_fail = !test_helper::IsStarnix() && !has_net_admin && has_sys_admin &&
                  map_type == BPF_MAP_TYPE_DEVMAP_HASH;

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&]() {
    if (!has_bpf) {
      test_helper::UnsetCapabilityEffective(CAP_BPF);
    }
    if (!has_net_admin) {
      test_helper::UnsetCapabilityEffective(CAP_NET_ADMIN);
    }
    if (!has_sys_admin) {
      test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
    }

    auto fd = TryCreateMap(map_type, key_size, value_size, max_entries, map_flags);
    if (may_fail) {
      EXPECT_THAT(fd.get(), AnyOf(SyscallSucceeds(), SyscallFailsWithErrno(EPERM)));
    } else {
      EXPECT_THAT(fd.get(), SyscallSucceedsOrFailsWithErrno(expect_success, EPERM));
    }
  });
}

std::string BpfMapCapabilityTestName(
    const testing::TestParamInfo<BpfMapCapabilityTest::ParamType>& info) {
  auto [map_type, unpriv_bpf_disabled, has_bpf, has_net_admin, has_sys_admin] = info.param;
  std::string name;
  switch (map_type) {
    case BPF_MAP_TYPE_HASH:
      name = "hash";
      break;
    case BPF_MAP_TYPE_RINGBUF:
      name = "ringbuf";
      break;
    case BPF_MAP_TYPE_SK_STORAGE:
      name = "sk_storage";
      break;
    case BPF_MAP_TYPE_LPM_TRIE:
      name = "lpm_trie";
      break;
    case BPF_MAP_TYPE_LRU_HASH:
      name = "lru_hash";
      break;
    case BPF_MAP_TYPE_DEVMAP_HASH:
      name = "devmap_hash";
      break;
    default:
      name = std::to_string(map_type);
      break;
  }
  name += unpriv_bpf_disabled ? "_unpriv_disabled" : "_unpriv_enabled";
  std::string caps;
  if (has_bpf) {
    caps += "_bpf";
  }
  if (has_net_admin) {
    caps += "_net_admin";
  }
  if (has_sys_admin) {
    caps += "_sys_admin";
  }
  if (caps.empty()) {
    caps = "_no_caps";
  }
  name += caps;
  return name;
}

INSTANTIATE_TEST_SUITE_P(
    BpfMapCapabilityTests, BpfMapCapabilityTest,
    ::testing::Combine(::testing::Values(BPF_MAP_TYPE_HASH, BPF_MAP_TYPE_RINGBUF,
                                         BPF_MAP_TYPE_SK_STORAGE, BPF_MAP_TYPE_LPM_TRIE,
                                         BPF_MAP_TYPE_LRU_HASH, BPF_MAP_TYPE_DEVMAP_HASH),
                       ::testing::Bool(), ::testing::Bool(), ::testing::Bool(), ::testing::Bool()),
    BpfMapCapabilityTestName);

class BpfProgramCapabilityTest
    : public BpfTestBase,
      public ::testing::WithParamInterface<std::tuple<uint32_t, bool, bool, bool, bool, bool>> {
 protected:
  void SetUp() override {
    BpfTestBase::SetUp();
    if (IsSkipped() || HasFatalFailure()) {
      return;
    }
    SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_BPF, CAP_PERFMON, CAP_NET_ADMIN}));
  }
};

TEST_P(BpfProgramCapabilityTest, ProgramLoad) {
  auto [prog_type, unpriv_bpf_disabled, has_bpf, has_perfmon, has_net_admin, has_sys_admin] =
      GetParam();

  auto unpriv_bpf_disabled_sysctl = SetUnprivilegedBpfDisabled(unpriv_bpf_disabled);
  if (unpriv_bpf_disabled_sysctl.is_error() && unpriv_bpf_disabled_sysctl.error_value() == EPERM) {
    GTEST_SKIP() << "/proc/sys/kernel/unprivileged_bpf_disabled is set to 1";
  }
  ASSERT_THAT(unpriv_bpf_disabled_sysctl, SyscallResultIsOk());

  bool allow_unpriv = !unpriv_bpf_disabled && (prog_type == BPF_PROG_TYPE_SOCKET_FILTER ||
                                               prog_type == BPF_PROG_TYPE_CGROUP_SKB);

  bool bpf_ok = allow_unpriv || has_bpf || has_sys_admin;
  bool perfmon_ok = has_perfmon || has_sys_admin;
  bool net_admin_ok = has_net_admin || has_sys_admin;

  bool expect_success = bpf_ok;
  if (prog_type == BPF_PROG_TYPE_SCHED_CLS) {
    expect_success = bpf_ok && net_admin_ok;
  } else if (prog_type == BPF_PROG_TYPE_KPROBE || prog_type == BPF_PROG_TYPE_TRACEPOINT) {
    expect_success = bpf_ok && perfmon_ok;
  }

  bpf_insn program_insns[] = {
      BPF_MOV_IMM(0, 1),
      BPF_RETURN(),
  };

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&]() {
    if (!has_bpf) {
      test_helper::UnsetCapabilityEffective(CAP_BPF);
    }
    if (!has_perfmon) {
      test_helper::UnsetCapabilityEffective(CAP_PERFMON);
    }
    if (!has_net_admin) {
      test_helper::UnsetCapabilityEffective(CAP_NET_ADMIN);
    }
    if (!has_sys_admin) {
      test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
    }

    auto fd = TryLoadProgram(program_insns, sizeof(program_insns) / sizeof(program_insns[0]),
                             prog_type, 0);
    EXPECT_THAT(fd.get(), SyscallSucceedsOrFailsWithErrno(expect_success, EPERM));
  });
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

std::string BpfProgramCapabilityTestName(
    const testing::TestParamInfo<BpfProgramCapabilityTest::ParamType>& info) {
  auto [prog_type, unpriv_bpf_disabled, has_bpf, has_perfmon, has_net_admin, has_sys_admin] =
      info.param;
  std::string name;
  switch (prog_type) {
    case BPF_PROG_TYPE_SOCKET_FILTER:
      name = "socket_filter";
      break;
    case BPF_PROG_TYPE_CGROUP_SKB:
      name = "cgroup_skb";
      break;
    case BPF_PROG_TYPE_SCHED_CLS:
      name = "sched_cls";
      break;
    case BPF_PROG_TYPE_KPROBE:
      name = "kprobe";
      break;
    default:
      name = std::to_string(prog_type);
      break;
  }
  name += unpriv_bpf_disabled ? "_unpriv_disabled" : "_unpriv_enabled";
  std::string caps;
  if (has_bpf) {
    caps += "_bpf";
  }
  if (has_perfmon) {
    caps += "_perfmon";
  }
  if (has_net_admin) {
    caps += "_net_admin";
  }
  if (has_sys_admin) {
    caps += "_sys_admin";
  }
  if (caps.empty()) {
    caps = "_no_caps";
  }
  name += caps;
  return name;
}

INSTANTIATE_TEST_SUITE_P(
    BpfProgramCapabilityTests, BpfProgramCapabilityTest,
    ::testing::Combine(::testing::Values(BPF_PROG_TYPE_SOCKET_FILTER, BPF_PROG_TYPE_CGROUP_SKB,
                                         BPF_PROG_TYPE_SCHED_CLS, BPF_PROG_TYPE_KPROBE),
                       ::testing::Bool(), ::testing::Bool(), ::testing::Bool(), ::testing::Bool(),
                       ::testing::Bool()),
    BpfProgramCapabilityTestName);

TEST_F(BpfTestBase, ProgRunDoesNotRequireCapabilities) {
  bpf_insn prog[] = {
      BPF_MOV_IMM(0, 42),
      BPF_RETURN(),
  };
  fbl::unique_fd prog_fd = LoadProgram(prog, std::size(prog), BPF_PROG_TYPE_SOCKET_FILTER, 0);
  ASSERT_TRUE(prog_fd.is_valid());

  auto unpriv_bpf_disabled_sysctl = SetUnprivilegedBpfDisabled(/*disabled=*/true);
  ASSERT_THAT(unpriv_bpf_disabled_sysctl, SyscallResultIsOk());

  uint8_t data_in[64] = {};
  bpf_attr run_attr = {};
  run_attr.test.prog_fd = static_cast<uint32_t>(prog_fd.get());
  run_attr.test.data_size_in = sizeof(data_in);
  run_attr.test.data_in = reinterpret_cast<uint64_t>(data_in);

  // BPF_PROG_TEST_RUN does not require capabilities even when unprivileged_bpf_disabled is set.
  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&]() {
    test_helper::DropAllCapabilities();
    EXPECT_THAT(bpf(BPF_PROG_TEST_RUN, &run_attr), SyscallSucceeds());
    EXPECT_EQ(run_attr.test.retval, 42u);
  });
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

TEST_F(BpfTestBase, BtfLoadRequiresCapBpfOrSysAdmin) {
  struct MinimalBtf {
    btf_header header;
    btf_type ptr_type;
    char str_section[1];
  } __attribute__((packed));

  constexpr MinimalBtf kMinimalBtf = {
      .header = {
          .magic = BTF_MAGIC,
          .version = BTF_VERSION,
          .flags = 0,
          .hdr_len = sizeof(btf_header),
          .type_off = 0,
          .type_len = sizeof(btf_type),
          .str_off = sizeof(btf_type),
          .str_len = sizeof(kMinimalBtf.str_section),
      },
      .ptr_type = {
          .name_off = 0,
          .info = static_cast<uint32_t>(BTF_KIND_PTR) << 24,
          .type = 0,
      },
      .str_section = {'\0'},
  };

  struct Case {
    const char* label;
    bool unpriv_bpf_disabled;
    std::vector<int> unset_caps;
    int expected_errno = 0;
  };
  test_helper::ForkHelper fork_helper;
  for (const auto& tc : {
           Case{
               .label = "CAP_BPF only", .unpriv_bpf_disabled = true, .unset_caps = {CAP_SYS_ADMIN}},
           Case{
               .label = "CAP_SYS_ADMIN only", .unpriv_bpf_disabled = true, .unset_caps = {CAP_BPF}},
           Case{.label = "neither CAP_BPF nor CAP_SYS_ADMIN",
                .unpriv_bpf_disabled = false,
                .unset_caps = {CAP_BPF, CAP_SYS_ADMIN},
                .expected_errno = EPERM},
       }) {
    SCOPED_TRACE(tc.label);
    auto unpriv_bpf_disabled_sysctl = SetUnprivilegedBpfDisabled(tc.unpriv_bpf_disabled);
    if (unpriv_bpf_disabled_sysctl.is_error()) {
      ASSERT_FALSE(tc.unpriv_bpf_disabled);
      ASSERT_EQ(unpriv_bpf_disabled_sysctl.error_value(), EPERM);
    }
    fork_helper.RunInForkedProcess([&]() {
      for (int cap : tc.unset_caps) {
        test_helper::UnsetCapabilityEffective(cap);
      }
      bpf_attr attr = {};
      attr.btf = reinterpret_cast<uint64_t>(&kMinimalBtf);
      attr.btf_size = sizeof(kMinimalBtf);
      fbl::unique_fd fd(bpf(BPF_BTF_LOAD, &attr));
      if (tc.expected_errno == 0) {
        EXPECT_THAT(fd.get(), SyscallSucceeds());
      } else {
        EXPECT_THAT(fd.get(), SyscallFailsWithErrno(tc.expected_errno));
      }
    });
    EXPECT_TRUE(fork_helper.WaitForChildren());
  }
}

TEST_F(BpfMapTest, UnprivilegedMapOpsIgnoreUnprivilegedBpfDisabled) {
  auto unpriv_bpf_disabled_sysctl = SetUnprivilegedBpfDisabled(/*disabled=*/true);
  ASSERT_THAT(unpriv_bpf_disabled_sysctl, SyscallResultIsOk());

  fbl::unique_fd freeze_map_fd = CreateMap(BPF_MAP_TYPE_ARRAY, sizeof(int), sizeof(int), 1);
  ASSERT_TRUE(freeze_map_fd.is_valid());

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&]() {
    test_helper::DropAllCapabilities();

    int key = 1;
    int val = 100;
    bpf_attr update_attr = {
        .map_fd = static_cast<uint32_t>(map_fd()),
        .key = reinterpret_cast<uint64_t>(&key),
        .value = reinterpret_cast<uint64_t>(&val),
    };
    EXPECT_THAT(bpf(BPF_MAP_UPDATE_ELEM, &update_attr), SyscallSucceeds());

    int out_val = 0;
    bpf_attr lookup_attr = {
        .map_fd = static_cast<uint32_t>(map_fd()),
        .key = reinterpret_cast<uint64_t>(&key),
        .value = reinterpret_cast<uint64_t>(&out_val),
    };
    EXPECT_THAT(bpf(BPF_MAP_LOOKUP_ELEM, &lookup_attr), SyscallSucceeds());
    EXPECT_EQ(out_val, 100);

    int next_key = 0;
    bpf_attr next_key_attr = {
        .map_fd = static_cast<uint32_t>(map_fd()),
        .next_key = reinterpret_cast<uint64_t>(&next_key),
    };
    EXPECT_THAT(bpf(BPF_MAP_GET_NEXT_KEY, &next_key_attr), SyscallSucceeds());
    EXPECT_EQ(next_key, 1);

    bpf_attr delete_attr = {
        .map_fd = static_cast<uint32_t>(map_fd()),
        .key = reinterpret_cast<uint64_t>(&key),
    };
    EXPECT_THAT(bpf(BPF_MAP_DELETE_ELEM, &delete_attr), SyscallSucceeds());

    bpf_attr freeze_attr = {.map_fd = static_cast<uint32_t>(freeze_map_fd.get())};
    EXPECT_THAT(bpf(BPF_MAP_FREEZE, &freeze_attr), SyscallSucceeds());
  });
  ASSERT_TRUE(fork_helper.WaitForChildren());
}

TEST_F(BpfMapTest, UnprivilegedObjOpsIgnoreUnprivilegedBpfDisabled) {
  constexpr char kPinPath[] = "/sys/fs/bpf/unpriv_pin_test";

  bpf_insn prog_insns[] = {
      BPF_MOV_IMM(0, 1),
      BPF_RETURN(),
  };
  fbl::unique_fd prog_fd =
      LoadProgram(prog_insns, std::size(prog_insns), BPF_PROG_TYPE_SOCKET_FILTER, 0);
  ASSERT_TRUE(prog_fd.is_valid());

  auto unpriv_bpf_disabled_sysctl = SetUnprivilegedBpfDisabled(/*disabled=*/true);
  ASSERT_THAT(unpriv_bpf_disabled_sysctl, SyscallResultIsOk());

  unlink(kPinPath);
  auto cleanup_pin = fit::defer([&]() { unlink(kPinPath); });

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&]() {
    test_helper::UnsetCapabilityEffective(CAP_BPF);
    test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);

    EXPECT_THAT(BpfGetMapId(map_fd()), SyscallSucceeds());
    EXPECT_THAT(BpfGetProgId(prog_fd.get()), SyscallSucceeds());
    EXPECT_THAT(TryPin(array_fd(), kPinPath), SyscallSucceeds());

    fbl::unique_fd get_fd = BpfFdGet(kPinPath, 0);
    EXPECT_THAT(get_fd.get(), SyscallSucceeds());
  });
  ASSERT_TRUE(fork_helper.WaitForChildren());
}

class BpfCgroupTest : public BpfTestBase {
 protected:
  const uint16_t BLOCKED_PORT = 1236;

  void SetUp() override {
    BpfTestBase::SetUp();
    if (IsSkipped() || HasFatalFailure()) {
      return;
    }
    ASSERT_FALSE(temp_dir_.path().empty());
    if (mount(nullptr, temp_dir_.path().c_str(), "cgroup2", 0, nullptr) == -1) {
      const int err = errno;
      if (err == EPERM) {
        SKIP_UNLESS_PRIVILEGED(false) << "Can't mount cgroup2.";
      }
      FAIL() << "mount(cgroup2) failed: " << strerror(err);
    }

    root_cgroup_.reset(open(temp_dir_.path().c_str(), O_RDONLY));
    assert(root_cgroup_);
  }

  fbl::unique_fd LoadBlockPortProgram(uint32_t expected_attach_type, int32_t block_ret = 0,
                                      int32_t allow_ret = 1) {
    // A bpf program that blocks bind on BLOCKED_PORT.
    bpf_insn program[] = {
        // r0 <- [r1+24] (bpf_sock_addr.user_port)
        BPF_LOAD_OFFSET(0, 1, offsetof(bpf_sock_addr, user_port)),
        // r0 != BLOCKED_PORT -> JMP 2
        BPF_JNE_IMM(0, htons(BLOCKED_PORT), 2),

        // r0 <- block_ret
        BPF_MOV_IMM(0, block_ret),
        // exit
        BPF_RETURN(),

        // r0 <- allow_ret
        BPF_MOV_IMM(0, allow_ret),
        // exit
        BPF_RETURN(),
    };

    return LoadProgram(program, sizeof(program) / sizeof(program[0]),
                       BPF_PROG_TYPE_CGROUP_SOCK_ADDR, expected_attach_type);
  }

  fbl::unique_fd LoadConstSockAddrProgram(uint32_t expected_attach_type, int32_t return_value) {
    bpf_insn program[] = {
        BPF_MOV_IMM(0, return_value),
        BPF_RETURN(),
    };

    return LoadProgram(program, sizeof(program) / sizeof(program[0]),
                       BPF_PROG_TYPE_CGROUP_SOCK_ADDR, expected_attach_type);
  }

  std::optional<uint16_t> FindAvailablePrivilegedPort(int domain, int upper_bound) {
    int limit = std::min(upper_bound, 1024);
    for (int port = std::min(600, limit); port < limit; ++port) {
      if (TryBind(static_cast<uint16_t>(port), 0, domain)) {
        return static_cast<uint16_t>(port);
      }
    }
    for (int port = 1; port < std::min(600, limit); ++port) {
      if (TryBind(static_cast<uint16_t>(port), 0, domain)) {
        return static_cast<uint16_t>(port);
      }
    }
    return std::nullopt;
  }

  fbl::unique_fd LoadCgroupSkbProgram(uint32_t expected_attach_type) {
    bpf_insn program[] = {
        BPF_MOV_IMM(0, 1),
        BPF_RETURN(),
    };

    return LoadProgram(program, sizeof(program) / sizeof(program[0]), BPF_PROG_TYPE_CGROUP_SKB,
                       expected_attach_type);
  }

  int TryAttachToRootCgroup(uint32_t attach_type, int prog_fd) {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.target_fd = root_cgroup_.get();
    attr.attach_bpf_fd = prog_fd;
    attr.attach_type = attach_type;
    return bpf(BPF_PROG_ATTACH, &attr);
  }

  void AttachToRootCgroup(uint32_t attach_type, int prog_fd) {
    ASSERT_THAT(TryAttachToRootCgroup(attach_type, prog_fd), SyscallSucceeds());
  }

  int TryDetachFromRootCgroup(uint32_t attach_type) {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.target_fd = root_cgroup_.get();
    attr.attach_type = attach_type;
    return bpf(BPF_PROG_DETACH, &attr);
  }

  void DetachFromRootCgroup(uint32_t attach_type) {
    ASSERT_THAT(TryDetachFromRootCgroup(attach_type), SyscallSucceeds());
  }

  testing::AssertionResult TryBind(uint16_t port, int expected_errno, int domain = AF_INET) {
    fbl::unique_fd sock(socket(domain, SOCK_DGRAM, IPPROTO_UDP));
    if (!sock) {
      return testing::AssertionFailure() << "socket failed: " << strerror(errno);
    }
    sockaddr_in addr4 = {
        .sin_family = AF_INET,
        .sin_port = htons(port),
        .sin_addr = {
            .s_addr = htonl(INADDR_LOOPBACK),
        },
    };
    sockaddr_in6 addr6 = {
        .sin6_family = AF_INET6,
        .sin6_port = htons(port),
        .sin6_addr = IN6ADDR_ANY_INIT,
    };
    sockaddr* addr = domain == AF_INET6 ? reinterpret_cast<sockaddr*>(&addr6)
                                        : reinterpret_cast<sockaddr*>(&addr4);
    socklen_t addrlen = domain == AF_INET6 ? sizeof(addr6) : sizeof(addr4);
    int r = bind(sock.get(), addr, addrlen);
    if (expected_errno) {
      if (r != -1) {
        return testing::AssertionFailure() << "bind succeeded when it expected to fail";
      }
      if (errno != expected_errno) {
        return testing::AssertionFailure() << "bind failed with an invalid errno=" << errno
                                           << ", expected errno=" << expected_errno;
      }
    } else if (r != 0) {
      return testing::AssertionFailure() << "bind failed: " << strerror(errno);
    }
    return testing::AssertionSuccess();
  }

  testing::AssertionResult TryConnect(uint16_t port, int expected_errno) {
    fbl::unique_fd sock(socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP));
    if (!sock) {
      return testing::AssertionFailure() << "socket failed: " << strerror(errno);
    }

    sockaddr_in addr = {
        .sin_family = AF_INET,
        .sin_port = htons(port),
        .sin_addr = {
            .s_addr = htonl(INADDR_LOOPBACK),
        },
    };
    int r = connect(sock.get(), reinterpret_cast<sockaddr*>(&addr), sizeof(addr));
    if (expected_errno) {
      if (r != -1) {
        return testing::AssertionFailure() << "connect succeeded when it expected to fail";
      }
      if (errno != expected_errno) {
        return testing::AssertionFailure() << "connect failed with an invalid errno=" << errno
                                           << ", expected errno=" << expected_errno;
      }
    } else if (r != 0) {
      return testing::AssertionFailure() << "connect failed: " << strerror(errno);
    }
    return testing::AssertionSuccess();
  }

 protected:
  test_helper::ScopedTempDir temp_dir_;
  fbl::unique_fd root_cgroup_;
};

TEST_F(BpfCgroupTest, BlockBind) {
  ASSERT_TRUE(TryBind(BLOCKED_PORT, 0));

  auto prog = LoadBlockPortProgram(BPF_CGROUP_INET4_BIND);

  AttachToRootCgroup(BPF_CGROUP_INET4_BIND, prog.get());

  // The port should be blocked now.
  ASSERT_TRUE(TryBind(BLOCKED_PORT, EPERM));

  // Other ports are not blocked.
  ASSERT_TRUE(TryBind(BLOCKED_PORT + 1, 0));

  DetachFromRootCgroup(BPF_CGROUP_INET4_BIND);

  // Repeated attempt to detach the program should fail.
  EXPECT_EQ(TryDetachFromRootCgroup(BPF_CGROUP_INET4_BIND), -1);
  EXPECT_EQ(errno, ENOENT);

  // Should be unblocked now.
  ASSERT_TRUE(TryBind(BLOCKED_PORT, 0));
}

TEST_F(BpfCgroupTest, BlockBindWithReturnFlags) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(5, 12)) {
    GTEST_SKIP() << "BPF_RET_BIND_NO_CAP_NET_BIND_SERVICE return values require Linux >= 5.12.";
  }

  // BPF_CGROUP_INET{4,6}_BIND encodes BPF_RET_BIND_NO_CAP_NET_BIND_SERVICE (1) in result >> 1
  // and the allow/reject verdict in result & 1: 2 rejects the bind, 3 allows it.
  constexpr int32_t kRejectWithNoCapNetBindService = 2;
  constexpr int32_t kAllowWithNoCapNetBindService = 3;

  {
    SCOPED_TRACE("BPF_CGROUP_INET4_BIND");
    ASSERT_TRUE(TryBind(BLOCKED_PORT, 0, AF_INET));
    auto prog = LoadBlockPortProgram(BPF_CGROUP_INET4_BIND, kRejectWithNoCapNetBindService,
                                     kAllowWithNoCapNetBindService);
    AttachToRootCgroup(BPF_CGROUP_INET4_BIND, prog.get());
    EXPECT_TRUE(TryBind(BLOCKED_PORT, EPERM, AF_INET));
    EXPECT_TRUE(TryBind(BLOCKED_PORT + 1, 0, AF_INET));
    DetachFromRootCgroup(BPF_CGROUP_INET4_BIND);
    EXPECT_TRUE(TryBind(BLOCKED_PORT, 0, AF_INET));
  }

  {
    SCOPED_TRACE("BPF_CGROUP_INET6_BIND");
    ASSERT_TRUE(TryBind(BLOCKED_PORT, 0, AF_INET6));
    auto prog = LoadBlockPortProgram(BPF_CGROUP_INET6_BIND, kRejectWithNoCapNetBindService,
                                     kAllowWithNoCapNetBindService);
    AttachToRootCgroup(BPF_CGROUP_INET6_BIND, prog.get());
    EXPECT_TRUE(TryBind(BLOCKED_PORT, EPERM, AF_INET6));
    EXPECT_TRUE(TryBind(BLOCKED_PORT + 1, 0, AF_INET6));
    DetachFromRootCgroup(BPF_CGROUP_INET6_BIND);
    EXPECT_TRUE(TryBind(BLOCKED_PORT, 0, AF_INET6));
  }
}

TEST_F(BpfCgroupTest, BindBypassCapNetBindService) {
  if (!test_helper::IsStarnix() && !test_helper::IsKernelVersionAtLeast(5, 12)) {
    GTEST_SKIP() << "BPF_RET_BIND_NO_CAP_NET_BIND_SERVICE requires Linux >= 5.12.";
  }
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_NET_BIND_SERVICE}));

  int unprivileged_port_start = 1024;
  if (!test_helper::IsStarnix()) {
    std::ifstream sysctl_file("/proc/sys/net/ipv4/ip_unprivileged_port_start");
    if (sysctl_file.is_open()) {
      sysctl_file >> unprivileged_port_start;
    }
    if (unprivileged_port_start <= 1) {
      GTEST_SKIP() << "ip_unprivileged_port_start=" << unprivileged_port_start
                   << " leaves no privileged ports to test.";
    }
  }

  constexpr int32_t kAllowDefault = 1;
  constexpr int32_t kRejectWithNoCapNetBindService = 2;
  constexpr int32_t kAllowWithNoCapNetBindService = 3;

  struct Case {
    const char* name;
    int domain;
    uint32_t attach_type;
  };
  for (const auto& tc : {
           Case{"BPF_CGROUP_INET4_BIND", AF_INET, BPF_CGROUP_INET4_BIND},
           Case{"BPF_CGROUP_INET6_BIND", AF_INET6, BPF_CGROUP_INET6_BIND},
       }) {
    SCOPED_TRACE(tc.name);
    auto priv_port = FindAvailablePrivilegedPort(tc.domain, unprivileged_port_start);
    ASSERT_TRUE(priv_port.has_value()) << "No available privileged port found";

    auto expect_unprivileged_bind = [&](int expected_errno) {
      test_helper::ForkHelper fork_helper;
      fork_helper.RunInForkedProcess([&]() {
        test_helper::UnsetCapabilityEffective(CAP_NET_BIND_SERVICE);
        EXPECT_TRUE(TryBind(*priv_port, expected_errno, tc.domain));
      });
      EXPECT_TRUE(fork_helper.WaitForChildren());
    };

    // 1. Without a cgroup bind program, binding < 1024 without CAP_NET_BIND_SERVICE fails with
    // EACCES.
    expect_unprivileged_bind(EACCES);

    // 2. Returning 1 (Allow without BPF_RET_BIND_NO_CAP_NET_BIND_SERVICE) still enforces
    // CAP_NET_BIND_SERVICE -> EACCES.
    {
      auto allow_prog = LoadConstSockAddrProgram(tc.attach_type, kAllowDefault);
      AttachToRootCgroup(tc.attach_type, allow_prog.get());
      expect_unprivileged_bind(EACCES);
      DetachFromRootCgroup(tc.attach_type);
    }

    // 3. Returning 3 (Allow with BPF_RET_BIND_NO_CAP_NET_BIND_SERVICE) bypasses
    // CAP_NET_BIND_SERVICE -> bind succeeds.
    {
      auto bypass_prog = LoadConstSockAddrProgram(tc.attach_type, kAllowWithNoCapNetBindService);
      AttachToRootCgroup(tc.attach_type, bypass_prog.get());
      expect_unprivileged_bind(0);
      DetachFromRootCgroup(tc.attach_type);
    }

    // 4. Returning 2 (Block with BPF_RET_BIND_NO_CAP_NET_BIND_SERVICE) rejects in eBPF before
    // CAP_NET_BIND_SERVICE -> EPERM.
    {
      auto reject_prog = LoadConstSockAddrProgram(tc.attach_type, kRejectWithNoCapNetBindService);
      AttachToRootCgroup(tc.attach_type, reject_prog.get());
      expect_unprivileged_bind(EPERM);
      DetachFromRootCgroup(tc.attach_type);
    }
  }
}

TEST_F(BpfCgroupTest, BlockConnect) {
  ASSERT_TRUE(TryConnect(BLOCKED_PORT, 0));

  auto prog = LoadBlockPortProgram(BPF_CGROUP_INET4_CONNECT);

  AttachToRootCgroup(BPF_CGROUP_INET4_CONNECT, prog.get());

  // The port should be blocked now.
  ASSERT_TRUE(TryConnect(BLOCKED_PORT, EPERM));

  // Other ports are not blocked.
  ASSERT_TRUE(TryConnect(BLOCKED_PORT + 1, 0));

  DetachFromRootCgroup(BPF_CGROUP_INET4_CONNECT);

  // Should be unblocked now.
  ASSERT_TRUE(TryConnect(BLOCKED_PORT, 0));
}

// Checks that epoll is handled properly for program FDs.
TEST_F(BpfCgroupTest, ProgFdEpoll) {
  auto prog = LoadBlockPortProgram(BPF_CGROUP_INET4_CONNECT);

  fbl::unique_fd epollfd(SAFE_SYSCALL(epoll_create(1)));

  struct epoll_event ev;
  ev.events = EPOLLIN;

  ASSERT_EQ(epoll_ctl(epollfd.get(), EPOLL_CTL_ADD, prog.get(), &ev), -1);
  ASSERT_EQ(errno, EPERM);
}

TEST_F(BpfCgroupTest, CgroupSkbAttachRequiresNetAdmin) {
  auto prog = LoadCgroupSkbProgram(BPF_CGROUP_INET_INGRESS);

  AttachToRootCgroup(BPF_CGROUP_INET_INGRESS, prog.get());
  DetachFromRootCgroup(BPF_CGROUP_INET_INGRESS);

  // Older versions of Linux behave inconsisntently with current versions:
  //  - CAP_NET_ADMIN is needed even with CAP_SYS_ADMIN.
  //  - EINVAL returned instead of EPERM.
  bool version_at_least_6_9 = test_helper::IsKernelVersionAtLeast(6, 9);

  test_helper::ForkHelper fork_helper;
  if (version_at_least_6_9) {
    SCOPED_TRACE("Without CAP_NET_ADMIN");
    fork_helper.RunInForkedProcess([&]() {
      test_helper::UnsetCapabilityEffective(CAP_NET_ADMIN);
      AttachToRootCgroup(BPF_CGROUP_INET_INGRESS, prog.get());
      DetachFromRootCgroup(BPF_CGROUP_INET_INGRESS);
    });
    ASSERT_TRUE(fork_helper.WaitForChildren());
  }

  {
    SCOPED_TRACE("Without CAP_SYS_ADMIN");
    fork_helper.RunInForkedProcess([&]() {
      test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
      AttachToRootCgroup(BPF_CGROUP_INET_INGRESS, prog.get());
      DetachFromRootCgroup(BPF_CGROUP_INET_INGRESS);
    });
    ASSERT_TRUE(fork_helper.WaitForChildren());
  }

  {
    SCOPED_TRACE("Without CAP_SYS_ADMIN and CAP_BPF, unpriv_disabled");
    auto unpriv_bpf_disabled_sysctl = SetUnprivilegedBpfDisabled(/*disabled=*/true);
    ASSERT_THAT(unpriv_bpf_disabled_sysctl, SyscallResultIsOk());

    fork_helper.RunInForkedProcess([&]() {
      test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
      test_helper::UnsetCapabilityEffective(CAP_BPF);
      AttachToRootCgroup(BPF_CGROUP_INET_INGRESS, prog.get());
      DetachFromRootCgroup(BPF_CGROUP_INET_INGRESS);
    });
    ASSERT_TRUE(fork_helper.WaitForChildren());
  }

  SCOPED_TRACE("Without CAP_SYS_ADMIN and CAP_NET_ADMIN");
  AttachToRootCgroup(BPF_CGROUP_INET_INGRESS, prog.get());
  auto detach_on_exit = fit::defer([&]() { TryDetachFromRootCgroup(BPF_CGROUP_INET_INGRESS); });
  fork_helper.RunInForkedProcess([&]() {
    test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
    test_helper::UnsetCapabilityEffective(CAP_NET_ADMIN);
    EXPECT_THAT(TryAttachToRootCgroup(BPF_CGROUP_INET_INGRESS, prog.get()), SyscallFails());

    // On Linux this may fail with `EINVAL`,
    if (version_at_least_6_9) {
      EXPECT_EQ(errno, EPERM);
    }

    test_helper::DropAllCapabilities();
    EXPECT_THAT(TryDetachFromRootCgroup(BPF_CGROUP_INET_INGRESS), SyscallSucceeds());
  });
  ASSERT_TRUE(fork_helper.WaitForChildren());
}

class BpfIdTest : public BpfTestBase {
 protected:
  std::optional<int> GetNext(int cmd, int start_id) {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.start_id = start_id;
    int result = bpf(cmd, &attr);
    if (result < 0) {
      return std::nullopt;
    }
    return attr.next_id;
  }

  std::vector<int> GetObjectList(int get_next_cmd) {
    int last = 0;
    std::vector<int> result;
    while (true) {
      auto next = GetNext(get_next_cmd, last);
      if (!next) {
        EXPECT_EQ(errno, ENOENT);
        break;
      }
      last = *next;
      result.push_back(*next);
    }
    return result;
  }

  std::vector<int> GetProgIds() { return GetObjectList(BPF_PROG_GET_NEXT_ID); }
  std::vector<int> GetMapIds() { return GetObjectList(BPF_MAP_GET_NEXT_ID); }
  std::vector<int> GetBtfIds() { return GetObjectList(BPF_BTF_GET_NEXT_ID); }

  static fbl::unique_fd BtfGetFdById(uint32_t btf_id, uint32_t open_flags = 0,
                                     uint32_t next_id = 0) {
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.btf_id = btf_id;
    attr.open_flags = open_flags;
    attr.next_id = next_id;
    return fbl::unique_fd(bpf(BPF_BTF_GET_FD_BY_ID, &attr));
  }

  static uint32_t BpfGetBtfId(int fd) {
    bpf_btf_info info = {};
    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.info.bpf_fd = static_cast<uint32_t>(fd);
    attr.info.info_len = sizeof(info);
    attr.info.info = reinterpret_cast<uint64_t>(&info);
    EXPECT_THAT(bpf(BPF_OBJ_GET_INFO_BY_FD, &attr), SyscallSucceeds());
    return info.id;
  }
};

TEST_F(BpfIdTest, ProgIds) {
  auto progs_before = GetProgIds();

  // A bpf program that blocks bind on 42.
  bpf_insn program[] = {
      // r0 <- 1
      BPF_MOV_IMM(0, 1),
      // exit
      BPF_RETURN(),
  };

  auto prog =
      LoadProgram(program, sizeof(program) / sizeof(program[0]), BPF_PROG_TYPE_SOCKET_FILTER, 0);
  int prog_id = BpfGetProgId(prog.get());

  auto progs_after = GetProgIds();

  ASSERT_TRUE(std::find(progs_before.begin(), progs_before.end(), prog_id) == progs_before.end());
  ASSERT_TRUE(std::find(progs_after.begin(), progs_after.end(), prog_id) != progs_after.end());

  prog.reset();

  progs_after = GetProgIds();
  ASSERT_TRUE(std::find(progs_after.begin(), progs_after.end(), prog_id) == progs_after.end());
}

TEST_F(BpfIdTest, MapIds) {
  auto maps_before = GetMapIds();

  auto map = CreateMap(BPF_MAP_TYPE_ARRAY, sizeof(int), 1024, 10);
  int map_id = BpfGetMapId(map.get());

  auto maps_after = GetMapIds();

  ASSERT_TRUE(std::find(maps_before.begin(), maps_before.end(), map_id) == maps_before.end());
  ASSERT_TRUE(std::find(maps_after.begin(), maps_after.end(), map_id) != maps_after.end());

  map.reset();

  maps_after = GetMapIds();
  ASSERT_TRUE(std::find(maps_after.begin(), maps_after.end(), map_id) == maps_after.end());
}

TEST_F(BpfIdTest, BtfIds) {
  auto btfs_before = GetBtfIds();

  fbl::unique_fd btf = LoadIntBtf();
  ASSERT_THAT(btf.get(), SyscallSucceeds());
  uint32_t btf_id = BpfGetBtfId(btf.get());
  ASSERT_GT(btf_id, 0u);
  int btf_id_int = static_cast<int>(btf_id);

  // Hold a second live BTF object simultaneously so GetBtfIds() steps between user BTF IDs.
  fbl::unique_fd btf2 = LoadIntBtf();
  ASSERT_THAT(btf2.get(), SyscallSucceeds());
  uint32_t btf_id2 = BpfGetBtfId(btf2.get());
  ASSERT_GT(btf_id2, 0u);
  ASSERT_NE(btf_id, btf_id2);
  int btf_id2_int = static_cast<int>(btf_id2);

  auto btfs_after = GetBtfIds();
  ASSERT_EQ(std::ranges::find(btfs_before, btf_id_int), btfs_before.end());
  ASSERT_EQ(std::ranges::find(btfs_before, btf_id2_int), btfs_before.end());
  ASSERT_NE(std::ranges::find(btfs_after, btf_id_int), btfs_after.end());
  ASSERT_NE(std::ranges::find(btfs_after, btf_id2_int), btfs_after.end());

  // BPF_BTF_GET_NEXT_ID accepts an 8-byte attr_size (start_id + next_id), preserves start_id,
  // accepts a non-zero input next_id, and leaves bytes past next_id untouched.
  struct ShortNextIdAttr {
    uint32_t start_id;
    uint32_t next_id;
    uint32_t sentinel;
  };
  static_assert(offsetof(bpf_attr, next_id) == 4);
  static_assert(offsetof(ShortNextIdAttr, sentinel) == 8);
  const uint32_t low_id = std::min(btf_id, btf_id2);
  const uint32_t high_id = std::max(btf_id, btf_id2);
  ShortNextIdAttr short_attr = {
      .start_id = low_id,
      .next_id = 0xdeadbeef,
      .sentinel = 0xa5a5a5a5,
  };
  ASSERT_THAT(syscall(__NR_bpf, BPF_BTF_GET_NEXT_ID, &short_attr, 8), SyscallSucceeds());
  EXPECT_EQ(short_attr.start_id, low_id);
  EXPECT_GT(short_attr.next_id, low_id);
  EXPECT_LE(short_attr.next_id, high_id);
  EXPECT_EQ(short_attr.sentinel, 0xa5a5a5a5u);

  // Re-opening by ID succeeds, opens read-only, matches the ID, and keeps the BTF object alive.
  fbl::unique_fd reopened = BtfGetFdById(btf_id);
  ASSERT_THAT(reopened.get(), SyscallSucceeds());
  EXPECT_EQ(fcntl(reopened.get(), F_GETFL) & O_ACCMODE, O_RDONLY);
  uint8_t byte = 0;
  EXPECT_THAT(write(reopened.get(), &byte, sizeof(byte)), SyscallFailsWithErrno(EBADF));
  EXPECT_EQ(BpfGetBtfId(reopened.get()), btf_id);

  // Non-zero open_flags is rejected on BPF_BTF_GET_FD_BY_ID; non-zero next_id is rejected prior
  // to Linux 6.15 (which extended the command with BPF token fields).
  EXPECT_THAT(BtfGetFdById(btf_id, BPF_F_RDONLY).get(), SyscallFailsWithErrno(EINVAL));
  if (!test_helper::IsKernelVersionAtLeast(6, 15)) {
    EXPECT_THAT(BtfGetFdById(btf_id, 0, 1).get(), SyscallFailsWithErrno(EINVAL));
  }

  // Non-zero open_flags are rejected on BPF_BTF_GET_NEXT_ID.
  bpf_attr next_attr;
  memset(&next_attr, 0, sizeof(next_attr));
  next_attr.open_flags = 1;
  EXPECT_THAT(bpf(BPF_BTF_GET_NEXT_ID, &next_attr), SyscallFailsWithErrno(EINVAL));

  // Querying at INT32_MAX - 1 returns ENOENT; start_id >= INT32_MAX fails with EINVAL.
  memset(&next_attr, 0, sizeof(next_attr));
  next_attr.start_id = static_cast<uint32_t>(INT32_MAX) - 1u;
  EXPECT_THAT(bpf(BPF_BTF_GET_NEXT_ID, &next_attr), SyscallFailsWithErrno(ENOENT));
  memset(&next_attr, 0, sizeof(next_attr));
  next_attr.start_id = static_cast<uint32_t>(INT32_MAX);
  EXPECT_THAT(bpf(BPF_BTF_GET_NEXT_ID, &next_attr), SyscallFailsWithErrno(EINVAL));
  memset(&next_attr, 0, sizeof(next_attr));
  next_attr.start_id = UINT32_MAX;
  EXPECT_THAT(bpf(BPF_BTF_GET_NEXT_ID, &next_attr), SyscallFailsWithErrno(EINVAL));

  btf.reset();
  btfs_after = GetBtfIds();
  ASSERT_NE(std::ranges::find(btfs_after, btf_id_int), btfs_after.end());

  reopened.reset();
  btfs_after = GetBtfIds();
  ASSERT_EQ(std::ranges::find(btfs_after, btf_id_int), btfs_after.end());
  ASSERT_NE(std::ranges::find(btfs_after, btf_id2_int), btfs_after.end());
  EXPECT_THAT(BtfGetFdById(btf_id).get(), SyscallFailsWithErrno(ENOENT));

  btf2.reset();
  btfs_after = GetBtfIds();
  ASSERT_EQ(std::ranges::find(btfs_after, btf_id2_int), btfs_after.end());
  EXPECT_THAT(BtfGetFdById(btf_id2).get(), SyscallFailsWithErrno(ENOENT));
}

TEST_F(BpfIdTest, RequiresSysAdmin) {
  // Create a BPF program, a map, and a BTF object while capabilities are still present.
  bpf_insn program_insns[] = {
      BPF_MOV_IMM(0, 1),
      BPF_RETURN(),
  };
  auto prog = LoadProgram(program_insns, sizeof(program_insns) / sizeof(program_insns[0]),
                          BPF_PROG_TYPE_SOCKET_FILTER, 0);
  int prog_id = BpfGetProgId(prog.get());

  auto map = CreateMap(BPF_MAP_TYPE_ARRAY, sizeof(int), 1024, 10);
  int map_id = BpfGetMapId(map.get());

  fbl::unique_fd btf = LoadIntBtf();
  ASSERT_THAT(btf.get(), SyscallSucceeds());
  uint32_t btf_id = BpfGetBtfId(btf.get());

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([prog_id, map_id, btf_id] {
    test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);

    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));

    // BPF_PROG_GET_NEXT_ID
    attr.start_id = 0;
    EXPECT_EQ(bpf(BPF_PROG_GET_NEXT_ID, &attr), -1);
    EXPECT_EQ(errno, EPERM);

    // BPF_MAP_GET_NEXT_ID
    memset(&attr, 0, sizeof(attr));
    attr.start_id = 0;
    EXPECT_EQ(bpf(BPF_MAP_GET_NEXT_ID, &attr), -1);
    EXPECT_EQ(errno, EPERM);

    // BPF_BTF_GET_NEXT_ID
    memset(&attr, 0, sizeof(attr));
    attr.start_id = 0;
    EXPECT_EQ(bpf(BPF_BTF_GET_NEXT_ID, &attr), -1);
    EXPECT_EQ(errno, EPERM);

    // BPF_PROG_GET_FD_BY_ID
    memset(&attr, 0, sizeof(attr));
    attr.prog_id = prog_id;
    EXPECT_EQ(bpf(BPF_PROG_GET_FD_BY_ID, &attr), -1);
    EXPECT_EQ(errno, EPERM);

    // BPF_MAP_GET_FD_BY_ID
    memset(&attr, 0, sizeof(attr));
    attr.map_id = map_id;
    EXPECT_EQ(bpf(BPF_MAP_GET_FD_BY_ID, &attr), -1);
    EXPECT_EQ(errno, EPERM);

    // BPF_BTF_GET_FD_BY_ID
    memset(&attr, 0, sizeof(attr));
    attr.btf_id = btf_id;
    EXPECT_EQ(bpf(BPF_BTF_GET_FD_BY_ID, &attr), -1);
    EXPECT_EQ(errno, EPERM);

    // Malformed BTF ID attributes fail with EINVAL before CAP_SYS_ADMIN is checked.
    memset(&attr, 0, sizeof(attr));
    attr.open_flags = 1;
    EXPECT_THAT(bpf(BPF_BTF_GET_NEXT_ID, &attr), SyscallFailsWithErrno(EINVAL));

    memset(&attr, 0, sizeof(attr));
    attr.start_id = static_cast<uint32_t>(INT32_MAX);
    EXPECT_THAT(bpf(BPF_BTF_GET_NEXT_ID, &attr), SyscallFailsWithErrno(EINVAL));

    memset(&attr, 0, sizeof(attr));
    attr.btf_id = btf_id;
    attr.open_flags = BPF_F_RDONLY;
    EXPECT_THAT(bpf(BPF_BTF_GET_FD_BY_ID, &attr), SyscallFailsWithErrno(EINVAL));
  });
  EXPECT_TRUE(fork_helper.WaitForChildren());
}

TEST_F(BpfIdTest, MapGetFdByIdRespectsOpenFlags) {
  auto map = TryCreateMap(BPF_MAP_TYPE_HASH, sizeof(int), sizeof(int), 10);
  ASSERT_THAT(map.get(), SyscallSucceeds());

  int key = 1;
  int value = 42;
  ASSERT_THAT(MapUpdate(map.get(), &key, &value), SyscallSucceeds());

  int map_id = BpfGetMapId(map.get());
  ASSERT_GT(map_id, 0);
  const uint32_t id = static_cast<uint32_t>(map_id);

  {
    SCOPED_TRACE("BPF_F_RDONLY");
    fbl::unique_fd ro_fd = MapGetFdById(id, BPF_F_RDONLY);
    ASSERT_THAT(ro_fd.get(), SyscallSucceeds());
    ExpectReadOnlyMapFd(ro_fd.get(), map.get(), key);
  }

  {
    SCOPED_TRACE("BPF_F_WRONLY");
    fbl::unique_fd wo_fd = MapGetFdById(id, BPF_F_WRONLY);
    ASSERT_THAT(wo_fd.get(), SyscallSucceeds());
    ExpectWriteOnlyMapFd(wo_fd.get(), key);
  }

  // Conflicting or unrecognized open_flags must be rejected with EINVAL.
  EXPECT_THAT(MapGetFdById(id, BPF_F_RDONLY | BPF_F_WRONLY).get(), SyscallFailsWithErrno(EINVAL));
  EXPECT_THAT(MapGetFdById(id, BPF_F_NO_PREALLOC).get(), SyscallFailsWithErrno(EINVAL));
}

TEST_F(BpfCgroupTest, QueryProg) {
  // Load program
  bpf_insn program[] = {
      BPF_MOV_IMM(0, 1),
      BPF_RETURN(),
  };
  fbl::unique_fd prog_fd = LoadProgram(program, sizeof(program) / sizeof(program[0]),
                                       BPF_PROG_TYPE_CGROUP_SOCK_ADDR, BPF_CGROUP_INET4_BIND);
  ASSERT_TRUE(prog_fd.is_valid());

  // Attach program
  AttachToRootCgroup(BPF_CGROUP_INET4_BIND, prog_fd.get());

  // Query program
  uint32_t prog_ids[4] = {};
  bpf_attr attr;
  memset(&attr, 0, sizeof(attr));
  attr.query.target_fd = root_cgroup_.get();
  attr.query.attach_type = BPF_CGROUP_INET4_BIND;
  attr.query.prog_cnt = 4;
  attr.query.prog_ids = reinterpret_cast<uint64_t>(prog_ids);

  ASSERT_THAT(bpf(BPF_PROG_QUERY, &attr), SyscallSucceeds());
  EXPECT_EQ(attr.query.prog_cnt, 1u);
  EXPECT_NE(prog_ids[0], 0u);

  // Query program count with prog_cnt = 0 and prog_ids = NULL.
  memset(&attr, 0, sizeof(attr));
  attr.query.target_fd = root_cgroup_.get();
  attr.query.attach_type = BPF_CGROUP_INET4_BIND;
  attr.query.prog_cnt = 0;
  attr.query.prog_ids = 0;

  ASSERT_THAT(bpf(BPF_PROG_QUERY, &attr), SyscallSucceeds());
  EXPECT_EQ(attr.query.prog_cnt, 1u);

  // Querying succeeds with CAP_NET_ADMIN alone (without CAP_BPF or CAP_SYS_ADMIN).
  test_helper::ForkHelper fork_helper;
  attr.query.prog_cnt = 0;
  fork_helper.RunInForkedProcess([&]() {
    test_helper::UnsetCapabilityEffective(CAP_BPF);
    test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
    EXPECT_THAT(bpf(BPF_PROG_QUERY, &attr), SyscallSucceeds());
    EXPECT_EQ(attr.query.prog_cnt, 1u);
  });
  EXPECT_TRUE(fork_helper.WaitForChildren());

  // Querying without CAP_NET_ADMIN fails with EPERM.
  fork_helper.RunInForkedProcess([&]() {
    test_helper::UnsetCapabilityEffective(CAP_NET_ADMIN);
    EXPECT_THAT(bpf(BPF_PROG_QUERY, &attr), SyscallFailsWithErrno(EPERM));
  });
  EXPECT_TRUE(fork_helper.WaitForChildren());

  DetachFromRootCgroup(BPF_CGROUP_INET4_BIND);

  // Query after detach returns 0 programs.
  memset(&attr, 0, sizeof(attr));
  attr.query.target_fd = root_cgroup_.get();
  attr.query.attach_type = BPF_CGROUP_INET4_BIND;
  attr.query.prog_cnt = 4;
  attr.query.prog_ids = reinterpret_cast<uint64_t>(prog_ids);
  ASSERT_THAT(bpf(BPF_PROG_QUERY, &attr), SyscallSucceeds());
  EXPECT_EQ(attr.query.prog_cnt, 0u);

  // Query netstack-attached cgroup skb program (BPF_CGROUP_INET_INGRESS).
  auto skb_prog_fd = LoadCgroupSkbProgram(BPF_CGROUP_INET_INGRESS);
  AttachToRootCgroup(BPF_CGROUP_INET_INGRESS, skb_prog_fd.get());

  memset(prog_ids, 0, sizeof(prog_ids));
  memset(&attr, 0, sizeof(attr));
  attr.query.target_fd = root_cgroup_.get();
  attr.query.attach_type = BPF_CGROUP_INET_INGRESS;
  attr.query.prog_cnt = 4;
  attr.query.prog_ids = reinterpret_cast<uint64_t>(prog_ids);
  ASSERT_THAT(bpf(BPF_PROG_QUERY, &attr), SyscallSucceeds());
  EXPECT_EQ(attr.query.prog_cnt, 1u);
  EXPECT_NE(prog_ids[0], 0u);

  DetachFromRootCgroup(BPF_CGROUP_INET_INGRESS);
}

TEST_F(BpfCgroupTest, AttachRejectsInvalidBpfFd) {
  fbl::unique_fd non_bpf_fd(open("/dev/null", O_RDWR));
  ASSERT_THAT(non_bpf_fd.get(), SyscallSucceeds());

  fbl::unique_fd opath_fd(open("/dev/null", O_PATH));
  ASSERT_THAT(opath_fd.get(), SyscallSucceeds());

  fbl::unique_fd map_fd = CreateMap(BPF_MAP_TYPE_ARRAY, sizeof(int), sizeof(int), 1);
  ASSERT_THAT(map_fd.get(), SyscallSucceeds());

  // Open and close `temp_fd` last so no subsequent setup call reuses `closed_fd`.
  fbl::unique_fd temp_fd(open("/dev/null", O_RDWR));
  ASSERT_THAT(temp_fd.get(), SyscallSucceeds());
  int closed_fd = temp_fd.get();
  temp_fd.reset();

  struct Case {
    const char* name;
    int fd;
    int expected_errno;
  };
  for (const Case& tc : {
           Case{"non_bpf_fd", non_bpf_fd.get(), EINVAL},
           Case{"closed_fd", closed_fd, EBADF},
           Case{"opath_fd", opath_fd.get(), EBADF},
           Case{"map_fd", map_fd.get(), EINVAL},
       }) {
    SCOPED_TRACE(tc.name);

    bpf_attr attach_attr;
    memset(&attach_attr, 0, sizeof(attach_attr));
    attach_attr.target_fd = static_cast<uint32_t>(root_cgroup_.get());
    attach_attr.attach_bpf_fd = static_cast<uint32_t>(tc.fd);
    attach_attr.attach_type = BPF_CGROUP_INET4_BIND;
    EXPECT_THAT(bpf(BPF_PROG_ATTACH, &attach_attr), SyscallFailsWithErrno(tc.expected_errno));
  }
}

TEST(BpfTest, SocketFilterDiamondBranchingBounded) {
  // Construct a cBPF diamond-branching program (64 conditional branches that converge at every
  // step: 2^64 abstract paths without state pruning). Both Linux and Starnix must complete
  // verification quickly without unbounded memory or CPU growth.
  std::vector<sock_filter> filter;
  filter.push_back(BPF_STMT(BPF_LD | BPF_W | BPF_LEN, 0));
  for (int i = 0; i < 64; ++i) {
    filter.push_back(BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, static_cast<uint32_t>(i), 0, 1));
    filter.push_back(BPF_STMT(BPF_ALU | BPF_ADD | BPF_K, 1));
  }
  filter.push_back(BPF_STMT(BPF_RET | BPF_K, 0xffff));

  sock_fprog prog = {
      .len = static_cast<unsigned short>(filter.size()),
      .filter = filter.data(),
  };

  bool verified_on_at_least_one_socket = false;

  fbl::unique_fd udp_sock(socket(AF_INET, SOCK_DGRAM, 0));
  ASSERT_TRUE(udp_sock.is_valid()) << strerror(errno);
  if (setsockopt(udp_sock.get(), SOL_SOCKET, SO_ATTACH_FILTER, &prog, sizeof(prog)) == 0) {
    verified_on_at_least_one_socket = true;
  } else {
    // Starnix currently supports SO_ATTACH_FILTER only on AF_PACKET sockets and returns ENOTSUP
    // on AF_INET sockets.
    EXPECT_THAT(errno, testing::AnyOf(testing::Eq(ENOTSUP), testing::Eq(EOPNOTSUPP)))
        << "Unexpected errno: " << strerror(errno);
  }

  fbl::unique_fd packet_sock(socket(AF_PACKET, SOCK_RAW, 0));
  if (packet_sock.is_valid()) {
    EXPECT_THAT(setsockopt(packet_sock.get(), SOL_SOCKET, SO_ATTACH_FILTER, &prog, sizeof(prog)),
                SyscallSucceeds());
    verified_on_at_least_one_socket = true;
  } else {
    const int err = errno;
    EXPECT_TRUE(err == EPERM || err == EACCES || err == EAFNOSUPPORT)
        << "Unexpected errno: " << strerror(err);
    if (err == EPERM || err == EACCES) {
      if (!verified_on_at_least_one_socket || test_helper::IsPrivilegedTestEnvironment()) {
        SKIP_UNLESS_PRIVILEGED(false) << "CAP_NET_RAW required for AF_PACKET socket";
      }
    } else if (err == EAFNOSUPPORT && !verified_on_at_least_one_socket) {
      GTEST_SKIP() << "AF_PACKET socket not supported";
    }
  }

  EXPECT_TRUE(verified_on_at_least_one_socket);
}

TEST_F(BpfTestBase, SocketFilterSoAttachBpf) {
  bpf_insn program[] = {
      {BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0xffff},
      {BPF_JMP | BPF_EXIT, 0, 0, 0, 0},
  };
  fbl::unique_fd prog_fd = LoadProgram(program, std::size(program), BPF_PROG_TYPE_SOCKET_FILTER, 0);
  ASSERT_TRUE(prog_fd.is_valid());

  bool verified_on_at_least_one_socket = false;

  fbl::unique_fd udp_sock(socket(AF_INET, SOCK_DGRAM, 0));
  ASSERT_TRUE(udp_sock.is_valid()) << strerror(errno);
  int fd = prog_fd.get();
  if (setsockopt(udp_sock.get(), SOL_SOCKET, SO_ATTACH_BPF, &fd, sizeof(fd)) == 0) {
    verified_on_at_least_one_socket = true;
  } else {
    EXPECT_THAT(errno, testing::AnyOf(testing::Eq(ENOTSUP), testing::Eq(EOPNOTSUPP)))
        << "Unexpected errno: " << strerror(errno);
  }

  fbl::unique_fd packet_sock(socket(AF_PACKET, SOCK_RAW, 0));
  if (packet_sock.is_valid()) {
    EXPECT_THAT(setsockopt(packet_sock.get(), SOL_SOCKET, SO_ATTACH_BPF, &fd, sizeof(fd)),
                SyscallSucceeds());
    verified_on_at_least_one_socket = true;

    // Reject attaching a program of wrong type (e.g. CGROUP_SKB).
    bpf_insn cgroup_program[] = {
        {BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 1},
        {BPF_JMP | BPF_EXIT, 0, 0, 0, 0},
    };
    fbl::unique_fd cgroup_prog_fd =
        LoadProgram(cgroup_program, std::size(cgroup_program), BPF_PROG_TYPE_CGROUP_SKB, 0);
    if (cgroup_prog_fd.is_valid()) {
      int invalid_fd = cgroup_prog_fd.get();
      EXPECT_THAT(
          setsockopt(packet_sock.get(), SOL_SOCKET, SO_ATTACH_BPF, &invalid_fd, sizeof(invalid_fd)),
          SyscallFailsWithErrno(EINVAL));
    }
  } else {
    const int err = errno;
    EXPECT_TRUE(err == EPERM || err == EACCES || err == EAFNOSUPPORT)
        << "Unexpected errno: " << strerror(err);
    if (err == EPERM || err == EACCES) {
      if (!verified_on_at_least_one_socket || test_helper::IsPrivilegedTestEnvironment()) {
        SKIP_UNLESS_PRIVILEGED(false) << "CAP_NET_RAW required for AF_PACKET socket";
      }
    } else if (err == EAFNOSUPPORT && !verified_on_at_least_one_socket) {
      GTEST_SKIP() << "AF_PACKET socket not supported";
    }
  }

  EXPECT_TRUE(verified_on_at_least_one_socket);
}

TEST_F(BpfTestBase, VerifierRejectsUnboundedBackwardLoop) {
  // Backward jump loop: r0 = 0; loop: r0 += 1; if r0 != 2000000 goto loop; exit
  // In Starnix, this exceeds MAX_JMP_SEQ (8,192) after 8,193 jumps (16,385 instructions, well
  // below BPF_MAX_INSTS = 65,536). In Linux, 2,000,000 iterations also exceeds the verifier
  // complexity limits (BPF_COMPLEXITY_LIMIT_JMP_SEQ / BPF_COMPLEXITY_LIMIT_INSNS).
  // Load with log_level = 0 so the Linux kernel verifier returns E2BIG directly rather than
  // ENOSPC from overflowing a small log_buf.
  bpf_insn program[] = {
      BPF_MOV_IMM(0, 0),
      BPF_ADD_IMM(0, 1),
      BPF_JNE_IMM(0, 2000000, -2),
      BPF_RETURN(),
  };

  union bpf_attr attr;
  memset(&attr, 0, sizeof(attr));
  attr.prog_type = BPF_PROG_TYPE_SOCKET_FILTER;
  attr.insns = reinterpret_cast<uint64_t>(program);
  attr.insn_cnt = static_cast<uint32_t>(sizeof(program) / sizeof(program[0]));
  attr.license = reinterpret_cast<uint64_t>("N/A");

  fbl::unique_fd fd(bpf(BPF_PROG_LOAD, &attr));
  EXPECT_THAT(fd.get(), SyscallFailsWithErrno(E2BIG));
}

TEST_F(BpfTestBase, SkbPullDataInvalidatesPacketPointers) {
  // Stale `data` (r7) and `data_end` (r8) held in registers across `bpf_skb_pull_data` must be
  // invalidated so the program cannot re-establish packet bounds and dereference stale `data`.
  bpf_insn stale_regs_prog[] = {
      // r6 = r1 (__sk_buff*)
      BPF_MOV_REG(6, 1),
      // r7 = skb->data; r8 = skb->data_end
      BPF_LOAD_OFFSET(7, 6, static_cast<int16_t>(offsetof(__sk_buff, data))),
      BPF_LOAD_OFFSET(8, 6, static_cast<int16_t>(offsetof(__sk_buff, data_end))),
      // bpf_skb_pull_data(skb, 8)
      BPF_MOV_REG(1, 6),
      BPF_MOV_IMM(2, 8),
      BPF_CALL_EXTERNAL(BPF_FUNC_skb_pull_data),
      // Attempt to re-check stale r7/r8 and read *(uint8_t*)r7.
      BPF_MOV_REG(9, 7),
      BPF_ADD_IMM(9, 4),
      bpf_insn{
          .code = BPF_JMP | BPF_JGT | BPF_X,
          .dst_reg = 9,
          .src_reg = 8,
          .off = 1,
          .imm = 0,
      },
      bpf_insn{
          .code = BPF_LDX | BPF_MEM | BPF_B,
          .dst_reg = 0,
          .src_reg = 7,
          .off = 0,
          .imm = 0,
      },
      BPF_MOV_IMM(0, 0),
      BPF_RETURN(),
  };
  fbl::unique_fd stale_regs_fd =
      TryLoadProgram(stale_regs_prog, std::size(stale_regs_prog), BPF_PROG_TYPE_SCHED_ACT, 0);
  EXPECT_THAT(stale_regs_fd.get(), SyscallFailsWithErrno(EACCES));

  // Spilled `data` ([r10 - 8]) and `data_end` ([r10 - 16]) on the stack must likewise be
  // invalidated across `bpf_skb_pull_data`.
  bpf_insn stale_stack_prog[] = {
      // r6 = r1 (__sk_buff*)
      BPF_MOV_REG(6, 1),
      // Spill skb->data and skb->data_end to the stack.
      BPF_LOAD_OFFSET(2, 6, static_cast<int16_t>(offsetof(__sk_buff, data))),
      BPF_LOAD_OFFSET(3, 6, static_cast<int16_t>(offsetof(__sk_buff, data_end))),
      bpf_insn{
          .code = BPF_STX | BPF_MEM | BPF_DW,
          .dst_reg = 10,
          .src_reg = 2,
          .off = -8,
          .imm = 0,
      },
      bpf_insn{
          .code = BPF_STX | BPF_MEM | BPF_DW,
          .dst_reg = 10,
          .src_reg = 3,
          .off = -16,
          .imm = 0,
      },
      // bpf_skb_pull_data(skb, 8)
      BPF_MOV_REG(1, 6),
      BPF_MOV_IMM(2, 8),
      BPF_CALL_EXTERNAL(BPF_FUNC_skb_pull_data),
      // Reload stale pointers from the stack, re-check, and read *(uint8_t*)r7.
      bpf_insn{
          .code = BPF_LDX | BPF_MEM | BPF_DW,
          .dst_reg = 7,
          .src_reg = 10,
          .off = -8,
          .imm = 0,
      },
      bpf_insn{
          .code = BPF_LDX | BPF_MEM | BPF_DW,
          .dst_reg = 8,
          .src_reg = 10,
          .off = -16,
          .imm = 0,
      },
      BPF_MOV_REG(9, 7),
      BPF_ADD_IMM(9, 4),
      bpf_insn{
          .code = BPF_JMP | BPF_JGT | BPF_X,
          .dst_reg = 9,
          .src_reg = 8,
          .off = 1,
          .imm = 0,
      },
      bpf_insn{
          .code = BPF_LDX | BPF_MEM | BPF_B,
          .dst_reg = 0,
          .src_reg = 7,
          .off = 0,
          .imm = 0,
      },
      BPF_MOV_IMM(0, 0),
      BPF_RETURN(),
  };
  fbl::unique_fd stale_stack_fd =
      TryLoadProgram(stale_stack_prog, std::size(stale_stack_prog), BPF_PROG_TYPE_SCHED_ACT, 0);
  EXPECT_THAT(stale_stack_fd.get(), SyscallFailsWithErrno(EACCES));

  // Reloading fresh `data` and `data_end` from `r6` (`__sk_buff*`) after `bpf_skb_pull_data`
  // must verify and load successfully.
  bpf_insn fresh_reload_prog[] = {
      // r6 = r1 (__sk_buff*)
      BPF_MOV_REG(6, 1),
      // Load initial skb->data and skb->data_end before calling skb_pull_data.
      BPF_LOAD_OFFSET(7, 6, static_cast<int16_t>(offsetof(__sk_buff, data))),
      BPF_LOAD_OFFSET(8, 6, static_cast<int16_t>(offsetof(__sk_buff, data_end))),
      // bpf_skb_pull_data(skb, 8)
      BPF_MOV_REG(1, 6),
      BPF_MOV_IMM(2, 8),
      BPF_CALL_EXTERNAL(BPF_FUNC_skb_pull_data),
      // Reload fresh skb->data and skb->data_end from r6, bounds-check, and read *(uint8_t*)r7.
      BPF_LOAD_OFFSET(7, 6, static_cast<int16_t>(offsetof(__sk_buff, data))),
      BPF_LOAD_OFFSET(8, 6, static_cast<int16_t>(offsetof(__sk_buff, data_end))),
      BPF_MOV_REG(9, 7),
      BPF_ADD_IMM(9, 4),
      bpf_insn{
          .code = BPF_JMP | BPF_JGT | BPF_X,
          .dst_reg = 9,
          .src_reg = 8,
          .off = 1,
          .imm = 0,
      },
      bpf_insn{
          .code = BPF_LDX | BPF_MEM | BPF_B,
          .dst_reg = 0,
          .src_reg = 7,
          .off = 0,
          .imm = 0,
      },
      BPF_MOV_IMM(0, 0),
      BPF_RETURN(),
  };
  fbl::unique_fd fresh_reload_fd =
      LoadProgram(fresh_reload_prog, std::size(fresh_reload_prog), BPF_PROG_TYPE_SCHED_ACT, 0);
  EXPECT_TRUE(fresh_reload_fd.is_valid());
}

TEST_F(BpfTestBase, AttrSizeAbovePageSizeReturnsE2Big) {
  const size_t page_size = static_cast<size_t>(getpagesize());
  std::vector<uint8_t> buf(page_size + 1, 0);

  bpf_attr attr;
  memset(&attr, 0, sizeof(attr));
  attr.map_type = BPF_MAP_TYPE_ARRAY;
  attr.key_size = sizeof(int);
  attr.value_size = sizeof(int);
  attr.max_entries = 1;
  ASSERT_LT(sizeof(attr), page_size);
  memcpy(buf.data(), &attr, sizeof(attr));

  // Exactly PAGE_SIZE with zeroed tail bytes is accepted.
  EXPECT_THAT(
      fbl::unique_fd(static_cast<int>(syscall(__NR_bpf, BPF_MAP_CREATE, buf.data(), page_size)))
          .get(),
      SyscallSucceeds());

  // Exceeding PAGE_SIZE must fail with E2BIG even when trailing bytes are zero or unmapped.
  EXPECT_THAT(
      fbl::unique_fd(static_cast<int>(syscall(__NR_bpf, BPF_MAP_CREATE, buf.data(), page_size + 1)))
          .get(),
      SyscallFailsWithErrno(E2BIG));
  EXPECT_THAT(
      fbl::unique_fd(static_cast<int>(syscall(__NR_bpf, BPF_MAP_CREATE, nullptr, page_size + 1)))
          .get(),
      SyscallFailsWithErrno(E2BIG));

  // Non-zero trailing bytes anywhere up to PAGE_SIZE must fail with E2BIG.
  buf[page_size - 1] = 1;
  EXPECT_THAT(
      fbl::unique_fd(static_cast<int>(syscall(__NR_bpf, BPF_MAP_CREATE, buf.data(), page_size)))
          .get(),
      SyscallFailsWithErrno(E2BIG));
}

// Exceeds Linux's 1,000,000-instruction privileged program limit.
constexpr uint32_t kExcessiveInsnCnt = 1000001;

TEST_F(BpfTestBase, ProgLoadChecksInsnCntBeforeCopy) {
  bpf_attr attr;
  memset(&attr, 0, sizeof(attr));
  attr.prog_type = BPF_PROG_TYPE_SOCKET_FILTER;
  attr.insns = 0;
  attr.license = reinterpret_cast<uint64_t>("N/A");

  // Zero instructions must fail with E2BIG.
  attr.insn_cnt = 0;
  EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(E2BIG));

  // Excess instruction count must fail with E2BIG before reading insns (not EFAULT).
  attr.insn_cnt = kExcessiveInsnCnt;
  EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(E2BIG));

  // Instruction count validation precedes copying `insns` and `prog_name` validation (E2BIG).
  // Once `insn_cnt` is valid, Linux copies `insns` (EFAULT) before validating `prog_name` (EINVAL).
  memcpy(attr.prog_name, "bad/name", sizeof("bad/name"));
  EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(E2BIG));

  attr.insn_cnt = 2;
  EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EFAULT));

  bpf_insn prog[] = {
      BPF_MOV_IMM(0, 0),
      BPF_RETURN(),
  };
  attr.insns = reinterpret_cast<uint64_t>(prog);
  EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EINVAL));
}

TEST_F(BpfTestBase, BtfLoadChecksMaxSizeBeforeCopy) {
  bpf_attr attr;
  memset(&attr, 0, sizeof(attr));
  attr.btf = 0;
  attr.btf_size = (16 * 1024 * 1024) + 1;
  EXPECT_THAT(fbl::unique_fd(bpf(BPF_BTF_LOAD, &attr)).get(), SyscallFailsWithErrno(E2BIG));

  // Flag validation precedes capability checks (EINVAL), which precede the BTF size limit
  // (EPERM rather than E2BIG).
  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([&]() {
    test_helper::DropAllCapabilities();
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_BTF_LOAD, &attr)).get(), SyscallFailsWithErrno(EPERM));

    bpf_attr bad_flags_attr;
    memset(&bad_flags_attr, 0, sizeof(bad_flags_attr));
    bad_flags_attr.btf_flags = 1u << 31;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_BTF_LOAD, &bad_flags_attr)).get(),
                SyscallFailsWithErrno(EINVAL));
  });
  ASSERT_TRUE(fork_helper.WaitForChildren());
}

TEST_F(BpfTestBase, ProgRunChecksInputSizeBoundsBeforeCopy) {
  bpf_insn prog[] = {
      BPF_MOV_IMM(0, 0),
      BPF_RETURN(),
  };
  fbl::unique_fd prog_fd = TryLoadProgram(prog, std::size(prog), BPF_PROG_TYPE_SOCKET_FILTER, 0);
  ASSERT_THAT(prog_fd.get(), SyscallSucceeds());

  // Excessive data_size_in must fail before copying from data_in (not EFAULT).
  {
    bpf_attr run_attr;
    memset(&run_attr, 0, sizeof(run_attr));
    run_attr.test.prog_fd = static_cast<uint32_t>(prog_fd.get());
    run_attr.test.data_in = 1;
    run_attr.test.data_size_in = UINT32_MAX;
    EXPECT_THAT(bpf(BPF_PROG_RUN, &run_attr), SyscallFailsWithErrno(EINVAL));

    run_attr.test.data_size_in = 16 * 1024 * 1024;
    EXPECT_THAT(bpf(BPF_PROG_RUN, &run_attr), SyscallFailsWithErrno(EINVAL));
  }

  // ctx_size_in up to PAGE_SIZE with zeroed trailing bytes is accepted, while non-zero trailing
  // bytes or ctx_size_in exceeding PAGE_SIZE must fail with E2BIG (the latter before copy).
  {
    const size_t page_size = static_cast<size_t>(getpagesize());
    uint8_t data_in[64] = {};
    std::vector<uint8_t> ctx_in(page_size, 0);
    ASSERT_LT(sizeof(__sk_buff), page_size);

    bpf_attr run_attr;
    memset(&run_attr, 0, sizeof(run_attr));
    run_attr.test.prog_fd = static_cast<uint32_t>(prog_fd.get());
    run_attr.test.data_in = reinterpret_cast<uint64_t>(data_in);
    run_attr.test.data_size_in = sizeof(data_in);
    run_attr.test.ctx_in = reinterpret_cast<uint64_t>(ctx_in.data());
    run_attr.test.ctx_size_in = static_cast<uint32_t>(page_size);
    EXPECT_THAT(bpf(BPF_PROG_RUN, &run_attr), SyscallSucceeds());

    ctx_in[page_size - 1] = 1;
    EXPECT_THAT(bpf(BPF_PROG_RUN, &run_attr), SyscallFailsWithErrno(E2BIG));

    run_attr.test.ctx_in = 1;
    run_attr.test.ctx_size_in = static_cast<uint32_t>(page_size) + 1;
    EXPECT_THAT(bpf(BPF_PROG_RUN, &run_attr), SyscallFailsWithErrno(E2BIG));
  }
}

TEST_F(BpfTestBase, ProgLoadChecksCapabilitiesBeforeCopy) {
  test_helper::ForkHelper fork_helper;
  {
    auto unpriv_bpf_disabled_sysctl = SetUnprivilegedBpfDisabled(/*disabled=*/true);
    ASSERT_THAT(unpriv_bpf_disabled_sysctl, SyscallResultIsOk());

    fork_helper.RunInForkedProcess([]() {
      test_helper::DropAllCapabilities();

      bpf_attr attr;
      memset(&attr, 0, sizeof(attr));
      attr.prog_type = BPF_PROG_TYPE_SOCKET_FILTER;
      attr.insns = 0;
      attr.license = reinterpret_cast<uint64_t>("N/A");

      // `unprivileged_bpf_disabled` rejection must precede instruction count, `prog_name`, and
      // copying `insns` (returning EPERM rather than E2BIG, EINVAL, or EFAULT).
      attr.insn_cnt = 0;
      EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EPERM));

      attr.insn_cnt = 2;
      EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EPERM));

      memcpy(attr.prog_name, "bad/name", sizeof("bad/name"));
      EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EPERM));

      memset(attr.prog_name, 0, sizeof(attr.prog_name));
      attr.insn_cnt = kExcessiveInsnCnt;
      EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EPERM));
    });
    ASSERT_TRUE(fork_helper.WaitForChildren());
  }

  // When unprivileged BPF is enabled, loading a privileged program type checks `insn_cnt` (E2BIG)
  // before per-type capabilities (EPERM), and both before copying `insns` (EFAULT).
  auto unpriv_bpf_enabled_sysctl = SetUnprivilegedBpfDisabled(/*disabled=*/false);
  if (unpriv_bpf_enabled_sysctl.is_error() && unpriv_bpf_enabled_sysctl.error_value() == EPERM) {
    if (test_helper::IsStarnix()) {
      FAIL() << "/proc/sys/kernel/unprivileged_bpf_disabled should be writable on Starnix";
    }
    GTEST_SKIP() << "/proc/sys/kernel/unprivileged_bpf_disabled is locked to 1";
  }
  ASSERT_THAT(unpriv_bpf_enabled_sysctl, SyscallResultIsOk());

  fork_helper.RunInForkedProcess([]() {
    test_helper::DropAllCapabilities();

    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.prog_type = BPF_PROG_TYPE_SCHED_CLS;
    attr.insns = 0;
    attr.license = reinterpret_cast<uint64_t>("N/A");

    attr.insn_cnt = 0;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(E2BIG));

    attr.insn_cnt = 2;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EPERM));

    attr.insn_cnt = kExcessiveInsnCnt;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(E2BIG));
  });
  ASSERT_TRUE(fork_helper.WaitForChildren());
}

TEST_F(BpfTestBase, ProgLoadChecksPerTypeCapabilitiesBeforeCopy) {
  // Per-program-type capability checks (e.g., CAP_NET_ADMIN for SCHED_CLS) run after the
  // instruction count check and before validating `prog_name` or copying `insns`.
  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_BPF}));

  auto unpriv_bpf_disabled_sysctl = SetUnprivilegedBpfDisabled(/*disabled=*/true);
  ASSERT_THAT(unpriv_bpf_disabled_sysctl, SyscallResultIsOk());

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([]() {
    test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
    test_helper::UnsetCapabilityEffective(CAP_NET_ADMIN);

    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.prog_type = BPF_PROG_TYPE_SCHED_CLS;
    attr.insns = 0;
    attr.license = reinterpret_cast<uint64_t>("N/A");

    attr.insn_cnt = 0;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(E2BIG));

    attr.insn_cnt = 2;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EPERM));

    // Per-type capability rejection must precede `prog_name` validation (EPERM, not EINVAL).
    memcpy(attr.prog_name, "bad/name", sizeof("bad/name"));
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EPERM));

    memset(attr.prog_name, 0, sizeof(attr.prog_name));
    attr.insn_cnt = kExcessiveInsnCnt;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(E2BIG));
  });
  ASSERT_TRUE(fork_helper.WaitForChildren());
}

TEST_F(BpfTestBase, UnprivilegedProgLoadEnforcesMaxInsnsBeforeCopy) {
  auto unpriv_bpf_disabled_sysctl = SetUnprivilegedBpfDisabled(/*disabled=*/false);
  if (unpriv_bpf_disabled_sysctl.is_error() && unpriv_bpf_disabled_sysctl.error_value() == EPERM) {
    if (test_helper::IsStarnix()) {
      FAIL() << "/proc/sys/kernel/unprivileged_bpf_disabled should be writable on Starnix";
    }
    GTEST_SKIP() << "/proc/sys/kernel/unprivileged_bpf_disabled is locked to 1";
  }
  ASSERT_THAT(unpriv_bpf_disabled_sysctl, SyscallResultIsOk());

  test_helper::ForkHelper fork_helper;
  fork_helper.RunInForkedProcess([]() {
    test_helper::DropAllCapabilities();

    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.insns = 0;
    attr.license = reinterpret_cast<uint64_t>("N/A");

    // Unprivileged callers exceeding BPF_MAXINSNS fail with E2BIG before per-type capability
    // checks, program-type validation, or copying `insns` (not EPERM, EINVAL, or EFAULT).
    attr.insn_cnt = BPF_MAXINSNS + 1;
    attr.prog_type = BPF_PROG_TYPE_SOCKET_FILTER;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(E2BIG));

    attr.prog_type = BPF_PROG_TYPE_CGROUP_SKB;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(E2BIG));

    attr.prog_type = BPF_PROG_TYPE_SCHED_CLS;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(E2BIG));

    attr.prog_type = 999;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(E2BIG));

    // At exactly BPF_MAXINSNS, unprivileged SOCKET_FILTER and CGROUP_SKB pass the size limit and
    // fail when copying from the null `insns` pointer, while privileged and invalid program types
    // fail with EPERM.
    attr.insn_cnt = BPF_MAXINSNS;
    attr.prog_type = BPF_PROG_TYPE_SOCKET_FILTER;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EFAULT));

    attr.prog_type = BPF_PROG_TYPE_CGROUP_SKB;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EFAULT));

    attr.prog_type = BPF_PROG_TYPE_SCHED_CLS;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EPERM));

    attr.prog_type = 999;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EPERM));
  });
  ASSERT_TRUE(fork_helper.WaitForChildren());

  // With CAP_SYS_ADMIN alone (without CAP_BPF or CAP_NET_ADMIN), exceeding BPF_MAXINSNS bypasses
  // the unprivileged cap and satisfies per-type capability checks, proceeding to instruction copy
  // (EFAULT).
  fork_helper.RunInForkedProcess([]() {
    test_helper::UnsetCapabilityEffective(CAP_BPF);
    test_helper::UnsetCapabilityEffective(CAP_NET_ADMIN);

    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.insns = 0;
    attr.license = reinterpret_cast<uint64_t>("N/A");
    attr.insn_cnt = BPF_MAXINSNS + 1;

    attr.prog_type = BPF_PROG_TYPE_SOCKET_FILTER;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EFAULT));

    attr.prog_type = BPF_PROG_TYPE_CGROUP_SKB;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EFAULT));

    attr.prog_type = BPF_PROG_TYPE_SCHED_CLS;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EFAULT));
  });
  ASSERT_TRUE(fork_helper.WaitForChildren());

  SKIP_UNLESS_PRIVILEGED(test_helper::HasCapabilities({CAP_BPF}));

  fork_helper.RunInForkedProcess([]() {
    test_helper::UnsetCapabilityEffective(CAP_SYS_ADMIN);
    test_helper::UnsetCapabilityEffective(CAP_NET_ADMIN);

    bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.insns = 0;
    attr.license = reinterpret_cast<uint64_t>("N/A");
    attr.insn_cnt = BPF_MAXINSNS + 1;

    // With CAP_BPF, exceeding BPF_MAXINSNS proceeds to per-type capability checks (EPERM for
    // SCHED_CLS without CAP_NET_ADMIN) and instruction copy (EFAULT for SOCKET_FILTER/CGROUP_SKB).
    attr.prog_type = BPF_PROG_TYPE_SCHED_CLS;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EPERM));

    attr.prog_type = BPF_PROG_TYPE_SOCKET_FILTER;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EFAULT));

    attr.prog_type = BPF_PROG_TYPE_CGROUP_SKB;
    EXPECT_THAT(fbl::unique_fd(bpf(BPF_PROG_LOAD, &attr)).get(), SyscallFailsWithErrno(EFAULT));
  });
  ASSERT_TRUE(fork_helper.WaitForChildren());
}

}  // namespace
