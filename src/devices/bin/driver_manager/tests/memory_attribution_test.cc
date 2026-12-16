// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/bin/driver_manager/memory_attribution.h"

#include <fidl/fuchsia.io/cpp/fidl.h>
#include <fidl/fuchsia.memory.attribution/cpp/fidl.h>
#include <lib/component/incoming/cpp/directory.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/fit/defer.h>
#include <lib/zx/event.h>
#include <lib/zx/process.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/syscalls/object.h>
#include <zircon/types.h>

#include <cstdint>
#include <optional>
#include <unordered_map>
#include <unordered_set>
#include <vector>

#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/test_loop_fixture.h"

namespace {

namespace fma = fuchsia_memory_attribution;

zx::event CreateEvent() {
  zx::event event;
  ZX_ASSERT(zx::event::create(0, &event) == ZX_OK);
  return event;
}

zx_koid_t GetKoid(const zx::event& handle) {
  zx_info_handle_basic_t info{};
  ZX_ASSERT(handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr) == ZX_OK);
  return info.koid;
}

uint32_t GetHandleCount(const zx::event& handle) {
  zx_info_handle_count_t info{};
  ZX_ASSERT(handle.get_info(ZX_INFO_HANDLE_COUNT, &info, sizeof(info), nullptr, nullptr) == ZX_OK);
  return info.handle_count;
}

uint32_t GetProcessEventHandleCount() {
  zx_info_process_handle_stats_t stats{};
  ZX_ASSERT(zx::process::self()->get_info(ZX_INFO_PROCESS_HANDLE_STATS, &stats, sizeof(stats),
                                          nullptr, nullptr) == ZX_OK);
  return stats.handle_count[ZX_OBJ_TYPE_EVENT];
}

struct ObservedDriver {
  zx_koid_t token_koid;
  zx_koid_t process_koid;

  bool operator==(const ObservedDriver&) const = default;
};

using DriverMap = std::unordered_map<zx_koid_t, ObservedDriver>;
using GetResult = std::optional<fidl::Result<fma::Provider::Get>>;

struct ParsedUpdates {
  DriverMap added;
  std::vector<zx_koid_t> removed;
  size_t raw_update_count = 0;
};

ObservedDriver AddDriverTo(driver_manager::MemoryAttributor& attributor, zx_koid_t id,
                           zx_koid_t process_koid) {
  zx::event token = CreateEvent();
  const zx_koid_t token_koid = GetKoid(token);
  attributor.AddDriver(std::move(token), id, process_koid);
  return {.token_koid = token_koid, .process_koid = process_koid};
}

void ParseUpdates(const std::vector<fma::AttributionUpdate>& updates, ParsedUpdates* parsed) {
  *parsed = {.raw_update_count = updates.size()};
  for (size_t i = 0; i < updates.size(); ++i) {
    const auto& update = updates[i];
    switch (update.Which()) {
      case fma::AttributionUpdate::Tag::kAdd: {
        ASSERT_TRUE(update.add().has_value());
        const auto& add = update.add().value();
        ASSERT_TRUE(add.identifier().has_value());
        const zx_koid_t id = add.identifier().value();
        ASSERT_TRUE(add.description().has_value());
        ASSERT_EQ(add.description()->Which(), fma::Description::Tag::kComponent);
        ASSERT_TRUE(add.description()->component().has_value());
        const zx_koid_t token_koid = GetKoid(add.description()->component().value());
        ASSERT_EQ(add.principal_type(), fma::PrincipalType::kRunnable);

        ASSERT_LT(i + 1, updates.size()) << "Add for driver " << id << " not followed by Update";
        const auto& next = updates[++i];
        ASSERT_EQ(next.Which(), fma::AttributionUpdate::Tag::kUpdate);
        ASSERT_TRUE(next.update().has_value());
        const auto& updated = next.update().value();
        ASSERT_EQ(updated.identifier(), id);
        ASSERT_TRUE(updated.resources().has_value());
        ASSERT_EQ(updated.resources()->Which(), fma::Resources::Tag::kData);
        ASSERT_TRUE(updated.resources()->data().has_value());
        const auto& resources = updated.resources()->data()->resources();
        ASSERT_EQ(resources.size(), 1u);
        ASSERT_EQ(resources[0].Which(), fma::Resource::Tag::kKernelObject);
        ASSERT_TRUE(resources[0].kernel_object().has_value());
        const zx_koid_t process_koid = resources[0].kernel_object().value();

        auto [_, inserted] = parsed->added.emplace(
            id, ObservedDriver{.token_koid = token_koid, .process_koid = process_koid});
        ASSERT_TRUE(inserted) << "Duplicate Add for driver " << id << " in single response";
        break;
      }
      case fma::AttributionUpdate::Tag::kRemove:
        ASSERT_TRUE(update.remove().has_value());
        parsed->removed.push_back(update.remove().value());
        break;
      default:
        FAIL() << "Unexpected AttributionUpdate tag at index " << i;
    }
  }
}

