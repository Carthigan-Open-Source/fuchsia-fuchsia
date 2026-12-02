// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.cpp.constraint.protocol.test/cpp/fidl.h>
#include <fidl/test.basic.protocol/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/sync/cpp/completion.h>
#include <pthread.h>
#include <zircon/compiler.h>

#include <memory>
#include <string>
#include <vector>

#include <gtest/gtest.h>

#include "src/lib/testing/predicates/status.h"

namespace {

using ::fidl_cpp_constraint_protocol_test::Constraint;
using ::test_basic_protocol::Resources;
using ::test_basic_protocol::Values;

// An integration-style test that verifies that user-supplied async callbacks
// attached using |Then| with client lifetime are not invoked when the client is
// destroyed by the user (i.e. explicit cancellation) instead of due to errors.
template <typename ClientType>
void ThenWithClientLifetimeTest() {
  auto [local, remote] = fidl::Endpoints<Values>::Create();
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  ClientType client(std::move(local), loop.dispatcher());
  bool destroyed = false;

  client->Echo({"foo"}).Then(
      [observer = fit::defer([&] { destroyed = true; })](fidl::Result<Values::Echo>& result) {
        FAIL() << "Should not be invoked";
      });
  // Immediately start cancellation.
  client = {};
  ASSERT_FALSE(destroyed);
  loop.RunUntilIdle();

  // The callback should be destroyed without being called.
  ASSERT_TRUE(destroyed);
}

TEST(Client, ThenWithClientLifetime) { ThenWithClientLifetimeTest<fidl::Client<Values>>(); }

TEST(SharedClient, ThenWithClientLifetime) {
  ThenWithClientLifetimeTest<fidl::SharedClient<Values>>();
}

// An integration-style test that verifies that user-supplied async callbacks
// that takes |fidl::WireUnownedResult| are correctly notified when the binding
// is torn down by the user (i.e. explicit cancellation).
template <typename ClientType>
void ThenExactlyOnceTest() {
  auto [local, remote] = fidl::Endpoints<Values>::Create();
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  ClientType client(std::move(local), loop.dispatcher());
  bool called = false;
  bool destroyed = false;
  auto callback_destruction_observer = fit::defer([&] { destroyed = true; });

  client->Echo({"foo"}).ThenExactlyOnce([observer = std::move(callback_destruction_observer),
                                         &called](fidl::Result<Values::Echo>& result) {
    called = true;
    EXPECT_FALSE(result.is_ok());
    EXPECT_STATUS(ZX_ERR_CANCELED, result.error_value().status());
    EXPECT_EQ(fidl::Reason::kUnbind, result.error_value().reason());
  });
  // Immediately start cancellation.
  client = {};
  loop.RunUntilIdle();

  ASSERT_TRUE(called);
  // The callback should be destroyed after being called.
  ASSERT_TRUE(destroyed);
}

TEST(Client, ThenExactlyOnce) { ThenExactlyOnceTest<fidl::Client<Values>>(); }

TEST(SharedClient, ThenExactlyOnce) { ThenExactlyOnceTest<fidl::SharedClient<Values>>(); }

TEST(Client, PropagateEncodeError) {
  using ::fidl_cpp_constraint_protocol_test::Bits;
  auto [local, remote] = fidl::Endpoints<Constraint>::Create();
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  fidl::Client client(std::move(local), loop.dispatcher());

  static_assert(Bits::TryFrom(0xff) == std::nullopt, "0xff should have invalid bits");
  client->Echo({{.bits = Bits(0xff)}}).ThenExactlyOnce([&](fidl::Result<Constraint::Echo>& result) {
    // 0xff leads to strict bits constraint validation error.
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.error_value().reason(), fidl::Reason::kEncodeError);
  });

  client->Echo({{.bits = Bits::kA}}).ThenExactlyOnce([&](fidl::Result<Constraint::Echo>& result) {
    // |Bits::kA| is valid, but this call is canceled due to the previous error.
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.error_value().reason(), fidl::Reason::kCanceledDueToOtherError);
    EXPECT_EQ(result.error_value().underlying_reason().value(), fidl::Reason::kEncodeError);
    loop.Quit();
  });

  loop.Run();
}

