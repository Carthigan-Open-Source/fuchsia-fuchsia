// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#include <dirent.h>
#include <fcntl.h>
#include <lib/fit/defer.h>
#include <limits.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#include <cerrno>
#include <charconv>
#include <initializer_list>
#include <optional>
#include <set>
#include <string>
#include <string_view>
#include <tuple>
#include <vector>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/files/directory.h"
#include "src/lib/files/file.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

using testing::ContainsRegex;
using testing::IsSupersetOf;

class SysfsKernelTest : public ::testing::Test {
 public:
  void SetUp() override {
    // TODO(https://fxbug.dev/317285180) don't skip on baseline
    // Assume starnix always has /sys/kernel.
    if (!test_helper::IsStarnix() && access("/sys/kernel/wakeup_reasons", F_OK) == -1) {
      GTEST_SKIP() << "/sys/kernel/wakeup_reasons not available, skipping...";
    }
  }
};

TEST_F(SysfsKernelTest, KernelDirectoryContainsExpectedContents) {
  std::vector<std::string> files;
  EXPECT_TRUE(files::ReadDirContents("/sys/kernel", &files));
  EXPECT_THAT(files, IsSupersetOf({"tracing", "wakeup_reasons"}));
}

TEST_F(SysfsKernelTest, WakeupReasonsDirectoryContainsExpectedContents) {
  std::vector<std::string> files;
  EXPECT_TRUE(files::ReadDirContents("/sys/kernel/wakeup_reasons", &files));
  EXPECT_THAT(files, IsSupersetOf({"last_resume_reason", "last_suspend_time"}));
}

TEST_F(SysfsKernelTest, WakeupReasonsDirectoryContainDefaultsLastResumeReason) {
  std::string last_resume_reason_str;
  EXPECT_TRUE(files::ReadFileToString("/sys/kernel/wakeup_reasons/last_resume_reason",
                                      &last_resume_reason_str));
  EXPECT_THAT(last_resume_reason_str, ContainsRegex("^.*\n"));
}

TEST_F(SysfsKernelTest, WakeupReasonsDirectoryContainDefaultsLastSuspendTime) {
  std::string last_suspend_time_str;
  EXPECT_TRUE(files::ReadFileToString("/sys/kernel/wakeup_reasons/last_suspend_time",
                                      &last_suspend_time_str));
  EXPECT_THAT(last_suspend_time_str, ContainsRegex("^[0-9]+ [0-9]+\n"));
}

namespace {

std::optional<std::string> ReadSymlink(const std::string& path) {
  char buf[PATH_MAX];
  ssize_t len = readlink(path.c_str(), buf, sizeof(buf));
  if (len < 0) {
    return std::nullopt;
  }
  return std::string(buf, static_cast<size_t>(len));
}

}  // namespace

