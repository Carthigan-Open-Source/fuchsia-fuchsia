// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <assert.h>
#include <fidl/fuchsia.kernel/cpp/fidl.h>
#include <fidl/fuchsia.logger/cpp/fidl.h>
#include <fidl/fuchsia.process.explorer/cpp/fidl.h>
#include <lib/fdio/spawn.h>
#include <lib/sys/component/cpp/testing/realm_builder.h>
#include <lib/syslog/cpp/macros.h>
#include <sys/socket.h>
#include <zircon/rights.h>

#include <utility>

#include <fbl/unique_fd.h>

#include "lib/sys/component/cpp/testing/realm_builder_types.h"
#include "src/developer/process_explorer/process_data.h"
#include "src/lib/fsl/socket/strings.h"
#include "src/lib/testing/loop_fixture/real_loop_fixture.h"

namespace process_explorer {
namespace {

using component_testing::ChildRef;
using component_testing::LocalCppComponent;
using component_testing::ParentRef;
using component_testing::Protocol;
using component_testing::RealmBuilder;
using component_testing::Route;

// Rights sufficient to walk the job tree and read process names, but missing
// ZX_RIGHT_MANAGE_PROCESS | ZX_RIGHT_MANAGE_THREAD required by ZX_INFO_HANDLE_TABLE.
constexpr zx_rights_t kRestrictedJobRights = ZX_RIGHT_TRANSFER | ZX_RIGHT_DUPLICATE |
                                             ZX_RIGHT_ENUMERATE | ZX_RIGHT_INSPECT |
                                             ZX_RIGHT_GET_PROPERTY;

zx::job CreateJob() {
  zx_handle_t default_job = zx_job_default();
  zx_handle_t job;
  if (auto status = zx_job_create(default_job, 0u, &job); status != ZX_OK) {
    FX_LOGS(ERROR) << "Failed to create job: " << zx_status_get_string(status);
  }
  return zx::job(job);
}

class LocalRootJobImpl : public fidl::Server<fuchsia_kernel::RootJob>, public LocalCppComponent {
 public:
  explicit LocalRootJobImpl(fit::closure quit_loop, async_dispatcher_t* dispatcher,
                            bool with_restricted_job_rights)
      : quit_loop_(std::move(quit_loop)),
        dispatcher_(dispatcher),
        with_restricted_job_rights_(with_restricted_job_rights),
        called_(false) {}

  // Override `Get` from `RootJob` protocol.
  void Get(GetCompleter::Sync& completer) override {
    // job_ acts as the root job
    // job_ has two child processes
    job_ = CreateJob();
    LaunchProcess(job_, "MockProcess1", {"/pkg/bin/mock_process"});
    LaunchProcess(job_, "MockProcess2", {"/pkg/bin/mock_process"});

    zx::job reply_job;
    if (with_restricted_job_rights_) {
      EXPECT_EQ(job_.replace(kRestrictedJobRights, &reply_job), ZX_OK);
    } else {
      reply_job = std::move(job_);
    }

    completer.Reply({{.job = std::move(reply_job)}});
    called_ = true;
    quit_loop_();
  }

  std::string ProcessesDataAsJson() {
    FillPeerOwnerKoid(processes_);
    std::string json = "{\"Processes\":[";
    for (const auto& process : processes_) {
      json.append("{\"koid\":").append(std::to_string(process.koid)).append(",");
      json.append("\"name\":\"").append(process.name).append("\",");
      json.append("\"objects\":[");
      for (const auto& object : process.objects) {
        json.append("{\"object_type\":").append(std::to_string(object.object_type));
        json.append(",\"koid\":").append(std::to_string(object.koid));
        json.append(",\"related_koid\":").append(std::to_string(object.related_koid));
        json.append(",\"peer_owner_koid\":").append(std::to_string(object.peer_owner_koid));
        json.append("},");
      }
      if (!process.objects.empty()) {
        json.pop_back();
      }
      json.append("]},");
    }
    if (!processes_.empty()) {
      json.pop_back();
    }
    json.append("]}");

    for (const auto& stdin : processes_stdin_) {
      EXPECT_EQ(close(stdin.get()), 0);
    }
    return json;
  }

