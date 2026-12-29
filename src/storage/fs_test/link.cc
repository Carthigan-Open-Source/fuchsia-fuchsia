// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <fcntl.h>
#include <fidl/fuchsia.io/cpp/fidl.h>
#include <lib/fdio/directory.h>
#include <lib/zx/event.h>
#include <lib/zx/handle.h>
#include <lib/zx/result.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#include <zircon/errors.h>
#include <zircon/status.h>

#include <algorithm>
#include <array>
#include <latch>
#include <optional>
#include <random>
#include <thread>
#include <vector>

#include "src/storage/fs_test/fs_test_fixture.h"
#include "src/storage/fs_test/misc.h"

namespace fs_test {
namespace {

using HardLinkTest = FilesystemTest;

namespace fio = fuchsia_io;

zx::result<fidl::WireSyncClient<fio::Directory>> OpenDirectoryClient(const std::string& path) {
  auto endpoints = fidl::Endpoints<fio::Directory>::Create();
  zx_status_t status = fdio_open3(path.c_str(),
                                  static_cast<uint64_t>(fio::kPermReadable | fio::kPermWritable |
                                                        fio::Flags::kProtocolDirectory),
                                  endpoints.server.TakeChannel().release());
  if (status != ZX_OK) {
    return zx::error(status);
  }
  return zx::ok(fidl::WireSyncClient{std::move(endpoints.client)});
}

zx::result<zx::event> GetDirectoryToken(fidl::WireSyncClient<fio::Directory>& client) {
  auto token_result = client->GetToken();
  if (token_result.status() != ZX_OK) {
    return zx::error(token_result.status());
  }
  if (token_result->is_error()) {
    return zx::error(token_result->error_value());
  }
  return zx::ok(std::move(token_result->value()->token));
}

void CheckLinkCount(const std::string& path, unsigned count) {
  struct stat s;
  ASSERT_EQ(stat(path.c_str(), &s), 0);
  ASSERT_EQ(s.st_nlink, count);
}

TEST_P(HardLinkTest, Basic) {
  const std::string old_path = GetPath("a");
  const std::string new_path = GetPath("b");

  // Make a file, fill it with content
  int fd = open(old_path.c_str(), O_RDWR | O_CREAT | O_EXCL, 0644);
  ASSERT_GT(fd, 0);
  std::array<uint8_t, 100> buf;
  std::generate(buf.begin(), buf.end(), rand);
  ASSERT_EQ(write(fd, buf.data(), buf.size()), static_cast<ssize_t>(buf.size()));
  ASSERT_NO_FATAL_FAILURE(CheckFileContents(fd, buf));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(old_path, 1));

  ASSERT_EQ(link(old_path.c_str(), new_path.c_str()), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(old_path, 2));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(new_path, 2));

  // Confirm that both the old link and the new links exist
  int fd2 = open(new_path.c_str(), O_RDONLY, 0644);
  ASSERT_GT(fd2, 0);
  ASSERT_NO_FATAL_FAILURE(CheckFileContents(fd2, buf));
  ASSERT_NO_FATAL_FAILURE(CheckFileContents(fd, buf));

  // Remove the old link
  ASSERT_EQ(close(fd), 0);
  ASSERT_EQ(close(fd2), 0);
  ASSERT_EQ(unlink(old_path.c_str()), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(new_path, 1));

  // Open the link by its new name, and verify that the contents have
  // not been altered by the removal of the old link.
  fd = open(new_path.c_str(), O_RDONLY, 0644);
  ASSERT_GT(fd, 0);
  ASSERT_NO_FATAL_FAILURE(CheckFileContents(fd, buf));

  ASSERT_EQ(close(fd), 0);
  ASSERT_EQ(unlink(new_path.c_str()), 0);
}