class ErrorTracker : public fidl::AsyncEventHandler<fma::Provider> {
 public:
  void on_fidl_error(fidl::UnbindInfo info) override { error = info; }
  void handle_unknown_event(fidl::UnknownEventMetadata<fma::Provider> metadata) override {}

  std::optional<fidl::UnbindInfo> error;
};

void StartGet(fidl::Client<fma::Provider>& client, GetResult* out) {
  out->reset();
  client->Get().Then(
      [out](fidl::Result<fma::Provider::Get>& res) { out->emplace(std::move(res)); });
}

void ExpectPendingOk(const GetResult& result, ParsedUpdates* parsed) {
  ASSERT_TRUE(result.has_value()) << "Expected Provider::Get to have completed";
  ASSERT_TRUE(result->is_ok()) << result->error_value().FormatDescription();
  const auto& attributions = result->value().attributions();
  ASSERT_TRUE(attributions.has_value());
  ASSERT_NO_FATAL_FAILURE(ParseUpdates(attributions.value(), parsed));
}

void ExpectGetFrameworkError(const GetResult& result, zx_status_t expected_status) {
  ASSERT_TRUE(result.has_value()) << "Expected Provider::Get to have completed";
  ASSERT_TRUE(result->is_error());
  ASSERT_TRUE(result->error_value().is_framework_error());
  EXPECT_EQ(result->error_value().framework_error().status(), expected_status);
}

void ExpectPeerClosed(const ErrorTracker& tracker, zx_status_t expected_status) {
  ASSERT_TRUE(tracker.error.has_value());
  EXPECT_TRUE(tracker.error->is_peer_closed());
  EXPECT_EQ(tracker.error->status(), expected_status);
}

