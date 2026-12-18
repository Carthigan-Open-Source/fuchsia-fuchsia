// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>
#include <lib/fit/result.h>
#include <sched.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/types.h>

#include <array>
#include <cerrno>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <ios>
#include <optional>
#include <string>
#include <string_view>
#include <utility>

#include <fbl/unique_fd.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

using ::testing::AnyOf;
using ::testing::ElementsAre;

constexpr size_t kBlockSize = 4096;
constexpr uint8_t kBlockSizeBits = 12;
constexpr uint32_t kBlockCount = 4;
constexpr size_t kImageSize = kBlockSize * kBlockCount;

constexpr size_t kSuperblockOffset = 1024;
constexpr uint32_t kErofsMagic = 0xE0F5E1E2;
constexpr uint32_t kMetaBlockAddr = 1;
constexpr uint32_t kDirBlockAddr = 2;
constexpr uint32_t kDataBlockAddr = 3;
constexpr size_t kInodeSlotSize = 32;
constexpr uint16_t kRootNid = 0;
constexpr uint64_t kChildNid = 1;

constexpr uint16_t kInodeFormatCompactFlatPlain = 0x0000;
constexpr uint16_t kInodeFormatExtendedFlatPlain = 0x0001;

constexpr size_t kDirentSize = 12;
constexpr uint8_t kErofsFtRegFile = 1;
constexpr uint8_t kErofsFtDir = 2;

constexpr std::string_view kChildName = "child";
constexpr std::string_view kChildPayload = "ok!\n";
constexpr unsigned int kInvalidFileType = 0x3000u;

struct ErofsImageSpec {
  uint16_t root_mode = S_IFDIR | 0755;
  uint16_t child_mode = S_IFREG | 0644;
  bool extended_child = false;
};

void WriteLe16(std::array<uint8_t, kImageSize> &buf, size_t offset, uint16_t value) {
  const unsigned int v = value;
  buf.at(offset) = static_cast<uint8_t>(v & 0xffu);
  buf.at(offset + 1) = static_cast<uint8_t>((v >> 8u) & 0xffu);
}

void WriteLe32(std::array<uint8_t, kImageSize> &buf, size_t offset, uint32_t value) {
  buf.at(offset) = static_cast<uint8_t>(value & 0xffu);
  buf.at(offset + 1) = static_cast<uint8_t>((value >> 8u) & 0xffu);
  buf.at(offset + 2) = static_cast<uint8_t>((value >> 16u) & 0xffu);
  buf.at(offset + 3) = static_cast<uint8_t>((value >> 24u) & 0xffu);
}

void WriteLe64(std::array<uint8_t, kImageSize> &buf, size_t offset, uint64_t value) {
  for (size_t i = 0; i < 8; ++i) {
    buf.at(offset + i) = static_cast<uint8_t>((value >> (8u * i)) & 0xffu);
  }
}

void WriteDirent(std::array<uint8_t, kImageSize> &buf, size_t block_offset, size_t index,
                 uint64_t nid, uint16_t nameoff, uint8_t file_type) {
  const size_t offset = block_offset + (index * kDirentSize);
  WriteLe64(buf, offset, nid);
  WriteLe16(buf, offset + 8, nameoff);
  buf.at(offset + 10) = file_type;
  buf.at(offset + 11) = 0;
}

