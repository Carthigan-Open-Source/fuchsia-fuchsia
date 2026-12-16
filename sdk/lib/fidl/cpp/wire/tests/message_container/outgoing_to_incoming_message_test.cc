// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fidl/cpp/wire/internal/transport_channel.h>
#include <lib/fidl/cpp/wire/message.h>
#include <lib/zx/event.h>

#include <cstring>
#include <iterator>

#include <gtest/gtest.h>

#ifdef __Fuchsia__
#include <lib/fdio/spawn.h>
#include <lib/fit/defer.h>
#include <lib/zx/job.h>
#include <lib/zx/process.h>
#include <unistd.h>
#include <zircon/syscalls/policy.h>

#include <cstdlib>
#include <string>
#include <string_view>
#include <vector>

#include "sdk/lib/fidl/cpp/wire/tests/types_test_utils.h"
#endif

// Test that |OutgoingToEncodedMessage| concatenates iovec elements correctly.
TEST(OutgoingToEncodedMessage, IovecMessage) {
  uint8_t bytes1[8] = {
      0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08,
  };
  uint8_t bytes2[8] = {
      0xff, 0x00, 0xff, 0x00, 0xff, 0x00, 0xff, 0x00,
  };
  zx_channel_iovec_t iovecs[2] = {
      {.buffer = bytes1, .capacity = std::size(bytes1), .reserved = 0},
      {.buffer = bytes2, .capacity = std::size(bytes2), .reserved = 0},
  };
  auto msg = fidl::OutgoingMessage::Create_InternalMayBreak({
      .transport_vtable = &fidl::internal::ChannelTransport::VTable,
      .iovecs = iovecs,
      .num_iovecs = std::size(iovecs),
  });
  auto result = fidl::OutgoingToEncodedMessage(msg);
  ASSERT_EQ(ZX_OK, result.status());
  ASSERT_EQ(std::size(bytes1) + std::size(bytes2), result.message().bytes().size());
  EXPECT_EQ(0, memcmp(result.message().bytes().data(), bytes1, std::size(bytes1)));
  EXPECT_EQ(0, memcmp(&result.message().bytes()[std::size(bytes1)], bytes2, std::size(bytes2)));
  ASSERT_EQ(0u, result.message().num_handles());
}

TEST(OutgoingToEncodedMessage, LargeMessage) {
  constexpr uint32_t kLargeMessageSize = 1024 * 1024;  // 1 MiB
  std::vector<uint8_t> bytes(kLargeMessageSize);
  for (size_t i = 0; i < kLargeMessageSize; i++) {
    bytes[i] = i % 0xFF;
  }
  zx_channel_iovec_t iovecs[] = {
      {
          .buffer = bytes.data(),
          .capacity = kLargeMessageSize,
      },
  };
  auto msg = fidl::OutgoingMessage::Create_InternalMayBreak({
      .transport_vtable = &fidl::internal::ChannelTransport::VTable,
      .iovecs = iovecs,
      .num_iovecs = std::size(iovecs),
  });
  auto result = fidl::OutgoingToEncodedMessage(msg);
  ASSERT_EQ(ZX_OK, result.status());
  EXPECT_EQ(bytes, std::vector(result.message().bytes().begin(), result.message().bytes().end()));
}