TEST(Client, TwoWayRememberErrorAfterUnbinding) {
  using ::fidl_cpp_constraint_protocol_test::Bits;
  auto [local, remote] = fidl::Endpoints<Constraint>::Create();
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);

  struct EventHandler : public fidl::AsyncEventHandler<Constraint> {
    explicit EventHandler(async::Loop& loop) : loop(loop) {}

    void on_fidl_error(::fidl::UnbindInfo error) final {
      EXPECT_EQ(error.reason(), fidl::Reason::kEncodeError);
      loop.Quit();
    }

    async::Loop& loop;
  };
  EventHandler event_handler{loop};

  fidl::Client client(std::move(local), loop.dispatcher(), &event_handler);

  static_assert(Bits::TryFrom(0xff) == std::nullopt, "0xff should have invalid bits");
  client->Echo({{.bits = Bits(0xff)}}).ThenExactlyOnce([&](fidl::Result<Constraint::Echo>& result) {
    // 0xff leads to strict bits constraint validation error.
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.error_value().reason(), fidl::Reason::kEncodeError);
  });

  loop.Run();
  loop.ResetQuit();

  client->Echo({{.bits = Bits::kA}}).ThenExactlyOnce([&](fidl::Result<Constraint::Echo>& result) {
    // |Bits::kA| is valid, but this call is canceled due to the previous error.
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.error_value().reason(), fidl::Reason::kCanceledDueToOtherError);
    EXPECT_EQ(result.error_value().underlying_reason().value(), fidl::Reason::kEncodeError);
    loop.Quit();
  });

  loop.Run();
}

TEST(Client, OneWayRememberErrorAfterUnbinding) {
  auto [local, remote] = fidl::Endpoints<Values>::Create();
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);

  struct EventHandler : public fidl::AsyncEventHandler<Values> {
    explicit EventHandler(async::Loop& loop) : loop(loop) {}

    void on_fidl_error(::fidl::UnbindInfo error) final {
      EXPECT_EQ(error.reason(), fidl::Reason::kUnexpectedMessage);
      loop.Quit();
    }

    async::Loop& loop;
  };
  EventHandler event_handler{loop};
  fidl::Client client(std::move(local), loop.dispatcher(), &event_handler);

  // Send a malformed message from the server endpoint.
  uint8_t byte = 0x0;
  ASSERT_OK(remote.channel().write(0, &byte, sizeof(byte), nullptr, 0));
  loop.Run();
  loop.ResetQuit();

  fit::result<fidl::OneWayError> result = client->OneWay({"a"});
  // The string is valid, but this call is canceled due to the previous error.
  ASSERT_TRUE(result.is_error());
  EXPECT_EQ(result.error_value().reason(), fidl::Reason::kCanceledDueToOtherError);
  EXPECT_EQ(result.error_value().underlying_reason().value(), fidl::Reason::kUnexpectedMessage);
}

template <typename T>
struct ClientUnbindTest : public ::testing::Test {};
TYPED_TEST_SUITE_P(ClientUnbindTest);

TYPED_TEST_P(ClientUnbindTest, UnbindMaybeGetEndpoint) {
  using Client = TypeParam;

  auto [local, remote] = fidl::Endpoints<Constraint>::Create();
  zx_handle_t handle_number = local.channel().get();
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  Client client(std::move(local), loop.dispatcher());

  fit::result<fidl::Error, fidl::ClientEnd<Constraint>> result = client.UnbindMaybeGetEndpoint();
  ASSERT_TRUE(result.is_ok()) << result.error_value();
  ASSERT_EQ(handle_number, result.value().channel().get());
}

TYPED_TEST_P(ClientUnbindTest, UnbindAfterFatalError) {
  using Client = TypeParam;
  using ::fidl_cpp_constraint_protocol_test::Bits;

  auto endpoints = fidl::Endpoints<Constraint>::Create();

  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  Client client(std::move(endpoints.client), loop.dispatcher());

  endpoints.server.Close(ZX_ERR_IO);
  loop.RunUntilIdle();

  fit::result result = client.UnbindMaybeGetEndpoint();
  ASSERT_TRUE(result.is_error());
  EXPECT_TRUE(result.error_value().is_peer_closed());
  EXPECT_EQ(result.error_value().status(), ZX_ERR_IO);
}

