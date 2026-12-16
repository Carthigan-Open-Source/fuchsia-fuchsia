// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <fcntl.h>
#include <lib/fit/defer.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/utsname.h>
#include <sys/xattr.h>
#include <syscall.h>
#include <unistd.h>

#include <atomic>
#include <cerrno>
#include <csignal>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <functional>
#include <optional>
#include <ostream>

#include <linux/capability.h>
#include <linux/userfaultfd.h>

#include "gtest/gtest.h"
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"
#include "src/starnix/tests/syscalls/cpp/proc_test_base.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

#ifndef MADV_FREE
#define MADV_FREE 8
#endif

#ifndef MREMAP_DONTUNMAP
#define MREMAP_DONTUNMAP 4
#endif

#ifndef UFFD_USER_MODE_ONLY
#define UFFD_USER_MODE_ONLY 1
#endif

#ifndef UFFDIO_REGISTER_MODE_MINOR
#define UFFDIO_REGISTER_MODE_MINOR (1ULL << 2)
#endif

class UffdWrapper {
 public:
  UffdWrapper() {
    int flags = O_CLOEXEC | O_NONBLOCK;
    // UFFD_USER_MODE_ONLY was introduced in 5.11 and restricts page fault handling to faults
    // originated from user space only. Without this flag, additional privileges might be needed to
    // run these tests.
    if (test_helper::IsKernelVersionAtLeast(5, 11) || test_helper::IsStarnix()) {
      flags |= UFFD_USER_MODE_ONLY;
    }
    uffd_ = SAFE_SYSCALL(static_cast<int>(syscall(__NR_userfaultfd, flags)));
  }

  ~UffdWrapper() { SAFE_SYSCALL(close(uffd_)); }

  void api() const { api(0); }

  void api(uint64_t features) const {
    uffdio_api api = {.api = UFFD_API, .features = features, .ioctls = 0};
    SAFE_SYSCALL(ioctl(uffd_, UFFDIO_API, &api));
  }

  void register_range(uintptr_t start, size_t len, size_t mode) const {
    uffdio_register uffdio_register;
    uffdio_register.range.start = start;
    uffdio_register.range.len = len;
    uffdio_register.mode = mode;

    ASSERT_EQ(ioctl(uffd_, UFFDIO_REGISTER, &uffdio_register), 0);
  }

  int unregister_range(uintptr_t start, size_t len) const {
    uffdio_range uffdio_range;
    uffdio_range.start = start;
    uffdio_range.len = len;

    return ioctl(uffd_, UFFDIO_UNREGISTER, &uffdio_range);
  }

  void copy_one_page(uintptr_t src, uintptr_t dst) const {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    uffdio_copy uffdio_copy{
        .dst = dst & ~(page_size - 1),  // Align to page size
        .src = src,
        .len = page_size,
        .mode = 0,
        .copy = 0,
    };
    ASSERT_EQ(ioctl(uffd_, UFFDIO_COPY, &uffdio_copy), 0);
  }

  int zero_one_page(uintptr_t dst) const {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    uffdio_range uffdio_range;
    uffdio_range.start = dst;
    uffdio_range.len = page_size;
    uffdio_zeropage uffdio_zeropage;
    uffdio_zeropage.range = uffdio_range;
    uffdio_zeropage.mode = 0;

    int res = ioctl(uffd_, UFFDIO_ZEROPAGE, &uffdio_zeropage);
    return res;
  }

  int fd() const { return uffd_; }

 private:
  int uffd_;
};

TEST(UffdTest, InitReturnsSupportedFeatures) {
  UffdWrapper uffd;
  uffdio_api api = {.api = UFFD_API, .features = 0, .ioctls = 0};
  ASSERT_EQ(ioctl(uffd.fd(), UFFDIO_API, &api), 0);
  // Lists of supported features and supported ioctls are not empty
  ASSERT_NE(api.features, 0ul);
  ASSERT_NE(api.ioctls, 0ul);
}

TEST(UffdTest, NoOperationsBeforeInit) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  uffdio_range uffdio_range{.start = reinterpret_cast<uintptr_t>(full_range.mapping()),
                            .len = page_size};

  UffdWrapper uffd;

  // No other ioctl is permitted on this file descriptor until the UFFDIO_API is called for the
  // first time
  uffdio_register uffdio_register{
      .range = uffdio_range, .mode = UFFDIO_REGISTER_MODE_MISSING, .ioctls = 0};
  EXPECT_NE(ioctl(uffd.fd(), UFFDIO_REGISTER, &uffdio_register), 0);
  EXPECT_EQ(errno, EINVAL);
  EXPECT_NE(ioctl(uffd.fd(), UFFDIO_UNREGISTER, &uffdio_range), 0);
  EXPECT_EQ(errno, EINVAL);

  uffdio_api api = {.api = UFFD_API, .features = UFFD_FEATURE_SIGBUS, .ioctls = 0};
  ASSERT_EQ(ioctl(uffd.fd(), UFFDIO_API, &api), 0);

  // The same ioctls succeed now
  EXPECT_EQ(ioctl(uffd.fd(), UFFDIO_REGISTER, &uffdio_register), 0);
  EXPECT_EQ(ioctl(uffd.fd(), UFFDIO_UNREGISTER, &uffdio_range), 0);

  // Reinitialization is not allowed
  ASSERT_NE(ioctl(uffd.fd(), UFFDIO_API, &api), 0);
  EXPECT_EQ(errno, EPERM);
}

using UffdProcTest = ProcTestBase;

TEST_F(UffdProcTest, Register) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  size_t len = page_size;

  UffdWrapper uffd;
  uffd.api(UFFD_FEATURE_SIGBUS);

  auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  uintptr_t start = reinterpret_cast<uintptr_t>(full_range.mapping());

  uffd.register_range(start, len, UFFDIO_REGISTER_MODE_MISSING);

  auto registered_mapping = FindMemoryMappingExt(start);
  ASSERT_TRUE(registered_mapping.has_value());
  ASSERT_TRUE(registered_mapping->ContainsFlag("um"));
}

TEST_F(UffdProcTest, RegisterPart) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  size_t len = 3 * page_size;

  UffdWrapper uffd;
  uffd.api(UFFD_FEATURE_SIGBUS);

  auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  uintptr_t start = reinterpret_cast<uintptr_t>(full_range.mapping());

  uffd.register_range(start + page_size, page_size, UFFDIO_REGISTER_MODE_MISSING);

  auto page1 = FindMemoryMappingExt(start);
  ASSERT_TRUE(page1.has_value());
  ASSERT_FALSE(page1->ContainsFlag("um"));
  auto page2 = FindMemoryMappingExt(start + page_size);
  ASSERT_TRUE(page2.has_value());
  ASSERT_TRUE(page2->ContainsFlag("um"));
  ASSERT_EQ(page2->start, start + page_size);
  ASSERT_EQ(page2->end, start + (2 * page_size));
  auto page3 = FindMemoryMappingExt(start + (2 * page_size));
  ASSERT_TRUE(page3.has_value());
  ASSERT_FALSE(page3->ContainsFlag("um"));
}

