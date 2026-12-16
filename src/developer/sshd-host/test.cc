// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <dirent.h>
#include <fcntl.h>
#include <fidl/fuchsia.boot/cpp/test_base.h>
#include <fidl/fuchsia.component.resolution/cpp/fidl.h>
#include <fidl/fuchsia.component/cpp/test_base.h>
#include <fidl/fuchsia.io/cpp/fidl.h>
#include <fidl/fuchsia.io/cpp/test_base.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/zx/object.h>
#include <unistd.h>
#include <zircon/status.h>

#include <atomic>
#include <cstddef>
#include <memory>
#include <mutex>
#include <string>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "src/developer/sshd-host/authorized_keys.h"
#include "src/developer/sshd-host/constants.h"
#include "src/developer/sshd-host/service.h"
#include "src/lib/testing/loop_fixture/real_loop_fixture.h"

namespace sshd_host {

namespace {

using fuchsia_boot::Items;

// Mock fuchsia.boot.Items server
class FakeItems final : public fidl::testing::TestBase<Items> {
 public:
  void NotImplemented_(const std::string &name, fidl::CompleterBase &completer) override {
    ASSERT_TRUE(false) << name << " not implemented.";
  }

  void GetBootloaderFile(GetBootloaderFileRequest &request,
                         GetBootloaderFileCompleter::Sync &completer) override {
    if (!bootloader_file_set_) {
      completer.Reply({{.payload = zx::vmo(ZX_HANDLE_INVALID)}});
      return;
    }
    bootloader_file_set_ = false;

    if (request.filename() == filename_) {
      completer.Reply({{.payload = zx::vmo(std::move(vmo_))}});
    } else {
      completer.Reply({{.payload = zx::vmo(ZX_HANDLE_INVALID)}});
    }
  }

  void SetFile(const char *filename, const char *payload, uint64_t payload_len) {
    filename_ = std::string(filename);

    ASSERT_EQ(zx::vmo::create(payload_len, 0, &vmo_), ZX_OK);
    ASSERT_EQ(vmo_.write((payload), 0, payload_len), ZX_OK);
    ASSERT_EQ(vmo_.set_property(ZX_PROP_VMO_CONTENT_SIZE, &payload_len, sizeof(payload_len)),
              ZX_OK);

    bootloader_file_set_ = true;
  }

 private:
  bool bootloader_file_set_ = false;
  std::string filename_;
  ::zx::vmo vmo_;
};

class SshdHostBootItemTest : public gtest::RealLoopFixture {
 public:
  void SetUp() override {
    EXPECT_EQ(loop_.StartThread(), ZX_OK);

    auto items_endpoints = fidl::Endpoints<Items>::Create();

    binding_ref_ =
        fidl::BindServer(loop_.dispatcher(), std::move(items_endpoints.server), &fake_items_);

    items_client_ = fidl::SyncClient(std::move(items_endpoints.client));
  }

  void TearDown() override {
    loop_.Quit();
    loop_.JoinThreads();
  }