TYPED_TEST_P(ClientUnbindTest, UnbindTwice) {
  using Client = TypeParam;

  auto [local, remote] = fidl::Endpoints<Constraint>::Create();
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  Client client(std::move(local), loop.dispatcher());

  {
    fit::result result = client.UnbindMaybeGetEndpoint();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
  }

  {
    fit::result result = client.UnbindMaybeGetEndpoint();
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.error_value().reason(), fidl::Reason::kUnbind);
  }
}

TYPED_TEST_P(ClientUnbindTest, UnbindWithPendingCallsShouldFail) {
  using Client = TypeParam;

  auto [local, remote] = fidl::Endpoints<Constraint>::Create();
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  Client client(std::move(local), loop.dispatcher());

  client->Echo({}).ThenExactlyOnce([](auto&) {});

  {
    fit::result result = client.UnbindMaybeGetEndpoint();
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.error_value().reason(), fidl::Reason::kPendingTwoWayCallPreventsUnbind);
  }

  {
    fit::result result = client.UnbindMaybeGetEndpoint();
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.error_value().reason(), fidl::Reason::kUnbind);
  }
}

TYPED_TEST_P(ClientUnbindTest, UnbindAfterACompletedTwoWayCall) {
  using Client = TypeParam;

  auto [local, remote] = fidl::Endpoints<Constraint>::Create();
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  zx_handle_t handle_number = local.channel().get();
  Client client(std::move(local), loop.dispatcher());

  client->Echo({}).ThenExactlyOnce([&](auto&) { loop.Quit(); });

  class Server : public fidl::Server<Constraint> {
   public:
    void Echo(EchoRequest& request, EchoCompleter::Sync& completer) final {
      completer.Reply({request.bits()});
    }
  } server;
  fidl::ServerBinding<Constraint> binding{loop.dispatcher(), std::move(remote), &server,
                                          fidl::kIgnoreBindingClosure};
  loop.Run();

  fit::result result = client.UnbindMaybeGetEndpoint();
  ASSERT_TRUE(result.is_ok()) << result.error_value();
  ASSERT_EQ(handle_number, result.value().channel().get());
}

REGISTER_TYPED_TEST_SUITE_P(ClientUnbindTest, UnbindMaybeGetEndpoint, UnbindAfterFatalError,
                            UnbindTwice, UnbindWithPendingCallsShouldFail,
                            UnbindAfterACompletedTwoWayCall);
using ClientTypes = testing::Types<fidl::Client<Constraint>, fidl::WireClient<Constraint>>;
INSTANTIATE_TYPED_TEST_SUITE_P(TestPrefix, ClientUnbindTest, ClientTypes);
TEST(SharedClient, UafRaceOnWriteErrorDuringTeardown) {
  // Execute a multi-threaded loop to trigger the race condition between
  // Write error handling (ForgetAsyncTxn) and unbinding (ReleaseResponseContexts).
  for (int i = 0; i < 500; ++i) {
    auto [local, remote] = fidl::Endpoints<Values>::Create();
    async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
    ASSERT_OK(loop.StartThread("test-dispatcher-thread"));

    fidl::SharedClient client(std::move(local), loop.dispatcher());

    std::thread thread_call([&] {
      client->Echo({"foo"}).ThenExactlyOnce([](fidl::Result<Values::Echo>& result) {
        // Callback may or may not run depending on teardown timing.
      });
    });

    std::thread thread_teardown([&] { client.AsyncTeardown(); });

    thread_call.join();
    thread_teardown.join();
    loop.Shutdown();
  }
}