TEST(UffdTest, RegisterEmpty) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  UffdWrapper uffd;
  uffd.api(UFFD_FEATURE_SIGBUS);

  // Identify an empty page by mapping and then unmapping
  auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  uintptr_t start = reinterpret_cast<uintptr_t>(full_range.mapping());
  full_range.Unmap();

  uffdio_register uffdio_register;
  uffdio_register.range.start = start;
  uffdio_register.range.len = page_size;
  uffdio_register.mode = UFFDIO_REGISTER_MODE_MISSING;

  ASSERT_NE(ioctl(uffd.fd(), UFFDIO_REGISTER, &uffdio_register), 0);
  EXPECT_EQ(errno, EINVAL);
}

TEST(UffdTest, TwoUffdCantOverlap) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  size_t len = page_size;

  auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  uintptr_t start = reinterpret_cast<uintptr_t>(full_range.mapping());
  uffdio_register uffdio_register;

  // Register the mapping with uffd_a
  UffdWrapper uffd_a;
  uffd_a.api(UFFD_FEATURE_SIGBUS);
  uffdio_register.range.start = start;
  uffdio_register.range.len = len;
  uffdio_register.mode = UFFDIO_REGISTER_MODE_MISSING;
  ASSERT_EQ(ioctl(uffd_a.fd(), UFFDIO_REGISTER, &uffdio_register), 0);

  // Can't register the same mapping with a different uffd
  UffdWrapper uffd_b;
  uffd_b.api(UFFD_FEATURE_SIGBUS);
  uffdio_register.range.start = start;
  uffdio_register.range.len = page_size;
  uffdio_register.mode = UFFDIO_REGISTER_MODE_MISSING;
  ASSERT_NE(ioctl(uffd_b.fd(), UFFDIO_REGISTER, &uffdio_register), 0);
  EXPECT_EQ(errno, EBUSY);
}

TEST_F(UffdProcTest, SmapsOnFork) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  size_t len = page_size;

  UffdWrapper uffd;
  uffd.api(UFFD_FEATURE_SIGBUS);

  auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  uintptr_t start = reinterpret_cast<uintptr_t>(full_range.mapping());

  test_helper::ForkHelper helper;
  helper.RunInForkedProcess([&] {
    uffd.register_range(start, len, UFFDIO_REGISTER_MODE_MISSING);

    // The registration isn't reflected in child's smaps
    auto registered_mapping = FindMemoryMappingExt(start);
    ASSERT_TRUE(registered_mapping.has_value());
    ASSERT_FALSE(registered_mapping->ContainsFlag("um"));
  });
  ASSERT_TRUE(helper.WaitForChildren());

  // Instead, it is reflected in the parent's smaps
  auto registered_mapping = FindMemoryMappingExt(start);
  ASSERT_TRUE(registered_mapping.has_value());
  ASSERT_TRUE(registered_mapping->ContainsFlag("um"));
}

TEST_F(UffdProcTest, Unregister) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  size_t len = 2 * page_size;
  UffdWrapper uffd_a;
  uffd_a.api(UFFD_FEATURE_SIGBUS);
  UffdWrapper uffd_b;
  uffd_b.api(UFFD_FEATURE_SIGBUS);

  auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  uintptr_t start = reinterpret_cast<uintptr_t>(full_range.mapping());
  reinterpret_cast<char *>(full_range.mapping())[0] = 'a';

  // Unregistering without prior registration is a noop
  EXPECT_EQ(uffd_a.unregister_range(start, len), 0);
  uffd_a.register_range(start, page_size, UFFDIO_REGISTER_MODE_MISSING);
  EXPECT_EQ(uffd_a.unregister_range(start, len), 0);
  uffd_b.register_range(start, page_size, UFFDIO_REGISTER_MODE_MISSING);
  uffd_a.register_range(start + page_size, page_size, UFFDIO_REGISTER_MODE_MISSING);
  // Unregistration affects all uffd registrations in the range, regardless of which uffd they
  // belong to.
  EXPECT_EQ(uffd_a.unregister_range(start, len), 0);

  auto registered_mapping_a = FindMemoryMappingExt(start);
  ASSERT_TRUE(registered_mapping_a.has_value());
  ASSERT_FALSE(registered_mapping_a->ContainsFlag("um"));
  auto registered_mapping_b = FindMemoryMappingExt(start + page_size);
  ASSERT_TRUE(registered_mapping_b.has_value());
  ASSERT_FALSE(registered_mapping_b->ContainsFlag("um"));
}

TEST_F(UffdProcTest, Close) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  size_t len = 2 * page_size;

  auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  uintptr_t start = reinterpret_cast<uintptr_t>(full_range.mapping());
  memset(full_range.mapping(), 'a', len);
  UffdWrapper uffd_a;
  uffd_a.api(UFFD_FEATURE_SIGBUS);
  {
    UffdWrapper uffd_b;
    uffd_b.api(UFFD_FEATURE_SIGBUS);

    uffd_a.register_range(start, page_size, UFFDIO_REGISTER_MODE_MISSING);
    uffd_b.register_range(start + page_size, page_size, UFFDIO_REGISTER_MODE_MISSING);
  }

  auto registered_mapping_a = FindMemoryMappingExt(start);
  ASSERT_TRUE(registered_mapping_a.has_value());
  auto registered_mapping_b = FindMemoryMappingExt(start + page_size);
  ASSERT_TRUE(registered_mapping_b.has_value());
  ASSERT_NE(registered_mapping_a->start, registered_mapping_b->start);
  ASSERT_TRUE(registered_mapping_a->ContainsFlag("um"));
  ASSERT_FALSE(registered_mapping_b->ContainsFlag("um"));
}

// This test intentionally triggers a deadly signal (SIGBUS) which can't pass on sanitizer runs.
#if (!__has_feature(address_sanitizer))
TEST(UffdTest, Sigbus) {
  test_helper::ForkHelper helper;
  helper.ExpectSignal(SIGBUS);
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    size_t len = page_size;

    auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    intptr_t start = reinterpret_cast<intptr_t>(full_range.mapping());

    // Register the mapping with uffd_a
    UffdWrapper uffd;
    uffd.api(UFFD_FEATURE_SIGBUS);

    uffd.register_range(start, len, UFFDIO_REGISTER_MODE_MISSING);

    reinterpret_cast<char *>(full_range.mapping())[0] = 'a';
  });
  ASSERT_TRUE(helper.WaitForChildren());
}
#endif

TEST(UffdTest, NoSigbusAfterUnregister) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    size_t len = page_size;

    auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    intptr_t start = reinterpret_cast<intptr_t>(full_range.mapping());

    // Register the mapping with uffd_a
    UffdWrapper uffd;
    uffd.api(UFFD_FEATURE_SIGBUS);

    uffd.register_range(start, len, UFFDIO_REGISTER_MODE_MISSING);
    uffd.unregister_range(start, len);

    reinterpret_cast<char *>(full_range.mapping())[0] = 'a';
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(UffdTest, NoSigbusAfterClose) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    size_t len = page_size;

    auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    intptr_t start = reinterpret_cast<intptr_t>(full_range.mapping());

    {
      UffdWrapper uffd;
      uffd.api(UFFD_FEATURE_SIGBUS);

      uffd.register_range(start, len, UFFDIO_REGISTER_MODE_MISSING);
    }

    reinterpret_cast<char *>(full_range.mapping())[0] = 'a';
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(UffdTest, NoSigbusFromSyscall) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

  auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, 2 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  uintptr_t start = reinterpret_cast<uintptr_t>(full_range.mapping());

  UffdWrapper uffd;
  uffd.api(UFFD_FEATURE_SIGBUS);

  // Register 2nd page only.
  uffd.register_range(start + page_size, page_size, UFFDIO_REGISTER_MODE_MISSING);

  test_helper::ScopedTempFD temp_file;
  ASSERT_TRUE(temp_file);

  // Complete bad write.
  errno = 0;
  ssize_t sresult = write(temp_file.fd(), reinterpret_cast<void *>(start + page_size), page_size);
  EXPECT_EQ(-1, sresult);
  EXPECT_EQ(EFAULT, errno);
}

