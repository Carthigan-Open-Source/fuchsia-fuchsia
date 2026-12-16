// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/bringup/bin/critical-services/storage-watchdog/wedge_dump.h"

#include <fidl/fuchsia.driver.development/cpp/fidl.h>
#include <fidl/fuchsia.driver.development/cpp/test_base.h>
#include <fidl/fuchsia.driver.framework/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/zx/clock.h>

#include <deque>
#include <functional>
#include <string>
#include <string_view>
#include <unordered_map>
#include <vector>

#include <gtest/gtest.h>

#include "src/bringup/bin/critical-services/storage-watchdog/archivist_snapshot.h"
#include "src/bringup/bin/critical-services/storage-watchdog/diagnostics_text.h"

namespace storage_watchdog {
namespace {

namespace fdf = fuchsia_driver_framework;
namespace fdd = fuchsia_driver_development;

class FakeNodeInfoIterator final : public fidl::Server<fdd::NodeInfoIterator> {
 public:
  FakeNodeInfoIterator(std::deque<std::vector<fdd::NodeInfo>> batches, bool hang_get_next,
                       std::vector<GetNextCompleter::Async>* held_completers)
      : batches_(std::move(batches)),
        hang_get_next_(hang_get_next),
        held_completers_(held_completers) {}

  void GetNext(GetNextCompleter::Sync& completer) override {
    if (hang_get_next_) {
      if (held_completers_) {
        held_completers_->push_back(completer.ToAsync());
      }
      return;
    }
    if (batches_.empty()) {
      completer.Reply({{}});
      return;
    }
    std::vector<fdd::NodeInfo> next = std::move(batches_.front());
    batches_.pop_front();
    completer.Reply({std::move(next)});
  }

 private:
  std::deque<std::vector<fdd::NodeInfo>> batches_;
  bool hang_get_next_ = false;
  std::vector<GetNextCompleter::Async>* held_completers_ = nullptr;
};

class FakeDriverManager final : public fidl::testing::TestBase<fdd::Manager> {
 public:
  using Handler = std::function<void(const RunHealthCheckRequest&, RunHealthCheckCompleter::Sync&)>;

  void SetNodes(std::vector<fdd::NodeInfo> nodes) { batches_ = {std::move(nodes)}; }

  void SetNodeBatches(std::deque<std::vector<fdd::NodeInfo>> batches) {
    batches_ = std::move(batches);
  }

  void SetHangGetNext(
      bool hang,
      std::vector<fidl::Server<fdd::NodeInfoIterator>::GetNextCompleter::Async>* held_completers) {
    hang_get_next_ = hang;
    held_iter_completers_ = held_completers;
  }

  void SetHandler(std::string moniker, Handler handler) {
    handlers_[std::move(moniker)] = std::move(handler);
  }

  const std::vector<std::pair<std::string, fdf::HealthCheckRequest>>& Calls() const {
    return calls_;
  }

  void Bind(async_dispatcher_t* dispatcher, fidl::ServerEnd<fdd::Manager> server_end) {
    dispatcher_ = dispatcher;
    fidl::BindServer(dispatcher, std::move(server_end), this);
  }

  void GetNodeInfo(GetNodeInfoRequest& request, GetNodeInfoCompleter::Sync&) override {
    auto iterator =
        std::make_unique<FakeNodeInfoIterator>(batches_, hang_get_next_, held_iter_completers_);
    fidl::BindServer(dispatcher_, std::move(request.iterator()), std::move(iterator));
  }

  void RunHealthCheck(RunHealthCheckRequest& request,
                      RunHealthCheckCompleter::Sync& completer) override {
    calls_.emplace_back(request.moniker(), request.request());
    if (auto it = handlers_.find(request.moniker()); it != handlers_.end()) {
      it->second(request, completer);
      return;
    }
    fdf::HealthCheckResponse response;
    completer.Reply(fit::ok(std::move(response)));
  }

