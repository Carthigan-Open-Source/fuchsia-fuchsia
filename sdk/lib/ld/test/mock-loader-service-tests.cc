// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/ld/testing/mock-loader-service.h>
#include <lib/zx/clock.h>

#include <algorithm>
#include <array>
#include <random>
#include <ranges>
#include <string>
#include <vector>

namespace {

using ld::testing::MockLoaderService;
using ld::testing::MockLoaderServiceForTest;

zx_koid_t GetKoid(const zx::vmo& vmo) {
  zx_info_handle_basic_t info = {};
  EXPECT_EQ(vmo.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr), ZX_OK);
  return info.koid;
}

void CreateVmo(zx::vmo& vmo, zx_info_handle_basic_t& info) {
  ASSERT_EQ(zx::vmo::create(0, 0, &vmo), ZX_OK);
  ASSERT_EQ(vmo.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr), ZX_OK);
}

zx::result<zx::vmo> MakeLoadObjectRequest(fidl::ClientEnd<fuchsia_ldsvc::Loader>& client,
                                          std::string_view name) {
  auto result = fidl::WireCall(client)->LoadObject(fidl::StringView::FromExternal(name));
  EXPECT_EQ(result.status(), ZX_OK);
  auto load_result = result.Unwrap();
  if (load_result->rv != ZX_OK) {
    return zx::error(load_result->rv);
  }
  return zx::ok(std::move(load_result->object));
}

TEST(LdTests, MockLoaderServiceLoadObject) {
  MockLoaderService mock_loader_service;
  ASSERT_NO_FATAL_FAILURE(mock_loader_service.Init());

  constexpr std::string_view kFoo = "foo.so";
  constexpr std::string_view kBaz = "baz.so";

  zx::vmo vmo;
  zx_info_handle_basic_t info;
  CreateVmo(vmo, info);

  mock_loader_service.ExpectLoadObject(kFoo, zx::ok(std::move(vmo)));
  mock_loader_service.ExpectLoadObject(kBaz, zx::error(ZX_ERR_NOT_FOUND));

  zx_info_handle_basic_t result_info;
  auto foo_result = MakeLoadObjectRequest(mock_loader_service.client(), kFoo);
  EXPECT_EQ(foo_result.status_value(), ZX_OK);
  ASSERT_EQ(foo_result->get_info(ZX_INFO_HANDLE_BASIC, &result_info, sizeof(result_info), nullptr,
                                 nullptr),
            ZX_OK);
  EXPECT_EQ(info.koid, result_info.koid);

  auto baz_result = MakeLoadObjectRequest(mock_loader_service.client(), kBaz);
  EXPECT_EQ(baz_result.status_value(), ZX_ERR_NOT_FOUND);
}

TEST(LdTests, MockLoaderServiceMultipleRequestsSameObject) {
  MockLoaderService mock_loader_service;
  ASSERT_NO_FATAL_FAILURE(mock_loader_service.Init());

  constexpr std::string_view kFoo = "foo.so";

  zx::vmo vmo;
  zx_info_handle_basic_t info;
  CreateVmo(vmo, info);

  mock_loader_service.ExpectLoadObject(kFoo, zx::ok(std::move(vmo)));
  mock_loader_service.ExpectLoadObject(kFoo, zx::error(ZX_ERR_NOT_FOUND));

  // Test that the first request for "foo.so" succeeds per first expectation.
  zx_info_handle_basic_t result_info;
  auto foo1_result = MakeLoadObjectRequest(mock_loader_service.client(), kFoo);
  EXPECT_EQ(foo1_result.status_value(), ZX_OK);
  ASSERT_EQ(foo1_result->get_info(ZX_INFO_HANDLE_BASIC, &result_info, sizeof(result_info), nullptr,
                                  nullptr),
            ZX_OK);
  EXPECT_EQ(info.koid, result_info.koid);

  // Test that the second request for "foo.so" fails fails per second expectation.
  auto foo2_result = MakeLoadObjectRequest(mock_loader_service.client(), kFoo);
  EXPECT_EQ(foo2_result.status_value(), ZX_ERR_NOT_FOUND);
}