// Builds a minimal 16 KiB EROFS image (4 x 4 KiB blocks) containing a root directory and a single
// entry named `child` according to `spec`. `feature_compat` is left at 0 (no SB_CHKSUM) so the
// superblock requires no checksum.
std::array<uint8_t, kImageSize> BuildMinimalErofsImage(const ErofsImageSpec &spec) {
  std::array<uint8_t, kImageSize> image{};

  // Block 0: superblock at byte offset 1024 (128 bytes).
  WriteLe32(image, kSuperblockOffset + 0, kErofsMagic);
  image.at(kSuperblockOffset + 12) = kBlockSizeBits;
  WriteLe16(image, kSuperblockOffset + 14, kRootNid);
  WriteLe64(image, kSuperblockOffset + 16, 2);  // inode_count
  WriteLe32(image, kSuperblockOffset + 36, kBlockCount);
  WriteLe32(image, kSuperblockOffset + 40, kMetaBlockAddr);

  // Block 2 layout: 3 sorted directory entries (".", "..", "child") followed by packed names.
  constexpr uint16_t kNamesStart = 3 * kDirentSize;
  constexpr uint16_t kDotOffset = kNamesStart;
  constexpr uint16_t kDotDotOffset = kDotOffset + 1;
  constexpr uint16_t kChildNameOffset = kDotDotOffset + 2;
  constexpr uint32_t kDirSize = kChildNameOffset + static_cast<uint32_t>(kChildName.size());

  // Block 1, nid 0: root compact inode.
  constexpr size_t kRootInodeOffset = kMetaBlockAddr * kBlockSize;
  WriteLe16(image, kRootInodeOffset + 0, kInodeFormatCompactFlatPlain);
  WriteLe16(image, kRootInodeOffset + 4, spec.root_mode);
  WriteLe16(image, kRootInodeOffset + 6, 2);  // link_count
  WriteLe32(image, kRootInodeOffset + 8, kDirSize);
  WriteLe32(image, kRootInodeOffset + 16, kDirBlockAddr);  // i_u (raw_blkaddr)
  WriteLe32(image, kRootInodeOffset + 20, 1);              // ino

  // Block 1, nid 1: child inode (compact: 32 bytes, extended: 64 bytes).
  constexpr size_t kChildInodeOffset = kRootInodeOffset + (kChildNid * kInodeSlotSize);
  if (spec.extended_child) {
    WriteLe16(image, kChildInodeOffset + 0, kInodeFormatExtendedFlatPlain);
    WriteLe16(image, kChildInodeOffset + 4, spec.child_mode);
    WriteLe64(image, kChildInodeOffset + 8, kChildPayload.size());
    WriteLe32(image, kChildInodeOffset + 16, kDataBlockAddr);  // i_u (raw_blkaddr)
    WriteLe32(image, kChildInodeOffset + 20, 2);               // ino
    WriteLe32(image, kChildInodeOffset + 44, 1);               // link_count
  } else {
    WriteLe16(image, kChildInodeOffset + 0, kInodeFormatCompactFlatPlain);
    WriteLe16(image, kChildInodeOffset + 4, spec.child_mode);
    WriteLe16(image, kChildInodeOffset + 6, 1);  // link_count
    WriteLe32(image, kChildInodeOffset + 8, static_cast<uint32_t>(kChildPayload.size()));
    WriteLe32(image, kChildInodeOffset + 16, kDataBlockAddr);  // i_u (raw_blkaddr)
    WriteLe32(image, kChildInodeOffset + 20, 2);               // ino
  }

  // Block 2: root directory entries and names.
  constexpr size_t kDirBlockOffset = kDirBlockAddr * kBlockSize;
  WriteDirent(image, kDirBlockOffset, 0, kRootNid, kDotOffset, kErofsFtDir);
  WriteDirent(image, kDirBlockOffset, 1, kRootNid, kDotDotOffset, kErofsFtDir);
  WriteDirent(image, kDirBlockOffset, 2, kChildNid, kChildNameOffset, kErofsFtRegFile);
  std::memcpy(image.data() + kDirBlockOffset + kDotOffset, ".", 1);
  std::memcpy(image.data() + kDirBlockOffset + kDotDotOffset, "..", 2);
  std::memcpy(image.data() + kDirBlockOffset + kChildNameOffset, kChildName.data(),
              kChildName.size());

  // Block 3: child file payload.
  constexpr size_t kDataBlockOffset = kDataBlockAddr * kBlockSize;
  std::memcpy(image.data() + kDataBlockOffset, kChildPayload.data(), kChildPayload.size());

  return image;
}

std::string GetImageBaseDir() {
  // Prefer `MUTABLE_STORAGE` (fxfs on Starnix) when available because `tmpfs` files are backed by
  // resizable VMOs that reject `VmoChildOptions::SLICE` in Starnix's loop device `get_memory`.
  const char *mutable_storage = std::getenv("MUTABLE_STORAGE");
  if (mutable_storage != nullptr && *mutable_storage != '\0') {
    return mutable_storage;
  }
  return test_helper::get_tmp_path();
}

// Owns a synthetic EROFS image file, its attached loop device, and an optional read-only mount.
// Members are declared in setup order so destruction runs in reverse:
// unmount -> detach loop device -> close image fd -> remove temp directory.
class ScopedErofsImage {
 public:
  void Attach(const ErofsImageSpec &spec) {
    temp_dir_.emplace(GetImageBaseDir());
    ASSERT_FALSE(temp_dir_->path().empty());

    const auto image = BuildMinimalErofsImage(spec);
    const std::string image_path = files::JoinPath(temp_dir_->path(), "image.erofs");
    ASSERT_TRUE(files::WriteFile(image_path, reinterpret_cast<const char *>(image.data()),
                                 static_cast<ssize_t>(image.size())));

    image_fd_.reset(open(image_path.c_str(), O_RDONLY | O_CLOEXEC));
    ASSERT_TRUE(image_fd_.is_valid()) << std::strerror(errno);

    auto loop_res = test_helper::ScopedLoopDevice::Create(image_fd_.get());
    ASSERT_THAT(loop_res, SyscallResultIsOk());
    loop_device_ = std::move(loop_res.value());
    mount_dir_ = files::JoinPath(temp_dir_->path(), "mnt");
  }

  fit::result<int> TryMount() {
    auto mount_res = test_helper::ScopedMount::CreateDirAndMount(loop_device_.path(), mount_dir_,
                                                                 "erofs", MS_RDONLY, nullptr);
    if (mount_res.is_error()) {
      return mount_res.take_error();
    }
    mount_ = std::move(mount_res.value());
    return fit::ok();
  }

