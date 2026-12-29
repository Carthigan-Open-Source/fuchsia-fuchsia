// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.io/cpp/common_types.h>
#include <fidl/fuchsia.io/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async-testing/test_loop.h>
#include <lib/fidl/cpp/wire/channel.h>
#include <lib/fit/function.h>
#include <lib/zx/event.h>
#include <lib/zx/result.h>
#include <lib/zx/time.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <cstddef>
#include <mutex>
#include <string_view>
#include <utility>

#include <fbl/ref_ptr.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/storage/lib/vfs/cpp/fuchsia_vfs.h"
#include "src/storage/lib/vfs/cpp/managed_vfs.h"
#include "src/storage/lib/vfs/cpp/pseudo_dir.h"
#include "src/storage/lib/vfs/cpp/remote_dir.h"
#include "src/storage/lib/vfs/cpp/synchronous_vfs.h"
#include "src/storage/lib/vfs/cpp/vfs_types.h"
#include "src/storage/lib/vfs/cpp/vnode.h"

namespace {

using ::testing::_;

// Simple vnode implementation that provides a way to query whether the vfs pointer is set.
class TestNode : public fs::Vnode {
 public:
  // Vnode implementation:
  fuchsia_io::NodeProtocolKinds GetProtocols() const override {
    return fuchsia_io::NodeProtocolKinds::kFile;
  }

 private:
  friend fbl::internal::MakeRefCountedHelper<TestNode>;
  friend fbl::RefPtr<TestNode>;

  ~TestNode() override = default;
};

// A mock file designed to trigger specific failure paths in `Vfs::Open` and `Vfs::DeprecatedOpen`
// to verify that the vnode is correctly closed upon failure (e.g. failing rights validation by
// rejecting `kExecute` rights).
class MockFile : public fs::Vnode {
 public:
  MockFile() = default;

  fuchsia_io::NodeProtocolKinds GetProtocols() const override {
    return fuchsia_io::NodeProtocolKinds::kFile;
  }

  bool ValidateRights(fuchsia_io::Rights rights) const override {
    if (rights & fuchsia_io::Rights::kExecute) {
      return false;
    }
    return true;
  }

  zx_status_t CloseNode() override {
    closed_ = true;
    return ZX_OK;
  }

  zx_status_t OnZeroOpenCount() override {
    zero_open_count_calls_++;
    return ZX_OK;
  }

  bool closed() const { return closed_; }
  size_t zero_open_count_calls() const { return zero_open_count_calls_; }
  size_t GetOpenCount() const {
    std::lock_guard lock(mutex_);
    return open_count();
  }

 private:
  friend fbl::internal::MakeRefCountedHelper<MockFile>;
  friend fbl::RefPtr<MockFile>;

  ~MockFile() override = default;

  bool closed_ = false;
  size_t zero_open_count_calls_ = 0;
};

class MockDirectory : public fs::Vnode {
 public:
  MockDirectory(fbl::RefPtr<MockFile> child) : child_(std::move(child)) {}

  fuchsia_io::NodeProtocolKinds GetProtocols() const override {
    return fuchsia_io::NodeProtocolKinds::kDirectory;
  }

  zx_status_t Lookup(std::string_view name, fbl::RefPtr<fs::Vnode>* out) override {
    if (created_) {
      *out = child_;
      return ZX_OK;
    }
    return ZX_ERR_NOT_FOUND;
  }

  zx::result<fbl::RefPtr<fs::Vnode>> Create(std::string_view name, fs::CreationType type) override {
    if (created_) {
      return zx::error(ZX_ERR_ALREADY_EXISTS);
    }
    fbl::RefPtr<fs::Vnode> redirect;
    zx_status_t status = child_->Open(&redirect);
    if (status != ZX_OK) {
      return zx::error(status);
    }
    created_ = true;
    return zx::ok(child_);
  }

 private:
  friend fbl::internal::MakeRefCountedHelper<MockDirectory>;
  friend fbl::RefPtr<MockDirectory>;

  ~MockDirectory() override = default;

  fbl::RefPtr<MockFile> child_;
  bool created_ = false;
};

}  // namespace

// ManagedVfs always sets the dispatcher in its constructor, and trying to change it using
// Vfs::SetDispatcher should fail.
TEST(ManagedVfs, CantSetDispatcher) {
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  fs::ManagedVfs vfs(loop.dispatcher());
  ASSERT_DEATH(vfs.SetDispatcher(loop.dispatcher()), _);
}