// This test intentionally triggers a deadly signal (SIGBUS) which can't pass on sanitizer runs.
#if (!__has_feature(address_sanitizer))
TEST(UffdTest, RegisterThenFork) {
  test_helper::ForkHelper helper;
  helper.ExpectSignal(SIGBUS);
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    size_t len = page_size;

    auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    intptr_t start = reinterpret_cast<intptr_t>(full_range.mapping());

    UffdWrapper uffd;
    uffd.api(UFFD_FEATURE_SIGBUS);
    uffd.register_range(start, len, UFFDIO_REGISTER_MODE_MISSING);

    test_helper::ForkHelper helper2;
    helper2.OnlyWaitForForkedChildren();
    helper2.RunInForkedProcess([&] {
      char c_from_fork = reinterpret_cast<char *>(full_range.mapping())[0];
      // Accessing the registered range from child doesn't trigger uffd
      EXPECT_EQ(c_from_fork, 0);
    });
    ASSERT_TRUE(helper2.WaitForChildren());
    // Accessing the registered range from parent triggers uffd
    char c = reinterpret_cast<char *>(full_range.mapping())[0];
    EXPECT_EQ(c, 0);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}
#endif

// This test intentionally triggers a deadly signal (SIGBUS) which can't pass on sanitizer runs.
#if (!__has_feature(address_sanitizer))
TEST(UffdTest, ForkThenRegister) {
  test_helper::ForkHelper helper;
  helper.ExpectSignal(SIGBUS);
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    size_t len = page_size;

    auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    intptr_t start = reinterpret_cast<intptr_t>(full_range.mapping());

    UffdWrapper uffd;
    uffd.api(UFFD_FEATURE_SIGBUS);

    test_helper::ForkHelper helper2;
    helper2.OnlyWaitForForkedChildren();
    helper2.RunInForkedProcess([&] {
      uffd.register_range(start, len, UFFDIO_REGISTER_MODE_MISSING);
      // Accessing the registered range from child doesn't trigger uffd
      char c_from_fork = reinterpret_cast<char *>(full_range.mapping())[0];
      EXPECT_EQ(c_from_fork, 0);
    });
    ASSERT_TRUE(helper2.WaitForChildren());
    // Accessing the registered range from parent triggers uffd
    char c = reinterpret_cast<char *>(full_range.mapping())[0];
    EXPECT_EQ(c, 0);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}
#endif

// This test intentionally triggers a deadly signal (SIGBUS) which can't pass on sanitizer runs.
#if (!__has_feature(address_sanitizer))
TEST(UffdTest, ForkThenInit) {
  test_helper::ForkHelper helper;
  helper.ExpectSignal(SIGBUS);
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    size_t len = page_size;
    UffdWrapper uffd;

    auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    intptr_t start = reinterpret_cast<intptr_t>(full_range.mapping());

    test_helper::ForkHelper helper2;
    helper2.OnlyWaitForForkedChildren();
    helper2.RunInForkedProcess([&] {
      uffd.api(UFFD_FEATURE_SIGBUS);
      uffd.register_range(start, len, UFFDIO_REGISTER_MODE_MISSING);
      // Accessing the registered range from child doesn't trigger uffd
      char c_from_fork = reinterpret_cast<char *>(full_range.mapping())[0];
      EXPECT_EQ(c_from_fork, 0);
    });
    ASSERT_TRUE(helper2.WaitForChildren());
    // Accessing the registered range from parent triggers uffd
    char c = reinterpret_cast<char *>(full_range.mapping())[0];
    EXPECT_EQ(c, 0);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}
#endif