TEST_P(HardLinkTest, test_link_count_dirs) {
  ASSERT_EQ(mkdir(GetPath("dira").c_str(), 0755), 0);
  // New directories should have two links:
  // Parent --> newdir
  // newdir ('.') --> newdir
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira"), 2));

  // Adding a file won't change the parent link count...
  int fd = open(GetPath("dira/file").c_str(), O_RDWR | O_CREAT | O_EXCL, 0644);
  ASSERT_GT(fd, 0);
  ASSERT_EQ(close(fd), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira"), 2));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira/file"), 1));

  // But adding a directory WILL change the parent link count.
  ASSERT_EQ(mkdir(GetPath("dira/dirb").c_str(), 0755), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira"), 3));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira/dirb"), 2));

  // Test that adding "depth" increases the dir count as we expect.
  ASSERT_EQ(mkdir(GetPath("dira/dirb/dirc").c_str(), 0755), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira"), 3));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira/dirb"), 3));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira/dirb/dirc"), 2));

  // Demonstrate that unwinding also reduces the link count.
  ASSERT_EQ(unlink(GetPath("dira/dirb/dirc").c_str()), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira"), 3));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira/dirb"), 2));

  ASSERT_EQ(unlink(GetPath("dira/dirb").c_str()), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira"), 2));

  // Test that adding "width" increases the dir count too.
  ASSERT_EQ(mkdir(GetPath("dira/dirb").c_str(), 0755), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira"), 3));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira/dirb"), 2));

  ASSERT_EQ(mkdir(GetPath("dira/dirc").c_str(), 0755), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira"), 4));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira/dirb"), 2));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira/dirc"), 2));

  // Demonstrate that unwinding also reduces the link count.
  ASSERT_EQ(unlink(GetPath("dira/dirc").c_str()), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira"), 3));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira/dirb"), 2));

  ASSERT_EQ(unlink(GetPath("dira/dirb").c_str()), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira"), 2));

  ASSERT_EQ(unlink(GetPath("dira/file").c_str()), 0);
  ASSERT_EQ(unlink(GetPath("dira").c_str()), 0);
}