TEST(Client, DoNotInvokeErrorHandlerAfterDestroyOnOneWayEncodeError) {
  auto [local, remote] = fidl::Endpoints<Resources>::Create();
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);

  struct Owner : public fidl::AsyncEventHandler<Resources> {
    Owner(fidl::ClientEnd<Resources> client_end, async_dispatcher_t* dispatcher)
        : client(std::move(client_end), dispatcher, /*event_handler=*/this) {}

    void on_fidl_error(::fidl::UnbindInfo error) final {
      ADD_FAILURE() << "on_fidl_error must not be called after client destruction: " << error;
    }

    fidl::Client<Resources> client;
  };

  auto owner = std::make_unique<Owner>(std::move(local), loop.dispatcher());
  fit::result<fidl::OneWayError> result = owner->client->OneWay({{.h = zx::handle{}}});
  ASSERT_TRUE(result.is_error());
  EXPECT_EQ(result.error_value().reason(), fidl::Reason::kEncodeError);

  // Destroy the owner (and its fidl::Client + borrowed AsyncEventHandler) on
  // the dispatcher thread before running the queued teardown task.
  owner.reset();

  loop.RunUntilIdle();
}

TEST(WireClient, DoNotInvokeErrorHandlerAfterDestroyOnOneWayEncodeError) {
  auto [local, remote] = fidl::Endpoints<Resources>::Create();
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);

  struct Owner : public fidl::WireAsyncEventHandler<Resources> {
    Owner(fidl::ClientEnd<Resources> client_end, async_dispatcher_t* dispatcher)
        : client(std::move(client_end), dispatcher, /*event_handler=*/this) {}

    void on_fidl_error(::fidl::UnbindInfo error) final {
      ADD_FAILURE() << "on_fidl_error must not be called after client destruction: " << error;
    }

    fidl::WireClient<Resources> client;
  };

  auto owner = std::make_unique<Owner>(std::move(local), loop.dispatcher());
  fidl::OneWayStatus status = owner->client->OneWay(zx::handle{});
  ASSERT_FALSE(status.ok());
  EXPECT_EQ(status.reason(), fidl::Reason::kEncodeError);

  owner.reset();

  loop.RunUntilIdle();
}

TEST(Client, DoNotInvokeErrorHandlerAfterDestroyOnTwoWayEncodeError) {
  using ::fidl_cpp_constraint_protocol_test::Bits;
  auto [local, remote] = fidl::Endpoints<Constraint>::Create();
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);

  struct Owner : public fidl::AsyncEventHandler<Constraint> {
    Owner(fidl::ClientEnd<Constraint> client_end, async_dispatcher_t* dispatcher)
        : client(std::move(client_end), dispatcher, /*event_handler=*/this) {}

    void on_fidl_error(::fidl::UnbindInfo error) final {
      ADD_FAILURE() << "on_fidl_error must not be called after client destruction: " << error;
    }

    fidl::Client<Constraint> client;
  };

  bool callback_called = false;
  auto owner = std::make_unique<Owner>(std::move(local), loop.dispatcher());
  static_assert(Bits::TryFrom(0xff) == std::nullopt, "0xff should have invalid bits");
  owner->client->Echo({{.bits = Bits(0xff)}})
      .ThenExactlyOnce([&](fidl::Result<Constraint::Echo>& result) {
        callback_called = true;
        ASSERT_TRUE(result.is_error());
        EXPECT_EQ(result.error_value().reason(), fidl::Reason::kEncodeError);
      });

  owner.reset();

  loop.RunUntilIdle();
  EXPECT_TRUE(callback_called);
}

TEST(SharedClient, OwnedErrorHandlerStillInvokedAfterDestroyOnEncodeError) {
  auto [local, remote] = fidl::Endpoints<Resources>::Create();
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);

  bool error_called = false;
  bool handler_destroyed = false;

  struct EventHandler : public fidl::AsyncEventHandler<Resources> {
    EventHandler(bool& error_called, bool& handler_destroyed)
        : error_called(error_called), handler_destroyed(handler_destroyed) {}

    ~EventHandler() override { handler_destroyed = true; }

    void on_fidl_error(::fidl::UnbindInfo error) final {
      EXPECT_FALSE(handler_destroyed);
      EXPECT_EQ(error.reason(), fidl::Reason::kEncodeError);
      error_called = true;
    }

    bool& error_called;
    bool& handler_destroyed;
  };

  fidl::SharedClient client(std::move(local), loop.dispatcher(),
                            std::make_unique<EventHandler>(error_called, handler_destroyed));
  fit::result<fidl::OneWayError> result = client->OneWay({{.h = zx::handle{}}});
  ASSERT_TRUE(result.is_error());
  EXPECT_EQ(result.error_value().reason(), fidl::Reason::kEncodeError);

  client = {};
  EXPECT_FALSE(error_called);
  EXPECT_FALSE(handler_destroyed);

  loop.RunUntilIdle();
  EXPECT_TRUE(error_called);
  EXPECT_TRUE(handler_destroyed);
}