TEST(LdTests, MockLoaderServiceConfig) {
  MockLoaderService mock_loader_service;
  ASSERT_NO_FATAL_FAILURE(mock_loader_service.Init());

  constexpr std::string_view kFoo = "foo.so";
  constexpr std::string_view kBaz = "baz.so";

  mock_loader_service.ExpectConfig(kFoo, zx::ok());
  mock_loader_service.ExpectConfig(kBaz, zx::error(ZX_ERR_NOT_FOUND));

  auto foo_result =
      fidl::WireCall(mock_loader_service.client())->Config(fidl::StringView::FromExternal(kFoo));
  // expect FIDL call success.
  EXPECT_EQ(foo_result.status(), ZX_OK);
  // expect Config result success.
  EXPECT_EQ(foo_result.Unwrap()->rv, ZX_OK);

  auto baz_result =
      fidl::WireCall(mock_loader_service.client())->Config(fidl::StringView::FromExternal(kBaz));
  // expect FIDL call success.
  EXPECT_EQ(baz_result.status(), ZX_OK);
  // expect Config result failure.
  EXPECT_EQ(baz_result.Unwrap()->rv, ZX_ERR_NOT_FOUND);
}

constexpr size_t kAsyncBatchSize = 8;

// The mock loader service seeds its PRNG the same way, so a test can predict
// exactly how it will permute each batch of replies.
std::default_random_engine GtestRandomEngine() {
  return std::default_random_engine{static_cast<std::default_random_engine::result_type>(
      ::testing::UnitTest::GetInstance()->random_seed())};
}

std::vector<size_t> ExpectedReplyOrder(std::default_random_engine& engine) {
  std::vector<size_t> order(std::from_range, std::views::iota(size_t{0}, kAsyncBatchSize));
  std::ranges::shuffle(order, engine);
  return order;
}

// Issue kAsyncBatchSize pipelined LoadObject requests on `client` and collect
// the order in which their replies arrive.  Each batch uses distinct names.
void RunAsyncLoadObjectBatch(MockLoaderService& mock_loader_service, async::Loop& loop,
                             fidl::WireClient<fuchsia_ldsvc::Loader>& client,
                             std::vector<size_t>& reply_order) {
  static int batch_number = 0;
  const std::string prefix = "async-dep-" + std::to_string(batch_number++) + "-";

  std::array<std::string, kAsyncBatchSize> names;
  std::array<zx_koid_t, kAsyncBatchSize> expected_koids = {};
  for (size_t i = 0; i < kAsyncBatchSize; ++i) {
    names[i] = prefix + std::to_string(i) + ".so";
    zx::vmo vmo;
    zx_info_handle_basic_t info = {};
    ASSERT_NO_FATAL_FAILURE(CreateVmo(vmo, info));
    expected_koids[i] = info.koid;
    mock_loader_service.ExpectLoadObject(names[i], zx::ok(std::move(vmo)));
  }

  reply_order.clear();
  reply_order.reserve(kAsyncBatchSize);
  size_t completed = 0;

  loop.ResetQuit();
  for (size_t i = 0; i < kAsyncBatchSize; ++i) {
    client->LoadObject(fidl::StringView::FromExternal(names[i]))
        .Then([&, i](fidl::WireUnownedResult<fuchsia_ldsvc::Loader::LoadObject>& result) {
          if (result.ok()) {
            EXPECT_EQ(result->rv, ZX_OK);
            EXPECT_EQ(GetKoid(result->object), expected_koids[i]);
            reply_order.push_back(i);
          } else {
            ADD_FAILURE() << result.FormatDescription();
          }
          if (++completed == kAsyncBatchSize) {
            loop.Quit();
          }
        });
  }

  EXPECT_EQ(loop.Run(), ZX_ERR_CANCELED);
  ASSERT_EQ(reply_order.size(), kAsyncBatchSize);
}

