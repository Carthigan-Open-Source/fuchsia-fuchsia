// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.component.runner/cpp/wire_types.h>
#include <fidl/fuchsia.logger/cpp/wire.h>
#include <fuchsia/io/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/driver/component/cpp/tests/test_base.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/driver/logging/cpp/structured_logger.h>
#include <lib/fidl/cpp/binding.h>
#include <lib/zx/thread.h>
#include <lib/zx/time.h>

#include <atomic>
#include <memory>
#include <optional>
#include <thread>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/diagnostics/fake-log-sink/cpp/fake_log_sink.h"

namespace {

namespace fio = fuchsia::io;
namespace frunner = fuchsia_component_runner;

using ::diagnostics::reader::LogsData;
using ::testing::ElementsAre;

constexpr char kName[] = "my-name";
constexpr char kMessage[] = "my-message";
constexpr char kDriverTag[] = "driver";

void CheckLogReadable(fuchsia_logging::FakeLogSink& sink,
                      fuchsia_diagnostics_types::Severity severity) {
  auto data = sink.ReadLogsData();
  ASSERT_TRUE(data);
  const auto& metadata = data->metadata();
  EXPECT_EQ(metadata.severity, severity);
  EXPECT_THAT(metadata.tags, ElementsAre(kDriverTag, kName));
  EXPECT_EQ(data->message(), kMessage);
}

TEST(LoggerTest, CreateAndLog) {
  async::Loop loop{&kAsyncLoopConfigNoAttachToCurrentThread};
  async::Loop ns_loop{&kAsyncLoopConfigNoAttachToCurrentThread};
  ns_loop.StartThread();

  // Set up namespace.
  auto svc = fidl::Endpoints<fuchsia_io::Directory>::Create();
  auto ns = fdf::testing::CreateNamespace(std::move(svc.client));
  ASSERT_TRUE(ns.is_ok());

  std::optional<fuchsia_logging::FakeLogSink> log_sink;

  fdf::testing::Directory svc_directory;
  svc_directory.SetOpenHandler([&log_sink](const std::string& path, auto object) {
    EXPECT_EQ(path, fidl::DiscoverableProtocolName<fuchsia_logger::LogSink>);
    ASSERT_FALSE(log_sink);
    log_sink.emplace(FUCHSIA_LOG_INFO,
                     fidl::ServerEnd<fuchsia_logger::LogSink>(object.TakeChannel()));
  });
  fidl::Binding<fio::Directory> svc_binding(&svc_directory);

  fdf::testing::Directory svc_directory2;
  svc_directory2.SetOpenHandler([&ns_loop, &svc_binding](const std::string& path, auto object) {
    EXPECT_EQ(path, ".");
    svc_binding.Bind(object.TakeChannel(), ns_loop.dispatcher());
  });

  fidl::Binding<fio::Directory> svc_binding2(&svc_directory2);
  svc_binding2.Bind(svc.server.TakeChannel(), ns_loop.dispatcher());

  auto logger = fdf::Logger::Create2(*ns, loop.dispatcher(), kName, FUCHSIA_LOG_INFO);
  ASSERT_FALSE(logger->IsNoOp());
  while (!log_sink) {
    loop.RunUntilIdle();
  }

  // Check initial state of logger.
  ASSERT_TRUE(log_sink);
  EXPECT_FALSE(log_sink->WaitForRecord(zx::time::infinite_past()));

  // Check state of logger after writing logs that were below |min_severity|.
  FDF_LOGL(TRACE, *logger, kMessage);
  EXPECT_FALSE(log_sink->WaitForRecord(zx::time::infinite_past()));
  FDF_LOGL(DEBUG, *logger, kMessage);
  EXPECT_FALSE(log_sink->WaitForRecord(zx::time::infinite_past()));

  // Check state of logger after writing logs.
  FDF_LOGL(INFO, *logger, kMessage);
  {
    SCOPED_TRACE("");
    CheckLogReadable(*log_sink, fuchsia_diagnostics_types::Severity::kInfo);
  }
  FDF_LOGL(WARNING, *logger, kMessage);
  {
    SCOPED_TRACE("");
    CheckLogReadable(*log_sink, fuchsia_diagnostics_types::Severity::kWarn);
  }
  FDF_LOGL(ERROR, *logger, kMessage);
  {
    SCOPED_TRACE("");
    CheckLogReadable(*log_sink, fuchsia_diagnostics_types::Severity::kError);
  }
}

TEST(LoggerTest, CreateNoLogSink) {
  async::Loop loop{&kAsyncLoopConfigNoAttachToCurrentThread};

  // Setup namespace.
  auto pkg = fidl::CreateEndpoints<fuchsia_io::Directory>();
  EXPECT_EQ(ZX_OK, pkg.status_value());
  auto svc = fidl::Endpoints<fuchsia_io::Directory>::Create();
  fidl::Arena arena;
  fidl::VectorView<frunner::wire::ComponentNamespaceEntry> ns_entries(arena, 2);
  ns_entries[0].Allocate(arena);
  ns_entries[0].set_path(arena, "/pkg").set_directory(std::move(pkg->client));
  ns_entries[1].Allocate(arena);
  ns_entries[1].set_path(arena, "/svc").set_directory(std::move(svc.client));
  auto ns = fdf::Namespace::Create(ns_entries);
  ASSERT_TRUE(ns.is_ok());

  svc.server.TakeChannel().reset();

  // Setup logger.
  auto logger = fdf::Logger::Create2(*ns, loop.dispatcher(), kName, FUCHSIA_LOG_INFO);
  ASSERT_TRUE(logger->IsNoOp());
}

TEST(LoggerTest, SetSeverity) {
  async::Loop loop{&kAsyncLoopConfigNoAttachToCurrentThread};
  async::Loop ns_loop{&kAsyncLoopConfigNoAttachToCurrentThread};
  ns_loop.StartThread();

  // Setup namespace.
  auto svc = fidl::Endpoints<fuchsia_io::Directory>::Create();
  auto ns = fdf::testing::CreateNamespace(std::move(svc.client));
  ASSERT_TRUE(ns.is_ok());

  // Setup logger.
  std::optional<fuchsia_logging::FakeLogSink> log_sink;

  fdf::testing::Directory svc_directory;
  svc_directory.SetOpenHandler([&log_sink](const std::string& path, auto object) {
    EXPECT_EQ(path, fidl::DiscoverableProtocolName<fuchsia_logger::LogSink>);
    ASSERT_FALSE(log_sink);
    log_sink.emplace(FUCHSIA_LOG_INFO,
                     fidl::ServerEnd<fuchsia_logger::LogSink>(object.TakeChannel()));
  });
  fidl::Binding<fio::Directory> svc_binding(&svc_directory);

  fdf::testing::Directory svc_directory2;
  svc_directory2.SetOpenHandler([&ns_loop, &svc_binding](const std::string& path, auto object) {
    EXPECT_EQ(path, ".");
    svc_binding.Bind(object.TakeChannel(), ns_loop.dispatcher());
  });
  fidl::Binding<fio::Directory> svc_binding2(&svc_directory2);

  svc_binding2.Bind(svc.server.TakeChannel(), ns_loop.dispatcher());

  auto logger = fdf::Logger::Create2(*ns, loop.dispatcher(), kName, FUCHSIA_LOG_INFO);
  ASSERT_FALSE(logger->IsNoOp());
  while (!log_sink) {
    loop.RunUntilIdle();
  }

  // Check initial state of logger.
  ASSERT_TRUE(log_sink);
  EXPECT_FALSE(log_sink->WaitForRecord(zx::time::infinite_past()));

  // Check state of logger after writing logs that were above or equal to the default
  // severity.
  FDF_LOGL(INFO, *logger, kMessage);
  {
    SCOPED_TRACE("");
    CheckLogReadable(*log_sink, fuchsia_diagnostics_types::Severity::kInfo);
  }
  FDF_LOGL(WARNING, *logger, kMessage);
  {
    SCOPED_TRACE("");
    CheckLogReadable(*log_sink, fuchsia_diagnostics_types::Severity::kWarn);
  }

  // Check severity after setting it.
  log_sink->SetSeverity(FUCHSIA_LOG_WARNING);

  for (;;) {
    loop.RunUntilIdle();

    if (logger->GetSeverity() == FUCHSIA_LOG_WARNING) {
      break;
    }

    // Unfortunately, setting the severity involves two async loops on different threads: a FIDL
    // message has to pass from the server and the client. It's not ideal, but the easiest way to
    // test this is just to sleep and then test again.
    usleep(1000);
  }

  // Check state of logger after writing logs that were below min severity.
  FDF_LOGL(INFO, *logger, kMessage);
  EXPECT_FALSE(log_sink->WaitForRecord(zx::time::infinite_past()));
  FDF_LOGL(WARNING, *logger, kMessage);
  {
    SCOPED_TRACE("");
    CheckLogReadable(*log_sink, fuchsia_diagnostics_types::Severity::kWarn);
  }
}

TEST(LoggerTest, LogVeryLongMessage) {
  async::Loop loop{&kAsyncLoopConfigNoAttachToCurrentThread};
  async::Loop ns_loop{&kAsyncLoopConfigNoAttachToCurrentThread};
  ns_loop.StartThread();

  // Set up namespace.
  auto svc = fidl::Endpoints<fuchsia_io::Directory>::Create();
  auto ns = fdf::testing::CreateNamespace(std::move(svc.client));
  ASSERT_TRUE(ns.is_ok());

  std::optional<fuchsia_logging::FakeLogSink> log_sink;

  fdf::testing::Directory svc_directory;
  svc_directory.SetOpenHandler([&log_sink](const std::string& path, auto object) {
    EXPECT_EQ(path, fidl::DiscoverableProtocolName<fuchsia_logger::LogSink>);
    ASSERT_FALSE(log_sink);
    log_sink.emplace(FUCHSIA_LOG_INFO,
                     fidl::ServerEnd<fuchsia_logger::LogSink>(object.TakeChannel()));
  });
  fidl::Binding<fio::Directory> svc_binding(&svc_directory);

  fdf::testing::Directory svc_directory2;
  svc_directory2.SetOpenHandler([&ns_loop, &svc_binding](const std::string& path, auto object) {
    EXPECT_EQ(path, ".");
    svc_binding.Bind(object.TakeChannel(), ns_loop.dispatcher());
  });

  fidl::Binding<fio::Directory> svc_binding2(&svc_directory2);
  svc_binding2.Bind(svc.server.TakeChannel(), ns_loop.dispatcher());

  auto logger = fdf::Logger::Create2(*ns, loop.dispatcher(), kName, FUCHSIA_LOG_INFO);
  ASSERT_FALSE(logger->IsNoOp());
  while (!log_sink) {
    loop.RunUntilIdle();
  }

  // Log a very long message.
  std::string long_msg(2000, 'a');
  logger->log(FUCHSIA_LOG_INFO, std::source_location::current(), "{}", long_msg);

  auto data = log_sink->ReadLogsData();
  ASSERT_TRUE(data);
  const auto& metadata = data->metadata();
  EXPECT_EQ(metadata.severity, fuchsia_diagnostics_types::Severity::kInfo);
  EXPECT_THAT(metadata.tags, ElementsAre(kDriverTag, kName));

  std::string message = data->message();
  EXPECT_LT(message.size(), 2000u);
  EXPECT_GE(message.size(), 1020u);

  if (!message.empty() && message.back() == '\0') {
    message.pop_back();
  }
  EXPECT_TRUE(message.ends_with("..."));
}

// A driver instance clears or replaces the global logger and then destroys the logger it took
// out, while other instances colocated with it may be in the middle of a logging call on their
// own threads. SetGlobalInstance must not return while such a call still holds the old logger,
// and callers that start on the new logger must not block or starve SetGlobalInstance.
TEST(LoggerTest, SetGlobalInstanceWaitsForLoggingInProgress) {
  ASSERT_FALSE(fdf::Logger::HasGlobalInstance());
  fdf::Logger first;
  fdf::Logger second;
  fdf::Logger::SetGlobalInstance(&first);

  // Stands for a logging call that is in progress on this thread.
  std::optional<fdf_internal::GlobalLoggerRef> in_progress;
  in_progress.emplace();
  EXPECT_EQ(&**in_progress, &first);

  zx::thread replacer_thread;
  zx_status_t dup_status = ZX_ERR_INTERNAL;
  std::atomic<bool> replaced = false;
  std::thread replacer([&] {
    dup_status = zx::thread::self()->duplicate(ZX_RIGHT_INSPECT, &replacer_thread);
    fdf::Logger::SetGlobalInstance(&second);
    replaced = true;
  });

  // The new logger is visible straight away, so logging calls that start now use it.
  while (fdf::Logger::GlobalInstance() != &second) {
    std::this_thread::yield();
  }
  ASSERT_EQ(dup_status, ZX_OK);

  // Keep a ref on the new logger alive across `in_progress.reset()` and `replacer.join()` to
  // verify that callers on the new epoch do not block or starve `SetGlobalInstance`.
  std::optional<fdf_internal::GlobalLoggerRef> later;
  later.emplace();
  EXPECT_EQ(&**later, &second);

  // Verify `replacer` actually blocks in `wait_cv` while `in_progress` is held.
  zx_info_thread_t info = {};
  for (;;) {
    ASSERT_EQ(replacer_thread.get_info(ZX_INFO_THREAD, &info, sizeof(info), nullptr, nullptr),
              ZX_OK);
    ASSERT_NE(info.state, ZX_THREAD_STATE_DEAD);
    ASSERT_FALSE(replaced.load());
    if (info.state == ZX_THREAD_STATE_BLOCKED_FUTEX) {
      break;
    }
    zx::nanosleep(zx::deadline_after(zx::msec(1)));
  }

  in_progress.reset();
  replacer.join();

  later.reset();
  fdf::Logger::SetGlobalInstance(nullptr);
}

// Concurrent logging on multiple threads must not starve repeated `SetGlobalInstance` swaps,
// and destroying each replaced logger immediately must not cause use-after-free.
TEST(LoggerTest, SetGlobalInstanceConcurrentLoggingAndSwaps) {
  ASSERT_FALSE(fdf::Logger::HasGlobalInstance());
  auto current = std::make_unique<fdf::Logger>();
  fdf::Logger::SetGlobalInstance(current.get());

  constexpr int kNumReaders = 4;
  std::atomic<int> ready = 0;
  std::atomic<bool> stop = false;
  std::vector<std::thread> readers;
  readers.reserve(kNumReaders);
  for (int i = 0; i < kNumReaders; ++i) {
    readers.emplace_back([&] {
      ready.fetch_add(1, std::memory_order_release);
      while (!stop.load(std::memory_order_relaxed)) {
        fdf_internal::GlobalLoggerRef ref;
        EXPECT_EQ(ref->GetSeverity(), FUCHSIA_LOG_FATAL);
      }
    });
  }

  while (ready.load(std::memory_order_acquire) < kNumReaders) {
    std::this_thread::yield();
  }

  for (int i = 0; i < 200; ++i) {
    auto next = std::make_unique<fdf::Logger>();
    fdf::Logger::SetGlobalInstance(next.get());
    // Destroy the previous logger immediately so sanitizers catch any premature return.
    current = std::move(next);
  }

  stop.store(true, std::memory_order_relaxed);
  for (auto& reader : readers) {
    reader.join();
  }

  fdf::Logger::SetGlobalInstance(nullptr);
}

// Argument expressions passed to `FDF_LOG`, `FDF_SLOG`, and `fdf::info` are evaluated before
// acquiring `GlobalLoggerRef`, so calling `SetGlobalInstance` while evaluating an argument does
// not deadlock on the same thread and routes the log record to the post-swap sink.
TEST(LoggerTest, SetGlobalInstanceInLogArgumentDoesNotDeadlock) {
  ASSERT_FALSE(fdf::Logger::HasGlobalInstance());
  async::Loop loop{&kAsyncLoopConfigNoAttachToCurrentThread};
  fdf::Namespace ns;

  auto first_endpoints = fidl::Endpoints<fuchsia_logger::LogSink>::Create();
  fuchsia_logging::FakeLogSink first_sink(FUCHSIA_LOG_INFO, std::move(first_endpoints.server));
  auto first = fdf::Logger::Create2(ns, loop.dispatcher(), "first", FUCHSIA_LOG_INFO,
                                    std::move(first_endpoints.client));
  ASSERT_FALSE(first->IsNoOp());

  auto second_endpoints = fidl::Endpoints<fuchsia_logger::LogSink>::Create();
  fuchsia_logging::FakeLogSink second_sink(FUCHSIA_LOG_INFO, std::move(second_endpoints.server));
  auto second = fdf::Logger::Create2(ns, loop.dispatcher(), "second", FUCHSIA_LOG_INFO,
                                     std::move(second_endpoints.client));
  ASSERT_FALSE(second->IsNoOp());

  fdf::Logger::SetGlobalInstance(first.get());

  FDF_LOG(INFO, "val=%d", [&] {
    fdf::Logger::SetGlobalInstance(second.get());
    return 1;
  }());
  EXPECT_EQ(fdf::Logger::GlobalInstance(), second.get());
  {
    auto data = second_sink.ReadLogsData();
    ASSERT_TRUE(data);
    EXPECT_EQ(data->message(), "val=1");
  }
  EXPECT_FALSE(first_sink.WaitForRecord(zx::time::infinite_past()));

  struct Bitfields {
    uint32_t field : 4;
  };
  Bitfields bits{.field = 7};
  FDF_SLOG(INFO, "msg",
           KV("k",
              [&] {
                fdf::Logger::SetGlobalInstance(first.get());
                return 2;
              }()),
           KV("bf", bits.field));
  EXPECT_EQ(fdf::Logger::GlobalInstance(), first.get());
  {
    auto data = first_sink.ReadLogsData();
    ASSERT_TRUE(data);
    EXPECT_EQ(data->message(), "msg");
    ASSERT_EQ(data->keys().size(), 2u);
    EXPECT_EQ(data->keys()[0].name(), "k");
    EXPECT_EQ(data->keys()[0].Get<inspect::IntPropertyValue>().value(), 2);
    EXPECT_EQ(data->keys()[1].name(), "bf");
    EXPECT_EQ(data->keys()[1].Get<inspect::UintPropertyValue>().value(), 7u);
  }
  EXPECT_FALSE(second_sink.WaitForRecord(zx::time::infinite_past()));

  fdf::info("val={}", [&] {
    fdf::Logger::SetGlobalInstance(second.get());
    return 3;
  }());
  EXPECT_EQ(fdf::Logger::GlobalInstance(), second.get());
  {
    auto data = second_sink.ReadLogsData();
    ASSERT_TRUE(data);
    EXPECT_EQ(data->message(), "val=3");
  }
  EXPECT_FALSE(first_sink.WaitForRecord(zx::time::infinite_past()));

  fdf::Logger::SetGlobalInstance(nullptr);
}

}  // namespace
