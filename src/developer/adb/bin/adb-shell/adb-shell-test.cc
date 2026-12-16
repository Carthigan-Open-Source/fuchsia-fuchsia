// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "adb-shell.h"

#include <fidl/fuchsia.developer.console/cpp/test_base.h>
#include <fidl/fuchsia.hardware.adb/cpp/wire_test_base.h>
#include <lib/async-loop/testing/cpp/real_loop.h>
#include <lib/component/incoming/cpp/directory.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/syslog/cpp/macros.h>

#include <memory>
#include <optional>
#include <string>
#include <vector>

#include <zxtest/zxtest.h>

namespace adb_shell {

class FakeConsoleLauncher : public fidl::testing::TestBase<fuchsia_developer_console::Launcher> {
 public:
  void NotImplemented_(const std::string& name, ::fidl::CompleterBase& completer) override {
    FX_LOGS(ERROR) << "Not implemented " << name;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_developer_console::Launcher> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override {
    FAIL("Unexpected unknown method");
  }

  void Launch(LaunchRequest& request, LaunchCompleter::Sync& completer) override {
    is_default_shell_ =
        request.program().has_value() &&
        request.program()->Which() == fuchsia_developer_console::Program::Tag::kDefaultShell;
    args_ = request.args();
    if (request.io_handles().has_value() && request.io_handles()->pty_socket().has_value()) {
      socket_ = std::move(request.io_handles()->pty_socket().value());
    }
    if (request.stopper().has_value()) {
      stopper_ = std::move(*request.stopper());
    }
    completers_.emplace_back(completer.ToAsync());
  }

  void CompleteLaunch(size_t index = 0, int64_t return_code = 0) {
    ASSERT_LT(index, completers_.size());
    completers_[index].Reply(
        fit::ok(fuchsia_developer_console::LauncherLaunchResponse{{.return_code = return_code}}));
  }

  void BindServer(async_dispatcher_t* dispatcher,
                  fidl::ServerEnd<fuchsia_developer_console::Launcher> server_end) {
    bindings_.AddBinding(dispatcher, std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  bool is_default_shell() const { return is_default_shell_; }
  const std::optional<std::vector<std::string>>& args() const { return args_; }
  zx::unowned_socket socket() const { return socket_.borrow(); }
  zx::unowned_eventpair stopper() const { return stopper_.borrow(); }

 private:
  fidl::ServerBindingGroup<fuchsia_developer_console::Launcher> bindings_;
  std::vector<LaunchCompleter::Async> completers_;
  bool is_default_shell_ = false;
  std::optional<std::vector<std::string>> args_;
  zx::socket socket_;
  zx::eventpair stopper_;
};

class AdbShellTest : public zxtest::Test, public loop_fixture::RealLoop {
 public:
  void SetUp() override {
    incoming_ = std::make_unique<component::OutgoingDirectory>(dispatcher());
    ASSERT_OK(incoming_->AddUnmanagedProtocol<fuchsia_developer_console::Launcher>(
        [this](fidl::ServerEnd<fuchsia_developer_console::Launcher> server_end) {
          fake_console_launcher_.BindServer(dispatcher(), std::move(server_end));
        }));
    auto [incoming_client, incoming_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    ASSERT_OK(incoming_->Serve(std::move(incoming_server)));
    zx::result svc_dir = component::OpenDirectoryAt(
        incoming_client, component::OutgoingDirectory::kServiceDirectory);
    ASSERT_OK(svc_dir);
    adb_ = std::make_unique<adb_shell::AdbShell>(std::move(*svc_dir), dispatcher());
  }

 protected:
  std::unique_ptr<component::OutgoingDirectory> incoming_;
  FakeConsoleLauncher fake_console_launcher_;
  std::unique_ptr<AdbShell> adb_;
};

TEST_F(AdbShellTest, LaunchShell) {
  zx::socket client, server;
  ASSERT_OK(zx::socket::create(0, &client, &server));
  ASSERT_OK(adb_->AddShell({}, std::move(server)));
  RunLoopUntilIdle();

  EXPECT_TRUE(fake_console_launcher_.is_default_shell());
  EXPECT_TRUE(fake_console_launcher_.socket()->is_valid());
  EXPECT_FALSE(fake_console_launcher_.args().has_value());
  EXPECT_TRUE(fake_console_launcher_.stopper()->is_valid());
  EXPECT_STATUS(ZX_ERR_TIMED_OUT,
                fake_console_launcher_.stopper()->wait_one(ZX_EVENTPAIR_PEER_CLOSED,
                                                           zx::time::infinite_past(), nullptr));
  EXPECT_EQ(1, adb_->ActiveShellInstances());

  // Closing the client socket signals the launcher stopper so an interactive shell exits.
  client.reset();
  RunLoopUntilIdle();
  EXPECT_OK(fake_console_launcher_.stopper()->wait_one(ZX_EVENTPAIR_PEER_CLOSED,
                                                       zx::time::infinite_past(), nullptr));

  fake_console_launcher_.CompleteLaunch();
  RunLoopUntilIdle();
  EXPECT_EQ(0, adb_->ActiveShellInstances());
}

TEST_F(AdbShellTest, LaunchShellWithCommands) {
  zx::socket client, server;
  ASSERT_OK(zx::socket::create(0, &client, &server));
  ASSERT_OK(adb_->AddShell("ls", std::move(server)));
  RunLoopUntilIdle();

  EXPECT_TRUE(fake_console_launcher_.is_default_shell());
  EXPECT_TRUE(fake_console_launcher_.socket()->is_valid());
  ASSERT_TRUE(fake_console_launcher_.args().has_value());
  EXPECT_EQ(fake_console_launcher_.args().value(), std::vector<std::string>{"ls"});
  EXPECT_EQ(1, adb_->ActiveShellInstances());

  fake_console_launcher_.CompleteLaunch();
  RunLoopUntilIdle();
  EXPECT_EQ(0, adb_->ActiveShellInstances());
}

TEST_F(AdbShellTest, MultipleShells) {
  zx::socket client0, server0, client1, server1;
  ASSERT_OK(zx::socket::create(0, &client0, &server0));
  ASSERT_OK(zx::socket::create(0, &client1, &server1));

  ASSERT_OK(adb_->AddShell("echo 'hi'", std::move(server0)));
  RunLoopUntilIdle();
  EXPECT_TRUE(fake_console_launcher_.socket()->is_valid());
  ASSERT_TRUE(fake_console_launcher_.args().has_value());
  EXPECT_EQ(fake_console_launcher_.args().value(), std::vector<std::string>{"echo 'hi'"});
  EXPECT_EQ(1, adb_->ActiveShellInstances());

  ASSERT_OK(adb_->AddShell("ls", std::move(server1)));
  RunLoopUntilIdle();
  EXPECT_TRUE(fake_console_launcher_.socket()->is_valid());
  ASSERT_TRUE(fake_console_launcher_.args().has_value());
  EXPECT_EQ(fake_console_launcher_.args().value(), std::vector<std::string>{"ls"});
  EXPECT_EQ(2, adb_->ActiveShellInstances());

  fake_console_launcher_.CompleteLaunch(0);
  fake_console_launcher_.CompleteLaunch(1);
  RunLoopUntilIdle();
  EXPECT_EQ(0, adb_->ActiveShellInstances());
}

}  // namespace adb_shell