TEST(SynchronousVfs, CanOnlySetDispatcherOnce) {
  fs::SynchronousVfs vfs;
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  vfs.SetDispatcher(loop.dispatcher());

  ASSERT_DEATH(vfs.SetDispatcher(loop.dispatcher()), _);
}

static void CheckClosesConnection(fs::FuchsiaVfs* vfs, async::TestLoop* loop) {
  zx::result a = fidl::CreateEndpoints<fuchsia_io::Directory>();
  zx::result b = fidl::CreateEndpoints<fuchsia_io::Directory>();
  ASSERT_EQ(a.status_value(), ZX_OK);
  ASSERT_EQ(b.status_value(), ZX_OK);

  auto dir_a = fbl::MakeRefCounted<fs::PseudoDir>();
  auto dir_b = fbl::MakeRefCounted<fs::PseudoDir>();
  ASSERT_EQ(vfs->ServeDirectory(dir_a, std::move(a->server)), ZX_OK);
  ASSERT_EQ(vfs->ServeDirectory(dir_b, std::move(b->server)), ZX_OK);
  bool callback_called = false;
  vfs->CloseAllConnectionsForVnode(*dir_a, [&callback_called]() { callback_called = true; });
  loop->RunUntilIdle();
  zx_signals_t signals;
  ASSERT_EQ(a->client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), &signals),
            ZX_OK);
  ASSERT_TRUE(signals & ZX_CHANNEL_PEER_CLOSED);
  ASSERT_EQ(ZX_ERR_TIMED_OUT,
            b->client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time(0), &signals));
  ASSERT_TRUE(callback_called);
}

TEST(ManagedVfs, CloseAllConnections) {
  async::TestLoop loop;
  fs::ManagedVfs vfs(loop.dispatcher());
  CheckClosesConnection(&vfs, &loop);
  loop.RunUntilIdle();
}

TEST(SynchronousVfs, CloseAllConnections) {
  async::TestLoop loop;
  fs::SynchronousVfs vfs(loop.dispatcher());
  CheckClosesConnection(&vfs, &loop);
  loop.RunUntilIdle();
}

TEST(ManagedVfs, CloseAllConnectionsForVnodeWithoutAnyConnections) {
  async::TestLoop loop;
  fs::ManagedVfs vfs(loop.dispatcher());
  auto dir = fbl::MakeRefCounted<fs::PseudoDir>();
  bool closed = false;
  vfs.CloseAllConnectionsForVnode(*dir, [&closed]() { closed = true; });
  loop.RunUntilIdle();
  ASSERT_TRUE(closed);
}

TEST(SynchronousVfs, CloseAllConnectionsForVnodeWithoutAnyConnections) {
  async::TestLoop loop;
  fs::SynchronousVfs vfs(loop.dispatcher());
  auto dir = fbl::MakeRefCounted<fs::PseudoDir>();
  bool closed = false;
  vfs.CloseAllConnectionsForVnode(*dir, [&closed]() { closed = true; });
  loop.RunUntilIdle();
  ASSERT_TRUE(closed);
}

TEST(VfsTest, FileClosedIfOpenFailed) {
  async::TestLoop loop;
  fs::SynchronousVfs vfs(loop.dispatcher());

  auto file = fbl::MakeRefCounted<MockFile>();
  auto dir = fbl::MakeRefCounted<MockDirectory>(file);

  fuchsia_io::Flags flags = fuchsia_io::Flags::kFlagMaybeCreate | fuchsia_io::Flags::kProtocolFile |
                            fuchsia_io::Flags::kPermExecute;

  // This call will internally:
  // 1. Traverse `dir`.
  // 2. Call `CreateOrLookup`, which calls `dir->Create()` to create and open `file`.
  // 3. Fail validation because we requested execute rights on a non-executable `MockFile`.
  auto open_result = vfs.Open(dir, "new_file", flags, nullptr, fuchsia_io::Rights::kExecute);

  ASSERT_TRUE(open_result.is_error());
  ASSERT_EQ(open_result.error_value(), ZX_ERR_ACCESS_DENIED);

  // Verify that the created file was closed because Open failed validation.
  EXPECT_TRUE(file->closed());
}

