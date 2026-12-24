// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <dirent.h>
#include <fcntl.h>
#include <fidl/fuchsia.boot/cpp/test_base.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/zx/object.h>
#include <lib/zx/result.h>
#include <unistd.h>
#include <zircon/status.h>

#include <memory>
#include <string>
#include <string_view>

#include <fbl/ref_ptr.h>
#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "src/developer/sshd-host/authorized_keys.h"
#include "src/developer/sshd-host/constants.h"
#include "src/developer/vsock-sshd-host/data_dir.h"
#include "src/lib/testing/loop_fixture/real_loop_fixture.h"
#include "src/storage/lib/vfs/cpp/pseudo_dir.h"
#include "src/storage/lib/vfs/cpp/vnode.h"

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

    auto items_endpoints = fidl::CreateEndpoints<Items>();
    ASSERT_TRUE(items_endpoints.is_ok());

    binding_ref_ =
        fidl::BindServer(loop_.dispatcher(), std::move(items_endpoints->server), &fake_items_);

    items_client_ = fidl::SyncClient(std::move(items_endpoints->client));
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

class DataDirTest : public ::testing::Test {
 protected:
  void SetUp() override {
    ASSERT_NO_FATAL_FAILURE(
        write_authorized_keys(kAuthorizedKeysPayload.data(), kAuthorizedKeysPayload.size()));
  }

  void TearDown() override { remove_authorized_keys(); }

  static void ReadSshEntry(std::string_view name, std::string *contents) {
    ASSERT_NE(contents, nullptr);

    fbl::RefPtr<fs::PseudoDir> data_dir = BuildDataDir();
    ASSERT_NE(data_dir, nullptr);

    fbl::RefPtr<fs::Vnode> ssh_dir;
    ASSERT_EQ(data_dir->Lookup("ssh", &ssh_dir), ZX_OK);
    ASSERT_NE(ssh_dir, nullptr);

    fbl::RefPtr<fs::Vnode> entry;
    ASSERT_EQ(ssh_dir->Lookup(name, &entry), ZX_OK);
    ASSERT_NE(entry, nullptr);

    zx::result attrs = entry->GetAttributes();
    ASSERT_TRUE(attrs.is_ok()) << zx_status_get_string(attrs.status_value());
    ASSERT_TRUE(attrs->content_size.has_value());

    const uint64_t size = attrs->content_size.value_or(0);
    contents->assign(size, '\0');
    size_t actual = 0;
    ASSERT_EQ(entry->Read(contents->data(), contents->size(), 0, &actual), ZX_OK);
    ASSERT_EQ(actual, contents->size());
  }

  static constexpr std::string_view kAuthorizedKeysPayload = "authorized_keys_file_data";
};

TEST_F(DataDirTest, BuildDataDirCopiesAuthorizedKeys) {
  std::string auth_contents;
  ASSERT_NO_FATAL_FAILURE(ReadSshEntry("authorized_key", &auth_contents));
  EXPECT_EQ(auth_contents, kAuthorizedKeysPayload);
}

TEST_F(DataDirTest, BuildDataDirGeneratesEd25519HostKey) {
  std::string key_contents;
  ASSERT_NO_FATAL_FAILURE(ReadSshEntry("ssh_host_ed25519_key", &key_contents));

  constexpr std::string_view kBeginMarker = "-----BEGIN OPENSSH PRIVATE KEY-----\n";
  constexpr std::string_view kEndMarker = "-----END OPENSSH PRIVATE KEY-----\n";
  ASSERT_GT(key_contents.size(), kBeginMarker.size() + kEndMarker.size());
  EXPECT_TRUE(key_contents.starts_with(kBeginMarker));
  EXPECT_TRUE(key_contents.ends_with(kEndMarker));
}

}  // namespace

}  // namespace sshd_host
