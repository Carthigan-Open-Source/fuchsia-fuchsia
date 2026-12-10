// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <fcntl.h>
#include <lib/magma/magma_common_defs.h>
#include <sys/ioctl.h>

#include <atomic>
#include <chrono>
#include <cstring>
#include <thread>

#include <gtest/gtest.h>

#include "src/graphics/lib/magma/include/virtio/virtio_magma.h"
#include "src/graphics/lib/magma/src/libmagma_virt/virtmagma.h"

class VirtMagmaUnitTest : public ::testing::Test {
 protected:
  VirtMagmaUnitTest() {}

  ~VirtMagmaUnitTest() override {}

  void SetUp() override {
    fd_ = open("/dev/magma0", O_RDWR);
    ASSERT_GE(fd_, 0);
  }

  void TearDown() override { close(fd_); }

  int fd_;
};

// Bypasses libmagma because passing an invalid buffer would cause a client-side crash.
TEST_F(VirtMagmaUnitTest, GetHandleForInvalidBuffer) {
  virtio_magma_buffer_get_handle_ctrl_t request = {
      .hdr = {.type = VIRTIO_MAGMA_CMD_BUFFER_GET_HANDLE},
      .buffer = 0x12345678abcd1234,
  };
  virtio_magma_buffer_get_handle_resp_t response{};

  virtmagma_ioctl_args_magma_command command = {
      .request_address = reinterpret_cast<uintptr_t>(&request),
      .request_size = sizeof(request),
      .response_address = reinterpret_cast<uintptr_t>(&response),
      .response_size = sizeof(response)};

  int ret = ioctl(fd_, VIRTMAGMA_IOCTL_MAGMA_COMMAND, &command);
  if (ret == -1)
    EXPECT_EQ(errno, EINVAL);
  EXPECT_EQ(response.result_return, 0u);
}

TEST_F(VirtMagmaUnitTest, PollConcurrentReleaseSemaphoreDoesNotUaf) {
  auto send_cmd = [&](auto& req, auto& resp) -> int {
    virtmagma_ioctl_args_magma_command command = {
        .request_address = reinterpret_cast<uintptr_t>(&req),
        .request_size = sizeof(req),
        .response_address = reinterpret_cast<uintptr_t>(&resp),
        .response_size = sizeof(resp),
    };
    return ioctl(fd_, VIRTMAGMA_IOCTL_MAGMA_COMMAND, &command);
  };

  virtio_magma_device_import_ctrl_t import_req = {
      .hdr = {.type = VIRTIO_MAGMA_CMD_DEVICE_IMPORT},
      .device_channel = 0,
  };
  virtio_magma_device_import_resp_t import_resp{};
  ASSERT_EQ(send_cmd(import_req, import_resp), 0) << strerror(errno);
  ASSERT_EQ(static_cast<int32_t>(import_resp.result_return), MAGMA_STATUS_OK);
  const uint64_t device = import_resp.device_out;

  virtio_magma_device_create_connection_ctrl_t conn_req = {
      .hdr = {.type = VIRTIO_MAGMA_CMD_DEVICE_CREATE_CONNECTION},
      .device = device,
  };
  virtio_magma_device_create_connection_resp_t conn_resp{};
  ASSERT_EQ(send_cmd(conn_req, conn_resp), 0) << strerror(errno);
  ASSERT_EQ(static_cast<int32_t>(conn_resp.result_return), MAGMA_STATUS_OK);
  const uint64_t connection = conn_resp.connection_out;

  auto create_semaphore = [&] {
    virtio_magma_connection_create_semaphore_ctrl_t req = {
        .hdr = {.type = VIRTIO_MAGMA_CMD_CONNECTION_CREATE_SEMAPHORE},
        .connection = connection,
    };
    virtio_magma_connection_create_semaphore_resp_t resp{};
    EXPECT_EQ(send_cmd(req, resp), 0) << strerror(errno);
    EXPECT_EQ(static_cast<int32_t>(resp.result_return), MAGMA_STATUS_OK);
    return resp.semaphore_out;
  };

  auto release_semaphore = [&](uint64_t sem) {
    virtio_magma_connection_release_semaphore_ctrl_t req = {
        .hdr = {.type = VIRTIO_MAGMA_CMD_CONNECTION_RELEASE_SEMAPHORE},
        .connection = connection,
        .semaphore = sem,
    };
    virtio_magma_connection_release_semaphore_resp_t resp{};
    EXPECT_EQ(send_cmd(req, resp), 0) << strerror(errno);
  };

  constexpr uint64_t kPollTimeoutNs = 20'000'000;  // 20 ms
  constexpr auto kReleaseDelay = std::chrono::milliseconds(2);
  constexpr int kIterations = 5;

  for (int iter = 0; iter < kIterations; ++iter) {
    const uint64_t victim_sem = create_semaphore();
    ASSERT_NE(victim_sem, 0u);

    magma_poll_item_t item = {};
    item.semaphore = victim_sem;
    item.type = MAGMA_POLL_TYPE_SEMAPHORE;
    item.condition = MAGMA_POLL_CONDITION_SIGNALED;

    std::atomic<bool> start{false};
    std::thread releaser([&] {
      while (!start.load(std::memory_order_acquire)) {
        std::this_thread::yield();
      }
      std::this_thread::sleep_for(kReleaseDelay);
      release_semaphore(victim_sem);
    });

    virtio_magma_poll_ctrl_t poll_req = {
        .hdr = {.type = VIRTIO_MAGMA_CMD_POLL},
        .items = reinterpret_cast<uintptr_t>(&item),
        .count = static_cast<uint32_t>(sizeof(item)),
        .timeout_ns = kPollTimeoutNs,
    };
    virtio_magma_poll_resp_t poll_resp{};

    start.store(true, std::memory_order_release);
    int rc = send_cmd(poll_req, poll_resp);
    releaser.join();

    ASSERT_EQ(rc, 0) << "iter=" << iter << ": " << strerror(errno);
    const int32_t st = static_cast<int32_t>(poll_resp.result_return);
    // With the fix, VIRTIO_MAGMA_CMD_POLL retains Arc<MagmaSemaphore> across
    // magma_poll() and times out cleanly (or sees INVALID_ARGS if release won
    // before lookup). Without the fix, closing the handle mid-wait returns
    // CONNECTION_LOST (ZX_ERR_CANCELED) or INTERNAL_ERROR (ZX_ERR_BAD_HANDLE).
    EXPECT_TRUE(st == MAGMA_STATUS_TIMED_OUT || st == MAGMA_STATUS_INVALID_ARGS)
        << "iter=" << iter << ": unexpected magma_poll status " << st;
  }
}