#ifdef __Fuchsia__
namespace {

constexpr char kStrictHandlePolicyChildEnv[] = "FIDL_STRICT_HANDLE_POLICY_CHILD";

// Re-runs the current gtest case in a child job that kills the process on any
// ZX_POL_BAD_HANDLE violation (such as double-closing a handle).
void RunCurrentTestUnderStrictHandlePolicy() {
  zx::job test_job;
  ASSERT_EQ(ZX_OK, zx::job::create(*zx::job::default_job(), 0, &test_job));
  auto kill_job = fit::defer([&test_job]() { test_job.kill(); });
  constexpr zx_policy_basic_v2_t kPolicy[] = {
      {
          .condition = ZX_POL_BAD_HANDLE,
          .action = ZX_POL_ACTION_KILL,
          .flags = ZX_POL_OVERRIDE_DENY,
      },
  };
  ASSERT_EQ(ZX_OK, test_job.set_policy(ZX_JOB_POL_RELATIVE, ZX_JOB_POL_BASIC_V2, kPolicy,
                                       std::size(kPolicy)));

  const ::testing::TestInfo* test_info = ::testing::UnitTest::GetInstance()->current_test_info();
  ASSERT_NE(nullptr, test_info);
  const char* root_dir = getenv("TEST_ROOT_DIR");
  const std::string binary_path = std::string(root_dir != nullptr ? root_dir : "") +
                                  "/pkg/test/fidl_cpp_wire_message_container_tests";
  const std::string filter_arg =
      std::string("--gtest_filter=") + test_info->test_suite_name() + "." + test_info->name();
  const char* argv[] = {binary_path.c_str(), filter_arg.c_str(), nullptr};

  std::vector<std::string> env_storage;
  if (environ != nullptr) {
    for (char** entry = environ; *entry != nullptr; ++entry) {
      std::string_view var(*entry);
      if (var.substr(0, 6) != "GTEST_" &&
          var.substr(0, std::string_view(kStrictHandlePolicyChildEnv).size()) !=
              kStrictHandlePolicyChildEnv) {
        env_storage.emplace_back(var);
      }
    }
  }
  env_storage.emplace_back(std::string(kStrictHandlePolicyChildEnv) + "=1");
  std::vector<const char*> envp;
  envp.reserve(env_storage.size() + 1);
  for (const std::string& entry : env_storage) {
    envp.push_back(entry.c_str());
  }
  envp.push_back(nullptr);

  zx::process process;
  char err_msg[FDIO_SPAWN_ERR_MSG_MAX_LENGTH] = {};
  zx_status_t status = fdio_spawn_etc(
      test_job.get(), FDIO_SPAWN_CLONE_ALL, binary_path.c_str(), argv, envp.data(),
      /*action_count=*/0, /*actions=*/nullptr, process.reset_and_get_address(), err_msg);
  ASSERT_EQ(ZX_OK, status) << err_msg;

  ASSERT_EQ(ZX_OK, process.wait_one(ZX_PROCESS_TERMINATED, zx::time::infinite(), nullptr));
  zx_info_process_t proc_info = {};
  ASSERT_EQ(ZX_OK,
            process.get_info(ZX_INFO_PROCESS, &proc_info, sizeof(proc_info), nullptr, nullptr));
  EXPECT_EQ(0, proc_info.return_code);
}

}  // namespace

// Test that |OutgoingToEncodedMessage| converts handle metadata.
TEST(OutgoingToEncodedMessage, Handles) {
  uint8_t bytes[8] = {
      0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08,
  };
  zx::event ev;
  ASSERT_EQ(ZX_OK, zx::event::create(0, &ev));
  zx_handle_t handle = ev.get();
  fidl_channel_handle_metadata_t handle_metadata = {
      .obj_type = ZX_OBJ_TYPE_EVENT,
      .rights = ZX_DEFAULT_EVENT_RIGHTS,
  };
  zx_channel_iovec_t iovecs[1] = {
      {.buffer = bytes, .capacity = std::size(bytes), .reserved = 0},
  };
  auto msg = fidl::OutgoingMessage::Create_InternalMayBreak({
      .transport_vtable = &fidl::internal::ChannelTransport::VTable,
      .iovecs = iovecs,
      .num_iovecs = std::size(iovecs),
      .handles = &handle,
      .handle_metadata = reinterpret_cast<fidl_handle_metadata_t*>(&handle_metadata),
      .num_handles = 1,
  });
  auto result = fidl::OutgoingToEncodedMessage(msg);
  ASSERT_EQ(ZX_OK, result.status());
  fidl::EncodedMessage& output = result.message();
  EXPECT_EQ(output.bytes().size(), std::size(bytes));
  EXPECT_EQ(0, memcmp(output.bytes().data(), bytes, output.bytes().size()));
  EXPECT_EQ(output.num_handles(), 1u);
  EXPECT_EQ(output.handles()[0], ev.get());
  fidl_channel_handle_metadata_t* out_handle_metadata =
      output.handle_metadata<fidl::internal::ChannelTransport>();
  EXPECT_EQ(out_handle_metadata[0].obj_type, handle_metadata.obj_type);
  EXPECT_EQ(out_handle_metadata[0].rights, handle_metadata.rights);
}