TEST(UffdTest, SigbusHandling) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    size_t len = page_size;

    auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    intptr_t start = reinterpret_cast<intptr_t>(full_range.mapping());

    static UffdWrapper uffd;
    uffd.api(UFFD_FEATURE_SIGBUS);

    // SIGBUS handler
    struct sigaction act;
    std::memset(&act, '\0', sizeof(act));
    act.sa_flags = SA_SIGINFO | SA_RESTART;
    act.sa_sigaction = [](int sig, siginfo_t *info, void *context) {
      const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
      size_t len = page_size;
      auto src = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
          nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
      auto dst = reinterpret_cast<uintptr_t>(info->si_addr) & ~(page_size - 1);
      uffd.copy_one_page(reinterpret_cast<uintptr_t>(src.mapping()), dst);
    };
    SAFE_SYSCALL(sigaction(SIGBUS, &act, nullptr));

    uffd.register_range(start, len, UFFDIO_REGISTER_MODE_MISSING);

    reinterpret_cast<char *>(full_range.mapping())[5] = 'a';
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(UffdTest, PopulateFromAnotherUffd) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    size_t len = page_size;

    auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));

    intptr_t start = reinterpret_cast<intptr_t>(full_range.mapping());

    static UffdWrapper uffd_a;
    uffd_a.api(UFFD_FEATURE_SIGBUS);
    static UffdWrapper uffd_b;
    uffd_b.api(UFFD_FEATURE_SIGBUS);

    uffd_a.register_range(start, page_size, UFFDIO_REGISTER_MODE_MISSING);

    struct sigaction act;
    std::memset(&act, '\0', sizeof(act));
    act.sa_flags = SA_SIGINFO | SA_RESTART;
    act.sa_sigaction = [](int sig, siginfo_t *info, void *context) {
      const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
      auto dst = reinterpret_cast<uintptr_t>(info->si_addr) & ~(page_size - 1);
      auto buffer = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
          nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
      memset(buffer.mapping(), 'a', page_size);

      // Populate from uffd_b a range that is registered with uffd_a
      uffd_b.copy_one_page(reinterpret_cast<uintptr_t>(buffer.mapping()), dst);
    };
    SAFE_SYSCALL(sigaction(SIGBUS, &act, nullptr));

    EXPECT_EQ(reinterpret_cast<char *>(start)[5], 'a');
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(UffdTest, IoctlZeroIncludingUnregistered) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    size_t len = 2 * page_size;

    auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));

    intptr_t start = reinterpret_cast<intptr_t>(full_range.mapping());

    static UffdWrapper uffd;
    uffd.api(UFFD_FEATURE_SIGBUS);
    // Register only the first page
    uffd.register_range(start, page_size, UFFDIO_REGISTER_MODE_MISSING);

    struct sigaction act;
    std::memset(&act, '\0', sizeof(act));
    act.sa_flags = SA_SIGINFO | SA_RESTART;
    act.sa_sigaction = [](int sig, siginfo_t *info, void *context) {
      const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
      auto dst = reinterpret_cast<uintptr_t>(info->si_addr) & ~(page_size - 1);
      uffdio_range uffdio_range;
      uffdio_range.start = dst;
      uffdio_range.len = 2 * page_size;
      uffdio_zeropage uffdio_zeropage;
      uffdio_zeropage.range = uffdio_range;
      uffdio_zeropage.mode = 0;

      // Try to fill both pages with zeroes. This should fail and the first page should remain
      // unmodified.
      EXPECT_NE(ioctl(uffd.fd(), UFFDIO_ZEROPAGE, &uffdio_zeropage), 0);
      EXPECT_EQ(errno, ENOENT);
      EXPECT_EQ(uffdio_zeropage.zeropage, -1 * ENOENT);
      // Try filling just first page.
      uffdio_range.len = page_size;
      uffdio_zeropage.range = uffdio_range;
      EXPECT_EQ(ioctl(uffd.fd(), UFFDIO_ZEROPAGE, &uffdio_zeropage), 0);
      EXPECT_EQ(uffdio_zeropage.zeropage, static_cast<int64_t>(page_size));
    };
    SAFE_SYSCALL(sigaction(SIGBUS, &act, nullptr));

    EXPECT_EQ(reinterpret_cast<char *>(start)[5], '\0');
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(UffdTest, CannotPopulateTwice) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    size_t len = 2 * page_size;

    auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));

    static intptr_t start = reinterpret_cast<intptr_t>(full_range.mapping());

    static UffdWrapper uffd;
    uffd.api(UFFD_FEATURE_SIGBUS);

    uffd.register_range(start, len, UFFDIO_REGISTER_MODE_MISSING);

    struct sigaction act;
    std::memset(&act, '\0', sizeof(act));
    act.sa_flags = SA_SIGINFO | SA_RESTART;
    act.sa_sigaction = [](int sig, siginfo_t *info, void *context) {
      const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
      auto buffer = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
          nullptr, 2 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
      memset(buffer.mapping(), 'a', 2 * page_size);
      uintptr_t src = reinterpret_cast<uintptr_t>(buffer.mapping());
      uintptr_t first_page = start;
      uintptr_t second_page = start + page_size;

      // Populate the second page (this should work)
      uffd.copy_one_page(src, second_page);

      // Filling the same page should fail as it is not empty.
      uffdio_copy uffdio_copy_second{
          .dst = second_page,
          .src = src,
          .len = page_size,
          .mode = 0,
          .copy = 0,
      };

      EXPECT_NE(ioctl(uffd.fd(), UFFDIO_COPY, &uffdio_copy_second), 0);
      EXPECT_EQ(errno, EEXIST);
      // The error is reported
      EXPECT_EQ(uffdio_copy_second.copy, -1 * EEXIST);

      // Filling both pages should fail as well, but first page should get filled. The error is
      // EAGAIN in that case.
      uffdio_copy uffdio_copy_both{
          .dst = first_page,
          .src = src,
          .len = 2 * page_size,
          .mode = 0,
          .copy = 0,
      };

      EXPECT_NE(ioctl(uffd.fd(), UFFDIO_COPY, &uffdio_copy_both), 0);
      EXPECT_EQ(errno, EAGAIN);

      // The number of bytes copied is reported
      ASSERT_EQ(uffdio_copy_both.copy, static_cast<int64_t>(page_size));
    };
    SAFE_SYSCALL(sigaction(SIGBUS, &act, nullptr));

    // Accessing any page in the registered range will trigger the signal handler.
    EXPECT_EQ(reinterpret_cast<char *>(start)[5], 'a');
    // Second page is still populated
    EXPECT_EQ(reinterpret_cast<char *>(start)[page_size + 5], 'a');
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// This doesn't work on Starnix as we don't have an easy way to check if a page is present in
// physical memory or not.
TEST(UffdTest, NoSigBusOnAccessedPage) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  size_t len = page_size;

  auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  intptr_t start = reinterpret_cast<intptr_t>(full_range.mapping());
  EXPECT_EQ(reinterpret_cast<char *>(start)[5], '\0');

  static UffdWrapper uffd;
  uffd.api(UFFD_FEATURE_SIGBUS);
  uffd.register_range(start, page_size, UFFDIO_REGISTER_MODE_MISSING);

  EXPECT_EQ(reinterpret_cast<char *>(start)[5], '\0');
}

// A weaker version of the previous test: sigbus is not triggered if the page was already populated
// from uffd.
TEST(UffdTest, NoSigbusAfterPopulating) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    size_t len = page_size;

    auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    intptr_t start = reinterpret_cast<intptr_t>(full_range.mapping());

    UffdWrapper uffd;
    uffd.api(UFFD_FEATURE_SIGBUS);

    uffd.register_range(start, len, UFFDIO_REGISTER_MODE_MISSING);
    uffd.zero_one_page(start);

    ASSERT_EQ(reinterpret_cast<char *>(start)[5], '\0');
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

// This test intentionally triggers a deadly signal (SIGBUS) which can't pass on sanitizer runs.
#if (!__has_feature(address_sanitizer))
TEST_F(UffdProcTest, RegisterThenMove) {
  test_helper::ForkHelper helper;
  helper.ExpectSignal(SIGBUS);
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([&] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    size_t len = page_size;

    void *source =
        mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    // Add an extra page to prevent the source being merged with the remapped region
    void *filler =
        mmap(nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(source, MAP_FAILED);
    ASSERT_NE(filler, MAP_FAILED);
    intptr_t start = reinterpret_cast<intptr_t>(source);

    UffdWrapper uffd;
    uffd.api(UFFD_FEATURE_SIGBUS);
    uffd.register_range(start, len, UFFDIO_REGISTER_MODE_MISSING);
    auto smaps_init = FindMemoryMappingExt(start);
    ASSERT_TRUE(smaps_init.has_value());
    ASSERT_TRUE(smaps_init->ContainsFlag("um"));

    void *remapped = mremap(source, len, len, MREMAP_MAYMOVE | MREMAP_DONTUNMAP, 0);
    ASSERT_NE(remapped, MAP_FAILED);
    ASSERT_NE(remapped, source);

    auto smaps_source = FindMemoryMappingExt(start);
    ASSERT_TRUE(smaps_source.has_value());
    ASSERT_TRUE(smaps_source->ContainsFlag("um"));
    auto smaps_remapped = FindMemoryMappingExt(remapped);
    ASSERT_TRUE(smaps_remapped.has_value());
    ASSERT_FALSE(smaps_remapped->ContainsFlag("um"));

    // No sigbus on remapped
    ASSERT_EQ(reinterpret_cast<char *>(remapped)[5], '\0');
    // SIGBUS on original
    ASSERT_EQ(reinterpret_cast<char *>(start)[5], '\0');
  });
  ASSERT_TRUE(helper.WaitForChildren());
}
#endif

