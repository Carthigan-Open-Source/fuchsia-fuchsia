// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/virtualization/lib/guest_interaction/interactive_guest/interactive_guest_impl.h"

#include <fidl/fuchsia.virtualization/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/zx/time.h>
#include <unistd.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <string_view>
#include <thread>

#include <gtest/gtest.h>

#include "src/virtualization/lib/guest_interaction/common.h"

namespace interactive_guest {
namespace {

constexpr const char* kTestGuestName = "test-guest";

TEST(WaitForGuestVsockTest, AcceptsConnection) {
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_virtualization::HostVsockAcceptor>::Create();

  zx::result<fbl::unique_fd> wait_result = zx::error(ZX_ERR_INTERNAL);
  std::thread wait_thread(
      [&] { wait_result = WaitForGuestVsock(kTestGuestName, std::move(server_end)); });

  fidl::SyncClient client(std::move(client_end));
  fidl::Result accept_result =
      client->Accept({{.src_cid = 3, .src_port = 1024, .port = GUEST_INTERACTION_PORT}});
  wait_thread.join();

  ASSERT_TRUE(accept_result.is_ok()) << accept_result.error_value().FormatDescription();
  ASSERT_TRUE(wait_result.is_ok()) << wait_result.status_string();

  constexpr std::string_view kPayload = "ping";
  ASSERT_EQ(write(wait_result->get(), kPayload.data(), kPayload.size()),
            static_cast<ssize_t>(kPayload.size()));

  char buf[kPayload.size()] = {};
  size_t actual = 0;
  ASSERT_EQ(accept_result->socket().read(0, buf, sizeof(buf), &actual), ZX_OK);
  EXPECT_EQ(std::string_view(buf, actual), kPayload);
}

TEST(WaitForGuestVsockTest, FailsWhenReplyPeerClosed) {
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_virtualization::HostVsockAcceptor>::Create();

  {
    async::Loop client_loop(&kAsyncLoopConfigNeverAttachToThread);
    fidl::Client client(std::move(client_end), client_loop.dispatcher());
    client->Accept({{.src_cid = 3, .src_port = 1024, .port = GUEST_INTERACTION_PORT}})
        .ThenExactlyOnce([](auto&) {});
  }

  zx_signals_t observed = 0;
  ASSERT_EQ(server_end.channel().wait_one(ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
                                          zx::time::infinite_past(), &observed),
            ZX_OK);
  ASSERT_EQ(observed & (ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED),
            ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED);

  zx::result<fbl::unique_fd> wait_result = WaitForGuestVsock(kTestGuestName, std::move(server_end));
  EXPECT_EQ(wait_result.status_value(), ZX_ERR_PEER_CLOSED);
}

TEST(WaitForGuestVsockTest, FailsWhenPeerClosesBeforeAccept) {
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_virtualization::HostVsockAcceptor>::Create();
  client_end.reset();

  zx::result<fbl::unique_fd> wait_result = WaitForGuestVsock(kTestGuestName, std::move(server_end));
  EXPECT_EQ(wait_result.status_value(), ZX_ERR_PEER_CLOSED);
}

TEST(WaitForGuestVsockTest, TimesOut) {
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_virtualization::HostVsockAcceptor>::Create();

  zx::result<fbl::unique_fd> wait_result =
      WaitForGuestVsock(kTestGuestName, std::move(server_end), zx::msec(1));
  EXPECT_EQ(wait_result.status_value(), ZX_ERR_TIMED_OUT);
}

}  // namespace
}  // namespace interactive_guest