TEST_P(HardLinkTest, CorrectLinkCountAfterRename) {
  // Check that link count does not change with simple rename
  ASSERT_EQ(mkdir(GetPath("dir").c_str(), 0755), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir"), 2));
  ASSERT_EQ(rename(GetPath("dir").c_str(), GetPath("dir_parent").c_str()), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent"), 2));

  // Set up parent directory with child directories
  ASSERT_EQ(mkdir(GetPath("dir_parent/dir_child_a").c_str(), 0755), 0);
  ASSERT_EQ(mkdir(GetPath("dir_parent/dir_child_b").c_str(), 0755), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent"), 4));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent/dir_child_a"), 2));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent/dir_child_b"), 2));

  // Rename a child directory out of its parent directory
  ASSERT_EQ(rename(GetPath("dir_parent/dir_child_b").c_str(), GetPath("dir_parent_alt").c_str()),
            0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent"), 3));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent/dir_child_a"), 2));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent_alt"), 2));

  // Rename a parent directory into another directory
  ASSERT_EQ(
      rename(GetPath("dir_parent").c_str(), GetPath("dir_parent_alt/dir_semi_parent").c_str()), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent_alt"), 3));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent_alt/dir_semi_parent"), 3));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent_alt/dir_semi_parent/dir_child_a"), 2));

  // Rename a directory on top of an empty directory
  ASSERT_EQ(mkdir(GetPath("dir_child").c_str(), 0755), 0);
  ASSERT_EQ(rename(GetPath("dir_child").c_str(),
                   GetPath("dir_parent_alt/dir_semi_parent/dir_child_a").c_str()),
            0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent_alt"), 3));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent_alt/dir_semi_parent"), 3));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent_alt/dir_semi_parent/dir_child_a"), 2));

  // Rename a directory on top of an empty directory from a non-root directory
  ASSERT_EQ(mkdir(GetPath("dir").c_str(), 0755), 0);
  ASSERT_EQ(mkdir(GetPath("dir/dir_child").c_str(), 0755), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir"), 3));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir/dir_child"), 2));
  ASSERT_EQ(rename(GetPath("dir/dir_child").c_str(),
                   GetPath("dir_parent_alt/dir_semi_parent/dir_child_a").c_str()),
            0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir"), 2));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent_alt"), 3));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent_alt/dir_semi_parent"), 3));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent_alt/dir_semi_parent/dir_child_a"), 2));

  // Rename a file on top of a file from a non-root directory
  ASSERT_EQ(unlink(GetPath("dir_parent_alt/dir_semi_parent/dir_child_a").c_str()), 0);
  int fd = open(GetPath("dir/dir_child").c_str(), O_RDWR | O_CREAT | O_EXCL, 0644);
  ASSERT_GT(fd, 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir"), 2));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir/dir_child"), 1));
  int fd2 = open(GetPath("dir_parent_alt/dir_semi_parent/dir_child_a").c_str(),
                 O_RDWR | O_CREAT | O_EXCL, 0644);
  ASSERT_GT(fd2, 0);
  ASSERT_EQ(rename(GetPath("dir/dir_child").c_str(),
                   GetPath("dir_parent_alt/dir_semi_parent/dir_child_a").c_str()),
            0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir"), 2));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent_alt"), 3));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent_alt/dir_semi_parent"), 2));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent_alt/dir_semi_parent/dir_child_a"), 1));
  ASSERT_EQ(close(fd), 0);
  ASSERT_EQ(close(fd2), 0);

  // Clean up
  ASSERT_EQ(unlink(GetPath("dir_parent_alt/dir_semi_parent/dir_child_a").c_str()), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent_alt"), 3));
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent_alt/dir_semi_parent"), 2));
  ASSERT_EQ(unlink(GetPath("dir_parent_alt/dir_semi_parent").c_str()), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dir_parent_alt"), 2));
  ASSERT_EQ(unlink(GetPath("dir_parent_alt").c_str()), 0);
  ASSERT_EQ(unlink(GetPath("dir").c_str()), 0);
}

TEST_P(HardLinkTest, AcrossDirectories) {
  ASSERT_EQ(mkdir(GetPath("dira").c_str(), 0755), 0);
  // New directories should have two links:
  // Parent --> newdir
  // newdir ('.') --> newdir
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dira"), 2));

  ASSERT_EQ(mkdir(GetPath("dirb").c_str(), 0755), 0);
  ASSERT_NO_FATAL_FAILURE(CheckLinkCount(GetPath("dirb"), 2));

  const std::string old_path = GetPath("dira/a");
  const std::string new_path = GetPath("dirb/b");

  // Make a file, fill it with content
  int fd = open(old_path.c_str(), O_RDWR | O_CREAT | O_EXCL, 0644);
  ASSERT_GT(fd, 0);
  std::array<uint8_t, 100> buf;
  std::generate(buf.begin(), buf.end(), rand);
  ASSERT_EQ(write(fd, buf.data(), buf.size()), static_cast<ssize_t>(buf.size()));
  ASSERT_NO_FATAL_FAILURE(CheckFileContents(fd, buf));

  ASSERT_EQ(link(old_path.c_str(), new_path.c_str()), 0);

  // Confirm that both the old link and the new links exist
  int fd2 = open(new_path.c_str(), O_RDWR, 0644);
  ASSERT_GT(fd2, 0);
  ASSERT_NO_FATAL_FAILURE(CheckFileContents(fd2, buf));
  ASSERT_NO_FATAL_FAILURE(CheckFileContents(fd, buf));

  // Remove the old link
  ASSERT_EQ(close(fd), 0);
  ASSERT_EQ(close(fd2), 0);
  ASSERT_EQ(unlink(old_path.c_str()), 0);

  // Open the link by its new name
  fd = open(new_path.c_str(), O_RDWR, 0644);
  ASSERT_GT(fd, 0);
  ASSERT_NO_FATAL_FAILURE(CheckFileContents(fd, buf));

  ASSERT_EQ(close(fd), 0);
  ASSERT_EQ(unlink(new_path.c_str()), 0);
  ASSERT_EQ(unlink(GetPath("dira").c_str()), 0);
  ASSERT_EQ(unlink(GetPath("dirb").c_str()), 0);
}

TEST_P(HardLinkTest, Errors) {
  const std::string dir_path = GetPath("dir");
  const std::string old_path = GetPath("a");
  const std::string new_path = GetPath("b");
  const std::string new_path_dir = GetPath("b/");

  // We should not be able to create hard links to directories
  ASSERT_EQ(mkdir(dir_path.c_str(), 0755), 0);
  ASSERT_EQ(link(dir_path.c_str(), new_path.c_str()), -1);
  ASSERT_EQ(unlink(dir_path.c_str()), 0);

  // We should not be able to create hard links to non-existent files
  ASSERT_EQ(link(old_path.c_str(), new_path.c_str()), -1);
  ASSERT_EQ(errno, ENOENT);

  int fd = open(old_path.c_str(), O_RDWR | O_CREAT | O_EXCL, 0644);
  ASSERT_GT(fd, 0);
  ASSERT_EQ(close(fd), 0);

  // We should not be able to link to or from . or ..
  ASSERT_EQ(link(old_path.c_str(), GetPath(".").c_str()), -1);
  ASSERT_EQ(link(old_path.c_str(), GetPath("..").c_str()), -1);
  ASSERT_EQ(link(GetPath(".").c_str(), new_path.c_str()), -1);
  ASSERT_EQ(link(GetPath("..").c_str(), new_path.c_str()), -1);

  // We should not be able to link a file to itself
  ASSERT_EQ(link(old_path.c_str(), old_path.c_str()), -1);
  ASSERT_EQ(errno, EEXIST);

  // We should not be able to link a file over an existing file
  fd = open(new_path.c_str(), O_RDWR | O_CREAT | O_EXCL, 0644);
  ASSERT_GT(fd, 0);
  ASSERT_EQ(close(fd), 0);
  ASSERT_EQ(link(old_path.c_str(), new_path.c_str()), -1);
  ASSERT_EQ(errno, EEXIST);
  ASSERT_EQ(unlink(new_path.c_str()), 0);

  // We should not be able to link a file over an existing directory
  ASSERT_EQ(mkdir(new_path.c_str(), 0755), 0);
  ASSERT_EQ(link(old_path.c_str(), new_path.c_str()), -1);
  ASSERT_EQ(errno, EEXIST);
  ASSERT_EQ(unlink(new_path.c_str()), 0);

  // We should not be able to link a file to a path that implies it must be a directory
  ASSERT_EQ(link(old_path.c_str(), new_path_dir.c_str()), -1);

  // After linking, we shouldn't be able to link again
  ASSERT_EQ(link(old_path.c_str(), new_path.c_str()), 0);
  ASSERT_EQ(link(old_path.c_str(), new_path.c_str()), -1);
  ASSERT_EQ(errno, EEXIST);
  // In either order
  ASSERT_EQ(link(new_path.c_str(), old_path.c_str()), -1);
  ASSERT_EQ(errno, EEXIST);

  ASSERT_EQ(unlink(new_path.c_str()), 0);
  ASSERT_EQ(unlink(old_path.c_str()), 0);
}

TEST_P(HardLinkTest, UnlinkRace) {
  const std::string file = GetPath("a");
  const char* filename = file.c_str();

  std::random_device random;
  std::uniform_int_distribution distribution(0, 1000);

  for (int i = 0; i < 100; ++i) {
    {
      fbl::unique_fd fd(open(filename, O_RDWR | O_CREAT | O_EXCL, 0644));
      ASSERT_TRUE(fd) << strerror(errno);
      EXPECT_EQ(write(fd.get(), "hello", 5), 5);
    }

    std::thread thread([&] {
      const std::string file2 = GetPath("b");
      const char* filename2 = file2.c_str();
      if (link(filename, filename2) == 0) {
        // The link succeeded
        fbl::unique_fd fd(open(filename2, O_RDONLY));
        ASSERT_TRUE(fd);
        char buf[5];
        EXPECT_EQ(read(fd.get(), buf, 5), 5);
        EXPECT_EQ(memcmp(buf, "hello", 5), 0);
        EXPECT_EQ(unlink(filename2), 0);
      } else {
        ASSERT_EQ(errno, ENOENT);
      }
    });
    int time = distribution(random);
    usleep(time);
    EXPECT_EQ(unlink(filename), 0) << "errno: " << errno;
    thread.join();
  }
}

TEST_P(HardLinkTest, RenameSourceAwayRace) {
  const std::string dir_src = GetPath("dir_src");
  const std::string dir_dst = GetPath("dir_dst");
  const std::string dir_other = GetPath("dir_other");
  ASSERT_EQ(mkdir(dir_src.c_str(), 0755), 0);
  ASSERT_EQ(mkdir(dir_dst.c_str(), 0755), 0);
  ASSERT_EQ(mkdir(dir_other.c_str(), 0755), 0);

  const std::string src_path = GetPath("dir_src/a");
  const std::string link_path = GetPath("dir_dst/b");
  const std::string moved_path = GetPath("dir_other/c");

  std::random_device random;
  std::uniform_int_distribution distribution(-50, 50);

  {
    auto link_src_client = OpenDirectoryClient(dir_src);
    ASSERT_TRUE(link_src_client.is_ok()) << link_src_client.status_string();
    auto rename_src_client = OpenDirectoryClient(dir_src);
    ASSERT_TRUE(rename_src_client.is_ok()) << rename_src_client.status_string();
    auto dst_client = OpenDirectoryClient(dir_dst);
    ASSERT_TRUE(dst_client.is_ok()) << dst_client.status_string();
    auto other_client = OpenDirectoryClient(dir_other);
    ASSERT_TRUE(other_client.is_ok()) << other_client.status_string();

    for (int i = 0; i < 100; ++i) {
      ino_t src_ino = 0;
      {
        fbl::unique_fd fd(open(src_path.c_str(), O_RDWR | O_CREAT | O_EXCL, 0644));
        ASSERT_TRUE(fd) << strerror(errno);
        ASSERT_EQ(write(fd.get(), "hello", 5), 5);
        struct stat st;
        ASSERT_EQ(fstat(fd.get(), &st), 0);
        src_ino = st.st_ino;
      }

      auto link_token = GetDirectoryToken(*dst_client);
      ASSERT_TRUE(link_token.is_ok()) << link_token.status_string();
      auto rename_token = GetDirectoryToken(*other_client);
      ASSERT_TRUE(rename_token.is_ok()) << rename_token.status_string();

      const int jitter_us = distribution(random);
      std::latch start_latch(2);
      zx_status_t link_fidl_status = ZX_ERR_INTERNAL;
      zx_status_t link_status = ZX_ERR_INTERNAL;
      std::thread thread([&] {
        start_latch.arrive_and_wait();
        if (jitter_us > 0) {
          usleep(jitter_us);
        }
        auto result = (*link_src_client)
                          ->Link(fidl::StringView("a"), zx::handle(link_token->release()),
                                 fidl::StringView("b"));
        link_fidl_status = result.status();
        if (result.ok()) {
          link_status = result->s;
        }
      });

      start_latch.arrive_and_wait();
      if (jitter_us < 0) {
        usleep(-jitter_us);
      }
      auto rename_result =
          (*rename_src_client)
              ->Rename(fidl::StringView("a"), std::move(*rename_token), fidl::StringView("c"));
      thread.join();

      ASSERT_EQ(rename_result.status(), ZX_OK) << rename_result.status_string();
      ASSERT_TRUE(rename_result->is_ok()) << zx_status_get_string(rename_result->error_value());
      ASSERT_EQ(link_fidl_status, ZX_OK) << zx_status_get_string(link_fidl_status);

      struct stat st;
      EXPECT_EQ(stat(src_path.c_str(), &st), -1);
      EXPECT_EQ(errno, ENOENT);

      struct stat moved_st;
      ASSERT_EQ(stat(moved_path.c_str(), &moved_st), 0) << strerror(errno);
      EXPECT_EQ(moved_st.st_ino, src_ino);
      {
        fbl::unique_fd fd(open(moved_path.c_str(), O_RDONLY));
        ASSERT_TRUE(fd) << strerror(errno);
        char buf[5];
        EXPECT_EQ(read(fd.get(), buf, 5), 5);
        EXPECT_EQ(memcmp(buf, "hello", 5), 0);
      }

      if (link_status == ZX_OK) {
        struct stat link_st;
        ASSERT_EQ(stat(link_path.c_str(), &link_st), 0) << strerror(errno);
        EXPECT_EQ(link_st.st_ino, src_ino);
        EXPECT_EQ(link_st.st_nlink, 2u);
        EXPECT_EQ(moved_st.st_nlink, 2u);
        {
          fbl::unique_fd fd(open(link_path.c_str(), O_RDONLY));
          ASSERT_TRUE(fd) << strerror(errno);
          char buf[5];
          EXPECT_EQ(read(fd.get(), buf, 5), 5);
          EXPECT_EQ(memcmp(buf, "hello", 5), 0);
        }
        ASSERT_EQ(unlink(link_path.c_str()), 0) << strerror(errno);
      } else {
        EXPECT_EQ(link_status, ZX_ERR_NOT_FOUND) << zx_status_get_string(link_status);
        EXPECT_EQ(stat(link_path.c_str(), &st), -1);
        EXPECT_EQ(errno, ENOENT);
        EXPECT_EQ(moved_st.st_nlink, 1u);
      }
      ASSERT_EQ(unlink(moved_path.c_str()), 0) << strerror(errno);
    }
  }

  ASSERT_EQ(rmdir(dir_src.c_str()), 0);
  ASSERT_EQ(rmdir(dir_dst.c_str()), 0);
  ASSERT_EQ(rmdir(dir_other.c_str()), 0);
}

TEST_P(HardLinkTest, RenameReplaceSourceRace) {
  const std::string dir_src = GetPath("dir_src");
  const std::string dir_dst = GetPath("dir_dst");
  const std::string dir_other = GetPath("dir_other");
  ASSERT_EQ(mkdir(dir_src.c_str(), 0755), 0);
  ASSERT_EQ(mkdir(dir_dst.c_str(), 0755), 0);
  ASSERT_EQ(mkdir(dir_other.c_str(), 0755), 0);

  const std::string src_path = GetPath("dir_src/a");
  const std::string link_path = GetPath("dir_dst/b");
  const std::string replacement_path = GetPath("dir_other/x");

  std::random_device random;
  std::uniform_int_distribution distribution(-50, 50);

  {
    auto link_src_client = OpenDirectoryClient(dir_src);
    ASSERT_TRUE(link_src_client.is_ok()) << link_src_client.status_string();
    auto dst_client = OpenDirectoryClient(dir_dst);
    ASSERT_TRUE(dst_client.is_ok()) << dst_client.status_string();
    auto other_client = OpenDirectoryClient(dir_other);
    ASSERT_TRUE(other_client.is_ok()) << other_client.status_string();

    for (int i = 0; i < 100; ++i) {
      ino_t ino_a = 0;
      {
        fbl::unique_fd fd(open(src_path.c_str(), O_RDWR | O_CREAT | O_EXCL, 0644));
        ASSERT_TRUE(fd) << strerror(errno);
        ASSERT_EQ(write(fd.get(), "hello", 5), 5);
        struct stat st;
        ASSERT_EQ(fstat(fd.get(), &st), 0);
        ino_a = st.st_ino;
      }
      ino_t ino_x = 0;
      {
        fbl::unique_fd fd(open(replacement_path.c_str(), O_RDWR | O_CREAT | O_EXCL, 0644));
        ASSERT_TRUE(fd) << strerror(errno);
        ASSERT_EQ(write(fd.get(), "world", 5), 5);
        struct stat st;
        ASSERT_EQ(fstat(fd.get(), &st), 0);
        ino_x = st.st_ino;
      }
      ASSERT_NE(ino_a, ino_x);

      auto link_token = GetDirectoryToken(*dst_client);
      ASSERT_TRUE(link_token.is_ok()) << link_token.status_string();
      auto rename_token = GetDirectoryToken(*link_src_client);
      ASSERT_TRUE(rename_token.is_ok()) << rename_token.status_string();

      const int jitter_us = distribution(random);
      std::latch start_latch(2);
      zx_status_t link_fidl_status = ZX_ERR_INTERNAL;
      zx_status_t link_status = ZX_ERR_INTERNAL;
      std::thread thread([&] {
        start_latch.arrive_and_wait();
        if (jitter_us > 0) {
          usleep(jitter_us);
        }
        auto result = (*link_src_client)
                          ->Link(fidl::StringView("a"), zx::handle(link_token->release()),
                                 fidl::StringView("b"));
        link_fidl_status = result.status();
        if (result.ok()) {
          link_status = result->s;
        }
      });

      start_latch.arrive_and_wait();
      if (jitter_us < 0) {
        usleep(-jitter_us);
      }
      auto rename_result =
          (*other_client)
              ->Rename(fidl::StringView("x"), std::move(*rename_token), fidl::StringView("a"));
      thread.join();

      ASSERT_EQ(rename_result.status(), ZX_OK) << rename_result.status_string();
      ASSERT_TRUE(rename_result->is_ok()) << zx_status_get_string(rename_result->error_value());
      ASSERT_EQ(link_fidl_status, ZX_OK) << zx_status_get_string(link_fidl_status);

      // Since `src_path` exists both before and after the atomic rename, `Link` must succeed in
      // either serialization order and refer to either the old or replacement file consistently.
      ASSERT_EQ(link_status, ZX_OK) << "Link failed with " << zx_status_get_string(link_status);

      struct stat st;
      EXPECT_EQ(stat(replacement_path.c_str(), &st), -1);
      EXPECT_EQ(errno, ENOENT);

      struct stat src_st;
      ASSERT_EQ(stat(src_path.c_str(), &src_st), 0) << strerror(errno);
      EXPECT_EQ(src_st.st_ino, ino_x);
      {
        fbl::unique_fd fd(open(src_path.c_str(), O_RDONLY));
        ASSERT_TRUE(fd) << strerror(errno);
        char buf[5];
        EXPECT_EQ(read(fd.get(), buf, 5), 5);
        EXPECT_EQ(memcmp(buf, "world", 5), 0);
      }

      struct stat link_st;
      ASSERT_EQ(stat(link_path.c_str(), &link_st), 0) << strerror(errno);
      {
        fbl::unique_fd fd(open(link_path.c_str(), O_RDONLY));
        ASSERT_TRUE(fd) << strerror(errno);
        char buf[5];
        ASSERT_EQ(read(fd.get(), buf, 5), 5);
        if (link_st.st_ino == ino_a) {
          // Link occurred before rename.
          EXPECT_EQ(memcmp(buf, "hello", 5), 0);
          EXPECT_EQ(link_st.st_nlink, 1u);
          EXPECT_EQ(src_st.st_nlink, 1u);
        } else if (link_st.st_ino == ino_x) {
          // Link occurred after rename.
          EXPECT_EQ(memcmp(buf, "world", 5), 0);
          EXPECT_EQ(link_st.st_nlink, 2u);
          EXPECT_EQ(src_st.st_nlink, 2u);
        } else {
          ADD_FAILURE() << "Unexpected inode " << link_st.st_ino << " (expected " << ino_a << " or "
                        << ino_x << ")";
        }
      }

      ASSERT_EQ(unlink(link_path.c_str()), 0) << strerror(errno);
      ASSERT_EQ(unlink(src_path.c_str()), 0) << strerror(errno);
    }
  }

  ASSERT_EQ(rmdir(dir_src.c_str()), 0);
  ASSERT_EQ(rmdir(dir_dst.c_str()), 0);
  ASSERT_EQ(rmdir(dir_other.c_str()), 0);
}

using HardLinkUnsupportedTest = FilesystemTest;

TEST_P(HardLinkUnsupportedTest, LinkReturnsError) {
  const std::string path = GetPath("a");
  const std::string newpath = GetPath("b");

  fbl::unique_fd fd(open(path.c_str(), O_RDWR | O_CREAT, 0644));
  ASSERT_TRUE(fd) << strerror(errno);

  ASSERT_NE(link(path.c_str(), newpath.c_str()), 0);
  ASSERT_EQ(errno, ENOTSUP) << strerror(errno);
}

INSTANTIATE_TEST_SUITE_P(
    /*no prefix*/, HardLinkTest,
    testing::ValuesIn(MapAndFilterAllTestFilesystems(
        [](const TestFilesystemOptions& options) -> std::optional<TestFilesystemOptions> {
          if (options.filesystem->GetTraits().supports_hard_links) {
            return options;
          } else {
            return std::nullopt;
          }
        })),
    testing::PrintToStringParamName());

GTEST_ALLOW_UNINSTANTIATED_PARAMETERIZED_TEST(HardLinkTest);

INSTANTIATE_TEST_SUITE_P(
    /*no prefix*/, HardLinkUnsupportedTest,
    testing::ValuesIn(MapAndFilterAllTestFilesystems(
        [](const TestFilesystemOptions& options) -> std::optional<TestFilesystemOptions> {
          if (options.filesystem->GetTraits().supports_hard_links) {
            return std::nullopt;
          } else {
            return options;
          }
        })),
    testing::PrintToStringParamName());

GTEST_ALLOW_UNINSTANTIATED_PARAMETERIZED_TEST(HardLinkUnsupportedTest);

}  // namespace
}  // namespace fs_test