class MemoryAttributionTest : public gtest::TestLoopFixture {
 protected:
  void SetUp() override {
    auto& attributor = attributor_.emplace(dispatcher());
    auto& outgoing = outgoing_.emplace(dispatcher());
    ASSERT_EQ(ZX_OK, attributor.Publish(outgoing).status_value());
    auto [root_client, root_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    ASSERT_EQ(ZX_OK, outgoing.Serve(std::move(root_server)).status_value());
    auto svc_client = component::OpenDirectoryAt(root_client, component::kServiceDirectory);
    ASSERT_EQ(ZX_OK, svc_client.status_value());
    svc_dir_ = std::move(*svc_client);
  }

  driver_manager::MemoryAttributor& attributor() {
    ZX_ASSERT(attributor_.has_value());
    return *attributor_;
  }

  void DestroyAttributor() {
    svc_dir_.reset();
    outgoing_.reset();
    attributor_.reset();
  }

  ObservedDriver AddDriver(zx_koid_t id, zx_koid_t process_koid) {
    return AddDriverTo(attributor(), id, process_koid);
  }

  fidl::Client<fma::Provider> Connect(fidl::AsyncEventHandler<fma::Provider>* handler = nullptr) {
    auto client_end = component::ConnectAt<fma::Provider>(svc_dir_);
    ZX_ASSERT(client_end.is_ok());
    return fidl::Client<fma::Provider>(std::move(*client_end), dispatcher(), handler);
  }

  void ExpectGetOk(fidl::Client<fma::Provider>& client, ParsedUpdates* parsed) {
    GetResult result;
    StartGet(client, &result);
    RunLoopUntilIdle();
    ASSERT_NO_FATAL_FAILURE(ExpectPendingOk(result, parsed));
  }

  void ExpectGetHangs(fidl::Client<fma::Provider>& client, GetResult* out) {
    StartGet(client, out);
    RunLoopUntilIdle();
    EXPECT_FALSE(out->has_value());
  }

  void ExpectTransientChurnDoesNotLeak(zx_koid_t base_id, size_t count) {
    ASSERT_GT(count, 0u);
    const uint32_t baseline_events = GetProcessEventHandleCount();
    {
      zx::event token = CreateEvent();
      zx::event probe;
      ASSERT_EQ(ZX_OK, token.duplicate(ZX_RIGHT_SAME_RIGHTS, &probe));
      attributor().AddDriver(std::move(token), base_id, base_id * 10);
      EXPECT_EQ(GetHandleCount(probe), 2u);
      attributor().RemoveDriver(base_id);
      EXPECT_EQ(GetHandleCount(probe), 1u);
    }
    for (size_t i = 1; i < count; ++i) {
      const zx_koid_t id = base_id + i;
      attributor().AddDriver(CreateEvent(), id, id * 10);
      attributor().RemoveDriver(id);
    }
    EXPECT_EQ(GetProcessEventHandleCount(), baseline_events);
  }

 private:
  std::optional<driver_manager::MemoryAttributor> attributor_;
  std::optional<component::OutgoingDirectory> outgoing_;
  fidl::ClientEnd<fuchsia_io::Directory> svc_dir_;
};

TEST_F(MemoryAttributionTest, NoLeakWithoutConsumer) {
  const uint32_t baseline_events = GetProcessEventHandleCount();

  DriverMap expected_live;
  for (zx_koid_t id = 1; id <= 3; ++id) {
    expected_live.emplace(id, AddDriver(id, 100 + id));
  }

  ASSERT_NO_FATAL_FAILURE(ExpectTransientChurnDoesNotLeak(/*base_id=*/1000, /*count=*/201));
  EXPECT_EQ(GetProcessEventHandleCount(), baseline_events + 3u);

  // Connecting now should yield only the 3 live drivers.
  auto client = Connect();
  ParsedUpdates parsed;
  ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client, &parsed));
  EXPECT_EQ(parsed.raw_update_count, 6u);
  EXPECT_TRUE(parsed.removed.empty());
  EXPECT_EQ(parsed.added, expected_live);
}

TEST_F(MemoryAttributionTest, InitialSnapshotAndIncrementalUpdates) {
  DriverMap expected_initial;
  for (zx_koid_t id = 1; id <= 2; ++id) {
    expected_initial.emplace(id, AddDriver(id, 100 + id));
  }
  AddDriver(/*id=*/3, /*process_koid=*/103);
  attributor().RemoveDriver(/*id=*/3);

  GetResult pending;
  auto client = Connect();

  // Initial Get returns only the live drivers.
  ParsedUpdates parsed;
  ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client, &parsed));
  EXPECT_EQ(parsed.raw_update_count, 4u);
  EXPECT_TRUE(parsed.removed.empty());
  EXPECT_EQ(parsed.added, expected_initial);

  // Subsequent Get hangs until a driver is added.
  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client, &pending));
  const ObservedDriver driver4 = AddDriver(/*id=*/4, /*process_koid=*/404);
  RunLoopUntilIdle();
  ASSERT_NO_FATAL_FAILURE(ExpectPendingOk(pending, &parsed));
  EXPECT_TRUE(parsed.removed.empty());
  EXPECT_EQ(parsed.added, (DriverMap{{4, driver4}}));

  // Next Get hangs; unknown RemoveDriver is a no-op, known RemoveDriver resolves it.
  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client, &pending));
  attributor().RemoveDriver(/*id=*/999);
  RunLoopUntilIdle();
  EXPECT_FALSE(pending.has_value());

  attributor().RemoveDriver(/*id=*/1);
  RunLoopUntilIdle();
  ASSERT_NO_FATAL_FAILURE(ExpectPendingOk(pending, &parsed));
  EXPECT_TRUE(parsed.added.empty());
  EXPECT_EQ(parsed.removed, (std::vector<zx_koid_t>{1}));

  // Duplicate RemoveDriver for an already-removed driver is a no-op.
  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client, &pending));
  attributor().RemoveDriver(/*id=*/1);
  RunLoopUntilIdle();
  EXPECT_FALSE(pending.has_value());
}