  async::Loop loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
  FakeItems fake_items_;
  std::optional<fidl::ServerBindingRef<Items>> binding_ref_;
  fidl::SyncClient<Items> items_client_;
  thrd_t thread_;
};

void remove_authorized_keys() {
  if (unlink(kAuthorizedKeysPath)) {
    ASSERT_EQ(errno, ENOENT);
  }
  if (rmdir(kSshDirectory)) {
    ASSERT_EQ(errno, ENOENT);
  }
}

void write_authorized_keys(const char *payload, size_t len) {
  if (mkdir(kSshDirectory, 0700), 0) {
    ASSERT_EQ(errno, EEXIST);
  }
  fbl::unique_fd kfd(open(kAuthorizedKeysPath, O_CREAT | O_TRUNC | O_WRONLY, S_IRUSR | S_IWUSR));
  ASSERT_TRUE(kfd.is_valid());
  ASSERT_EQ(write(kfd.get(), payload, len), ssize_t(len));
  fsync(kfd.get());
  ASSERT_EQ(close(kfd.release()), 0);
}

void verify_authorized_keys(const char *payload, size_t len) {
  auto file_buf = std::make_unique<uint8_t[]>(len);

  fbl::unique_fd kfd(open(kAuthorizedKeysPath, O_RDONLY));
  ASSERT_TRUE(kfd.is_valid());
  ASSERT_EQ(read(kfd.get(), file_buf.get(), len), ssize_t(len));
  // verify entire file was read.
  uint8_t tmp;
  ASSERT_EQ(read(kfd.get(), &tmp, sizeof(uint8_t)), 0);
  ASSERT_EQ(close(kfd.release()), 0);

  ASSERT_EQ(memcmp(file_buf.get(), payload, len), 0);
}

// If key file does not exist and the bootloader file is not found, nothing should happen.
TEST_F(SshdHostBootItemTest, TestNoKeyFileNoBootloaderFile) {
  remove_authorized_keys();

  zx_status_t status = provision_authorized_keys_from_bootloader_file(items_client_);
  ASSERT_EQ(status, ZX_OK);

  ASSERT_EQ(opendir(kSshDirectory), nullptr);
  ASSERT_EQ(errno, ENOENT);
}

// If key file exists and no bootloader file is found, file should be untouched.
TEST_F(SshdHostBootItemTest, TestKeyFileExistsNoBootloaderFile) {
  constexpr char kAuthorizedKeysPayload[] = "authorized_keys_file_data";
  write_authorized_keys(kAuthorizedKeysPayload, strlen(kAuthorizedKeysPayload));

  zx_status_t status = provision_authorized_keys_from_bootloader_file(items_client_);
  ASSERT_EQ(status, ZX_OK);

  verify_authorized_keys(kAuthorizedKeysPayload, strlen(kAuthorizedKeysPayload));
}

// If key file does not exist and a bootloader file is found, file should be written.
TEST_F(SshdHostBootItemTest, TestBootloaderFileProvisioningNoKeyFile) {
  constexpr char kAuthorizedKeysPayload[] = "authorized_keys_file_data_new";

  fake_items_.SetFile(kAuthorizedKeysBootloaderFileName.data(), kAuthorizedKeysPayload,
                      strlen(kAuthorizedKeysPayload));

  remove_authorized_keys();

  zx_status_t status = provision_authorized_keys_from_bootloader_file(items_client_);
  ASSERT_EQ(status, ZX_OK);

  verify_authorized_keys(kAuthorizedKeysPayload, strlen(kAuthorizedKeysPayload));
}

// If key file does not exist, the ssh directory does exist and a bootloader file is found,
// key file should be written.
TEST_F(SshdHostBootItemTest, TestBootloaderFileProvisioningSshDirNoKeyFile) {
  constexpr char kAuthorizedKeysPayload[] = "authorized_keys_file_data_new";

  fake_items_.SetFile(kAuthorizedKeysBootloaderFileName.data(), kAuthorizedKeysPayload,
                      strlen(kAuthorizedKeysPayload));

  remove_authorized_keys();
  ASSERT_EQ(mkdir(kSshDirectory, 0700), 0);

  zx_status_t status = provision_authorized_keys_from_bootloader_file(items_client_);
  ASSERT_EQ(status, ZX_OK);

  verify_authorized_keys(kAuthorizedKeysPayload, strlen(kAuthorizedKeysPayload));
}

// If key file already exists and a bootloader file is found, key file should not be changed.
TEST_F(SshdHostBootItemTest, TestBootloaderFileNotProvisionedWithExistingKeyFile) {
  constexpr char kAuthorizedKeysPayload[] = "existing authorized_keys_file_data";
  write_authorized_keys(kAuthorizedKeysPayload, strlen(kAuthorizedKeysPayload));

  constexpr char kAuthorizedKeysBootItemPayload[] = "new authorized_keys_file_data";
  fake_items_.SetFile(kAuthorizedKeysBootloaderFileName.data(), kAuthorizedKeysBootItemPayload,
                      strlen(kAuthorizedKeysBootItemPayload));

  zx_status_t status = provision_authorized_keys_from_bootloader_file(items_client_);
  ASSERT_EQ(status, ZX_ERR_ALREADY_EXISTS);

  verify_authorized_keys(kAuthorizedKeysPayload, strlen(kAuthorizedKeysPayload));
}

class FakeDirectory final : public fidl::testing::TestBase<fuchsia_io::Directory> {
 public:
  explicit FakeDirectory(async_dispatcher_t *dispatcher) : dispatcher_(dispatcher) {}

  void NotImplemented_(const std::string &name, fidl::CompleterBase &completer) override {
    ASSERT_TRUE(false) << name << " not implemented.";
  }

  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_io::Directory>,
                             fidl::UnknownMethodCompleter::Sync &) override {
    FAIL() << "Unexpected unknown Directory method call";
  }