  void AttachAndMountOrSkip(const ErofsImageSpec &spec) {
    ASSERT_NO_FATAL_FAILURE(Attach(spec));
    auto mount_res = TryMount();
    if (!test_helper::IsStarnix() && mount_res.is_error() && mount_res.error_value() == ENODEV) {
      GTEST_SKIP() << "erofs filesystem is not supported by kernel.";
    }
    ASSERT_THAT(mount_res, SyscallResultIsOk());
  }

  const std::string &mount_dir() const { return mount_dir_; }

  std::string ChildPath() const { return files::JoinPath(mount_dir_, std::string(kChildName)); }

 private:
  std::optional<test_helper::ScopedTempDir> temp_dir_;
  fbl::unique_fd image_fd_;
  test_helper::ScopedLoopDevice loop_device_;
  std::string mount_dir_;
  test_helper::ScopedMount mount_;
};

class ErofsTest : public ::testing::Test {
 protected:
  void SetUp() override {
    SKIP_UNLESS_PRIVILEGED(test_helper::HasSysAdmin());

    // Isolate the mount namespace once so mounts never escape into the host environment.
    static bool mount_ns_isolated = false;
    if (!mount_ns_isolated) {
      ASSERT_THAT(unshare(CLONE_NEWNS), SyscallSucceeds());
      ASSERT_THAT(mount(nullptr, "/", nullptr, MS_PRIVATE | MS_REC, nullptr), SyscallSucceeds());
      mount_ns_isolated = true;
    }
  }

  static void VerifyValidChild(bool extended_child) {
    ScopedErofsImage image;
    ASSERT_NO_FATAL_FAILURE(image.AttachAndMountOrSkip({.extended_child = extended_child}));
    if (IsSkipped()) {
      return;
    }

    const std::string child_path = image.ChildPath();
    struct stat st{};
    ASSERT_THAT(stat(child_path.c_str(), &st), SyscallSucceeds());
    EXPECT_TRUE(S_ISREG(st.st_mode)) << "unexpected mode: 0x" << std::hex << st.st_mode;
    EXPECT_EQ(st.st_size, static_cast<off_t>(kChildPayload.size()));

    std::string contents;
    ASSERT_TRUE(files::ReadFileToString(child_path, &contents));
    EXPECT_EQ(contents, kChildPayload);
  }

  static void VerifyInvalidChildMode(uint16_t child_mode, bool extended_child) {
    ScopedErofsImage image;
    ASSERT_NO_FATAL_FAILURE(
        image.AttachAndMountOrSkip({.child_mode = child_mode, .extended_child = extended_child}));
    if (IsSkipped()) {
      return;
    }

    struct stat st{};
    EXPECT_THAT(stat(image.ChildPath().c_str(), &st), SyscallFailsWithErrno(AnyOf(EIO, EUCLEAN)));

    // List the mount root (rather than calling `stat`, which can hit cached root metadata) to
    // verify the EROFS backend remains responsive after rejecting the malformed child inode.
    EXPECT_THAT(test_helper::ListDirectory(image.mount_dir().c_str()),
                SyscallResultIsOk(ElementsAre(std::string(kChildName))));
  }
};

TEST_F(ErofsTest, ValidCompactRegularFile) { VerifyValidChild(/*extended_child=*/false); }

TEST_F(ErofsTest, ValidExtendedRegularFile) { VerifyValidChild(/*extended_child=*/true); }

// Regression tests for https://fxbug.dev/594829774: crafted or corrupted EROFS inodes whose
// S_IFMT bits are zero or do not match a valid POSIX file type must fail cleanly without panicking.
TEST_F(ErofsTest, RejectsCompactInodeWithZeroFileType) {
  VerifyInvalidChildMode(/*child_mode=*/0644, /*extended_child=*/false);
}

TEST_F(ErofsTest, RejectsCompactInodeWithInvalidFileType) {
  VerifyInvalidChildMode(/*child_mode=*/kInvalidFileType | 0644u, /*extended_child=*/false);
}

TEST_F(ErofsTest, RejectsExtendedInodeWithZeroFileType) {
  VerifyInvalidChildMode(/*child_mode=*/0644, /*extended_child=*/true);
}

TEST_F(ErofsTest, RejectsExtendedInodeWithInvalidFileType) {
  VerifyInvalidChildMode(/*child_mode=*/kInvalidFileType | 0644u, /*extended_child=*/true);
}

TEST_F(ErofsTest, RejectsRootInodeWithZeroFileType) {
  ScopedErofsImage image;
  ASSERT_NO_FATAL_FAILURE(image.Attach({.root_mode = 0755}));
  auto mount_res = image.TryMount();
  if (!test_helper::IsStarnix() && mount_res.is_error() && mount_res.error_value() == ENODEV) {
    GTEST_SKIP() << "erofs filesystem is not supported by kernel.";
  }
  EXPECT_THAT(mount_res, SyscallResultIsErrno(AnyOf(EIO, EUCLEAN, EINVAL)));
}

}  // namespace
