// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/camera/bin/sensor_cli/debug_client.h"

#include <fidl/fuchsia.camera2.debug/cpp/wire.h>
#include <fidl/fuchsia.hardware.camera/cpp/wire.h>
#include <fidl/fuchsia.io/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async_patterns/testing/cpp/dispatcher_bound.h>
#include <lib/component/incoming/cpp/directory.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <zircon/assert.h>

#include <optional>

#include <gtest/gtest.h>

namespace camera {
namespace {

class FakeDebugServer : public fidl::WireServer<fuchsia_camera2_debug::Debug> {
 public:
  void SetDefaultSensorMode(SetDefaultSensorModeRequestView request,
                            SetDefaultSensorModeCompleter::Sync& completer) override {
    received_mode_ = request->mode;
    completer.Reply(ZX_OK);
  }

  std::optional<uint32_t> received_mode() const { return received_mode_; }

 private:
  std::optional<uint32_t> received_mode_;
};

class FakeCameraDeviceServer : public fidl::WireServer<fuchsia_hardware_camera::Device> {
 public:
  FakeCameraDeviceServer(async_dispatcher_t* dispatcher, FakeDebugServer& debug_server)
      : dispatcher_(dispatcher), debug_server_(debug_server) {}

  void GetChannel(GetChannelRequestView request, GetChannelCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  void GetChannel2(GetChannel2RequestView request, GetChannel2Completer::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  void GetDebugChannel(GetDebugChannelRequestView request,
                       GetDebugChannelCompleter::Sync& completer) override {
    debug_bindings_.AddBinding(dispatcher_, std::move(request->server_end), &debug_server_,
                               fidl::kIgnoreBindingClosure);
  }

 private:
  async_dispatcher_t* dispatcher_;
  FakeDebugServer& debug_server_;
  fidl::ServerBindingGroup<fuchsia_camera2_debug::Debug> debug_bindings_;
};

class FakeIncomingEnvironment {
 public:
  FakeIncomingEnvironment(async_dispatcher_t* dispatcher, bool advertise_device)
      : outgoing_(dispatcher), device_server_(dispatcher, debug_server_) {
    if (advertise_device) {
      fuchsia_hardware_camera::Service::InstanceHandler handler({
          .device = device_bindings_.CreateHandler(&device_server_, dispatcher,
                                                   fidl::kIgnoreBindingClosure),
      });
      ZX_ASSERT(outgoing_.AddService<fuchsia_hardware_camera::Service>(std::move(handler)).is_ok());
    }
  }

  fidl::ClientEnd<fuchsia_io::Directory> ServeOutgoing() {
    auto [client, server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    ZX_ASSERT(outgoing_.Serve(std::move(server)).is_ok());
    return std::move(client);
  }

  std::optional<uint32_t> received_mode() const { return debug_server_.received_mode(); }

 private:
  component::OutgoingDirectory outgoing_;
  FakeDebugServer debug_server_;
  FakeCameraDeviceServer device_server_;
  fidl::ServerBindingGroup<fuchsia_hardware_camera::Device> device_bindings_;
};

TEST(DebugClientTest, StartHandlesMissingControllerDevice) {
  async::Loop server_loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  ASSERT_EQ(server_loop.StartThread("fake-camera-server"), ZX_OK);

  async_patterns::TestDispatcherBound<FakeIncomingEnvironment> env(
      server_loop.dispatcher(), std::in_place, async_patterns::PassDispatcher,
      /*advertise_device=*/false);
  fidl::ClientEnd<fuchsia_io::Directory> outgoing_client =
      env.SyncCall(&FakeIncomingEnvironment::ServeOutgoing);
  zx::result svc_root =
      component::OpenDirectoryAt(outgoing_client, component::OutgoingDirectory::kServiceDirectory);
  ASSERT_EQ(svc_root.status_value(), ZX_OK);

  async::Loop client_loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  DebugClient client(client_loop, std::move(svc_root.value()));
  client.Start(0);
  EXPECT_EQ(client_loop.Run(), ZX_ERR_CANCELED);
}

TEST(DebugClientTest, StartSendsDefaultSensorMode) {
  async::Loop server_loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  ASSERT_EQ(server_loop.StartThread("fake-camera-server"), ZX_OK);

  async_patterns::TestDispatcherBound<FakeIncomingEnvironment> env(
      server_loop.dispatcher(), std::in_place, async_patterns::PassDispatcher,
      /*advertise_device=*/true);
  fidl::ClientEnd<fuchsia_io::Directory> outgoing_client =
      env.SyncCall(&FakeIncomingEnvironment::ServeOutgoing);
  zx::result svc_root =
      component::OpenDirectoryAt(outgoing_client, component::OutgoingDirectory::kServiceDirectory);
  ASSERT_EQ(svc_root.status_value(), ZX_OK);

  async::Loop client_loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  DebugClient client(client_loop, std::move(svc_root.value()));
  constexpr uint32_t kSensorMode = 3;
  client.Start(kSensorMode);
  EXPECT_EQ(client_loop.Run(), ZX_ERR_CANCELED);
  EXPECT_EQ(env.SyncCall(&FakeIncomingEnvironment::received_mode), kSensorMode);
}

}  // namespace
}  // namespace camera