  void Clone(CloneRequest &request, CloneCompleter::Sync &completer) override {
    bindings_.AddBinding(dispatcher_,
                         fidl::ServerEnd<fuchsia_io::Directory>(request.request().TakeChannel()),
                         this, fidl::kIgnoreBindingClosure);
    // Increment after AddBinding completes so RunLoopUntil cannot release
    // TearDown to shut down the dispatcher mid-bind.
    ++clone_calls_;
  }

  fidl::ClientEnd<fuchsia_io::Directory> AddBinding() {
    auto endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
    bindings_.AddBinding(dispatcher_, std::move(endpoints.server), this,
                         fidl::kIgnoreBindingClosure);
    return std::move(endpoints.client);
  }

  size_t clone_calls() const { return clone_calls_.load(); }

 private:
  async_dispatcher_t *dispatcher_;
  std::atomic<size_t> clone_calls_{0};
  fidl::ServerBindingGroup<fuchsia_io::Directory> bindings_;
};

class FakeRealm final : public fidl::testing::TestBase<fuchsia_component::Realm> {
 public:
  explicit FakeRealm(FakeDirectory *fake_dir) : fake_dir_(fake_dir) {}

  void NotImplemented_(const std::string &name, fidl::CompleterBase &completer) override {
    ASSERT_TRUE(false) << name << " not implemented.";
  }

  void GetResolvedInfo(GetResolvedInfoCompleter::Sync &completer) override {
    ++get_resolved_info_calls_;
    if (fail_get_resolved_info_.load()) {
      completer.Close(ZX_ERR_INTERNAL);
      return;
    }
    fidl::ClientEnd<fuchsia_io::Directory> dir_client;
    if (bind_dir_.load()) {
      dir_client = fake_dir_->AddBinding();
    } else {
      auto dir_endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
      {
        std::lock_guard lock(mutex_);
        dir_servers_.push_back(std::move(dir_endpoints.server));
      }
      dir_client = std::move(dir_endpoints.client);
    }
    fuchsia_component_resolution::Package package;
    if (include_url_.load()) {
      package.url() = "fuchsia-pkg://fuchsia.com/sshd-host";
    }
    package.directory() = std::move(dir_client);
    fuchsia_component_resolution::Component component{{
        .package = std::move(package),
    }};
    completer.Reply(fit::ok(fuchsia_component::RealmGetResolvedInfoResponse{{
        .resolved_info = std::move(component),
    }}));
  }

  void set_bind_dir(bool bind_dir) { bind_dir_.store(bind_dir); }
  void set_include_url(bool include_url) { include_url_.store(include_url); }
  void set_fail_get_resolved_info(bool fail) { fail_get_resolved_info_.store(fail); }
  void ClearDirServers() {
    std::lock_guard lock(mutex_);
    dir_servers_.clear();
  }
  size_t get_resolved_info_calls() const { return get_resolved_info_calls_.load(); }

 private:
  FakeDirectory *fake_dir_;
  std::atomic<bool> bind_dir_{true};
  std::atomic<bool> include_url_{true};
  std::atomic<bool> fail_get_resolved_info_{false};
  std::atomic<size_t> get_resolved_info_calls_{0};
  std::mutex mutex_;
  std::vector<fidl::ServerEnd<fuchsia_io::Directory>> dir_servers_;
};

class SshdHostPackageProviderTest : public gtest::RealLoopFixture {
 public:
  void SetUp() override { EXPECT_EQ(loop_.StartThread(), ZX_OK); }

  void TearDown() override {
    loop_.Quit();
    loop_.JoinThreads();
    loop_.Shutdown();
  }

  zx::result<fidl::ClientEnd<fuchsia_component::Realm>> ConnectRealm() {
    auto endpoints = fidl::Endpoints<fuchsia_component::Realm>::Create();
    bindings_.push_back(
        fidl::BindServer(loop_.dispatcher(), std::move(endpoints.server), &fake_realm_));
    return zx::ok(std::move(endpoints.client));
  }