TEST(VfsTest, CreateAsNodeReferenceDoesNotTriggerZeroOpenCount) {
  async::TestLoop loop;
  fs::SynchronousVfs vfs(loop.dispatcher());

  auto file = fbl::MakeRefCounted<MockFile>();
  auto dir = fbl::MakeRefCounted<MockDirectory>(file);

  constexpr fuchsia_io::Flags kFlags = fuchsia_io::Flags::kFlagMaybeCreate |
                                       fuchsia_io::Flags::kProtocolFile |
                                       fuchsia_io::Flags::kProtocolNode;
  {
    auto open_result = vfs.Open(dir, "new_file", kFlags, nullptr, fuchsia_io::Rights{});
    ASSERT_TRUE(open_result.is_ok()) << open_result.status_string();
    EXPECT_EQ(open_result->protocol(), fs::VnodeProtocol::kNode);
    // Create()'s regular open is closed after acquiring the node reference, so open_count() must
    // stay non-zero and OnZeroOpenCount() must not fire during creation.
    EXPECT_TRUE(file->closed());
    EXPECT_EQ(file->GetOpenCount(), 1u);
    EXPECT_EQ(file->zero_open_count_calls(), 0u);
  }
  // Destroying OpenResult balances the node reference via CloseNodeReference(), dropping
  // open_count() to zero and firing OnZeroOpenCount() once.
  EXPECT_EQ(file->GetOpenCount(), 0u);
  EXPECT_EQ(file->zero_open_count_calls(), 1u);
}

TEST(VfsTest, FailedConcurrentOpenRollbackTriggersZeroOpenCount) {
  class RollbackTestVnode : public fs::Vnode {
   public:
    fuchsia_io::NodeProtocolKinds GetProtocols() const override {
      return fuchsia_io::NodeProtocolKinds::kFile;
    }

    size_t zero_open_count_calls() const { return zero_open_count_calls_; }
    size_t GetOpenCount() const {
      std::lock_guard lock(mutex_);
      return open_count();
    }

    void set_on_open_node(fit::function<zx_status_t()> cb) { on_open_node_ = std::move(cb); }

   private:
    zx_status_t OpenNode(fbl::RefPtr<Vnode>* out_redirect) override {
      return on_open_node_ ? on_open_node_() : ZX_OK;
    }
    zx_status_t OnZeroOpenCount() override {
      zero_open_count_calls_++;
      return ZX_OK;
    }

    fit::function<zx_status_t()> on_open_node_;
    size_t zero_open_count_calls_ = 0;
  };

  auto vnode = fbl::MakeRefCounted<RollbackTestVnode>();
  vnode->OpenNodeReference();
  EXPECT_EQ(vnode->GetOpenCount(), 1u);

  // Simulate another connection closing while a concurrent Open()'s OpenNode() is executing
  // (dropping open_count_ from 2 to 1 and skipping OnZeroOpenCount()), followed by OpenNode()
  // failing and rolling open_count_ back to 0.
  vnode->set_on_open_node([&]() {
    EXPECT_EQ(vnode->GetOpenCount(), 2u);
    EXPECT_EQ(vnode->CloseNodeReference(), ZX_OK);
    EXPECT_EQ(vnode->GetOpenCount(), 1u);
    EXPECT_EQ(vnode->zero_open_count_calls(), 0u);
    return ZX_ERR_IO;
  });

  fbl::RefPtr<fs::Vnode> redirect;
  EXPECT_EQ(vnode->Open(&redirect), ZX_ERR_IO);
  EXPECT_EQ(vnode->GetOpenCount(), 0u);
  EXPECT_EQ(vnode->zero_open_count_calls(), 1u);
}

TEST(VfsTest, TruncateIgnoredOnCreation) {
  async::TestLoop loop;
  fs::SynchronousVfs vfs(loop.dispatcher());

  auto file = fbl::MakeRefCounted<MockFile>();
  auto dir = fbl::MakeRefCounted<MockDirectory>(file);

  fuchsia_io::Flags flags = fuchsia_io::Flags::kFlagMaybeCreate | fuchsia_io::Flags::kProtocolFile |
                            fuchsia_io::Flags::kFileTruncate;

  auto open_result = vfs.Open(dir, "new_file", flags, nullptr, fuchsia_io::Rights::kReadBytes);

  // We expect the open to succeed because the file is being newly created and the truncate flag is
  // ignored. If it had attempted to truncate, the open would have failed with ZX_ERR_NOT_SUPPORTED
  // because MockFile does not support truncate.
  ASSERT_TRUE(open_result.is_ok());
}