TEST_F(MemoryAttributionTest, EmptyInitialStateHangsUntilDriverAdded) {
  GetResult pending;
  auto client = Connect();

  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client, &pending));
  const ObservedDriver driver = AddDriver(/*id=*/42, /*process_koid=*/4242);
  RunLoopUntilIdle();

  ParsedUpdates parsed;
  ASSERT_NO_FATAL_FAILURE(ExpectPendingOk(pending, &parsed));
  EXPECT_TRUE(parsed.removed.empty());
  EXPECT_EQ(parsed.added, (DriverMap{{42, driver}}));
}

TEST_F(MemoryAttributionTest, CoalescesPendingUpdatesWhileConsumerIdle) {
  AddDriver(/*id=*/1, /*process_koid=*/100);
  AddDriver(/*id=*/2, /*process_koid=*/200);
  AddDriver(/*id=*/3, /*process_koid=*/300);

  GetResult pending;
  auto client = Connect();

  // Drain initial snapshot so consumer knows {1, 2, 3} and is now idle.
  ParsedUpdates parsed;
  ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client, &parsed));
  EXPECT_EQ(parsed.raw_update_count, 6u);

  // 100 transient add+remove cycles cancel out completely and close handles immediately.
  ASSERT_NO_FATAL_FAILURE(ExpectTransientChurnDoesNotLeak(/*base_id=*/1000, /*count=*/100));
  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client, &pending));

  // Unblock the hanging Get with a sentinel driver so consumer is idle again.
  const ObservedDriver sentinel = AddDriver(/*id=*/99, /*process_koid=*/990);
  RunLoopUntilIdle();
  ASSERT_NO_FATAL_FAILURE(ExpectPendingOk(pending, &parsed));
  EXPECT_TRUE(parsed.removed.empty());
  EXPECT_EQ(parsed.added, (DriverMap{{99, sentinel}}));

  // While consumer is idle, exercise all remaining coalescing state transitions:
  // 1) Remove -> Add -> Remove on already-reported driver 1 (kRemove -> kReplace -> kRemove).
  attributor().RemoveDriver(/*id=*/1);
  AddDriver(/*id=*/1, /*process_koid=*/101);
  attributor().RemoveDriver(/*id=*/1);

  // 2) Add -> Add on a new pending driver 4 (kAddNew -> kAddNew, keeps latest process_koid/token).
  AddDriver(/*id=*/4, /*process_koid=*/400);
  const ObservedDriver driver4_v2 = AddDriver(/*id=*/4, /*process_koid=*/401);

  // 3) Add on already-reported driver 2 (none -> kReplace, emits latest process_koid/token).
  const ObservedDriver driver2_v2 = AddDriver(/*id=*/2, /*process_koid=*/201);

  // 4) Remove -> Add on already-reported driver 3 (none -> kRemove -> kReplace, drained directly
  //    as Add+Update with no Remove).
  attributor().RemoveDriver(/*id=*/3);
  const ObservedDriver driver3_v2 = AddDriver(/*id=*/3, /*process_koid=*/301);

  ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client, &parsed));
  EXPECT_EQ(parsed.raw_update_count, 7u);
  EXPECT_EQ(parsed.removed, (std::vector<zx_koid_t>{1}));
  EXPECT_EQ(parsed.added, (DriverMap{{2, driver2_v2}, {3, driver3_v2}, {4, driver4_v2}}));

  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client, &pending));
}