// The batching window for this test must cover any stall between the client's
// back-to-back request writes, even on loaded QEMU/TCG or sanitizer bots, so
// that a batch is never split.
constexpr zx::duration kPermutationTestDelay = zx::msec(100);

TEST(LdTests, MockLoaderServiceAsyncRepliesPermuted) {
  MockLoaderService mock_loader_service(kPermutationTestDelay);
  ASSERT_NO_FATAL_FAILURE(mock_loader_service.Init());

  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  fidl::WireClient<fuchsia_ldsvc::Loader> client(std::move(mock_loader_service.client()),
                                                 loop.dispatcher());

  // Each batch gets the next permutation from the shared seed's sequence.
  std::default_random_engine engine = GtestRandomEngine();
  for (int batch = 0; batch < 2; ++batch) {
    std::vector<size_t> reply_order;
    ASSERT_NO_FATAL_FAILURE(
        RunAsyncLoadObjectBatch(mock_loader_service, loop, client, reply_order));
    EXPECT_EQ(reply_order, ExpectedReplyOrder(engine)) << "batch " << batch;
  }
}

TEST(LdTests, MockLoaderServiceAsyncDoesNotStallSynchronousClient) {
  constexpr zx::duration kDelay = zx::msec(15);
  MockLoaderService mock_loader_service(kDelay);
  ASSERT_NO_FATAL_FAILURE(mock_loader_service.Init());

  constexpr std::string_view kConfig = "asan";
  constexpr std::string_view kFoo = "foo.so";
  constexpr std::string_view kBar = "bar.so";

  zx::vmo foo_vmo;
  zx_info_handle_basic_t foo_info = {};
  ASSERT_NO_FATAL_FAILURE(CreateVmo(foo_vmo, foo_info));

  mock_loader_service.ExpectConfig(kConfig, zx::ok());
  mock_loader_service.ExpectLoadObject(kFoo, zx::ok(std::move(foo_vmo)));
  mock_loader_service.ExpectLoadObject(kBar, zx::error(ZX_ERR_NOT_FOUND));

  const zx::time start = zx::clock::get_monotonic();

  auto config_result =
      fidl::WireCall(mock_loader_service.client())->Config(fidl::StringView::FromExternal(kConfig));
  ASSERT_EQ(config_result.status(), ZX_OK);
  EXPECT_EQ(config_result.Unwrap()->rv, ZX_OK);

  auto foo_result = MakeLoadObjectRequest(mock_loader_service.client(), kFoo);
  ASSERT_EQ(foo_result.status_value(), ZX_OK);
  EXPECT_EQ(GetKoid(*foo_result), foo_info.koid);

  auto bar_result = MakeLoadObjectRequest(mock_loader_service.client(), kBar);
  EXPECT_EQ(bar_result.status_value(), ZX_ERR_NOT_FOUND);

  const zx::duration elapsed = zx::clock::get_monotonic() - start;
  EXPECT_GE(elapsed, kDelay * 3);
}