TEST(VfsTest, TruncateCalledOnExisting) {
  async::TestLoop loop;
  fs::SynchronousVfs vfs(loop.dispatcher());

  auto file = fbl::MakeRefCounted<MockFile>();
  auto dir = fbl::MakeRefCounted<MockDirectory>(file);

  fuchsia_io::Flags create_flags =
      fuchsia_io::Flags::kFlagMaybeCreate | fuchsia_io::Flags::kProtocolFile;
  auto create_result =
      vfs.Open(dir, "existing_file", create_flags, nullptr, fuchsia_io::Rights::kReadBytes);
  ASSERT_TRUE(create_result.is_ok());

  fuchsia_io::Flags truncate_flags =
      fuchsia_io::Flags::kProtocolFile | fuchsia_io::Flags::kFileTruncate;
  auto open_result =
      vfs.Open(dir, "existing_file", truncate_flags, nullptr, fuchsia_io::Rights::kReadBytes);

  // We expect the open to fail with ZX_ERR_NOT_SUPPORTED because the file already exists and the
  // VFS attempts to call Truncate on the node. Since MockFile does not support truncation, the
  // Truncate call returns ZX_ERR_NOT_SUPPORTED.
  ASSERT_TRUE(open_result.is_error());
  ASSERT_EQ(open_result.error_value(), ZX_ERR_NOT_SUPPORTED);
}

#if FUCHSIA_API_LEVEL_LESS_THAN(32) || FUCHSIA_API_LEVEL_AT_LEAST(PLATFORM)
TEST(VfsTest, DeprecatedTruncateNotCalledOnCreation) {
  async::TestLoop loop;
  fs::SynchronousVfs vfs(loop.dispatcher());

  auto file = fbl::MakeRefCounted<MockFile>();
  auto dir = fbl::MakeRefCounted<MockDirectory>(file);

  fs::DeprecatedOptions options;
  options.flags = fuchsia_io::OpenFlags::kCreate | fuchsia_io::OpenFlags::kTruncate;

  auto open_result = vfs.DeprecatedOpen(dir, "new_file", options, fuchsia_io::Rights::kReadBytes);

  // We expect the open to succeed because the file is being newly created and the truncate flag is
  // ignored. If it had attempted to truncate, the open would have failed with ZX_ERR_NOT_SUPPORTED
  // because MockFile does not support truncate.
  ASSERT_TRUE(open_result.is_ok());
}

TEST(VfsTest, DeprecatedTruncateCalledOnExisting) {
  async::TestLoop loop;
  fs::SynchronousVfs vfs(loop.dispatcher());

  auto file = fbl::MakeRefCounted<MockFile>();
  auto dir = fbl::MakeRefCounted<MockDirectory>(file);

  fs::DeprecatedOptions create_options;
  create_options.flags = fuchsia_io::OpenFlags::kCreate;
  auto create_result =
      vfs.DeprecatedOpen(dir, "existing_file", create_options, fuchsia_io::Rights::kReadBytes);
  ASSERT_TRUE(create_result.is_ok());

  fs::DeprecatedOptions truncate_options;
  truncate_options.flags = fuchsia_io::OpenFlags::kTruncate;
  auto open_result =
      vfs.DeprecatedOpen(dir, "existing_file", truncate_options, fuchsia_io::Rights::kReadBytes);

  // We expect the open to fail with ZX_ERR_NOT_SUPPORTED because the file already exists and the
  // VFS attempts to call Truncate on the node. Since MockFile does not support truncation, the
  // Truncate call returns ZX_ERR_NOT_SUPPORTED.
  ASSERT_TRUE(open_result.is_error());
  ASSERT_EQ(open_result.error(), ZX_ERR_NOT_SUPPORTED);
}
#endif