  void OnStart() override {
    zx::result<> result = outgoing()->AddUnmanagedProtocol<fuchsia_kernel::RootJob>(
        bindings_.CreateHandler(this, dispatcher_, fidl::kIgnoreBindingClosure));
    EXPECT_TRUE(result.is_ok()) << result.status_string();
  }

  bool WasCalled() const { return called_; }

 private:
  void LaunchProcess(const zx::job& job, const std::string& name, std::vector<const char*> argv) {
    // fdio_spawn requires that argv has a nullptr in the end.
    std::vector<const char*> normalized_argv = std::move(argv);
    normalized_argv.push_back(nullptr);

    zx::process process;
    std::vector<fdio_spawn_action_t> actions;
    actions.push_back({.action = FDIO_SPAWN_ACTION_SET_NAME, .name = {.data = name.c_str()}});

    int pipes[2];
    pipe2(pipes, 0);
    fbl::unique_fd stdin_fd(pipes[0]);
    actions.push_back({
        .action = FDIO_SPAWN_ACTION_TRANSFER_FD,
        .fd = {
            .local_fd = pipes[1],
            .target_fd = STDIN_FILENO,
        },
    });
    pipe2(pipes, 0);
    fbl::unique_fd stdout_fd(pipes[0]);
    actions.push_back({
        .action = FDIO_SPAWN_ACTION_TRANSFER_FD,
        .fd = {
            .local_fd = pipes[1],
            .target_fd = STDOUT_FILENO,
        },
    });

    char err_msg[FDIO_SPAWN_ERR_MSG_MAX_LENGTH];
    if (auto status = fdio_spawn_etc(job.get(), FDIO_SPAWN_CLONE_ALL, normalized_argv[0],
                                     normalized_argv.data(),
                                     /*environ=*/nullptr, actions.size(), actions.data(),
                                     process.reset_and_get_address(), err_msg);
        status != ZX_OK) {
      FX_LOGS(ERROR) << "Failed to spawn command: " << zx_status_get_string(status)
                     << ", error: " << err_msg;
    }

    char buffer[1];
    EXPECT_EQ(read(stdout_fd.get(), buffer, 1), 0);
    AddProcessToList(process.borrow(), name);
    processes_stdin_.push_back(std::move(stdin_fd));
  }

  void AddProcessToList(const zx::unowned_process& process, std::string name) {
    zx_info_handle_basic_t info;
    if (auto status =
            process->get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr);
        status != ZX_OK) {
      FX_LOGS(ERROR) << "Failed to get process koid: " << zx_status_get_string(status);
    }

    std::vector<zx_info_handle_extended_t> handles;
    zx::process restricted_process;
    zx::unowned_process query_process = process->borrow();
    zx_status_t expected_handles_status = ZX_OK;
    if (with_restricted_job_rights_) {
      EXPECT_EQ(process->duplicate(kRestrictedJobRights, &restricted_process), ZX_OK);
      query_process = restricted_process.borrow();
      expected_handles_status = ZX_ERR_ACCESS_DENIED;
    }

    const zx_status_t status = GetHandles(std::move(query_process), &handles);
    EXPECT_EQ(status, expected_handles_status) << zx_status_get_string(status);

    std::vector<KernelObject> process_objects;
    process_objects.reserve(handles.size());
    for (const auto& handle : handles) {
      process_objects.push_back({
          .object_type = handle.type,
          .koid = handle.koid,
          .related_koid = handle.related_koid,
          .peer_owner_koid = handle.peer_owner_koid,
      });
    }

    processes_.push_back({.koid = info.koid, .name = std::move(name), .objects = process_objects});
  }