TEST_F(MemoryAttributionTest, SplitsLargeInitialSnapshotAcrossResponses) {
  constexpr size_t kNumDrivers = 150;
  DriverMap expected;
  for (zx_koid_t id = 1; id <= kNumDrivers; ++id) {
    expected.emplace(id, AddDriver(id, 1000 + id));
  }

  // First client receives 64 + 64 + 22 = 150 drivers across 3 Get responses.
  {
    GetResult pending;
    auto client = Connect();

    DriverMap received;
    for (size_t expected_count : {size_t{64}, size_t{64}, size_t{22}}) {
      ParsedUpdates parsed;
      ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client, &parsed));
      EXPECT_EQ(parsed.raw_update_count, expected_count * 2);
      EXPECT_TRUE(parsed.removed.empty());
      for (const auto& [id, driver] : parsed.added) {
        EXPECT_TRUE(received.emplace(id, driver).second)
            << "Driver " << id << " reported more than once across batches";
      }
    }
    EXPECT_EQ(received, expected);
    ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client, &pending));
  }
  RunLoopUntilIdle();

  // Removing an unsent driver mid-snapshot omits it from remaining batches without emitting Remove.
  {
    GetResult pending;
    auto client = Connect();

    ParsedUpdates batch1;
    ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client, &batch1));
    EXPECT_EQ(batch1.raw_update_count, size_t{64} * 2);
    EXPECT_TRUE(batch1.removed.empty());
    DriverMap received = std::move(batch1.added);

    zx_koid_t unsent_id = ZX_KOID_INVALID;
    for (zx_koid_t id = 1; id <= kNumDrivers; ++id) {
      if (!received.contains(id)) {
        unsent_id = id;
        break;
      }
    }
    ASSERT_NE(unsent_id, ZX_KOID_INVALID);
    attributor().RemoveDriver(unsent_id);
    expected.erase(unsent_id);

    for (size_t expected_count : {size_t{64}, size_t{21}}) {
      ParsedUpdates batch;
      ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client, &batch));
      EXPECT_EQ(batch.raw_update_count, expected_count * 2);
      EXPECT_TRUE(batch.removed.empty());
      for (const auto& [id, driver] : batch.added) {
        EXPECT_TRUE(received.emplace(id, driver).second);
      }
    }

    EXPECT_FALSE(received.contains(unsent_id));
    EXPECT_EQ(received, expected);
    ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client, &pending));
  }
}

TEST_F(MemoryAttributionTest, SplitsLargeRemoveBatchByByteLimit) {
  constexpr size_t kNumDrivers = 1500;
  for (zx_koid_t id = 1; id <= kNumDrivers; ++id) {
    AddDriver(id, 10000 + id);
  }

  GetResult pending;
  auto client = Connect();

  // Drain the full initial snapshot so consumer knows all 1,500 drivers and is idle.
  std::unordered_set<zx_koid_t> added_ids;
  while (added_ids.size() < kNumDrivers) {
    ParsedUpdates parsed;
    ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client, &parsed));
    ASSERT_TRUE(parsed.removed.empty());
    ASSERT_FALSE(parsed.added.empty());
    for (const auto& [id, _] : parsed.added) {
      ASSERT_TRUE(added_ids.insert(id).second);
    }
  }

  // Remove all 1,500 drivers while the consumer is idle.
  for (zx_koid_t id = 1; id <= kNumDrivers; ++id) {
    attributor().RemoveDriver(id);
  }

  std::unordered_set<zx_koid_t> removed_ids;
  size_t response_count = 0;
  while (removed_ids.size() < kNumDrivers) {
    ParsedUpdates parsed;
    ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client, &parsed));
    ASSERT_TRUE(parsed.added.empty());
    ASSERT_FALSE(parsed.removed.empty());
    for (zx_koid_t id : parsed.removed) {
      ASSERT_TRUE(removed_ids.insert(id).second) << "Duplicate Remove for driver " << id;
    }
    ++response_count;
  }

  EXPECT_GE(response_count, 2u);
  EXPECT_EQ(removed_ids, added_ids);
  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client, &pending));
}

TEST_F(MemoryAttributionTest, DisconnectResetsStateAndReconnectGetsFreshSnapshot) {
  AddDriver(/*id=*/1, /*process_koid=*/101);
  const ObservedDriver driver2 = AddDriver(/*id=*/2, /*process_koid=*/102);

  // Client 1 reads initial snapshot, issues a hanging Get, then disconnects.
  {
    GetResult pending;
    auto client1 = Connect();

    ParsedUpdates parsed;
    ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client1, &parsed));
    EXPECT_EQ(parsed.raw_update_count, 4u);
    ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client1, &pending));
  }
  RunLoopUntilIdle();

  ASSERT_NO_FATAL_FAILURE(ExpectTransientChurnDoesNotLeak(/*base_id=*/100, /*count=*/50));

  attributor().RemoveDriver(/*id=*/1);
  const ObservedDriver driver3 = AddDriver(/*id=*/3, /*process_koid=*/103);

  // Client 2 gets a fresh snapshot containing only live drivers {2, 3}.
  auto client2 = Connect();
  ParsedUpdates parsed;
  ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client2, &parsed));
  EXPECT_EQ(parsed.raw_update_count, 4u);
  EXPECT_TRUE(parsed.removed.empty());
  EXPECT_EQ(parsed.added, (DriverMap{{2, driver2}, {3, driver3}}));
}