namespace {

TEST(VfsTest, IsValidNameRejectsEmbeddedNul) {
  EXPECT_FALSE(fs::IsValidName(std::string_view("\0", 1)));
  EXPECT_FALSE(fs::IsValidName(std::string_view("a\0b", 3)));
  EXPECT_FALSE(fs::IsValidName(std::string_view("a\0", 2)));
  EXPECT_FALSE(fs::IsValidName(std::string_view("\0a", 2)));
  EXPECT_TRUE(fs::IsValidName("abc"));
}

TEST(VfsTest, OpenRejectsEmbeddedNul) {
  async::TestLoop loop;
  fs::SynchronousVfs vfs(loop.dispatcher());

  auto root = fbl::MakeRefCounted<fs::PseudoDir>();
  auto subdir = fbl::MakeRefCounted<fs::PseudoDir>();
  ASSERT_EQ(root->AddEntry("subdir", subdir), ZX_OK);

  zx::result remote_endpoints = fidl::CreateEndpoints<fuchsia_io::Directory>();
  ASSERT_EQ(remote_endpoints.status_value(), ZX_OK);
  auto remote = fbl::MakeRefCounted<fs::RemoteDir>(std::move(remote_endpoints->client));
  ASSERT_EQ(root->AddEntry("remote", remote), ZX_OK);

  constexpr std::string_view kBadPaths[] = {
      {"\0", 1}, {"a\0b", 3}, {"subdir/a\0b", 10}, {"nonexistent/a\0b", 15}, {"remote/a\0b", 10},
  };
  for (std::string_view path : kBadPaths) {
    auto result = vfs.Open(root, path, fuchsia_io::Flags{}, nullptr, fuchsia_io::Rights::kTraverse);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.error_value(), ZX_ERR_INVALID_ARGS);
  }
#if FUCHSIA_API_LEVEL_LESS_THAN(32) || FUCHSIA_API_LEVEL_AT_LEAST(PLATFORM)
  for (std::string_view path : kBadPaths) {
    auto result =
        vfs.DeprecatedOpen(root, path, fs::DeprecatedOptions{}, fuchsia_io::Rights::kTraverse);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.error(), ZX_ERR_INVALID_ARGS);
  }
#endif
}

TEST(VfsTest, RenameAndLinkRejectEmbeddedNul) {
  async::TestLoop loop;
  fs::SynchronousVfs vfs(loop.dispatcher());

  auto dir = fbl::MakeRefCounted<fs::PseudoDir>();
  zx::event ios_token;
  auto get_token = [&] {
    zx::event token;
    EXPECT_EQ(vfs.VnodeToToken(dir, &ios_token, &token), ZX_OK);
    return token;
  };

  constexpr std::string_view kBadNames[] = {
      {"\0", 1},
      {"a\0b", 3},
      {"a\0b/", 4},
  };
  for (std::string_view bad_name : kBadNames) {
    EXPECT_EQ(vfs.Rename(get_token(), dir, bad_name, "dest", fuchsia_io::kRwStarDir),
              ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(vfs.Rename(get_token(), dir, "src", bad_name, fuchsia_io::kRwStarDir),
              ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(vfs.Link(get_token(), dir, bad_name, "dest"), ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(vfs.Link(get_token(), dir, "src", bad_name), ZX_ERR_INVALID_ARGS);
  }

  vfs.TokenDiscard(std::move(ios_token));
}

TEST(VfsTest, RenameAndLinkRejectDotAndDotDot) {
  async::TestLoop loop;
  fs::SynchronousVfs vfs(loop.dispatcher());

  auto dir = fbl::MakeRefCounted<fs::PseudoDir>();
  zx::event ios_token;
  auto get_token = [&] {
    zx::event token;
    EXPECT_EQ(vfs.VnodeToToken(dir, &ios_token, &token), ZX_OK);
    return token;
  };

  for (std::string_view bad_name : {".", ".."}) {
    EXPECT_EQ(vfs.Rename(get_token(), dir, bad_name, "dest", fuchsia_io::kRwStarDir),
              ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(vfs.Rename(get_token(), dir, "src", bad_name, fuchsia_io::kRwStarDir),
              ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(vfs.Link(get_token(), dir, bad_name, "dest"), ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(vfs.Link(get_token(), dir, "src", bad_name), ZX_ERR_INVALID_ARGS);
  }
  for (std::string_view bad_dir_name : {"./", "../"}) {
    EXPECT_EQ(vfs.Rename(get_token(), dir, bad_dir_name, "dest", fuchsia_io::kRwStarDir),
              ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(vfs.Rename(get_token(), dir, "src", bad_dir_name, fuchsia_io::kRwStarDir),
              ZX_ERR_INVALID_ARGS);
  }

  vfs.TokenDiscard(std::move(ios_token));
}

}  // namespace