TEST(UffdTest, NonUserModeOnlyRequiresCapSysPtrace) {
  test_helper::ForkHelper helper;

  // Subprocess 1: Without capability
  helper.RunInForkedProcess([]() {
    test_helper::UnsetCapabilityEffective(CAP_SYS_PTRACE);

    int flags = O_CLOEXEC | O_NONBLOCK;  // Omitted UFFD_USER_MODE_ONLY
    long ret = syscall(SYS_userfaultfd, flags);

    EXPECT_THAT(ret, SyscallFailsWithErrno(EPERM));
  });

  // Subprocess 2: With capability
  helper.RunInForkedProcess([]() {
    ASSERT_TRUE(test_helper::HasCapabilityEffective(CAP_SYS_PTRACE))
        << "Test must be run with CAP_SYS_PTRACE (e.g., as root)";

    int flags = O_CLOEXEC | O_NONBLOCK;
    long ret = syscall(SYS_userfaultfd, flags);

    EXPECT_THAT(ret, SyscallSucceeds());
    if (ret >= 0) {
      close(static_cast<int>(ret));
    }
  });

  EXPECT_TRUE(helper.WaitForChildren());
}

// This test intentionally triggers a deadly signal (SIGBUS) which can't pass on sanitizer runs.
#if (!__has_feature(address_sanitizer))
TEST_F(UffdProcTest, SmapsInheritanceOnFork) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  size_t len = 2 * page_size;

  UffdWrapper uffd;
  uffd.api(UFFD_FEATURE_SIGBUS);

  auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  uintptr_t start = reinterpret_cast<uintptr_t>(full_range.mapping());

  // Parent registers uffd BEFORE fork.
  uffd.register_range(start, len, UFFDIO_REGISTER_MODE_MISSING);

  // Reflects in parent's smaps.
  auto registered_mapping = FindMemoryMappingExt(start);
  ASSERT_TRUE(registered_mapping.has_value());
  ASSERT_TRUE(registered_mapping->ContainsFlag("um"));

  test_helper::ForkHelper helper;
  helper.ExpectSignal(SIGBUS);
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([&] {
    // Register the first page in the child before reading /proc/self/smaps so the forked mapping
    // is still lazy when registered.
    UffdWrapper child_uffd;
    child_uffd.api(UFFD_FEATURE_SIGBUS);
    child_uffd.register_range(start, page_size, UFFDIO_REGISTER_MODE_MISSING);

    auto first_page = FindMemoryMappingExt(start);
    ASSERT_TRUE(first_page.has_value());
    ASSERT_TRUE(first_page->ContainsFlag("um"));

    // The second page was only registered in the parent before fork, so it should NOT have "um" in
    // the child's smaps.
    auto second_page = FindMemoryMappingExt(start + page_size);
    ASSERT_TRUE(second_page.has_value());
    ASSERT_FALSE(second_page->ContainsFlag("um"));

    // Accessing the second page succeeds without triggering SIGBUS.
    ASSERT_EQ(reinterpret_cast<char *>(full_range.mapping())[page_size], '\0');

    // Accessing the registered first page triggers SIGBUS.
    ASSERT_EQ(reinterpret_cast<char *>(full_range.mapping())[0], '\0');
  });
  ASSERT_TRUE(helper.WaitForChildren());
}
#endif

TEST(UffdTest, MprotectRegisteredRange) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  size_t len = page_size;

  UffdWrapper uffd;
  uffd.api(UFFD_FEATURE_SIGBUS);

  auto full_range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  uintptr_t start = reinterpret_cast<uintptr_t>(full_range.mapping());

  uffd.register_range(start, len, UFFDIO_REGISTER_MODE_MISSING);

  EXPECT_THAT(mprotect(full_range.mapping(), len, PROT_READ), SyscallSucceeds());
}

TEST(UffdTest, UnmapClearsRegisteredRangeForRemap) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  UffdWrapper uffd_b;
  uffd_b.api(UFFD_FEATURE_SIGBUS);

  auto range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  uintptr_t start = reinterpret_cast<uintptr_t>(range.mapping());

  std::optional<test_helper::ScopedMMap> remapped;
  {
    UffdWrapper uffd_a;
    uffd_a.api(UFFD_FEATURE_SIGBUS);
    uffd_a.register_range(start, page_size, UFFDIO_REGISTER_MODE_MISSING);
    ASSERT_THAT(uffd_a.zero_one_page(start), SyscallSucceeds());
    range.Unmap();

    remapped = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        reinterpret_cast<void *>(start), page_size, PROT_READ | PROT_WRITE,
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0));
    uffd_b.register_range(start, page_size, UFFDIO_REGISTER_MODE_MISSING);
    // Closing `uffd_a` here cleans up any stale registration still retained by `uffd_a`; if
    // `range.Unmap()` did not clear `start` from `uffd_a`, closing `uffd_a` strips `UFFD` from
    // `remapped` and causes `uffd_b.zero_one_page(start)` below to fail with `ENOENT`.
  }
  EXPECT_THAT(uffd_b.zero_one_page(start), SyscallSucceeds());
  EXPECT_EQ(reinterpret_cast<char *>(remapped->mapping())[0], '\0');
}

TEST(UffdTest, RegisterRejectsInvalidModeFlags) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  UffdWrapper uffd;
  uffd.api(UFFD_FEATURE_SIGBUS);

  auto range = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  uintptr_t start = reinterpret_cast<uintptr_t>(range.mapping());

  uffdio_register reg_zero = {
      .range = {.start = start, .len = page_size},
      .mode = 0,
      .ioctls = 0,
  };
  EXPECT_THAT(ioctl(uffd.fd(), UFFDIO_REGISTER, &reg_zero), SyscallFailsWithErrno(EINVAL));

  uffdio_register reg_unknown = {
      .range = {.start = start, .len = page_size},
      .mode = UFFDIO_REGISTER_MODE_MISSING | (1ULL << 16),
      .ioctls = 0,
  };
  EXPECT_THAT(ioctl(uffd.fd(), UFFDIO_REGISTER, &reg_unknown), SyscallFailsWithErrno(EINVAL));

  uffdio_register reg_minor = {
      .range = {.start = start, .len = page_size},
      .mode = UFFDIO_REGISTER_MODE_MINOR,
      .ioctls = 0,
  };
  EXPECT_THAT(ioctl(uffd.fd(), UFFDIO_REGISTER, &reg_minor), SyscallFailsWithErrno(EINVAL));

  uffdio_register reg_missing_and_minor = {
      .range = {.start = start, .len = page_size},
      .mode = UFFDIO_REGISTER_MODE_MISSING | UFFDIO_REGISTER_MODE_MINOR,
      .ioctls = 0,
  };
  EXPECT_THAT(ioctl(uffd.fd(), UFFDIO_REGISTER, &reg_missing_and_minor),
              SyscallFailsWithErrno(EINVAL));
}