TEST_F(MemoryAttributionTest, ConcurrentGetClosesChannelWithBadState) {
  GetResult result1;
  GetResult result2;
  ErrorTracker tracker1;
  auto client1 = Connect(&tracker1);

  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client1, &result1));
  StartGet(client1, &result2);
  RunLoopUntilIdle();

  ASSERT_NO_FATAL_FAILURE(ExpectGetFrameworkError(result1, ZX_ERR_BAD_STATE));
  ASSERT_NO_FATAL_FAILURE(ExpectGetFrameworkError(result2, ZX_ERR_BAD_STATE));
  ASSERT_NO_FATAL_FAILURE(ExpectPeerClosed(tracker1, ZX_ERR_BAD_STATE));

  // A subsequent client can connect cleanly and observe live state.
  const ObservedDriver driver7 = AddDriver(/*id=*/7, /*process_koid=*/700);
  auto client2 = Connect();
  ParsedUpdates parsed;
  ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client2, &parsed));
  EXPECT_TRUE(parsed.removed.empty());
  EXPECT_EQ(parsed.added, (DriverMap{{7, driver7}}));
}

TEST_F(MemoryAttributionTest, SecondConnectionReplacesExistingConnection) {
  const ObservedDriver driver1 = AddDriver(/*id=*/1, /*process_koid=*/100);

  // Case 1: Replace an existing connection that has no pending Get.
  ErrorTracker tracker1;
  auto client1 = Connect(&tracker1);
  ParsedUpdates parsed;
  ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client1, &parsed));
  EXPECT_EQ(parsed.raw_update_count, 2u);

  GetResult pending2;
  ErrorTracker tracker2;
  auto client2 = Connect(&tracker2);
  RunLoopUntilIdle();

  ASSERT_NO_FATAL_FAILURE(ExpectPeerClosed(tracker1, ZX_ERR_CANCELED));
  EXPECT_FALSE(tracker2.error.has_value());

  ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client2, &parsed));
  EXPECT_TRUE(parsed.removed.empty());
  EXPECT_EQ(parsed.added, (DriverMap{{1, driver1}}));

  // Case 2: Replace an existing connection that has a pending hanging Get.
  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client2, &pending2));

  GetResult pending3;
  ErrorTracker tracker3;
  auto client3 = Connect(&tracker3);
  RunLoopUntilIdle();

  ASSERT_NO_FATAL_FAILURE(ExpectGetFrameworkError(pending2, ZX_ERR_CANCELED));
  ASSERT_NO_FATAL_FAILURE(ExpectPeerClosed(tracker2, ZX_ERR_CANCELED));
  EXPECT_FALSE(tracker3.error.has_value());

  // Client 3 receives a fresh snapshot followed by incremental updates.
  ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client3, &parsed));
  EXPECT_TRUE(parsed.removed.empty());
  EXPECT_EQ(parsed.added, (DriverMap{{1, driver1}}));

  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client3, &pending3));
  const ObservedDriver driver2 = AddDriver(/*id=*/2, /*process_koid=*/200);
  RunLoopUntilIdle();

  ASSERT_NO_FATAL_FAILURE(ExpectPendingOk(pending3, &parsed));
  EXPECT_TRUE(parsed.removed.empty());
  EXPECT_EQ(parsed.added, (DriverMap{{2, driver2}}));
}

TEST_F(MemoryAttributionTest, DirectBindServerWorks) {
  driver_manager::MemoryAttributor direct_attributor(dispatcher());
  const ObservedDriver driver1 = AddDriverTo(direct_attributor, /*id=*/1, /*process_koid=*/100);

  auto [client_end, server_end] = fidl::Endpoints<fma::Provider>::Create();
  auto binding = fidl::BindServer(dispatcher(), std::move(server_end), &direct_attributor);
  auto cleanup = fit::defer([&] {
    binding.Unbind();
    RunLoopUntilIdle();
  });

  GetResult pending;
  fidl::Client<fma::Provider> client(std::move(client_end), dispatcher());

  // Initial snapshot.
  ParsedUpdates parsed;
  ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client, &parsed));
  EXPECT_TRUE(parsed.removed.empty());
  EXPECT_EQ(parsed.added, (DriverMap{{1, driver1}}));

  // Incremental Add.
  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client, &pending));
  const ObservedDriver driver2 = AddDriverTo(direct_attributor, /*id=*/2, /*process_koid=*/200);
  RunLoopUntilIdle();
  ASSERT_NO_FATAL_FAILURE(ExpectPendingOk(pending, &parsed));
  EXPECT_TRUE(parsed.removed.empty());
  EXPECT_EQ(parsed.added, (DriverMap{{2, driver2}}));

  // Incremental Remove.
  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client, &pending));
  direct_attributor.RemoveDriver(/*id=*/1);
  RunLoopUntilIdle();
  ASSERT_NO_FATAL_FAILURE(ExpectPendingOk(pending, &parsed));
  EXPECT_TRUE(parsed.added.empty());
  EXPECT_EQ(parsed.removed, (std::vector<zx_koid_t>{1}));
}