// Test that |OutgoingToEncodedMessage| rejects handles with wrong type.
TEST(OutgoingToEncodedMessage, HandlesWrongType) {
  uint8_t bytes[16];
  memset(bytes, 0, std::size(bytes));
  zx::event ev;
  ASSERT_EQ(ZX_OK, zx::event::create(0, &ev));
  zx_handle_t handle = ev.get();
  fidl_channel_handle_metadata_t handle_metadata = {
      .obj_type = ZX_OBJ_TYPE_CHANNEL,
      .rights = ZX_RIGHT_SAME_RIGHTS,
  };
  zx_channel_iovec_t iovecs[] = {
      {.buffer = bytes, .capacity = std::size(bytes), .reserved = 0},
  };
  auto msg = fidl::OutgoingMessage::Create_InternalMayBreak({
      .transport_vtable = &fidl::internal::ChannelTransport::VTable,
      .iovecs = iovecs,
      .num_iovecs = std::size(iovecs),
      .handles = &handle,
      .handle_metadata = reinterpret_cast<fidl_handle_metadata_t*>(&handle_metadata),
      .num_handles = 1,
  });
  auto result = fidl::OutgoingToEncodedMessage(msg);
  ASSERT_EQ(ZX_ERR_INVALID_ARGS, result.status());
  ASSERT_EQ(fidl::Reason::kEncodeError, result.error().reason());
}

// Test that |OutgoingToEncodedMessage| rejects handles with too few rights.
TEST(OutgoingToEncodedMessage, HandlesWrongRights) {
  uint8_t bytes[16];
  memset(bytes, 0, std::size(bytes));
  zx::event ev;
  ASSERT_EQ(ZX_OK, zx::event::create(0, &ev));
  zx_handle_t handle = ev.get();
  fidl_channel_handle_metadata_t handle_metadata = {
      .obj_type = ZX_OBJ_TYPE_EVENT,
      .rights = ZX_RIGHT_DESTROY,
  };
  zx_channel_iovec_t iovecs[1] = {
      {.buffer = bytes, .capacity = std::size(bytes), .reserved = 0},
  };
  auto msg = fidl::OutgoingMessage::Create_InternalMayBreak({
      .transport_vtable = &fidl::internal::ChannelTransport::VTable,
      .iovecs = iovecs,
      .num_iovecs = std::size(iovecs),
      .handles = &handle,
      .handle_metadata = reinterpret_cast<fidl_handle_metadata_t*>(&handle_metadata),
      .num_handles = 1,
  });
  auto result = fidl::OutgoingToEncodedMessage(msg);
  ASSERT_EQ(ZX_ERR_INVALID_ARGS, result.status());
  ASSERT_EQ(fidl::Reason::kEncodeError, result.error().reason());
}