#if (!__has_feature(address_sanitizer))
TEST(UffdTest, PopulatedMremapDontUnmapResetsSource) {
  const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
  const size_t len = 2 * page_size;

  auto source = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  auto payload_a = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  auto payload_b = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  memset(payload_a.mapping(), 'A', page_size);
  memset(payload_b.mapping(), 'B', page_size);

  uintptr_t start = reinterpret_cast<uintptr_t>(source.mapping());
  UffdWrapper uffd_a;
  UffdWrapper uffd_b;
  uffd_a.api(UFFD_FEATURE_SIGBUS);
  uffd_b.api(UFFD_FEATURE_SIGBUS);

  ASSERT_NO_FATAL_FAILURE(uffd_a.register_range(start, page_size, UFFDIO_REGISTER_MODE_MISSING));
  ASSERT_NO_FATAL_FAILURE(
      uffd_b.register_range(start + page_size, page_size, UFFDIO_REGISTER_MODE_MISSING));
  ASSERT_NO_FATAL_FAILURE(
      uffd_a.copy_one_page(reinterpret_cast<uintptr_t>(payload_a.mapping()), start));
  ASSERT_NO_FATAL_FAILURE(
      uffd_b.copy_one_page(reinterpret_cast<uintptr_t>(payload_b.mapping()), start + page_size));

  ASSERT_EQ(reinterpret_cast<char *>(source.mapping())[0], 'A');
  ASSERT_EQ(reinterpret_cast<char *>(source.mapping())[page_size], 'B');

  // Remapping across two adjacent regions registered to different `userfaultfd`s spans separate
  // VMAs and must fail with `EFAULT`, leaving both registrations populated and intact.
  EXPECT_THAT(reinterpret_cast<intptr_t>(
                  mremap(source.mapping(), len, len, MREMAP_MAYMOVE | MREMAP_DONTUNMAP, nullptr)),
              SyscallFailsWithErrno(EFAULT));
  EXPECT_EQ(reinterpret_cast<char *>(source.mapping())[0], 'A');
  EXPECT_EQ(reinterpret_cast<char *>(source.mapping())[page_size], 'B');
  EXPECT_THAT(uffd_a.zero_one_page(start), SyscallFailsWithErrno(EEXIST));
  EXPECT_THAT(uffd_b.zero_one_page(start + page_size), SyscallFailsWithErrno(EEXIST));

  // Moving the second page (`uffd_b`) resets `uffd_b` to unpopulated while leaving `uffd_a` on
  // page 0 populated.
  void *remapped_page1 = mremap(reinterpret_cast<void *>(start + page_size), page_size, page_size,
                                MREMAP_MAYMOVE | MREMAP_DONTUNMAP, nullptr);
  ASSERT_NE(remapped_page1, MAP_FAILED);
  auto unmap_remapped_page1 =
      fit::defer([&] { EXPECT_THAT(munmap(remapped_page1, page_size), SyscallSucceeds()); });

  EXPECT_EQ(reinterpret_cast<char *>(remapped_page1)[0], 'B');
  EXPECT_EQ(reinterpret_cast<char *>(source.mapping())[0], 'A');
  EXPECT_THAT(uffd_a.zero_one_page(start), SyscallFailsWithErrno(EEXIST));
  EXPECT_THAT(uffd_b.zero_one_page(start + page_size), SyscallSucceeds());
  EXPECT_EQ(reinterpret_cast<char *>(source.mapping())[page_size], '\0');

  // Moving a 2-page range registered to a single `userfaultfd` with mixed populated/unpopulated
  // pages succeeds and resets the whole source range to unpopulated.
  auto single_src = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
      nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  uintptr_t single_start = reinterpret_cast<uintptr_t>(single_src.mapping());
  UffdWrapper uffd_single;
  uffd_single.api(UFFD_FEATURE_SIGBUS);
  ASSERT_NO_FATAL_FAILURE(
      uffd_single.register_range(single_start, len, UFFDIO_REGISTER_MODE_MISSING));
  ASSERT_NO_FATAL_FAILURE(
      uffd_single.copy_one_page(reinterpret_cast<uintptr_t>(payload_a.mapping()), single_start));
  ASSERT_EQ(reinterpret_cast<char *>(single_src.mapping())[0], 'A');

  void *remapped_single =
      mremap(single_src.mapping(), len, len, MREMAP_MAYMOVE | MREMAP_DONTUNMAP, nullptr);
  ASSERT_NE(remapped_single, MAP_FAILED);
  auto unmap_remapped_single =
      fit::defer([&] { EXPECT_THAT(munmap(remapped_single, len), SyscallSucceeds()); });
  EXPECT_EQ(reinterpret_cast<char *>(remapped_single)[0], 'A');
  EXPECT_EQ(reinterpret_cast<char *>(remapped_single)[page_size], '\0');
  EXPECT_THAT(uffd_single.zero_one_page(single_start), SyscallSucceeds());
  EXPECT_THAT(uffd_single.zero_one_page(single_start + page_size), SyscallSucceeds());

  // Also verify in a child process (which registers its own UFFDs, since UFFD registrations are
  // not inherited across `fork`) that `MREMAP_DONTUNMAP` strips permissions on a populated page so
  // reading the unpopulated source triggers `SIGBUS`.
  test_helper::ForkHelper helper;
  helper.ExpectSignal(SIGBUS);
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([&] {
    auto child_src = ASSERT_RESULT_SUCCESS_AND_RETURN(test_helper::ScopedMMap::MMap(
        nullptr, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    uintptr_t child_start = reinterpret_cast<uintptr_t>(child_src.mapping());

    UffdWrapper child_uffd_a;
    UffdWrapper child_uffd_b;
    child_uffd_a.api(UFFD_FEATURE_SIGBUS);
    child_uffd_b.api(UFFD_FEATURE_SIGBUS);
    ASSERT_NO_FATAL_FAILURE(
        child_uffd_a.register_range(child_start, page_size, UFFDIO_REGISTER_MODE_MISSING));
    ASSERT_NO_FATAL_FAILURE(child_uffd_b.register_range(child_start + page_size, page_size,
                                                        UFFDIO_REGISTER_MODE_MISSING));
    ASSERT_NO_FATAL_FAILURE(
        child_uffd_a.copy_one_page(reinterpret_cast<uintptr_t>(payload_a.mapping()), child_start));
    ASSERT_NO_FATAL_FAILURE(child_uffd_b.copy_one_page(
        reinterpret_cast<uintptr_t>(payload_b.mapping()), child_start + page_size));
    ASSERT_EQ(reinterpret_cast<char *>(child_src.mapping())[page_size], 'B');

    void *child_remapped = mremap(reinterpret_cast<void *>(child_start + page_size), page_size,
                                  page_size, MREMAP_MAYMOVE | MREMAP_DONTUNMAP, nullptr);
    ASSERT_NE(child_remapped, MAP_FAILED);
    ASSERT_EQ(reinterpret_cast<char *>(child_remapped)[0], 'B');
    ASSERT_EQ(reinterpret_cast<char *>(child_src.mapping())[0], 'A');

    // Reading the reset second page must raise `SIGBUS`.
    volatile char c = reinterpret_cast<volatile char *>(child_src.mapping())[page_size];
    (void)c;
  });
  ASSERT_TRUE(helper.WaitForChildren());
}
#endif

struct SigbusFaultState {
  std::atomic<int> uffd_fd{-1};
  std::atomic<uintptr_t> payload{0};
  std::atomic<bool> zero_page{false};
  std::atomic<size_t> page_size{0};
  std::atomic<int> count{0};
  std::atomic<uintptr_t> last_addr{0};
};

static_assert(std::atomic<int>::is_always_lock_free);
static_assert(std::atomic<uintptr_t>::is_always_lock_free);
static_assert(std::atomic<bool>::is_always_lock_free);
static_assert(std::atomic<size_t>::is_always_lock_free);

SigbusFaultState g_sigbus_fault_state;

void ResetSigbusFaultState(int uffd_fd, uintptr_t payload, bool zero_page = false) {
  g_sigbus_fault_state.uffd_fd.store(uffd_fd, std::memory_order_relaxed);
  g_sigbus_fault_state.payload.store(payload, std::memory_order_relaxed);
  g_sigbus_fault_state.zero_page.store(zero_page, std::memory_order_relaxed);
  g_sigbus_fault_state.count.store(0, std::memory_order_relaxed);
  g_sigbus_fault_state.last_addr.store(0, std::memory_order_relaxed);
  std::atomic_signal_fence(std::memory_order_release);
}

void HandleSigbusFault(int /*sig*/, siginfo_t *info, void * /*context*/) {
  std::atomic_signal_fence(std::memory_order_acquire);
  const int uffd_fd = g_sigbus_fault_state.uffd_fd.load(std::memory_order_relaxed);
  const size_t ps = g_sigbus_fault_state.page_size.load(std::memory_order_relaxed);
  const uintptr_t payload = g_sigbus_fault_state.payload.load(std::memory_order_relaxed);
  const bool zero_page = g_sigbus_fault_state.zero_page.load(std::memory_order_relaxed);
  if (uffd_fd < 0 || ps == 0 || (!zero_page && payload == 0) || info == nullptr) {
    _exit(1);
  }
  uintptr_t fault_page = reinterpret_cast<uintptr_t>(info->si_addr) & ~(ps - 1);
  g_sigbus_fault_state.last_addr.store(fault_page, std::memory_order_relaxed);
  g_sigbus_fault_state.count.store(g_sigbus_fault_state.count.load(std::memory_order_relaxed) + 1,
                                   std::memory_order_relaxed);
  if (zero_page) {
    uffdio_zeropage zeropage{
        .range = {.start = fault_page, .len = ps},
        .mode = 0,
        .zeropage = 0,
    };
    if (ioctl(uffd_fd, UFFDIO_ZEROPAGE, &zeropage) != 0) {
      _exit(1);
    }
  } else {
    uffdio_copy copy{
        .dst = fault_page,
        .src = payload,
        .len = ps,
        .mode = 0,
        .copy = 0,
    };
    if (ioctl(uffd_fd, UFFDIO_COPY, &copy) != 0) {
      _exit(1);
    }
  }
  std::atomic_signal_fence(std::memory_order_release);
}

void InstallSigbusFaultHandler(size_t page_size, int uffd_fd = -1, uintptr_t payload = 0,
                               bool zero_page = false) {
  g_sigbus_fault_state.page_size.store(page_size, std::memory_order_relaxed);
  ResetSigbusFaultState(uffd_fd, payload, zero_page);

  struct sigaction act = {};
  act.sa_flags = SA_SIGINFO | SA_RESTART;
  act.sa_sigaction = HandleSigbusFault;
  SAFE_SYSCALL(sigaction(SIGBUS, &act, nullptr));
}

TEST(UffdTest, MremapGrowInPlacePreservesUffdRegistration) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

    auto payload_a = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ | PROT_WRITE));
    auto payload_b = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ | PROT_WRITE));
    memset(payload_a.mapping(), 'A', page_size);
    memset(payload_b.mapping(), 'B', page_size);

    UffdWrapper uffd_a;
    UffdWrapper uffd_b;
    uffd_a.api(UFFD_FEATURE_SIGBUS);
    uffd_b.api(UFFD_FEATURE_SIGBUS);

    ASSERT_NO_FATAL_FAILURE(InstallSigbusFaultHandler(page_size));

    // Single-UFFD in-place growth: grown page must remain UFFD-registered and trap until populated.
    void *base =
        mmap(nullptr, 2 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(base, MAP_FAILED) << strerror(errno);
    auto cleanup_single = fit::defer([&] { munmap(base, 2 * page_size); });
    ASSERT_THAT(munmap(static_cast<char *>(base) + page_size, page_size), SyscallSucceeds());

    uintptr_t start = reinterpret_cast<uintptr_t>(base);
    ASSERT_NO_FATAL_FAILURE(uffd_a.register_range(start, page_size, UFFDIO_REGISTER_MODE_MISSING));
    ASSERT_NO_FATAL_FAILURE(
        uffd_a.copy_one_page(reinterpret_cast<uintptr_t>(payload_a.mapping()), start));

    void *grown = mremap(base, page_size, 2 * page_size, /*flags=*/0);
    ASSERT_EQ(grown, base) << strerror(errno);
    EXPECT_EQ(reinterpret_cast<volatile char *>(base)[0], 'A');
    EXPECT_THAT(uffd_a.zero_one_page(start), SyscallFailsWithErrno(EEXIST));

    ResetSigbusFaultState(uffd_a.fd(), reinterpret_cast<uintptr_t>(payload_b.mapping()));
    EXPECT_EQ(reinterpret_cast<volatile char *>(base)[page_size], 'B');
    std::atomic_signal_fence(std::memory_order_acquire);
    EXPECT_EQ(g_sigbus_fault_state.count.load(std::memory_order_relaxed), 1);
    EXPECT_EQ(g_sigbus_fault_state.last_addr.load(std::memory_order_relaxed), start + page_size);

    // Coalesced multi-UFFD range: growing across both UFFDs fails with `EFAULT`, whereas growing
    // only the trailing `uffd_b` page succeeds in place and registers the new page with `uffd_b`.
    void *multi =
        mmap(nullptr, 3 * page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(multi, MAP_FAILED) << strerror(errno);
    auto cleanup_multi = fit::defer([&] { munmap(multi, 3 * page_size); });
    ASSERT_THAT(munmap(static_cast<char *>(multi) + 2 * page_size, page_size), SyscallSucceeds());

    uintptr_t multi_start = reinterpret_cast<uintptr_t>(multi);
    ASSERT_NO_FATAL_FAILURE(
        uffd_a.register_range(multi_start, page_size, UFFDIO_REGISTER_MODE_MISSING));
    ASSERT_NO_FATAL_FAILURE(
        uffd_b.register_range(multi_start + page_size, page_size, UFFDIO_REGISTER_MODE_MISSING));

    EXPECT_THAT(
        reinterpret_cast<intptr_t>(mremap(multi, 2 * page_size, 3 * page_size, /*flags=*/0)),
        SyscallFailsWithErrno(EFAULT));

    void *page1 = static_cast<char *>(multi) + page_size;
    ASSERT_EQ(mremap(page1, page_size, 2 * page_size, /*flags=*/0), page1) << strerror(errno);

    ResetSigbusFaultState(uffd_b.fd(), reinterpret_cast<uintptr_t>(payload_b.mapping()));
    EXPECT_EQ(reinterpret_cast<volatile char *>(multi)[2 * page_size], 'B');
    std::atomic_signal_fence(std::memory_order_acquire);
    EXPECT_EQ(g_sigbus_fault_state.count.load(std::memory_order_relaxed), 1);
    EXPECT_EQ(g_sigbus_fault_state.last_addr.load(std::memory_order_relaxed),
              multi_start + 2 * page_size);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(UffdTest, MadviseDontNeedResetsUffdPages) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));

    auto payload_a = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ | PROT_WRITE));
    auto payload_b = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ | PROT_WRITE));
    auto payload_c = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ | PROT_WRITE));
    memset(payload_a.mapping(), 'A', page_size);
    memset(payload_b.mapping(), 'B', page_size);
    memset(payload_c.mapping(), 'C', page_size);

    UffdWrapper uffd_a;
    UffdWrapper uffd_b;
    uffd_a.api(UFFD_FEATURE_SIGBUS);
    uffd_b.api(UFFD_FEATURE_SIGBUS);

    ASSERT_NO_FATAL_FAILURE(InstallSigbusFaultHandler(page_size));

    // Single UFFD: partial `MADV_DONTNEED` resets only page 1; full resets both pages.
    auto single = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMapAnon(2 * page_size, PROT_READ | PROT_WRITE));
    uintptr_t start = reinterpret_cast<uintptr_t>(single.mapping());
    ASSERT_NO_FATAL_FAILURE(
        uffd_a.register_range(start, 2 * page_size, UFFDIO_REGISTER_MODE_MISSING));
    ASSERT_NO_FATAL_FAILURE(
        uffd_a.copy_one_page(reinterpret_cast<uintptr_t>(payload_a.mapping()), start));
    ASSERT_NO_FATAL_FAILURE(
        uffd_a.copy_one_page(reinterpret_cast<uintptr_t>(payload_b.mapping()), start + page_size));

    ASSERT_THAT(
        madvise(static_cast<char *>(single.mapping()) + page_size, page_size, MADV_DONTNEED),
        SyscallSucceeds());

    ResetSigbusFaultState(uffd_a.fd(), reinterpret_cast<uintptr_t>(payload_c.mapping()));
    // Page 0 remains populated with 'A' and must not fault.
    EXPECT_EQ(reinterpret_cast<volatile char *>(single.mapping())[0], 'A');
    std::atomic_signal_fence(std::memory_order_acquire);
    EXPECT_EQ(g_sigbus_fault_state.count.load(std::memory_order_relaxed), 0);
    EXPECT_THAT(uffd_a.zero_one_page(start), SyscallFailsWithErrno(EEXIST));

    // Page 1 must fault via `SIGBUS` and accept repopulation with 'C'.
    EXPECT_EQ(reinterpret_cast<volatile char *>(single.mapping())[page_size], 'C');
    std::atomic_signal_fence(std::memory_order_acquire);
    EXPECT_EQ(g_sigbus_fault_state.count.load(std::memory_order_relaxed), 1);
    EXPECT_EQ(g_sigbus_fault_state.last_addr.load(std::memory_order_relaxed), start + page_size);

    // Full-range `MADV_DONTNEED` resets both pages.
    ASSERT_THAT(madvise(single.mapping(), 2 * page_size, MADV_DONTNEED), SyscallSucceeds());
    ResetSigbusFaultState(uffd_a.fd(), reinterpret_cast<uintptr_t>(payload_c.mapping()));
    EXPECT_EQ(reinterpret_cast<volatile char *>(single.mapping())[0], 'C');
    EXPECT_EQ(reinterpret_cast<volatile char *>(single.mapping())[page_size], 'C');
    std::atomic_signal_fence(std::memory_order_acquire);
    EXPECT_EQ(g_sigbus_fault_state.count.load(std::memory_order_relaxed), 2);

    // Multi-UFFD coalesced range: `MADV_DONTNEED` resets each page in its own `userfaultfd`
    // without cross-registering pages.
    auto multi = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMapAnon(2 * page_size, PROT_READ | PROT_WRITE));
    uintptr_t multi_start = reinterpret_cast<uintptr_t>(multi.mapping());
    ASSERT_NO_FATAL_FAILURE(
        uffd_a.register_range(multi_start, page_size, UFFDIO_REGISTER_MODE_MISSING));
    ASSERT_NO_FATAL_FAILURE(
        uffd_b.register_range(multi_start + page_size, page_size, UFFDIO_REGISTER_MODE_MISSING));
    ASSERT_NO_FATAL_FAILURE(
        uffd_a.copy_one_page(reinterpret_cast<uintptr_t>(payload_a.mapping()), multi_start));
    ASSERT_NO_FATAL_FAILURE(uffd_b.copy_one_page(reinterpret_cast<uintptr_t>(payload_b.mapping()),
                                                 multi_start + page_size));

    ASSERT_THAT(madvise(multi.mapping(), 2 * page_size, MADV_DONTNEED), SyscallSucceeds());

    ResetSigbusFaultState(uffd_a.fd(), reinterpret_cast<uintptr_t>(payload_c.mapping()));
    EXPECT_EQ(reinterpret_cast<volatile char *>(multi.mapping())[0], 'C');
    std::atomic_signal_fence(std::memory_order_acquire);
    EXPECT_EQ(g_sigbus_fault_state.count.load(std::memory_order_relaxed), 1);

    ResetSigbusFaultState(uffd_b.fd(), reinterpret_cast<uintptr_t>(payload_a.mapping()));
    EXPECT_EQ(reinterpret_cast<volatile char *>(multi.mapping())[page_size], 'A');
    std::atomic_signal_fence(std::memory_order_acquire);
    EXPECT_EQ(g_sigbus_fault_state.count.load(std::memory_order_relaxed), 1);
  });
  ASSERT_TRUE(helper.WaitForChildren());
}