TEST_F(MemoryAttributionTest, DuplicateTokenFailureMaintainsConsistentState) {
  GetResult pending;
  auto client = Connect();

  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client, &pending));

  // kAddNew duplicate failure: driver 1's token lacks ZX_RIGHT_DUPLICATE. The un-duplicatable
  // handle must be erased from |drivers_| immediately, the parked Get must stay parked, and a
  // subsequent RemoveDriver(1) must not emit a spurious Remove.
  {
    zx::event raw_token = CreateEvent();
    zx::event probe;
    ASSERT_EQ(ZX_OK, raw_token.duplicate(ZX_RIGHT_SAME_RIGHTS, &probe));
    zx::event restricted_token;
    ASSERT_EQ(ZX_OK, raw_token.replace(ZX_RIGHT_TRANSFER, &restricted_token));

    attributor().AddDriver(std::move(restricted_token), /*id=*/1, /*process_koid=*/100);
    EXPECT_EQ(GetHandleCount(probe), 1u);
  }
  RunLoopUntilIdle();
  EXPECT_FALSE(pending.has_value());

  attributor().RemoveDriver(/*id=*/1);
  RunLoopUntilIdle();
  EXPECT_FALSE(pending.has_value());

  // Adding a valid driver resolves the still-parked Get cleanly.
  const ObservedDriver driver2 = AddDriver(/*id=*/2, /*process_koid=*/200);
  RunLoopUntilIdle();

  ParsedUpdates parsed;
  ASSERT_NO_FATAL_FAILURE(ExpectPendingOk(pending, &parsed));
  EXPECT_TRUE(parsed.removed.empty());
  EXPECT_EQ(parsed.added, (DriverMap{{2, driver2}}));

  // kReplace duplicate failure: replacing already-reported driver 2 with a non-duplicatable token
  // must emit Remove(2) and erase driver 2 from |drivers_|.
  zx::event raw_token2 = CreateEvent();
  zx::event probe2;
  ASSERT_EQ(ZX_OK, raw_token2.duplicate(ZX_RIGHT_SAME_RIGHTS, &probe2));
  zx::event restricted_token2;
  ASSERT_EQ(ZX_OK, raw_token2.replace(ZX_RIGHT_TRANSFER, &restricted_token2));
  attributor().AddDriver(std::move(restricted_token2), /*id=*/2, /*process_koid=*/201);

  ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client, &parsed));
  EXPECT_TRUE(parsed.added.empty());
  EXPECT_EQ(parsed.removed, (std::vector<zx_koid_t>{2}));
  EXPECT_EQ(GetHandleCount(probe2), 1u);

  // Subsequent RemoveDriver(2) is a no-op.
  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client, &pending));
  attributor().RemoveDriver(/*id=*/2);
  RunLoopUntilIdle();
  EXPECT_FALSE(pending.has_value());

  // Reconnecting must not observe driver 1 or driver 2.
  client = {};
  RunLoopUntilIdle();

  GetResult reconnect_pending;
  auto client2 = Connect();
  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client2, &reconnect_pending));
}

TEST_F(MemoryAttributionTest, InvalidAddDriverInputsIgnored) {
  const uint32_t baseline_events = GetProcessEventHandleCount();

  // Invalid inputs before any consumer connects are ignored and do not leak handles.
  attributor().AddDriver(zx::event(), /*id=*/10, /*process_koid=*/100);
  attributor().AddDriver(CreateEvent(), /*id=*/ZX_KOID_INVALID, /*process_koid=*/100);
  EXPECT_EQ(GetProcessEventHandleCount(), baseline_events);

  GetResult pending;
  auto client = Connect();
  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client, &pending));

  // Invalid inputs with an active parked Get are ignored without waking it.
  attributor().AddDriver(zx::event(), /*id=*/10, /*process_koid=*/100);
  attributor().AddDriver(CreateEvent(), /*id=*/ZX_KOID_INVALID, /*process_koid=*/100);
  RunLoopUntilIdle();
  EXPECT_FALSE(pending.has_value());
  EXPECT_EQ(GetProcessEventHandleCount(), baseline_events);
}