TEST(SysfsHierarchyTest, DeviceSubsystemSymlinks) {
  EXPECT_EQ(ReadSymlink("/sys/devices/system/cpu/cpu0/subsystem"), "../../../../bus/cpu");
  EXPECT_EQ(ReadSymlink("/sys/devices/virtual/mem/null/subsystem"), "../../../../class/mem");
  EXPECT_THAT(access("/sys/devices/system/cpu/subsystem", F_OK), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(access("/sys/devices/virtual/subsystem", F_OK), SyscallFailsWithErrno(ENOENT));
}

TEST(SysfsHierarchyTest, DevicetreeNodes) {
  if (!test_helper::IsStarnix() && access("/sys/firmware/devicetree/base", F_OK) != 0) {
    struct stat st{};
    EXPECT_THAT(fstatat(AT_FDCWD, "/proc/device-tree", &st, AT_SYMLINK_NOFOLLOW),
                SyscallFailsWithErrno(ENOENT));
    GTEST_SKIP() << "/sys/firmware/devicetree/base not available on this host";
  }

  struct stat base_st{};
  ASSERT_THAT(stat("/sys/firmware/devicetree/base", &base_st), SyscallSucceeds());
  EXPECT_TRUE(S_ISDIR(base_st.st_mode));

  EXPECT_EQ(ReadSymlink("/proc/device-tree"), "/sys/firmware/devicetree/base");
  struct stat proc_st{};
  ASSERT_THAT(stat("/proc/device-tree", &proc_st), SyscallSucceeds());
  EXPECT_TRUE(S_ISDIR(proc_st.st_mode));
  EXPECT_EQ(proc_st.st_dev, base_st.st_dev);
  EXPECT_EQ(proc_st.st_ino, base_st.st_ino);

  DIR* dir = opendir("/sys/firmware/devicetree/base");
  ASSERT_NE(dir, nullptr) << strerror(errno);
  auto close_dir = fit::defer([dir] { closedir(dir); });
  size_t non_dot_entries = 0;
  for (;;) {
    errno = 0;
    struct dirent* entry = readdir(dir);
    if (entry == nullptr) {
      ASSERT_EQ(errno, 0) << strerror(errno);
      break;
    }
    std::string_view name(entry->d_name);
    if (name == "." || name == "..") {
      continue;
    }
    ++non_dot_entries;
    std::string entry_path = "/sys/firmware/devicetree/base/" + std::string(name);
    struct stat entry_st{};
    ASSERT_THAT(fstatat(AT_FDCWD, entry_path.c_str(), &entry_st, AT_SYMLINK_NOFOLLOW),
                SyscallSucceeds())
        << entry_path;
    EXPECT_EQ(entry_st.st_ino, entry->d_ino) << entry_path;
    if (entry->d_type != DT_UNKNOWN) {
      EXPECT_EQ(entry->d_type == DT_DIR, S_ISDIR(entry_st.st_mode)) << entry_path;
      EXPECT_EQ(entry->d_type == DT_REG, S_ISREG(entry_st.st_mode)) << entry_path;
    }
  }
  EXPECT_GT(non_dot_entries, 0u);

  if (test_helper::IsStarnix()) {
    std::string root_name;
    ASSERT_TRUE(files::ReadFileToString("/sys/firmware/devicetree/base/name", &root_name));
    EXPECT_EQ(root_name, std::string("\0", 1));

    struct stat model_st{};
    ASSERT_THAT(stat("/sys/firmware/devicetree/base/model", &model_st), SyscallSucceeds());
    EXPECT_TRUE(S_ISREG(model_st.st_mode));
    EXPECT_EQ(model_st.st_mode & 0777, static_cast<mode_t>(0444));
    EXPECT_EQ(model_st.st_size, 13);

    std::string model;
    ASSERT_TRUE(files::ReadFileToString("/sys/firmware/devicetree/base/model", &model));
    EXPECT_EQ(model, std::string("Starnix Test\0", 13));

    std::string proc_model;
    ASSERT_TRUE(files::ReadFileToString("/proc/device-tree/model", &proc_model));
    EXPECT_EQ(proc_model, model);

    std::string compatible;
    ASSERT_TRUE(files::ReadFileToString("/sys/firmware/devicetree/base/compatible", &compatible));
    EXPECT_EQ(compatible, std::string("fuchsia,starnix-test\0", 21));

    std::string chosen_name;
    ASSERT_TRUE(files::ReadFileToString("/sys/firmware/devicetree/base/chosen/name", &chosen_name));
    EXPECT_EQ(chosen_name, std::string("chosen\0", 7));

    std::string bootargs;
    ASSERT_TRUE(
        files::ReadFileToString("/sys/firmware/devicetree/base/chosen/bootargs", &bootargs));
    EXPECT_EQ(bootargs, std::string("console=ttyS0\0", 14));

    std::string memory_name;
    ASSERT_TRUE(files::ReadFileToString("/sys/firmware/devicetree/base/memory@80000000/name",
                                        &memory_name));
    EXPECT_EQ(memory_name, std::string("memory\0", 7));

    // Bootloader-forwarded `/chosen/plat` properties are exposed with `product` left-padded to
    // 4 bytes, synthesized `name`, accurate `st_size`, and root-only `security-*` permissions;
    // sibling `/platform@0` is distinct and keeps its raw `product`.
    struct DevicetreePropCase {
      const char* path;
      std::string_view expected;
    };
    for (const auto& [path, expected] : {
             DevicetreePropCase{
                 .path = "/sys/firmware/devicetree/base/chosen/plat/name",
                 .expected = std::string_view("plat\0", 5),
             },
             DevicetreePropCase{
                 .path = "/sys/firmware/devicetree/base/chosen/plat/product",
                 .expected = std::string_view("\x00\x00\x00\x80", 4),
             },
             DevicetreePropCase{
                 .path = "/sys/firmware/devicetree/base/chosen/plat/stage",
                 .expected = std::string_view("\x00\x00\x00\x07", 4),
             },
             DevicetreePropCase{
                 .path = "/sys/firmware/devicetree/base/platform@0/product",
                 .expected = std::string_view("\x99", 1),
             },
         }) {
      SCOPED_TRACE(path);
      struct stat st{};
      ASSERT_THAT(stat(path, &st), SyscallSucceeds());
      EXPECT_TRUE(S_ISREG(st.st_mode));
      EXPECT_EQ(st.st_mode & 0777u, static_cast<mode_t>(0444));
      EXPECT_EQ(st.st_size, static_cast<off_t>(expected.size()));

      std::string content;
      ASSERT_TRUE(files::ReadFileToString(path, &content));
      EXPECT_EQ(content, expected);
    }

    std::string proc_product;
    ASSERT_TRUE(files::ReadFileToString("/proc/device-tree/chosen/plat/product", &proc_product));
    EXPECT_EQ(proc_product, std::string_view("\x00\x00\x00\x80", 4));

    // Security-prefixed properties are root-only with zero reported size (`st_size` / `SEEK_END`).
    for (const auto& [path, expected] : {
             DevicetreePropCase{
                 .path = "/sys/firmware/devicetree/base/chosen/plat/security-secret",
                 .expected = "hidden",
             },
             DevicetreePropCase{
                 .path = "/sys/firmware/devicetree/base/security-password",
                 .expected = std::string_view("secret\0", 7),
             },
         }) {
      SCOPED_TRACE(path);
      struct stat secret_st{};
      ASSERT_THAT(stat(path, &secret_st), SyscallSucceeds());
      EXPECT_TRUE(S_ISREG(secret_st.st_mode));
      EXPECT_EQ(secret_st.st_mode & 0777u, static_cast<mode_t>(0400));
      EXPECT_EQ(secret_st.st_size, 0);
      if (geteuid() == 0) {
        fbl::unique_fd fd(open(path, O_RDONLY | O_CLOEXEC));
        ASSERT_TRUE(fd.is_valid()) << strerror(errno);
        char buf[16]{};
        ASSERT_LT(expected.size(), sizeof(buf));
        ASSERT_THAT(read(fd.get(), buf, sizeof(buf)),
                    SyscallSucceedsWithValue(static_cast<ssize_t>(expected.size())));
        EXPECT_EQ(std::string_view(buf, expected.size()), expected);
        EXPECT_THAT(lseek(fd.get(), 0, SEEK_END), SyscallSucceedsWithValue(0));
      }
    }
  }
}

TEST(SysfsHierarchyTest, MmDirectoryNodes) {
  if (test_helper::IsStarnix()) {
    std::vector<std::string> files;
    ASSERT_TRUE(files::ReadDirContents("/sys/kernel/mm", &files));
    EXPECT_THAT(files,
                IsSupersetOf({"cma", "lru_gen", "pgsize_migration", "transparent_hugepage"}));

    std::vector<std::string> cma_entries;
    ASSERT_TRUE(files::ReadDirContents("/sys/kernel/mm/cma", &cma_entries));
    EXPECT_THAT(cma_entries, testing::UnorderedElementsAre(".", ".."));
  }

  if (test_helper::IsStarnix() || access("/sys/kernel/mm/cma", F_OK) == 0) {
    struct stat st{};
    ASSERT_THAT(stat("/sys/kernel/mm/cma", &st), SyscallSucceeds());
    EXPECT_TRUE(S_ISDIR(st.st_mode));
    EXPECT_EQ(st.st_mode & 0777u, static_cast<mode_t>(0755));
  }

  struct EnabledNodeCase {
    const char* path;
    const char* pattern;
    const char* starnix_expected;
  };
  for (const auto& [path, pattern, starnix_expected] : {
           EnabledNodeCase{
               "/sys/kernel/mm/transparent_hugepage/enabled",
               R"(^(\[always\] madvise never|always \[madvise\] never|always madvise \[never\]))"
               "\n$",
               "always madvise [never]\n",
           },
           EnabledNodeCase{"/sys/kernel/mm/lru_gen/enabled", "^0x[0-9a-fA-F]+\n$", "0x0000\n"},
           EnabledNodeCase{"/sys/kernel/mm/pgsize_migration/enabled", "^[01]\n$", "0\n"},
       }) {
    SCOPED_TRACE(path);
    if (test_helper::IsStarnix() || access(path, F_OK) == 0) {
      struct stat st{};
      ASSERT_THAT(stat(path, &st), SyscallSucceeds());
      EXPECT_TRUE(S_ISREG(st.st_mode));
      EXPECT_EQ(st.st_mode & 0777u, static_cast<mode_t>(0644));

      std::string enabled;
      ASSERT_TRUE(files::ReadFileToString(path, &enabled));
      EXPECT_THAT(enabled, ContainsRegex(pattern));
      if (test_helper::IsStarnix()) {
        EXPECT_EQ(enabled, starnix_expected);
      }

      if (test_helper::IsStarnix() ? geteuid() == 0 : access(path, W_OK) == 0) {
        fbl::unique_fd fd(open(path, O_WRONLY | O_CLOEXEC));
        ASSERT_TRUE(fd.is_valid()) << strerror(errno);
        if (!test_helper::IsStarnix() &&
            std::string_view(path) == "/sys/kernel/mm/pgsize_migration/enabled" &&
            sysconf(_SC_PAGESIZE) != 4096) {
          // On non-4 KB Android GKI Linux kernels, `store_pgsize_migration_enabled` returns `n` as
          // a no-op before parsing input.
          EXPECT_THAT(write(fd.get(), "invalid\n", 8), SyscallSucceedsWithValue(8));
        } else {
          EXPECT_THAT(write(fd.get(), "invalid\n", 8), SyscallFailsWithErrno(EINVAL));
        }

        std::string after_write;
        ASSERT_TRUE(files::ReadFileToString(path, &after_write));
        EXPECT_EQ(after_write, enabled);
      }
    }
  }
}

TEST(SysfsHierarchyTest, DefaultClassesAndCpuDevices) {
  EXPECT_THAT(access("/sys/class/bdi", F_OK), SyscallSucceeds());
  EXPECT_THAT(access("/sys/class/net", F_OK), SyscallSucceeds());
  EXPECT_THAT(access("/sys/class/power_supply", F_OK), SyscallSucceeds());

  EXPECT_THAT(access("/sys/devices/system/cpu/uevent", F_OK), SyscallSucceeds());
  EXPECT_THAT(access("/sys/devices/system/cpu/online", F_OK), SyscallSucceeds());
  EXPECT_THAT(access("/sys/devices/system/cpu/possible", F_OK), SyscallSucceeds());
  if (test_helper::IsStarnix()) {
    EXPECT_THAT(access("/sys/devices/system/cpu/cpufreq", F_OK), SyscallSucceeds());
  }
  EXPECT_THAT(access("/sys/devices/system/cpu/cpu0/uevent", F_OK), SyscallSucceeds());
  EXPECT_THAT(access("/sys/devices/system/cpu/cpu0/topology", F_OK), SyscallSucceeds());
  EXPECT_THAT(access("/sys/bus/cpu/devices/cpu0", F_OK), SyscallSucceeds());

  EXPECT_EQ(ReadSymlink("/sys/devices/system/cpu/cpu0/subsystem"), "../../../../bus/cpu");
  EXPECT_EQ(ReadSymlink("/sys/bus/cpu/devices/cpu0"), "../../../devices/system/cpu/cpu0");
}

TEST(SysfsHierarchyTest, AttributeAndDirectorySizes) {
  const off_t page_size = static_cast<off_t>(sysconf(_SC_PAGESIZE));
  ASSERT_GT(page_size, 0);

  for (const char* path : {
           "/sys/devices/system/cpu/online",
           "/sys/kernel/mm/transparent_hugepage/enabled",
       }) {
    SCOPED_TRACE(path);
    if (!test_helper::IsStarnix() && access(path, F_OK) != 0) {
      continue;
    }

    struct stat st{};
    ASSERT_THAT(stat(path, &st), SyscallSucceeds());
    EXPECT_TRUE(S_ISREG(st.st_mode));
    EXPECT_EQ(st.st_size, page_size);

    fbl::unique_fd fd(open(path, O_RDONLY | O_CLOEXEC));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    EXPECT_THAT(lseek(fd.get(), 0, SEEK_END), SyscallSucceedsWithValue(page_size));
    EXPECT_THAT(lseek(fd.get(), 0, SEEK_SET), SyscallSucceedsWithValue(0));

    std::vector<char> buf(static_cast<size_t>(page_size));
    ssize_t bytes_read = read(fd.get(), buf.data(), buf.size());
    ASSERT_THAT(bytes_read, SyscallSucceeds());
    EXPECT_GT(bytes_read, 0);
    EXPECT_LT(bytes_read, page_size);
    EXPECT_THAT(read(fd.get(), buf.data(), buf.size()), SyscallSucceedsWithValue(0));
  }

  for (const char* dir_path : {"/sys/devices", "/sys/kernel"}) {
    SCOPED_TRACE(dir_path);
    struct stat st{};
    ASSERT_THAT(stat(dir_path, &st), SyscallSucceeds());
    EXPECT_TRUE(S_ISDIR(st.st_mode));
    EXPECT_EQ(st.st_size, 0);
  }
}

TEST(SysfsHierarchyTest, BdiLifecycleOnMountAndUnmount) {
  auto root_mount_info = test_helper::ReadMountInfoLine("/");
  ASSERT_TRUE(root_mount_info.has_value());
  std::string root_bdi = root_mount_info->major_minor;
  if (test_helper::IsStarnix() || access(("/sys/class/bdi/" + root_bdi).c_str(), F_OK) == 0) {
    EXPECT_THAT(access(("/sys/class/bdi/" + root_bdi + "/read_ahead_kb").c_str(), F_OK),
                SyscallSucceeds());
    EXPECT_THAT(access(("/sys/class/bdi/" + root_bdi + "/max_ratio").c_str(), F_OK),
                SyscallSucceeds());
    EXPECT_EQ(ReadSymlink("/sys/class/bdi/" + root_bdi), "../../devices/virtual/bdi/" + root_bdi);
    EXPECT_EQ(ReadSymlink("/sys/devices/virtual/bdi/" + root_bdi + "/subsystem"),
              "../../../../class/bdi");
  }

  if (!test_helper::HasSysAdmin()) {
    GTEST_SKIP() << "Requires CAP_SYS_ADMIN to mount filesystems";
  }

  test_helper::ScopedTempDir temp_dir;
  auto tmpfs_mount_result =
      test_helper::ScopedMount::Mount("tmpfs", temp_dir.path(), "tmpfs", MS_NODEV, nullptr);
  ASSERT_THAT(tmpfs_mount_result, SyscallResultIsOk());
  test_helper::ScopedMount tmpfs_mount = std::move(tmpfs_mount_result.value());

  // tmpfs uses a no-op backing_dev_info and does not register an entry under /sys/class/bdi.
  auto tmpfs_mount_info = test_helper::ReadMountInfoLine(temp_dir.path());
  ASSERT_TRUE(tmpfs_mount_info.has_value());
  std::string tmpfs_bdi_path = "/sys/class/bdi/" + tmpfs_mount_info->major_minor;
  EXPECT_THAT(access(tmpfs_bdi_path.c_str(), F_OK), SyscallFailsWithErrno(ENOENT));

  fbl::unique_fd fuse_fd(open("/dev/fuse", O_RDWR | O_CLOEXEC));
  if (!fuse_fd.is_valid() && !test_helper::IsStarnix() && (errno == ENOENT || errno == ENODEV)) {
    GTEST_SKIP() << "/dev/fuse is not available";
  }
  ASSERT_TRUE(fuse_fd.is_valid()) << strerror(errno);

  std::string fuse_dir = temp_dir.path() + "/fuse";
  std::string options =
      "fd=" + std::to_string(fuse_fd.get()) + ",rootmode=40000,user_id=0,group_id=0";
  auto fuse_mount_result = test_helper::ScopedMount::CreateDirAndMount(
      "fuse", fuse_dir, "fuse", MS_NODEV | MS_NOSUID, options.c_str());
  ASSERT_THAT(fuse_mount_result, SyscallResultIsOk());
  test_helper::ScopedMount fuse_mount = std::move(fuse_mount_result.value());
  fuse_fd.reset();

  auto fuse_mount_info = test_helper::ReadMountInfoLine(fuse_dir);
  ASSERT_TRUE(fuse_mount_info.has_value());
  std::string bdi_name = fuse_mount_info->major_minor;
  std::string class_bdi_path = "/sys/class/bdi/" + bdi_name;
  std::string virtual_bdi_path = "/sys/devices/virtual/bdi/" + bdi_name;

  EXPECT_THAT(access((class_bdi_path + "/read_ahead_kb").c_str(), F_OK), SyscallSucceeds());
  EXPECT_THAT(access((class_bdi_path + "/max_ratio").c_str(), F_OK), SyscallSucceeds());
  EXPECT_EQ(ReadSymlink(class_bdi_path), "../../devices/virtual/bdi/" + bdi_name);
  EXPECT_EQ(ReadSymlink(virtual_bdi_path + "/subsystem"), "../../../../class/bdi");

  fuse_mount.Unmount();

  EXPECT_THAT(access(class_bdi_path.c_str(), F_OK), SyscallFailsWithErrno(ENOENT));
  EXPECT_THAT(access(virtual_bdi_path.c_str(), F_OK), SyscallFailsWithErrno(ENOENT));
}

class TracefsTest : public ::testing::Test {
 protected:
  void SetUp() override {
    if (!test_helper::HasSysAdmin()) {
      GTEST_SKIP() << "Requires CAP_SYS_ADMIN to mount tracefs";
    }
    auto mount_result =
        test_helper::ScopedMount::Mount("tracefs", temp_dir_.path(), "tracefs", MS_NODEV, nullptr);
    if (mount_result.is_error() && mount_result.error_value() == ENODEV) {
      GTEST_SKIP() << "tracefs not supported by kernel";
    }
    ASSERT_THAT(mount_result, SyscallResultIsOk());
    mount_ = std::move(mount_result.value());
  }

  std::string Path(std::string_view relative_path) const {
    return temp_dir_.path() + "/" + std::string(relative_path);
  }

  static fbl::unique_fd OpenForWrite(const std::string& path) {
    return fbl::unique_fd(open(path.c_str(), O_WRONLY | O_TRUNC));
  }

  static bool WriteString(const std::string& path, std::string_view value) {
    return files::WriteFile(path, value.data(), value.size());
  }

  static std::optional<size_t> ReadSizeKb(const std::string& path) {
    std::string content;
    if (!files::ReadFileToString(path, &content)) {
      return std::nullopt;
    }
    size_t value = 0;
    const char* begin = content.data();
    const char* end = begin + content.size();
    auto [ptr, ec] = std::from_chars(begin, end, value);
    if (ec != std::errc() || ptr == begin) {
      return std::nullopt;
    }
    return value;
  }

  void WriteTraceMarker(std::string_view marker) const {
    fbl::unique_fd fd = OpenForWrite(Path("trace_marker"));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    ASSERT_THAT(write(fd.get(), marker.data(), marker.size()),
                SyscallSucceedsWithValue(static_cast<ssize_t>(marker.size())));
  }

  void DrainTracePipeRawForMarkers(std::initializer_list<std::string_view> markers,
                                   std::vector<bool>* found_markers) const {
    found_markers->assign(markers.size(), false);
    std::vector<std::string> cpus;
    ASSERT_TRUE(files::ReadDirContents(Path("per_cpu"), &cpus));
    std::vector<char> page(static_cast<size_t>(sysconf(_SC_PAGESIZE)));
    for (const std::string& cpu : cpus) {
      if (cpu == "." || cpu == "..") {
        continue;
      }
      std::string path = Path("per_cpu/" + cpu + "/trace_pipe_raw");
      fbl::unique_fd fd(open(path.c_str(), O_RDONLY | O_NONBLOCK));
      ASSERT_TRUE(fd.is_valid()) << path << ": " << strerror(errno);
      ssize_t bytes_read;
      while ((bytes_read = read(fd.get(), page.data(), page.size())) > 0) {
        std::string_view page_view(page.data(), bytes_read);
        size_t marker_index = 0;
        for (std::string_view marker : markers) {
          if (page_view.find(marker) != std::string_view::npos) {
            (*found_markers)[marker_index] = true;
          }
          ++marker_index;
        }
      }
      EXPECT_THAT(bytes_read, SyscallFailsWithErrno(EAGAIN)) << path;
    }
  }

  static constexpr struct timespec kBackdatedTimes[2] = {
      {.tv_sec = 2000, .tv_nsec = 0},
      {.tv_sec = 3000, .tv_nsec = 0},
  };

 private:
  test_helper::ScopedTempDir temp_dir_;
  test_helper::ScopedMount mount_;
};

TEST_F(TracefsTest, BufferSizeKbReadWrite) {
  ASSERT_TRUE(WriteString(Path("tracing_on"), "0\n"));

  auto initial_kb = ReadSizeKb(Path("buffer_size_kb"));
  ASSERT_TRUE(initial_kb.has_value());
  EXPECT_GT(*initial_kb, 0u);

  // Writing a valid size succeeds and updates buffer_size_kb.
  {
    fbl::unique_fd fd = OpenForWrite(Path("buffer_size_kb"));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    EXPECT_THAT(write(fd.get(), "4096\n", 5), SyscallSucceedsWithValue(5));
  }
  std::string content;
  ASSERT_TRUE(files::ReadFileToString(Path("buffer_size_kb"), &content));
  EXPECT_THAT(content, ContainsRegex("^[0-9]+\n$"));
  auto size_4096 = ReadSizeKb(Path("buffer_size_kb"));
  ASSERT_TRUE(size_4096.has_value());
  // Linux divides by usable subbuffer capacity (PAGE_SIZE - 16), reading back 4099 KB on 4K pages.
  EXPECT_GE(*size_4096, 4096u);
  EXPECT_LE(*size_4096, 4160u);

  // Writing a small size succeeds and clamps up to the minimum ring buffer size.
  {
    fbl::unique_fd fd = OpenForWrite(Path("buffer_size_kb"));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    EXPECT_THAT(write(fd.get(), "4\n", 2), SyscallSucceedsWithValue(2));
  }
  auto clamped_kb = ReadSizeKb(Path("buffer_size_kb"));
  ASSERT_TRUE(clamped_kb.has_value());
  EXPECT_GT(*clamped_kb, 4u);
  EXPECT_LE(*clamped_kb, 64u);

  // Writing 0 fails with EINVAL.
  {
    fbl::unique_fd fd = OpenForWrite(Path("buffer_size_kb"));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    EXPECT_THAT(write(fd.get(), "0\n", 2), SyscallFailsWithErrno(EINVAL));
  }

  // Writing non-numeric input fails with EINVAL.
  {
    fbl::unique_fd fd = OpenForWrite(Path("buffer_size_kb"));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    EXPECT_THAT(write(fd.get(), "invalid\n", 8), SyscallFailsWithErrno(EINVAL));
  }

  // Resizing while tracing_on is enabled succeeds.
  ASSERT_TRUE(WriteString(Path("tracing_on"), "1\n"));
  {
    fbl::unique_fd fd = OpenForWrite(Path("buffer_size_kb"));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    EXPECT_THAT(write(fd.get(), "2048\n", 5), SyscallSucceedsWithValue(5));
  }
  auto size_2048 = ReadSizeKb(Path("buffer_size_kb"));
  ASSERT_TRUE(size_2048.has_value());
  EXPECT_GE(*size_2048, 2048u);
  EXPECT_LE(*size_2048, 2112u);

  ASSERT_TRUE(WriteString(Path("tracing_on"), "0\n"));
}

TEST_F(TracefsTest, TracePipeRawReadsPartialPage) {
  ASSERT_TRUE(WriteString(Path("tracing_on"), "1\n"));
  auto stop_tracing = fit::defer([this] { WriteString(Path("tracing_on"), "0\n"); });

  // One small event leaves the page it lands on far from full.
  constexpr std::string_view kMarker = "trace_pipe_raw_partial_page_marker";
  ASSERT_NO_FATAL_FAILURE(WriteTraceMarker(kMarker));

  std::vector<bool> found_markers;
  ASSERT_NO_FATAL_FAILURE(DrainTracePipeRawForMarkers({kMarker}, &found_markers));
  ASSERT_EQ(found_markers.size(), 1u);
  EXPECT_TRUE(found_markers[0])
      << "no trace_pipe_raw read returned the partial page with the marker";
}

TEST_F(TracefsTest, StubTracepointEventIds) {
  struct TracepointIdTestCase {
    std::string_view relative_path;
    bool required_on_linux;
  };
  constexpr TracepointIdTestCase kTracepointIdCases[] = {
      // Standard upstream Linux tracepoints expected whenever tracefs is mounted.
      {"events/vmscan/mm_vmscan_direct_reclaim_begin/id", true},
      {"events/vmscan/mm_vmscan_direct_reclaim_end/id", true},
      {"events/vmscan/mm_vmscan_kswapd_wake/id", true},
      {"events/vmscan/mm_vmscan_kswapd_sleep/id", true},
      {"events/oom/mark_victim/id", true},
      {"events/sched/sched_switch/id", true},
      // Optional on Linux (requires CONFIG_FUNCTION_TRACER=y).
      {"events/ftrace/function/id", false},
      // Android GKI vendor hook and Android Common Kernel tracepoints absent on upstream Linux.
      {"events/android_vendor_lmk/android_trigger_vendor_lmk_kill/id", false},
      {"events/kmem/mm_calculate_totalreserve_pages/id", false},
  };

  std::set<std::string> seen_tracepoint_ids;
  for (const TracepointIdTestCase& test_case : kTracepointIdCases) {
    std::string full_path = Path(test_case.relative_path);
    if (!test_helper::IsStarnix() && !test_case.required_on_linux &&
        access(full_path.c_str(), F_OK) == -1) {
      EXPECT_EQ(errno, ENOENT) << "Path: " << test_case.relative_path;
      continue;
    }

    std::string content;
    ASSERT_TRUE(files::ReadFileToString(full_path, &content))
        << "Failed to read " << test_case.relative_path;
    ASSERT_THAT(content, ContainsRegex("^[1-9][0-9]*\n$")) << "Path: " << test_case.relative_path;
    EXPECT_TRUE(seen_tracepoint_ids.insert(content).second)
        << "Duplicate tracepoint ID at " << test_case.relative_path << ": " << content;
  }
}

TEST_F(TracefsTest, TracePipeRawDrainsAfterTracingOff) {
  constexpr std::string_view kBeforeDisableMarker = "trace_pipe_raw_before_disable_marker";
  constexpr std::string_view kWhileDisabledMarker = "trace_pipe_raw_while_disabled_marker";

  ASSERT_TRUE(WriteString(Path("tracing_on"), "1\n"));
  auto stop_tracing = fit::defer([this] { WriteString(Path("tracing_on"), "0\n"); });
  ASSERT_NO_FATAL_FAILURE(WriteTraceMarker(kBeforeDisableMarker));

  // Disable tracing before draining trace_pipe_raw: previously committed events remain readable,
  // while writes after tracing_on=0 do not record new events.
  ASSERT_TRUE(WriteString(Path("tracing_on"), "0\n"));
  {
    fbl::unique_fd fd = OpenForWrite(Path("trace_marker"));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    // Ignore the write() return value here because this test focuses on trace_pipe_raw draining;
    // the assertion below verifies kWhileDisabledMarker is not recorded.
    (void)write(fd.get(), kWhileDisabledMarker.data(), kWhileDisabledMarker.size());
  }

  std::vector<bool> found_markers;
  ASSERT_NO_FATAL_FAILURE(
      DrainTracePipeRawForMarkers({kBeforeDisableMarker, kWhileDisabledMarker}, &found_markers));
  ASSERT_EQ(found_markers.size(), 2u);
  EXPECT_TRUE(found_markers[0]) << "event written before tracing_on=0 should still drain";
  EXPECT_FALSE(found_markers[1]) << "event written after tracing_on=0 should not be recorded";
}

TEST_F(TracefsTest, TracingOnTogglePreservesUnreadEvents) {
  constexpr std::string_view kBeforePauseMarker = "tracing_on_toggle_before_pause_marker";
  constexpr std::string_view kAfterResumeMarker = "tracing_on_toggle_after_resume_marker";

  ASSERT_TRUE(WriteString(Path("tracing_on"), "1\n"));
  auto stop_tracing = fit::defer([this] { WriteString(Path("tracing_on"), "0\n"); });
  ASSERT_NO_FATAL_FAILURE(WriteTraceMarker(kBeforePauseMarker));

  // Toggling tracing_on 0 -> 1 without draining must preserve unread events across the pause.
  ASSERT_TRUE(WriteString(Path("tracing_on"), "0\n"));
  ASSERT_TRUE(WriteString(Path("tracing_on"), "1\n"));
  ASSERT_NO_FATAL_FAILURE(WriteTraceMarker(kAfterResumeMarker));
  ASSERT_TRUE(WriteString(Path("tracing_on"), "0\n"));

  std::vector<bool> found_markers;
  ASSERT_NO_FATAL_FAILURE(
      DrainTracePipeRawForMarkers({kBeforePauseMarker, kAfterResumeMarker}, &found_markers));
  ASSERT_EQ(found_markers.size(), 2u);
  EXPECT_TRUE(found_markers[0]) << "event written before pause should survive tracing_on 0 -> 1";
  EXPECT_TRUE(found_markers[1]) << "event written after resume should also be present";
}

TEST_F(TracefsTest, AttributeUpdatesAdvanceCtime) {
  // Attribute updates (`chmod`, `chown`, and `utimensat` on regular files) advance `st_ctim`.
  for (const std::string_view relative_path : {"trace_marker", "events"}) {
    SCOPED_TRACE(std::string(relative_path));
    std::string full_path = Path(relative_path);

    struct stat orig{};
    ASSERT_THAT(stat(full_path.c_str(), &orig), SyscallSucceeds());
    const bool is_dir = S_ISDIR(orig.st_mode);
    constexpr mode_t kModeMask = 07777;
    const mode_t orig_mode = orig.st_mode & kModeMask;
    const struct timespec orig_times[2] = {orig.st_atim, orig.st_mtim};
    auto restore = fit::defer([full_path, orig, orig_mode, orig_times, is_dir] {
      EXPECT_THAT(chown(full_path.c_str(), orig.st_uid, orig.st_gid), SyscallSucceeds());
      EXPECT_THAT(chmod(full_path.c_str(), orig_mode), SyscallSucceeds());
      if (!is_dir) {
        EXPECT_THAT(utimensat(AT_FDCWD, full_path.c_str(), orig_times, 0), SyscallSucceeds());
      }
    });

    struct stat prev = orig;
    auto expect_ctime_advances = [&](auto&& op) {
      ASSERT_TRUE(test_helper::WaitForCtimeTick(prev.st_ctim));
      struct timespec before_op{};
      ASSERT_THAT(clock_gettime(CLOCK_REALTIME_COARSE, &before_op), SyscallSucceeds());
      ASSERT_THAT(op(), SyscallSucceeds());
      struct stat after{};
      ASSERT_THAT(stat(full_path.c_str(), &after), SyscallSucceeds());
      EXPECT_GT(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
                std::tie(prev.st_ctim.tv_sec, prev.st_ctim.tv_nsec));
      EXPECT_GE(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
                std::tie(before_op.tv_sec, before_op.tv_nsec));
      prev = after;
    };

    const mode_t new_mode = orig_mode ^ static_cast<mode_t>(S_IROTH);
    ASSERT_NO_FATAL_FAILURE(
        expect_ctime_advances([&] { return chmod(full_path.c_str(), new_mode); }));

    const uid_t new_uid = orig.st_uid == 1000 ? 1001 : 1000;
    const gid_t new_gid = orig.st_gid == 1000 ? 1001 : 1000;
    ASSERT_NO_FATAL_FAILURE(
        expect_ctime_advances([&] { return chown(full_path.c_str(), new_uid, new_gid); }));

    if (!is_dir) {
      ASSERT_NO_FATAL_FAILURE(expect_ctime_advances(
          [&] { return utimensat(AT_FDCWD, full_path.c_str(), kBackdatedTimes, 0); }));
      EXPECT_EQ(prev.st_atim.tv_sec, kBackdatedTimes[0].tv_sec);
      EXPECT_EQ(prev.st_mtim.tv_sec, kBackdatedTimes[1].tv_sec);
    }
  }
}

TEST_F(TracefsTest, WritesDoNotUpdateTimestamps) {
  // Writes on writable tracefs files (`trace_marker`, `tracing_on`) do not advance `st_mtim` or
  // `st_ctim`.
  auto restore_tracing_on = test_helper::ScopedSysctl::Create(Path("tracing_on"), "1\n");
  ASSERT_THAT(restore_tracing_on, SyscallResultIsOk());

  struct WriteCase {
    std::string_view relative_path;
    std::string_view payload;
  };
  constexpr WriteCase kCases[] = {
      {.relative_path = "trace_marker", .payload = "tracefs_timestamp_marker\n"},
      {.relative_path = "tracing_on", .payload = "0\n"},
  };

  for (const WriteCase& test_case : kCases) {
    SCOPED_TRACE(std::string(test_case.relative_path));
    std::string full_path = Path(test_case.relative_path);

    struct stat before{};
    ASSERT_THAT(stat(full_path.c_str(), &before), SyscallSucceeds());
    ASSERT_TRUE(test_helper::WaitForCtimeTick(before.st_ctim));
    ASSERT_TRUE(test_helper::WaitForCtimeTick(before.st_mtim));

    fbl::unique_fd fd(open(full_path.c_str(), O_WRONLY));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    ASSERT_THAT(write(fd.get(), test_case.payload.data(), test_case.payload.size()),
                SyscallSucceedsWithValue(static_cast<ssize_t>(test_case.payload.size())));

    struct stat after{};
    ASSERT_THAT(fstat(fd.get(), &after), SyscallSucceeds());
    EXPECT_EQ(std::tie(after.st_mtim.tv_sec, after.st_mtim.tv_nsec),
              std::tie(before.st_mtim.tv_sec, before.st_mtim.tv_nsec));
    EXPECT_EQ(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
              std::tie(before.st_ctim.tv_sec, before.st_ctim.tv_nsec));
  }
}

TEST_F(TracefsTest, OpenTruncUpdatesTimestamps) {
  // `open(..., O_WRONLY | O_TRUNC)` advances `st_mtim` and `st_ctim` on tracefs files even when
  // their size is already 0.
  for (const std::string_view relative_path : {"trace_marker", "tracing_on"}) {
    SCOPED_TRACE(std::string(relative_path));
    std::string full_path = Path(relative_path);

    struct stat before{};
    ASSERT_THAT(stat(full_path.c_str(), &before), SyscallSucceeds());
    ASSERT_TRUE(test_helper::WaitForCtimeTick(before.st_ctim));
    ASSERT_TRUE(test_helper::WaitForCtimeTick(before.st_mtim));

    fbl::unique_fd fd(open(full_path.c_str(), O_WRONLY | O_TRUNC));
    ASSERT_TRUE(fd.is_valid()) << strerror(errno);
    struct stat after{};
    ASSERT_THAT(fstat(fd.get(), &after), SyscallSucceeds());
    EXPECT_GT(std::tie(after.st_mtim.tv_sec, after.st_mtim.tv_nsec),
              std::tie(before.st_mtim.tv_sec, before.st_mtim.tv_nsec));
    EXPECT_GT(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
              std::tie(before.st_ctim.tv_sec, before.st_ctim.tv_nsec));
  }
}

TEST_F(TracefsTest, ZeroSizeTruncateDoesNotUpdateTimestamps) {
  // On Linux, `truncate(path, 0)` on already-0-byte tracefs files leaves `st_mtim` and `st_ctim`
  // unchanged because the size does not change.
  for (const std::string_view relative_path : {"trace_marker", "tracing_on"}) {
    SCOPED_TRACE(std::string(relative_path));
    std::string full_path = Path(relative_path);

    struct stat before{};
    ASSERT_THAT(stat(full_path.c_str(), &before), SyscallSucceeds());
    ASSERT_EQ(before.st_size, 0);
    ASSERT_TRUE(test_helper::WaitForCtimeTick(before.st_ctim));
    ASSERT_TRUE(test_helper::WaitForCtimeTick(before.st_mtim));

    ASSERT_THAT(truncate(full_path.c_str(), 0), SyscallSucceeds());
    struct stat after{};
    ASSERT_THAT(stat(full_path.c_str(), &after), SyscallSucceeds());
    EXPECT_EQ(std::tie(after.st_mtim.tv_sec, after.st_mtim.tv_nsec),
              std::tie(before.st_mtim.tv_sec, before.st_mtim.tv_nsec));
    EXPECT_EQ(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
              std::tie(before.st_ctim.tv_sec, before.st_ctim.tv_nsec));
  }
}

TEST_F(TracefsTest, DisabledTraceMarkerWriteReturnsEbadf) {
  // On Linux, writing to `trace_marker` while `tracing_on` is `0` fails with `EBADF` without
  // advancing `st_mtim` or `st_ctim`.
  auto restore_tracing_on = test_helper::ScopedSysctl::Create(Path("tracing_on"), "0\n");
  ASSERT_THAT(restore_tracing_on, SyscallResultIsOk());

  std::string full_path = Path("trace_marker");
  struct stat before{};
  ASSERT_THAT(stat(full_path.c_str(), &before), SyscallSucceeds());
  ASSERT_TRUE(test_helper::WaitForCtimeTick(before.st_ctim));
  ASSERT_TRUE(test_helper::WaitForCtimeTick(before.st_mtim));

  fbl::unique_fd fd(open(full_path.c_str(), O_WRONLY));
  ASSERT_TRUE(fd.is_valid()) << strerror(errno);
  constexpr std::string_view kPayload = "tracefs_timestamp_marker\n";
  ASSERT_THAT(write(fd.get(), kPayload.data(), kPayload.size()), SyscallFailsWithErrno(EBADF));

  struct stat after{};
  ASSERT_THAT(fstat(fd.get(), &after), SyscallSucceeds());
  EXPECT_EQ(std::tie(after.st_mtim.tv_sec, after.st_mtim.tv_nsec),
            std::tie(before.st_mtim.tv_sec, before.st_mtim.tv_nsec));
  EXPECT_EQ(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
            std::tie(before.st_ctim.tv_sec, before.st_ctim.tv_nsec));
}

TEST_F(TracefsTest, DirectoryUtimensatUpdatesCtime) {
  std::string events_path = Path("events");
  struct stat orig{};
  ASSERT_THAT(stat(events_path.c_str(), &orig), SyscallSucceeds());
  const struct timespec orig_times[2] = {orig.st_atim, orig.st_mtim};

  ASSERT_TRUE(test_helper::WaitForCtimeTick(orig.st_ctim));
  struct timespec before_op{};
  ASSERT_THAT(clock_gettime(CLOCK_REALTIME_COARSE, &before_op), SyscallSucceeds());
  ASSERT_THAT(utimensat(AT_FDCWD, events_path.c_str(), kBackdatedTimes, 0), SyscallSucceeds());
  auto restore = fit::defer([events_path, orig_times] {
    EXPECT_THAT(utimensat(AT_FDCWD, events_path.c_str(), orig_times, 0), SyscallSucceeds());
  });
  struct stat after{};
  ASSERT_THAT(stat(events_path.c_str(), &after), SyscallSucceeds());
  EXPECT_EQ(after.st_atim.tv_sec, kBackdatedTimes[0].tv_sec);
  EXPECT_EQ(after.st_mtim.tv_sec, kBackdatedTimes[1].tv_sec);
  EXPECT_GT(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
            std::tie(orig.st_ctim.tv_sec, orig.st_ctim.tv_nsec));
  EXPECT_GE(std::tie(after.st_ctim.tv_sec, after.st_ctim.tv_nsec),
            std::tie(before_op.tv_sec, before_op.tv_nsec));
}