// Test that |OutgoingToEncodedMessage| closes every open handle exactly once
// (with no double-closes and no leaks) when handle validation fails at any
// index, including when earlier handles had their rights reduced in place.
TEST(OutgoingToEncodedMessage, MultipleHandlesFailureClosesHandlesOnce) {
  if (getenv(kStrictHandlePolicyChildEnv) == nullptr) {
    RunCurrentTestUnderStrictHandlePolicy();
    return;
  }

  auto make_event = [](wire_types_test_utils::HandleChecker& checker) -> zx_handle_t {
    zx::event ev;
    EXPECT_EQ(ZX_OK, zx::event::create(0, &ev));
    checker.AddEvent(ev);
    return ev.release();
  };

  auto check_failure = [](const std::vector<zx_handle_t>& initial_handles,
                          std::vector<fidl_channel_handle_metadata_t> metadata,
                          zx_status_t expected_status,
                          wire_types_test_utils::HandleChecker& checker) {
    ASSERT_EQ(initial_handles.size(), metadata.size());
    std::vector<zx_handle_t> handles = initial_handles;
    uint8_t bytes[16] = {};
    zx_channel_iovec_t iovecs[] = {
        {.buffer = bytes, .capacity = std::size(bytes), .reserved = 0},
    };
    {
      auto msg = fidl::OutgoingMessage::Create_InternalMayBreak({
          .transport_vtable = &fidl::internal::ChannelTransport::VTable,
          .iovecs = iovecs,
          .num_iovecs = std::size(iovecs),
          .handles = handles.data(),
          .handle_metadata = reinterpret_cast<fidl_handle_metadata_t*>(metadata.data()),
          .num_handles = static_cast<uint32_t>(handles.size()),
      });
      auto result = fidl::OutgoingToEncodedMessage(msg);
      ASSERT_EQ(expected_status, result.status());
      EXPECT_EQ(fidl::Reason::kEncodeError, result.error().reason());
      EXPECT_EQ(0u, msg.handle_actual());
    }
    checker.CheckEvents();
  };

  {
    SCOPED_TRACE("Failure at index 0 with trailing handle");
    wire_types_test_utils::HandleChecker checker;
    check_failure({make_event(checker), make_event(checker)},
                  {
                      {.obj_type = ZX_OBJ_TYPE_EVENT, .rights = ZX_RIGHT_DESTROY},
                      {.obj_type = ZX_OBJ_TYPE_EVENT, .rights = ZX_DEFAULT_EVENT_RIGHTS},
                  },
                  ZX_ERR_INVALID_ARGS, checker);
  }

  {
    SCOPED_TRACE("Failure at middle index due to missing rights");
    wire_types_test_utils::HandleChecker checker;
    check_failure({make_event(checker), make_event(checker), make_event(checker)},
                  {
                      {.obj_type = ZX_OBJ_TYPE_EVENT, .rights = ZX_DEFAULT_EVENT_RIGHTS},
                      {.obj_type = ZX_OBJ_TYPE_EVENT, .rights = ZX_RIGHT_DESTROY},
                      {.obj_type = ZX_OBJ_TYPE_EVENT, .rights = ZX_DEFAULT_EVENT_RIGHTS},
                  },
                  ZX_ERR_INVALID_ARGS, checker);
  }

  {
    SCOPED_TRACE("Failure at middle index due to wrong type after rights reduction");
    wire_types_test_utils::HandleChecker checker;
    check_failure({make_event(checker), make_event(checker), make_event(checker)},
                  {
                      {.obj_type = ZX_OBJ_TYPE_EVENT, .rights = ZX_RIGHT_WAIT},
                      {.obj_type = ZX_OBJ_TYPE_CHANNEL, .rights = ZX_RIGHT_SAME_RIGHTS},
                      {.obj_type = ZX_OBJ_TYPE_EVENT, .rights = ZX_DEFAULT_EVENT_RIGHTS},
                  },
                  ZX_ERR_INVALID_ARGS, checker);
  }

  {
    SCOPED_TRACE("Failure at final index after multiple valid handles");
    wire_types_test_utils::HandleChecker checker;
    check_failure({make_event(checker), make_event(checker), make_event(checker)},
                  {
                      {.obj_type = ZX_OBJ_TYPE_EVENT, .rights = ZX_DEFAULT_EVENT_RIGHTS},
                      {.obj_type = ZX_OBJ_TYPE_EVENT, .rights = ZX_RIGHT_WAIT},
                      {.obj_type = ZX_OBJ_TYPE_EVENT, .rights = ZX_RIGHT_DESTROY},
                  },
                  ZX_ERR_INVALID_ARGS, checker);
  }

  {
    SCOPED_TRACE("Failure at index 2 after ZX_RIGHT_SAME_RIGHTS and reduction to ZX_RIGHT_NONE");
    wire_types_test_utils::HandleChecker checker;
    check_failure(
        {make_event(checker), make_event(checker), make_event(checker), make_event(checker)},
        {
            {.obj_type = ZX_OBJ_TYPE_EVENT, .rights = ZX_RIGHT_SAME_RIGHTS},
            {.obj_type = ZX_OBJ_TYPE_EVENT, .rights = ZX_RIGHT_NONE},
            {.obj_type = ZX_OBJ_TYPE_CHANNEL, .rights = ZX_RIGHT_SAME_RIGHTS},
            {.obj_type = ZX_OBJ_TYPE_EVENT, .rights = ZX_DEFAULT_EVENT_RIGHTS},
        },
        ZX_ERR_INVALID_ARGS, checker);
  }
}
#endif