__NO_INLINE void OccupyStackAndRun(fit::inline_function<void()> fn) {
  __UNINITIALIZED volatile uint8_t occupied[16 * 1024];
  volatile uint8_t* ptr = occupied;
  __asm__ volatile("" : "+r"(ptr) : : "memory");
  ptr[0] = 0x5a;
  ptr[sizeof(occupied) - 1] = 0xa5;
  fn();
  ZX_ASSERT(ptr[0] == 0x5a && ptr[sizeof(occupied) - 1] == 0xa5);
}

struct SmallStackClientArgs {
  fidl::ClientEnd<Values> client_end;
  const std::vector<std::string>* payloads = nullptr;
  std::vector<std::string> replies;
  zx_status_t status = ZX_OK;
};

void* RunWireClientOnSmallStack(void* raw_args) {
  auto* args = static_cast<SmallStackClientArgs*>(raw_args);
  OccupyStackAndRun([args] {
    async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
    fidl::WireClient<Values> client(std::move(args->client_end), loop.dispatcher());
    for (const std::string& payload : *args->payloads) {
      client->Echo(fidl::StringView::FromExternal(payload))
          .ThenExactlyOnce([args, &loop](fidl::WireUnownedResult<Values::Echo>& result) {
            if (!result.ok()) {
              args->status = result.status();
            } else {
              args->replies.emplace_back(result.value().s.get());
            }
            loop.Quit();
          });
      loop.Run();
      loop.ResetQuit();
      if (args->status != ZX_OK) {
        return;
      }
    }
  });
  return nullptr;
}

TEST(WireClient, SmallThreadStackAsyncTwoWay) {
  struct EchoServer final : public fidl::WireServer<Values> {
    void Echo(EchoRequestView request, EchoCompleter::Sync& completer) override {
      completer.Reply(request->s);
    }
    void OneWay(OneWayRequestView request, OneWayCompleter::Sync& completer) override {}
  };

  EchoServer server;
  async::Loop server_loop(&kAsyncLoopConfigNeverAttachToThread);
  ASSERT_OK(server_loop.StartThread("values-echo-server"));

  auto [client_end, server_end] = fidl::Endpoints<Values>::Create();
  fidl::BindServer(server_loop.dispatcher(), std::move(server_end), &server);

  // Test inline (<= 512 B), exact 512 B boundary (16 B header + 16 B StringView + 480 B body),
  // just over 512 B (488 B body -> 520 B), and multi-page (16 KiB) messages on a 64 KiB stack.
  const std::vector<std::string> payloads = {
      "hello",
      std::string(480, 'a'),
      std::string(488, 'b'),
      std::string(16 * 1024, 'c'),
  };

  SmallStackClientArgs args{
      .client_end = std::move(client_end),
      .payloads = &payloads,
  };

  pthread_attr_t attr;
  ASSERT_EQ(0, pthread_attr_init(&attr));
  ASSERT_EQ(0, pthread_attr_setstacksize(&attr, 64 * 1024));
  pthread_t thread;
  int create_err = pthread_create(&thread, &attr, &RunWireClientOnSmallStack, &args);
  ASSERT_EQ(0, pthread_attr_destroy(&attr));
  ASSERT_EQ(0, create_err);
  ASSERT_EQ(0, pthread_join(thread, nullptr));

  EXPECT_OK(args.status);
  EXPECT_EQ(args.replies, payloads);

  server_loop.Shutdown();
}

}  // namespace