TEST(LdTests, MockLoaderServiceForTestAsync) {
  constexpr zx::duration kDelay = zx::msec(5);
  MockLoaderServiceForTest mock;
  ASSERT_NO_FATAL_FAILURE(mock.set_async_delay(zx::sec(60)));
  ASSERT_NO_FATAL_FAILURE(mock.set_async_delay(kDelay));
  EXPECT_FALSE(mock.TakeLdsvc().is_valid());

  zx::vmo vmo_a, vmo_b, vmo_c, vmo_d;
  zx_info_handle_basic_t info_a = {}, info_b = {}, info_c = {}, info_d = {};
  ASSERT_NO_FATAL_FAILURE(CreateVmo(vmo_a, info_a));
  ASSERT_NO_FATAL_FAILURE(CreateVmo(vmo_b, info_b));
  ASSERT_NO_FATAL_FAILURE(CreateVmo(vmo_c, info_c));
  ASSERT_NO_FATAL_FAILURE(CreateVmo(vmo_d, info_d));

  mock.ExpectConfig("libprefix");
  mock.ExpectLoadObject("a.so", std::move(vmo_a));
  mock.ExpectMissing("missing.so");
  mock.ExpectLoadObject("b.so", std::move(vmo_b));

  size_t wave1_replies = 0;
  size_t wave2_replies = 0;

  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  fidl::WireClient<fuchsia_ldsvc::Loader> client(std::move(mock.client()), loop.dispatcher());

  auto on_wave1_done = [&] {
    if (++wave1_replies == 4) {
      loop.Quit();
    }
  };

  const zx::time start = zx::clock::get_monotonic();

  client->Config("libprefix")
      .Then([&](fidl::WireUnownedResult<fuchsia_ldsvc::Loader::Config>& result) {
        if (result.ok()) {
          EXPECT_EQ(result->rv, ZX_OK);
        } else {
          ADD_FAILURE() << result.FormatDescription();
        }
        on_wave1_done();
      });
  client->LoadObject("a.so").Then(
      [&](fidl::WireUnownedResult<fuchsia_ldsvc::Loader::LoadObject>& result) {
        if (result.ok()) {
          EXPECT_EQ(result->rv, ZX_OK);
          EXPECT_EQ(GetKoid(result->object), info_a.koid);
        } else {
          ADD_FAILURE() << result.FormatDescription();
        }
        on_wave1_done();
      });
  client->LoadObject("missing.so")
      .Then([&](fidl::WireUnownedResult<fuchsia_ldsvc::Loader::LoadObject>& result) {
        if (result.ok()) {
          EXPECT_EQ(result->rv, ZX_ERR_NOT_FOUND);
        } else {
          ADD_FAILURE() << result.FormatDescription();
        }
        on_wave1_done();
      });
  client->LoadObject("b.so").Then(
      [&](fidl::WireUnownedResult<fuchsia_ldsvc::Loader::LoadObject>& result) {
        if (result.ok()) {
          EXPECT_EQ(result->rv, ZX_OK);
          EXPECT_EQ(GetKoid(result->object), info_b.koid);
        } else {
          ADD_FAILURE() << result.FormatDescription();
        }
        on_wave1_done();
      });

  EXPECT_EQ(loop.Run(), ZX_ERR_CANCELED);

  // A second batch on the same mock loader.
  mock.ExpectLoadObject("c.so", std::move(vmo_c));
  mock.ExpectLoadObject("d.so", std::move(vmo_d));

  auto on_wave2_done = [&] {
    if (++wave2_replies == 2) {
      loop.Quit();
    }
  };

  loop.ResetQuit();
  client->LoadObject("c.so").Then(
      [&](fidl::WireUnownedResult<fuchsia_ldsvc::Loader::LoadObject>& result) {
        if (result.ok()) {
          EXPECT_EQ(result->rv, ZX_OK);
          EXPECT_EQ(GetKoid(result->object), info_c.koid);
        } else {
          ADD_FAILURE() << result.FormatDescription();
        }
        on_wave2_done();
      });
  client->LoadObject("d.so").Then(
      [&](fidl::WireUnownedResult<fuchsia_ldsvc::Loader::LoadObject>& result) {
        if (result.ok()) {
          EXPECT_EQ(result->rv, ZX_OK);
          EXPECT_EQ(GetKoid(result->object), info_d.koid);
        } else {
          ADD_FAILURE() << result.FormatDescription();
        }
        on_wave2_done();
      });

  EXPECT_EQ(loop.Run(), ZX_ERR_CANCELED);
  EXPECT_GE(zx::clock::get_monotonic() - start, kDelay * 2);
}

}  // namespace