TEST_F(MemoryAttributionTest, NoLeakWhenConsumerConnectedWithoutCallingGet) {
  const uint32_t baseline_events = GetProcessEventHandleCount();
  const ObservedDriver driver1 = AddDriver(/*id=*/1, /*process_koid=*/101);

  // Connect via Publish() so |binding_| is active, without calling Get().
  auto client = Connect();
  RunLoopUntilIdle();

  ASSERT_NO_FATAL_FAILURE(ExpectTransientChurnDoesNotLeak(/*base_id=*/100, /*count=*/50));
  EXPECT_EQ(GetProcessEventHandleCount(), baseline_events + 1u);

  ParsedUpdates parsed;
  ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client, &parsed));
  EXPECT_EQ(parsed.raw_update_count, 2u);
  EXPECT_TRUE(parsed.removed.empty());
  EXPECT_EQ(parsed.added, (DriverMap{{1, driver1}}));
}

TEST_F(MemoryAttributionTest, SplitsMixedAddAndRemoveBatchAcrossResponses) {
  constexpr size_t kInitialDrivers = 20;
  constexpr size_t kNewDrivers = 80;

  std::unordered_set<zx_koid_t> expected_removed;
  for (zx_koid_t id = 1; id <= kInitialDrivers; ++id) {
    expected_removed.insert(id);
    AddDriver(id, 100 + id);
  }

  GetResult pending;
  auto client = Connect();

  // Drain initial snapshot so consumer knows {1..20} and is idle.
  ParsedUpdates initial;
  ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client, &initial));
  EXPECT_EQ(initial.raw_update_count, kInitialDrivers * 2);

  // Queue both Removes and >64 Adds while consumer is idle.
  for (zx_koid_t id = 1; id <= kInitialDrivers; ++id) {
    attributor().RemoveDriver(id);
  }
  DriverMap expected_added;
  for (zx_koid_t i = 0; i < kNewDrivers; ++i) {
    const zx_koid_t id = 101 + i;
    expected_added.emplace(id, AddDriver(id, 1000 + id));
  }

  DriverMap received_added;
  std::unordered_set<zx_koid_t> received_removed;
  size_t response_count = 0;
  while (received_added.size() < kNewDrivers || received_removed.size() < kInitialDrivers) {
    ParsedUpdates parsed;
    ASSERT_NO_FATAL_FAILURE(ExpectGetOk(client, &parsed));
    ASSERT_GT(parsed.raw_update_count, 0u);
    for (const auto& [id, driver] : parsed.added) {
      ASSERT_TRUE(received_added.emplace(id, driver).second)
          << "Duplicate Add for driver " << id << " across batches";
    }
    for (zx_koid_t id : parsed.removed) {
      ASSERT_TRUE(received_removed.insert(id).second)
          << "Duplicate Remove for driver " << id << " across batches";
    }
    ++response_count;
  }

  EXPECT_GE(response_count, 2u);
  EXPECT_EQ(received_added, expected_added);
  EXPECT_EQ(received_removed, expected_removed);
  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client, &pending));
}

TEST_F(MemoryAttributionTest, DestroyAttributorWhileClientHasPendingGet) {
  GetResult pending;
  ErrorTracker tracker;
  auto client = Connect(&tracker);

  ASSERT_NO_FATAL_FAILURE(ExpectGetHangs(client, &pending));
  EXPECT_FALSE(tracker.error.has_value());

  // Destroy the attributor while |client| is still alive with a parked Get().
  DestroyAttributor();
  RunLoopUntilIdle();

  ASSERT_NO_FATAL_FAILURE(ExpectGetFrameworkError(pending, ZX_ERR_PEER_CLOSED));
  ASSERT_NO_FATAL_FAILURE(ExpectPeerClosed(tracker, ZX_ERR_PEER_CLOSED));
}

}  // namespace