  zx::job job_;
  std::vector<fbl::unique_fd> processes_stdin_;
  std::vector<Process> processes_;
  fit::closure quit_loop_;
  async_dispatcher_t* dispatcher_;
  fidl::ServerBindingGroup<fuchsia_kernel::RootJob> bindings_;
  bool with_restricted_job_rights_;
  bool called_;
};

class RealmBuilderTest : public gtest::RealLoopFixture {
 protected:
  void RunWriteJsonProcessesData(bool with_restricted_job_rights, std::string* out_json,
                                 std::string* out_expected_json) {
    auto builder = RealmBuilder::Create();
    builder.AddChild("process_explorer", "#meta/process_explorer.cm");
    LocalRootJobImpl* mock_root_job = nullptr;
    builder.AddLocalChild("root_job",
                          [this, &root_job = mock_root_job, with_restricted_job_rights] {
                            EXPECT_FALSE(root_job);
                            auto new_root_job = std::make_unique<LocalRootJobImpl>(
                                QuitLoopClosure(), dispatcher(), with_restricted_job_rights);
                            root_job = new_root_job.get();
                            return new_root_job;
                          });

    builder.AddRoute(Route{
        .capabilities = {Protocol{.name = fidl::DiscoverableProtocolName<fuchsia_kernel::RootJob>}},
        .source = ChildRef{"root_job"},
        .targets = {ChildRef{"process_explorer"}},
    });
    builder.AddRoute(Route{
        .capabilities = {Protocol{.name = fidl::DiscoverableProtocolName<fuchsia_logger::LogSink>}},
        .source = ParentRef(),
        .targets = {ChildRef{"process_explorer"}},
    });
    builder.AddRoute(Route{
        .capabilities = {
            Protocol{.name = fidl::DiscoverableProtocolName<fuchsia_process_explorer::Query>}},
        .source = ChildRef{"process_explorer"},
        .targets = {ParentRef()},
    });

    auto realm = builder.Build(dispatcher());
    auto cleanup = fit::defer([&] {
      bool complete = false;
      realm.Teardown([&](auto result) { complete = true; });
      RunLoopUntil([&] { return complete; });
    });
    zx::result client_end = realm.component().Connect<fuchsia_process_explorer::Query>();
    ASSERT_TRUE(client_end.is_ok()) << client_end.status_string();
    fidl::Client explorer(std::move(*client_end), dispatcher());
    zx::socket socket[2];
    ASSERT_EQ(zx::socket::create(0u, &socket[0], &socket[1]), ZX_OK);
    fit::result<fidl::OneWayError> result =
        explorer->WriteJsonProcessesData({{.socket = std::move(socket[0])}});
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    RunLoop();

    ASSERT_TRUE(fsl::BlockingCopyToString(std::move(socket[1]), out_json));
    ASSERT_NE(mock_root_job, nullptr);
    EXPECT_TRUE(mock_root_job->WasCalled());
    *out_expected_json = mock_root_job->ProcessesDataAsJson();
  }
};

TEST_F(RealmBuilderTest, RouteServiceToComponent) {
  std::string s;
  std::string expected;
  ASSERT_NO_FATAL_FAILURE(
      RunWriteJsonProcessesData(/*with_restricted_job_rights=*/false, &s, &expected));
  ASSERT_EQ(s, expected);
}

TEST_F(RealmBuilderTest, HandleReadErrorDoesNotAbortDump) {
  std::string s;
  std::string expected;
  ASSERT_NO_FATAL_FAILURE(
      RunWriteJsonProcessesData(/*with_restricted_job_rights=*/true, &s, &expected));
  ASSERT_EQ(s, expected);
  EXPECT_NE(s.find("\"name\":\"MockProcess1\",\"objects\":[]"), std::string::npos) << s;
  EXPECT_NE(s.find("\"name\":\"MockProcess2\",\"objects\":[]"), std::string::npos) << s;
}

}  // namespace
}  // namespace process_explorer
