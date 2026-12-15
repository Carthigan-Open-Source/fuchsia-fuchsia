// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "integration_test_lib.h"

#include <fidl/fuchsia.kernel/cpp/fidl.h>
#include <fidl/fuchsia.logger/cpp/fidl.h>
#include <fidl/fuchsia.net.stack/cpp/fidl.h>
#include <fidl/fuchsia.net.virtualization/cpp/fidl.h>
#include <fidl/fuchsia.scheduler/cpp/fidl.h>
#include <fidl/fuchsia.sysinfo/cpp/fidl.h>
#include <fidl/fuchsia.sysmem/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <fidl/fuchsia.tracing.provider/cpp/fidl.h>
#include <fidl/fuchsia.virtualization.guest.interaction/cpp/fidl.h>
#include <fidl/fuchsia.virtualization/cpp/fidl.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/socket.h>

#include "src/lib/testing/predicates/status.h"
#include "src/virtualization/lib/guest_interaction/common.h"

void GuestInteractionTest::SetUp() {
  using component_testing::ChildRef;
  using component_testing::Directory;
  using component_testing::ParentRef;
  using component_testing::Protocol;
  using component_testing::RealmBuilder;
  using component_testing::RealmRoot;
  using component_testing::Route;

  // Launch the Debian guest
  constexpr auto kFakeNetstackComponentName = "fake_netstack";
  constexpr auto kDebianGuestManagerUrl = "debian_guest_manager#meta/debian_guest_manager.cm";

  constexpr auto kGuestManagerName = "guest_manager";

  auto [acceptor_client, acceptor_server] =
      fidl::Endpoints<fuchsia_virtualization::HostVsockAcceptor>::Create();

  fuchsia_virtualization::GuestConfig cfg;
  cfg.virtio_gpu(false);
  cfg.vsock_listeners().emplace().emplace_back(GUEST_INTERACTION_PORT, std::move(acceptor_client));

  auto realm_builder = RealmBuilder::Create();
  realm_builder.AddChild(kGuestManagerName, kDebianGuestManagerUrl);
  realm_builder.AddLocalChild(kFakeNetstackComponentName,
                              [&]() { return fake_netstack_.NewComponent(); });

  realm_builder
      .AddRoute(
          Route{.capabilities = {
                    Protocol{fidl::DiscoverableProtocolName<fuchsia_logger::LogSink>},
                    Protocol{fidl::DiscoverableProtocolName<fuchsia_kernel::HypervisorResource>},
                    Protocol{fidl::DiscoverableProtocolName<fuchsia_kernel::VmexResource>},
                    Protocol{fidl::DiscoverableProtocolName<fuchsia_sysinfo::SysInfo>},
                    Protocol{fidl::DiscoverableProtocolName<fuchsia_sysmem::Allocator>},
                    Protocol{fidl::DiscoverableProtocolName<fuchsia_sysmem2::Allocator>},
                    Protocol{fidl::DiscoverableProtocolName<fuchsia_tracing_provider::Registry>},
                    Protocol{fidl::DiscoverableProtocolName<fuchsia_scheduler::RoleManager>},
                },
                .source = {ParentRef()},
                .targets = {ChildRef{kGuestManagerName}}})
      .AddRoute(
          Route{.capabilities = {
                    Protocol{fidl::DiscoverableProtocolName<fuchsia_net_virtualization::Control>},
                },
                .source = {ChildRef{kFakeNetstackComponentName}},
                .targets = {ChildRef{kGuestManagerName}}})
      .AddRoute(Route{
          .capabilities = {
              Protocol{fidl::DiscoverableProtocolName<fuchsia_virtualization::DebianGuestManager>},
          },
          .source = ChildRef{kGuestManagerName},
          .targets = {ParentRef()}});

  realm_root_ = realm_builder.Build(dispatcher());

  zx::result client_end =
      realm_root_->component().Connect<fuchsia_virtualization::DebianGuestManager>();
  ASSERT_OK(client_end.status_value());
  guest_manager_.Bind(std::move(*client_end));

  zx::result endpoints = fidl::CreateEndpoints<fuchsia_virtualization::Guest>();
  ASSERT_OK(endpoints.status_value());

  FX_LOGS(INFO) << "Starting Debian Guest";
  fidl::Result<fuchsia_virtualization::DebianGuestManager::Launch> res = guest_manager_->Launch(
      {{.guest_config = std::move(cfg), .controller = std::move(endpoints->server)}});
  ASSERT_TRUE(res.is_ok()) << res.error_value().FormatDescription();

  bool acceptor_closed = false;
  class Acceptor final : public fidl::Server<fuchsia_virtualization::HostVsockAcceptor> {
   public:
    explicit Acceptor(zx::socket& client_socket) : client_socket_(client_socket) {}

    void Accept(AcceptRequest& request, AcceptCompleter::Sync& completer) override {
      zx::socket client, device;
      if (zx_status_t status = zx::socket::create(ZX_SOCKET_STREAM, &client, &device);
          status != ZX_OK) {
        EXPECT_OK(status);
        completer.Close(status);
        return;
      }
      completer.Reply(
          fit::ok(fuchsia_virtualization::HostVsockAcceptorAcceptResponse(std::move(device))));
      client_socket_ = std::move(client);
    }

   private:
    zx::socket& client_socket_;
  } acceptor(vsock_socket_);

  fidl::ServerBinding binding(dispatcher(), std::move(acceptor_server), &acceptor,
                              [&](fidl::UnbindInfo) { acceptor_closed = true; });

  FX_LOGS(INFO) << "Waiting for guest_interaction_daemon over vsock";
  RunLoopUntil([&]() { return vsock_socket_.is_valid() || acceptor_closed; });
  ASSERT_FALSE(acceptor_closed)
      << "HostVsockAcceptor closed before guest_interaction_daemon connected";
  ASSERT_TRUE(vsock_socket_.is_valid());
}

void GuestInteractionTest::TearDown() {
  vsock_socket_.reset();
  guest_manager_ = {};
  if (realm_root_) {
    bool complete = false;
    realm_root_->Teardown([&](fit::result<fuchsia::component::Error> result) { complete = true; });
    RunLoopUntil([&]() { return complete; });
    realm_root_.reset();
  }
}