  async::Loop loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
  FakeDirectory fake_dir_{loop_.dispatcher()};
  FakeRealm fake_realm_{&fake_dir_};
  std::vector<fidl::ServerBindingRef<fuchsia_component::Realm>> bindings_;
};

// Verifies b/593557690 fix: GetPackage() caches resolved info and clones the
// cached directory across subsequent calls.
TEST_F(SshdHostPackageProviderTest, GetPackageCachesResolvedInfo) {
  PackageProvider provider([this]() { return ConnectRealm(); });

  std::optional first = provider.GetPackage();
  ASSERT_TRUE(first.has_value());
  ASSERT_TRUE(first->url().has_value());
  EXPECT_EQ(*first->url(), "fuchsia-pkg://fuchsia.com/sshd-host");
  ASSERT_TRUE(first->directory().has_value());
  EXPECT_TRUE(first->directory()->is_valid());

  std::optional second = provider.GetPackage();
  ASSERT_TRUE(second.has_value());
  ASSERT_TRUE(second->url().has_value());
  EXPECT_EQ(*second->url(), "fuchsia-pkg://fuchsia.com/sshd-host");
  ASSERT_TRUE(second->directory().has_value());
  EXPECT_TRUE(second->directory()->is_valid());

  EXPECT_EQ(fake_realm_.get_resolved_info_calls(), 1u);
  RunLoopUntil([this]() { return fake_dir_.clone_calls() >= 2u; });
  EXPECT_EQ(fake_dir_.clone_calls(), 2u);
}

// Verifies GetPackage() clears the cache and re-fetches once from Realm if
// cloning the cached directory handle fails.
TEST_F(SshdHostPackageProviderTest, GetPackageReFetchesWhenCloneFails) {
  fake_realm_.set_bind_dir(false);
  PackageProvider provider([this]() { return ConnectRealm(); });

  std::optional first = provider.GetPackage();
  ASSERT_TRUE(first.has_value());
  ASSERT_TRUE(first->directory().has_value());
  EXPECT_TRUE(first->directory()->is_valid());
  EXPECT_EQ(fake_realm_.get_resolved_info_calls(), 1u);

  // Close the cached server endpoint so the next Clone() fails peer-closed.
  fake_realm_.ClearDirServers();
  fake_realm_.set_bind_dir(true);

  std::optional second = provider.GetPackage();
  ASSERT_TRUE(second.has_value());
  ASSERT_TRUE(second->directory().has_value());
  EXPECT_TRUE(second->directory()->is_valid());
  EXPECT_EQ(fake_realm_.get_resolved_info_calls(), 2u);
  RunLoopUntil([this]() { return fake_dir_.clone_calls() >= 1u; });
  EXPECT_EQ(fake_dir_.clone_calls(), 1u);
}

// Verifies GetPackage() succeeds and caches when Realm omits Package::url.
TEST_F(SshdHostPackageProviderTest, GetPackageAllowsMissingUrl) {
  fake_realm_.set_include_url(false);
  PackageProvider provider([this]() { return ConnectRealm(); });

  std::optional first = provider.GetPackage();
  ASSERT_TRUE(first.has_value());
  EXPECT_FALSE(first->url().has_value());
  ASSERT_TRUE(first->directory().has_value());
  EXPECT_TRUE(first->directory()->is_valid());

  std::optional second = provider.GetPackage();
  ASSERT_TRUE(second.has_value());
  EXPECT_FALSE(second->url().has_value());
  ASSERT_TRUE(second->directory().has_value());
  EXPECT_TRUE(second->directory()->is_valid());

  EXPECT_EQ(fake_realm_.get_resolved_info_calls(), 1u);
  RunLoopUntil([this]() { return fake_dir_.clone_calls() >= 2u; });
  EXPECT_EQ(fake_dir_.clone_calls(), 2u);
}

// Verifies GetPackage() does not cache a failed Realm::GetResolvedInfo call
// and recovers on the subsequent call.
TEST_F(SshdHostPackageProviderTest, GetPackageDoesNotCacheFailure) {
  fake_realm_.set_fail_get_resolved_info(true);
  PackageProvider provider([this]() { return ConnectRealm(); });

  std::optional first = provider.GetPackage();
  EXPECT_FALSE(first.has_value());
  EXPECT_EQ(fake_realm_.get_resolved_info_calls(), 1u);

  fake_realm_.set_fail_get_resolved_info(false);
  std::optional second = provider.GetPackage();
  ASSERT_TRUE(second.has_value());
  ASSERT_TRUE(second->url().has_value());
  EXPECT_EQ(*second->url(), "fuchsia-pkg://fuchsia.com/sshd-host");
  ASSERT_TRUE(second->directory().has_value());
  EXPECT_TRUE(second->directory()->is_valid());
  EXPECT_EQ(fake_realm_.get_resolved_info_calls(), 2u);

  std::optional third = provider.GetPackage();
  ASSERT_TRUE(third.has_value());
  EXPECT_EQ(fake_realm_.get_resolved_info_calls(), 2u);
  RunLoopUntil([this]() { return fake_dir_.clone_calls() >= 2u; });
  EXPECT_EQ(fake_dir_.clone_calls(), 2u);
}

}  // namespace

}  // namespace sshd_host