TEST(UffdTest, MadviseFreeOnPopulatedUffdPage) {
  test_helper::ForkHelper helper;
  helper.OnlyWaitForForkedChildren();
  helper.RunInForkedProcess([] {
    const size_t page_size = SAFE_SYSCALL(sysconf(_SC_PAGE_SIZE));
    auto payload = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ | PROT_WRITE));
    memset(payload.mapping(), 'F', page_size);

    auto map = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMMap::MMapAnon(page_size, PROT_READ | PROT_WRITE));
    uintptr_t start = reinterpret_cast<uintptr_t>(map.mapping());

    UffdWrapper uffd;
    uffd.api(UFFD_FEATURE_SIGBUS);
    ASSERT_NO_FATAL_FAILURE(uffd.register_range(start, page_size, UFFDIO_REGISTER_MODE_MISSING));
    ASSERT_NO_FATAL_FAILURE(
        uffd.copy_one_page(reinterpret_cast<uintptr_t>(payload.mapping()), start));

    ASSERT_NO_FATAL_FAILURE(InstallSigbusFaultHandler(page_size, uffd.fd(), 0, /*zero_page=*/true));

    ASSERT_THAT(madvise(map.mapping(), page_size, MADV_FREE), SyscallSucceeds());
    char value = reinterpret_cast<volatile char *>(map.mapping())[0];
    std::atomic_signal_fence(std::memory_order_acquire);
    const int fault_count = g_sigbus_fault_state.count.load(std::memory_order_relaxed);
    if (test_helper::IsStarnix()) {
      // TODO(https://fxbug.dev/411748419): Starnix eagerly zeroes on `MADV_FREE`, so it must also
      // reset UFFD state and trap until lazy reclamation is implemented.
      EXPECT_EQ(fault_count, 1);
      EXPECT_EQ(value, '\0');
    } else {
      // Linux reclaims `MADV_FREE` pages lazily under memory pressure: either the page stayed
      // populated ('F', no fault) or it was reclaimed and refaulted via `SIGBUS` ('\0', 1 fault).
      if (fault_count == 0) {
        EXPECT_EQ(value, 'F');
      } else {
        EXPECT_EQ(fault_count, 1);
        EXPECT_EQ(value, '\0');
      }
    }
  });
  ASSERT_TRUE(helper.WaitForChildren());
}
