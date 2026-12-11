// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/virtualization/lib/guest_interaction/interactive_guest/running_guest.h"

#include <fcntl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/fdio/fd.h>
#include <lib/fit/defer.h>
#include <lib/zx/socket.h>
#include <lib/zx/time.h>
#include <zircon/status.h>

#include <future>
#include <optional>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "src/lib/testing/predicates/status.h"

namespace interactive_guest {
namespace {

struct RecordingCommandListener
    : public fidl::AsyncEventHandler<fuchsia_virtualization_guest_interaction::CommandListener> {
  explicit RecordingCommandListener(async_dispatcher_t* dispatcher) {
    auto [client_end, server_end_out] =
        fidl::Endpoints<fuchsia_virtualization_guest_interaction::CommandListener>::Create();
    server_end = std::move(server_end_out);
    client.Bind(std::move(client_end), dispatcher, this);
  }

  fidl::ServerEnd<fuchsia_virtualization_guest_interaction::CommandListener> TakeServerEnd() {
    return std::move(server_end);
  }

  void OnStarted(fidl::Event<fuchsia_virtualization_guest_interaction::CommandListener::OnStarted>&
                     event) override {
    started_status = event.status();
  }

  void OnTerminated(
      fidl::Event<fuchsia_virtualization_guest_interaction::CommandListener::OnTerminated>& event)
      override {
    terminated_status = event.status();
    terminated_return_code = event.return_code();
  }

  void on_fidl_error(fidl::UnbindInfo info) override {
    EXPECT_TRUE(info.is_peer_closed()) << info.FormatDescription();
    peer_closed = true;
  }

  std::optional<zx_status_t> started_status;
  std::optional<zx_status_t> terminated_status;
  std::optional<int32_t> terminated_return_code;
  bool peer_closed = false;
  fidl::ServerEnd<fuchsia_virtualization_guest_interaction::CommandListener> server_end;
  // Declared last so it unbinds before the recorded fields are destroyed.
  fidl::Client<fuchsia_virtualization_guest_interaction::CommandListener> client;
};

fbl::unique_fd CreateSocketFd(zx::socket& peer_out) {
  zx::socket local;
  ZX_ASSERT(zx::socket::create(ZX_SOCKET_STREAM, &local, &peer_out) == ZX_OK);
  fbl::unique_fd fd;
  ZX_ASSERT(fdio_fd_create(local.release(), fd.reset_and_get_address()) == ZX_OK);
  return fd;
}

fidl::ClientEnd<fuchsia_io::File> OpenTestBinaryAsFile() {
  fbl::unique_fd fd(open("/pkg/bin/running_guest_test_bin", O_RDONLY));
  ZX_ASSERT(fd.is_valid());
  zx::handle handle;
  ZX_ASSERT(fdio_fd_transfer(fd.release(), handle.reset_and_get_address()) == ZX_OK);
  return fidl::ClientEnd<fuchsia_io::File>(zx::channel(std::move(handle)));
}

TEST(RunningGuestTest, FileTransfersPropagateStatusesUnchanged) {
  zx::socket peer;
  RunningGuest guest("test-guest", CreateSocketFd(peer),
                     fidl::SyncClient<fuchsia_virtualization::Guest>{});
  auto shutdown_guest = fit::defer([&guest]() { guest.Shutdown(); });

  // Invalid local file handles should propagate their mapped error status directly rather than
  // being double-translated into a generic error.
  std::optional<zx_status_t> invalid_get_status;
  guest.GetFile("/remote/source", fidl::ClientEnd<fuchsia_io::File>{},
                [&invalid_get_status](zx_status_t status) { invalid_get_status = status; });
  ASSERT_TRUE(invalid_get_status.has_value());
  EXPECT_STATUS(*invalid_get_status, ZX_ERR_ACCESS_DENIED);

  std::optional<zx_status_t> invalid_put_status;
  guest.PutFile(fidl::ClientEnd<fuchsia_io::File>{}, "/remote/dest",
                [&invalid_put_status](zx_status_t status) { invalid_put_status = status; });
  ASSERT_TRUE(invalid_put_status.has_value());
  EXPECT_STATUS(*invalid_put_status, ZX_ERR_IO);

  // Transport-level gRPC failures should likewise propagate as ZX_ERR_PEER_CLOSED.
  peer.reset();

  std::promise<zx_status_t> put_promise;
  guest.PutFile(OpenTestBinaryAsFile(), "/remote/dest",
                [&put_promise](zx_status_t status) { put_promise.set_value(status); });
  EXPECT_STATUS(put_promise.get_future().get(), ZX_ERR_PEER_CLOSED);

  std::promise<zx_status_t> get_promise;
  guest.GetFile("/remote/source", OpenTestBinaryAsFile(),
                [&get_promise](zx_status_t status) { get_promise.set_value(status); });
  EXPECT_STATUS(get_promise.get_future().get(), ZX_ERR_PEER_CLOSED);
}

TEST(RunningGuestTest, ExecutePropagatesTransportFailure) {
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  RecordingCommandListener listener(loop.dispatcher());

  zx::socket peer;
  RunningGuest guest("test-guest", CreateSocketFd(peer),
                     fidl::SyncClient<fuchsia_virtualization::Guest>{});
  auto shutdown_guest = fit::defer([&guest]() { guest.Shutdown(); });

  peer.reset();

  zx::socket stdin_writer, stdin_reader;
  zx::socket stdout_writer, stdout_reader;
  zx::socket stderr_writer, stderr_reader;
  ASSERT_OK(zx::socket::create(ZX_SOCKET_STREAM, &stdin_writer, &stdin_reader));
  ASSERT_OK(zx::socket::create(ZX_SOCKET_STREAM, &stdout_writer, &stdout_reader));
  ASSERT_OK(zx::socket::create(ZX_SOCKET_STREAM, &stderr_writer, &stderr_reader));

  guest.Execute("echo hello", {}, std::move(stdin_reader), std::move(stdout_writer),
                std::move(stderr_writer), listener.TakeServerEnd());

  zx::time deadline = zx::deadline_after(zx::sec(10));
  while (!listener.started_status.has_value() || !listener.terminated_status.has_value() ||
         !listener.peer_closed) {
    ASSERT_OK(loop.Run(deadline, /*once=*/true));
  }

  ASSERT_TRUE(listener.started_status.has_value());
  // StartCall() only queues SendInitialMetadata on the direct chttp2 transport, so it may complete
  // with ZX_OK before the background reader observes peer closure, or with ZX_ERR_INTERNAL if the
  // stream is already closed for writes.
  EXPECT_TRUE(*listener.started_status == ZX_OK || *listener.started_status == ZX_ERR_INTERNAL)
      << zx_status_get_string(*listener.started_status);
  ASSERT_TRUE(listener.terminated_status.has_value());
  EXPECT_STATUS(*listener.terminated_status, ZX_ERR_PEER_CLOSED);
  ASSERT_TRUE(listener.terminated_return_code.has_value());
  EXPECT_EQ(*listener.terminated_return_code, 0);
}

}  // namespace
}  // namespace interactive_guest