  void NotImplemented_(const std::string&, fidl::CompleterBase& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  void handle_unknown_method(fidl::UnknownMethodMetadata<fdd::Manager>,
                             fidl::UnknownMethodCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

 private:
  async_dispatcher_t* dispatcher_ = nullptr;
  std::deque<std::vector<fdd::NodeInfo>> batches_;
  bool hang_get_next_ = false;
  std::vector<fidl::Server<fdd::NodeInfoIterator>::GetNextCompleter::Async>* held_iter_completers_ =
      nullptr;
  std::unordered_map<std::string, Handler> handlers_;
  std::vector<std::pair<std::string, fdf::HealthCheckRequest>> calls_;
};

fdd::NodeInfo MakeNode(std::string moniker, std::string url, bool running = true,
                       bool quarantined = false) {
  fdd::NodeInfo node;
  node.moniker(std::move(moniker));
  node.bound_driver_url(std::move(url));
  node.is_running(running);
  node.quarantined(quarantined);
  return node;
}

TEST(WedgeDumpTest, RunsFastHealthCheckBeforeArchivistSnapshotAndReportsUnhealthyDrivers) {
  bool nvme_checked = false;
  bool ufs_checked = false;
  FakeDriverManager fake_manager;
  async::Loop server_loop(&kAsyncLoopConfigNoAttachToCurrentThread);

  // Serve nodes across multiple GetNext pages, including an unbound node, a quarantined node,
  // and a packaged (fuchsia-pkg://) driver that must be skipped to avoid pager faults.
  fake_manager.SetNodeBatches({
      {
          MakeNode("unbound-child", "unbound", /*running=*/false),
          MakeNode("quarantined-node", "fuchsia-boot:///q#meta/q.cm", /*running=*/true,
                   /*quarantined=*/true),
          MakeNode("packaged-wlan", "fuchsia-pkg://fuchsia.com/wlan#meta/wlan.cm"),
          MakeNode("ramdisk", "fuchsia-boot:///ramdisk#meta/ramdisk.cm"),
      },
      {
          MakeNode("sdmmc", "fuchsia-boot:///sdmmc#meta/sdmmc.cm"),
          MakeNode("nvme-1000", "fuchsia-boot:///nvme#meta/nvme.cm"),
          MakeNode("ufs-3c400000", "fuchsia-boot:///ufs#meta/ufs.cm"),
      },
  });

  fake_manager.SetHandler("nvme-1000", [&](const FakeDriverManager::RunHealthCheckRequest&,
                                           FakeDriverManager::RunHealthCheckCompleter::Sync& c) {
    nvme_checked = true;
    c.Reply(fit::error(fdf::HealthCheckError::kTimeout));
  });

  fake_manager.SetHandler(
      "ufs-3c400000", [&](const FakeDriverManager::RunHealthCheckRequest&,
                          FakeDriverManager::RunHealthCheckCompleter::Sync& completer) {
        ufs_checked = true;
        // Return a DEGRADED condition followed by an UNHEALTHY condition with quotes/newlines;
        // the UNHEALTHY primary condition must win and be sanitized.
        fdf::HealthCondition degraded;
        degraded.status(fdf::HealthStatus::kDegraded);
        degraded.reason_code("THERMAL_THROTTLE");
        degraded.message("warm");

        fdf::HealthCondition unhealthy;
        unhealthy.status(fdf::HealthStatus::kUnhealthy);
        unhealthy.reason_code("UIC_LINK_LOST");
        unhealthy.message("uic \"link\" lost\nnow");

        fdf::HealthCheckResponse response;
        response.conditions(std::vector{std::move(degraded), std::move(unhealthy)});
        completer.Reply(fit::ok(std::move(response)));
      });

  fake_manager.SetHandler("ramdisk", [](const FakeDriverManager::RunHealthCheckRequest&,
                                        FakeDriverManager::RunHealthCheckCompleter::Sync& c) {
    c.Reply(fit::error(fdf::HealthCheckError::kNotSupported));
  });

  auto [client_end, server_end] = fidl::Endpoints<fdd::Manager>::Create();
  fake_manager.Bind(server_loop.dispatcher(), std::move(server_end));
  ASSERT_EQ(server_loop.StartThread("fake-driver-manager"), ZX_OK);

  bool archivist_called = false;
  WedgeDumpOptions options{
      .health_check_timeout = zx::sec(2),
      .archivist_timeout = zx::sec(2),
      .driver_manager = std::move(client_end),
      .take_archivist_snapshots = [&](zx::time) {
        archivist_called = true;
        EXPECT_TRUE(nvme_checked);
        EXPECT_TRUE(ufs_checked);

        const std::vector<std::string> inspect_batches = {
            R"([{"moniker": "bootstrap/boot-drivers:nvme-1000",
                    "payload": {"root": {"tx_pending": 4}}}])",
        };
        ArchivistSnapshots snapshots;
        snapshots.logs.summary = "logs: 1 batches, 1 lines";
        snapshots.logs.lines = {
            "[00010.000][driver_manager][W] [DHC][TIMEOUT] node=nvme-1000 "
            "level=FAST reason=DISPATCHER_TIMEOUT",
        };
        snapshots.inspect.lines = InspectLines(inspect_batches, 10'000, 10'000);
        snapshots.inspect.summary =
            "inspect: 1 batches, " + std::to_string(snapshots.inspect.lines.size()) + " lines";
        return snapshots;
      },
  };

  const std::string dump = BuildWedgeDump(
      "pager fault timed out", "STORAGE WATCHDOG: fxfs (42): 2 threads\n", 0, std::move(options));
  server_loop.Shutdown();

  EXPECT_TRUE(archivist_called);
  const auto& calls = fake_manager.Calls();
  ASSERT_EQ(calls.size(), 4u);
  for (const auto& [moniker, level] : calls) {
    EXPECT_EQ(level, fdf::HealthCheckRequest::kFast);
    EXPECT_NE(moniker, "unbound-child");
    EXPECT_NE(moniker, "quarantined-node");
    EXPECT_NE(moniker, "packaged-wlan");
  }

  EXPECT_NE(dump.find("STORAGE WATCHDOG: health_checks: 4 checked (1 ok, 1 no-info, 2 "
                      "problems), 2 lines, printing 2\n"),
            std::string::npos)
      << dump;
  EXPECT_NE(dump.find("health_check nvme-1000: ERROR=TIMEOUT\n"), std::string::npos) << dump;
  EXPECT_NE(dump.find("health_check ufs-3c400000: UNHEALTHY reason=UIC_LINK_LOST "
                      "msg=\"uic 'link' lost now\"\n"),
            std::string::npos)
      << dump;
  EXPECT_NE(dump.find(R"(inspect bootstrap/boot-drivers:nvme-1000: {"root":{"tx_pending":4}})"),
            std::string::npos)
      << dump;
}

TEST(WedgeDumpTest, UnresponsiveOrMissingManagerDoesNotStallWedgeDump) {
  // Case 1: Manager responds to one driver, hangs forever on nvme-1000; Run(deadline) times out.
  {
    std::vector<FakeDriverManager::RunHealthCheckCompleter::Async> held_hc_completers;
    FakeDriverManager fake_manager;
    async::Loop server_loop(&kAsyncLoopConfigNoAttachToCurrentThread);

    fake_manager.SetNodes({
        MakeNode("nvme-1000", "fuchsia-boot:///nvme#meta/nvme.cm"),
        MakeNode("ufs-3c400000", "fuchsia-boot:///ufs#meta/ufs.cm"),
    });
    fake_manager.SetHandler("nvme-1000", [&](const FakeDriverManager::RunHealthCheckRequest&,
                                             FakeDriverManager::RunHealthCheckCompleter::Sync& c) {
      held_hc_completers.push_back(c.ToAsync());
    });

    auto [client_end, server_end] = fidl::Endpoints<fdd::Manager>::Create();
    fake_manager.Bind(server_loop.dispatcher(), std::move(server_end));
    ASSERT_EQ(server_loop.StartThread("fake-driver-manager-hang-hc"), ZX_OK);

    bool archivist_called = false;
    WedgeDumpOptions options{
        .health_check_timeout = zx::msec(100),
        .archivist_timeout = zx::sec(1),
        .driver_manager = std::move(client_end),
        .take_archivist_snapshots = [&](zx::time) {
          archivist_called = true;
          ArchivistSnapshots snapshots;
          snapshots.logs.summary = "logs: 0 batches, 0 lines";
          snapshots.inspect.summary = "inspect: 0 batches, 0 lines";
          return snapshots;
        },
    };

    const zx::time start = zx::clock::get_monotonic();
    const std::string dump =
        BuildWedgeDump("pager fault timed out", "summary\n", 0, std::move(options));
    const zx::duration elapsed = zx::clock::get_monotonic() - start;
    server_loop.Shutdown();

    EXPECT_TRUE(archivist_called);
    EXPECT_GE(elapsed, zx::msec(100));
    EXPECT_NE(dump.find("STORAGE WATCHDOG: health_checks: 2 checked (1 ok, 0 no-info, 1 problems), "
                        "TIMED OUT, 1 lines, printing 1\n"),
              std::string::npos)
        << dump;
    EXPECT_NE(dump.find("health_check nvme-1000: TIMED_OUT\n"), std::string::npos) << dump;
  }

  // Case 2: NodeInfoIterator::GetNext hangs without replying until deadline.
  {
    std::vector<fidl::Server<fdd::NodeInfoIterator>::GetNextCompleter::Async> held_iter_completers;
    FakeDriverManager fake_manager;
    async::Loop server_loop(&kAsyncLoopConfigNoAttachToCurrentThread);

    fake_manager.SetHangGetNext(true, &held_iter_completers);
    auto [iter_hang_client, iter_hang_server] = fidl::Endpoints<fdd::Manager>::Create();
    fake_manager.Bind(server_loop.dispatcher(), std::move(iter_hang_server));
    ASSERT_EQ(server_loop.StartThread("fake-driver-manager-hang-iter"), ZX_OK);

    bool archivist_called_on_iter_hang = false;
    WedgeDumpOptions iter_hang_options{
        .health_check_timeout = zx::msec(100),
        .driver_manager = std::move(iter_hang_client),
        .take_archivist_snapshots = [&](zx::time) {
          archivist_called_on_iter_hang = true;
          ArchivistSnapshots snapshots;
          snapshots.logs.summary = "logs: 0 batches, 0 lines";
          snapshots.inspect.summary = "inspect: 0 batches, 0 lines";
          return snapshots;
        },
    };
    const zx::time start = zx::clock::get_monotonic();
    const std::string iter_hang_dump =
        BuildWedgeDump("pager fault timed out", "summary\n", 0, std::move(iter_hang_options));
    const zx::duration elapsed = zx::clock::get_monotonic() - start;
    server_loop.Shutdown();

    EXPECT_TRUE(archivist_called_on_iter_hang);
    EXPECT_GE(elapsed, zx::msec(100));
    EXPECT_NE(iter_hang_dump.find(
                  "STORAGE WATCHDOG: health_checks: 0 checked, TIMED OUT, 0 lines, printing 0\n"),
              std::string::npos)
        << iter_hang_dump;
  }

  // Case 3: Missing/closed Manager channel fails fast without waiting for health_check_timeout.
  {
    auto [closed_client, closed_server] = fidl::Endpoints<fdd::Manager>::Create();
    closed_server.reset();

    bool archivist_called_on_closed = false;
    WedgeDumpOptions closed_options{
        .health_check_timeout = zx::sec(5),
        .driver_manager = std::move(closed_client),
        .take_archivist_snapshots = [&](zx::time) {
          archivist_called_on_closed = true;
          ArchivistSnapshots snapshots;
          snapshots.logs.summary = "logs: 0 batches, 0 lines";
          snapshots.inspect.summary = "inspect: 0 batches, 0 lines";
          return snapshots;
        },
    };
    const zx::time start = zx::clock::get_monotonic();
    const std::string closed_dump =
        BuildWedgeDump("pager fault timed out", "summary\n", 0, std::move(closed_options));
    const zx::duration elapsed = zx::clock::get_monotonic() - start;

    EXPECT_TRUE(archivist_called_on_closed);
    EXPECT_LT(elapsed, zx::sec(1));
    EXPECT_NE(closed_dump.find("STORAGE WATCHDOG: health_checks: 0 checked, error: GetNext:"),
              std::string::npos)
        << closed_dump;
    EXPECT_NE(closed_dump.find("ZX_ERR_PEER_CLOSED"), std::string::npos) << closed_dump;
  }
}

}  // namespace
}  // namespace storage_watchdog
