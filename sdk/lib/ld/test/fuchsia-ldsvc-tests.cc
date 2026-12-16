// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.ldsvc/cpp/wire.h>
#include <lib/elfldltl/container.h>
#include <lib/elfldltl/diagnostics-ostream.h>
#include <lib/elfldltl/diagnostics.h>
#include <lib/elfldltl/fidl.h>
#include <lib/elfldltl/layout.h>
#include <lib/elfldltl/memory.h>
#include <lib/elfldltl/soname.h>
#include <lib/elfldltl/testing/diagnostics.h>
#include <lib/elfldltl/vmar-loader.h>
#include <lib/fidl/txn_header.h>
#include <lib/ld/fetch.h>
#include <lib/ld/fuchsia-ldsvc.h>
#include <lib/ld/testing/mock-loader-service.h>
#include <lib/zx/channel.h>
#include <lib/zx/event.h>
#include <lib/zx/vmo.h>
#include <zircon/fidl.h>
#include <zircon/syscalls/object.h>

#include <algorithm>
#include <array>
#include <concepts>
#include <cstdint>
#include <cstring>
#include <map>
#include <memory>
#include <optional>
#include <source_location>
#include <sstream>
#include <string>
#include <string_view>
#include <thread>
#include <tuple>
#include <type_traits>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

namespace {

using Elf = elfldltl::Elf<>;
using Soname = elfldltl::Soname<Elf>;
using ld::testing::MockLoaderService;

struct RawReply {
  fidl_message_header_t header;
  zx_status_t rv;
  zx_handle_t object;
};
static_assert(sizeof(RawReply) == 24);

constexpr zx_txid_t kTestTxidBias = 1u << 8u;
constexpr zx_txid_t kTestConfigTxid = 1u << 9u;

// A non-movable module type used via reference (TestModule&).
struct TestModule {
  explicit TestModule(std::string name) : name_(std::move(name)) {}
  TestModule(const TestModule&) = delete;
  TestModule(TestModule&&) = delete;

  std::string_view prefetch_name() const { return name_; }

  void set_prefetch_vmo(zx::vmo vmo) { prefetch_vmo_ = std::move(vmo); }

  zx::vmo take_prefetch_vmo() { return std::exchange(prefetch_vmo_, {}); }

  bool PrefetchFailure(auto& diag, zx_status_t status) {
    failed_status_ = status;
    if (status == ZX_ERR_NOT_FOUND) {
      return diag.MissingDependency(name_);
    }
    return diag.SystemError(
        [] { return elfldltl::FidlMethodName<fuchsia_ldsvc::Loader>("LoadObject") + "(\""; },
        std::string_view{name_}, "\"): ", elfldltl::ZirconError{status});
  }

  Soname soname() const { return Soname{name_}; }

  std::string name_;
  zx::vmo prefetch_vmo_;
  zx_status_t failed_status_ = ZX_OK;
};

// A move-only, non-trivially-destructible proxy type pointing at a TestModule.
struct TestModuleProxy {
  inline static int live_count = 0;

  // Implicit conversion from TestModule& allows LoaderServiceClient<TestModuleProxy>
  // lambdas to directly satisfy ld::PrefetchApi / ld::FetchApi for TestModule
  // even though TestModuleProxy is move-only.
  explicit(false) TestModuleProxy(TestModule& module) : module_(&module) { ++live_count; }
  TestModuleProxy(const TestModuleProxy&) = delete;
  TestModuleProxy(TestModuleProxy&& other) noexcept
      : module_(std::exchange(other.module_, nullptr)) {
    ++live_count;
  }
  TestModuleProxy& operator=(const TestModuleProxy&) = delete;
  TestModuleProxy& operator=(TestModuleProxy&& other) noexcept {
    if (this != &other) {
      module_ = std::exchange(other.module_, nullptr);
    }
    return *this;
  }
  ~TestModuleProxy() { --live_count; }

  std::string_view prefetch_name() const { return module_->prefetch_name(); }

  void set_prefetch_vmo(zx::vmo vmo) const { module_->set_prefetch_vmo(std::move(vmo)); }

  zx::vmo take_prefetch_vmo() const { return module_->take_prefetch_vmo(); }

  bool PrefetchFailure(auto& diag, zx_status_t status) const {
    return module_->PrefetchFailure(diag, status);
  }

  TestModule* module_ = nullptr;
};

// A trivially-destructible non-reference proxy containing a reference member
// (exercises both kTrivial && !kReference and std::launder across slot reuse).
struct RefProxy {
  explicit(false) RefProxy(TestModule& m) : module(m) {}

  std::string_view prefetch_name() const { return module.prefetch_name(); }
  void set_prefetch_vmo(zx::vmo vmo) const { module.set_prefetch_vmo(std::move(vmo)); }
  zx::vmo take_prefetch_vmo() const { return module.take_prefetch_vmo(); }
  bool PrefetchFailure(auto& diag, zx_status_t status) const {
    return module.PrefetchFailure(diag, status);
  }

  TestModule& module;
};

using TestLoader = elfldltl::LocalVmarLoader;
using TestPhdrAllocator = elfldltl::NoArrayFromFile<Elf::Phdr>;
using elfldltl::testing::ExpectedErrorList;
using elfldltl::testing::ExpectOkDiagnostics;
using elfldltl::testing::ExpectReport;

template <typename ClientModule, typename ApiModule, class Diagnostics = ExpectOkDiagnostics>
constexpr bool kSatisfiesFetchApis =
    ld::PrefetchApi<
        decltype(std::declval<ld::LoaderServiceClient<ClientModule>&>().prefetch_function()), Elf,
        Diagnostics, ApiModule> &&
    ld::FetchApi<decltype(std::declval<ld::LoaderServiceClient<ClientModule>&>().fetch_function()),
                 Elf, Diagnostics, ApiModule, TestLoader, TestPhdrAllocator>;

static_assert(sizeof(ld::LoaderServiceClientBase) == 8);
static_assert(!std::default_initializable<ld::LoaderServiceClientBase>);
static_assert(!std::is_copy_constructible_v<ld::LoaderServiceClientBase>);
static_assert(!std::is_copy_assignable_v<ld::LoaderServiceClientBase>);
static_assert(!std::is_move_constructible_v<ld::LoaderServiceClientBase>);
static_assert(!std::is_move_assignable_v<ld::LoaderServiceClientBase>);

// Reference type (kReference == true, kTrivial == true).
static_assert(ld::LoaderServiceClientModule<TestModule&>);
static_assert(!ld::LoaderServiceClientModule<TestModule&&>);
static_assert(ld::LoaderServiceClient<TestModule&>::kReference);
static_assert(ld::LoaderServiceClient<TestModule&>::kTrivial);
static_assert(std::default_initializable<ld::LoaderServiceClient<TestModule&>>);
static_assert(!std::is_copy_constructible_v<ld::LoaderServiceClient<TestModule&>>);
static_assert(!std::is_copy_assignable_v<ld::LoaderServiceClient<TestModule&>>);
static_assert(!std::is_move_constructible_v<ld::LoaderServiceClient<TestModule&>>);
static_assert(!std::is_move_assignable_v<ld::LoaderServiceClient<TestModule&>>);
static_assert(sizeof(ld::LoaderServiceClient<TestModule&, 8>) ==
              (8 * sizeof(void*)) + std::max(sizeof(void*), size_t{8}));
static_assert(sizeof(ld::LoaderServiceClient<TestModule&, 16>) ==
              (16 * sizeof(void*)) + std::max(sizeof(void*), size_t{8}));
static_assert(sizeof(ld::LoaderServiceClient<TestModule&, 32>) ==
              (32 * sizeof(void*)) + std::max(sizeof(void*), size_t{8}));
static_assert(kSatisfiesFetchApis<TestModule&, TestModule>);
static_assert(kSatisfiesFetchApis<TestModule&, TestModule&>);

// The flavor of prefetch function that states the Config satisfies the API
// too, though its function object is stateful and move-only.  Consumers'
// constraints check it both as an rvalue and as a non-const lvalue.
using ConfigPrefetch =
    decltype(std::declval<ld::LoaderServiceClient<TestModule&>&>().prefetch_function(
        std::string_view{}));
static_assert(!std::is_copy_constructible_v<ConfigPrefetch>);
static_assert(!std::is_copy_assignable_v<ConfigPrefetch>);
static_assert(std::move_constructible<ConfigPrefetch>);
static_assert(ld::PrefetchApi<ConfigPrefetch, Elf, ExpectOkDiagnostics, TestModule>);
static_assert(ld::PrefetchApi<ConfigPrefetch&, Elf, ExpectOkDiagnostics, TestModule>);

// Non-trivially-destructible, move-only non-reference type
// (kReference == false, kTrivial == false).
static_assert(ld::LoaderServiceClientModule<TestModuleProxy>);
static_assert(!std::is_reference_v<TestModuleProxy>);
static_assert(!std::is_trivially_destructible_v<TestModuleProxy>);
static_assert(!std::is_copy_constructible_v<TestModuleProxy>);
static_assert(!ld::LoaderServiceClient<TestModuleProxy>::kReference);
static_assert(!ld::LoaderServiceClient<TestModuleProxy>::kTrivial);
static_assert(std::default_initializable<ld::LoaderServiceClient<TestModuleProxy>>);
static_assert(!std::is_copy_constructible_v<ld::LoaderServiceClient<TestModuleProxy>>);
static_assert(!std::is_copy_assignable_v<ld::LoaderServiceClient<TestModuleProxy>>);
static_assert(!std::is_move_constructible_v<ld::LoaderServiceClient<TestModuleProxy>>);
static_assert(!std::is_move_assignable_v<ld::LoaderServiceClient<TestModuleProxy>>);
static_assert(kSatisfiesFetchApis<TestModuleProxy, TestModule>);

// Trivially-destructible non-reference type
// (kReference == false, kTrivial == true).
static_assert(ld::LoaderServiceClientModule<RefProxy>);
static_assert(!std::is_reference_v<RefProxy>);
static_assert(std::is_trivially_destructible_v<RefProxy>);
static_assert(!ld::LoaderServiceClient<RefProxy>::kReference);
static_assert(ld::LoaderServiceClient<RefProxy>::kTrivial);
static_assert(std::default_initializable<ld::LoaderServiceClient<RefProxy>>);
static_assert(!std::is_copy_constructible_v<ld::LoaderServiceClient<RefProxy>>);
static_assert(!std::is_copy_assignable_v<ld::LoaderServiceClient<RefProxy>>);
static_assert(!std::is_move_constructible_v<ld::LoaderServiceClient<RefProxy>>);
static_assert(!std::is_move_assignable_v<ld::LoaderServiceClient<RefProxy>>);
static_assert(kSatisfiesFetchApis<RefProxy, TestModule>);
static_assert(kSatisfiesFetchApis<RefProxy, RefProxy>);

zx_koid_t GetKoid(const zx::vmo& vmo, std::source_location loc = std::source_location::current()) {
  ::testing::ScopedTrace trace(loc.file_name(), static_cast<int>(loc.line()), "GetKoid");
  zx_info_handle_basic_t info = {};
  EXPECT_EQ(vmo.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr), ZX_OK);
  return info.koid;
}

struct TaggedVmo {
  zx::vmo vmo;
  zx_koid_t koid = ZX_KOID_INVALID;
};

TaggedVmo MakeTaggedVmo(uint64_t tag, std::source_location loc = std::source_location::current()) {
  ::testing::ScopedTrace trace(loc.file_name(), static_cast<int>(loc.line()), "MakeTaggedVmo");
  TaggedVmo result;
  EXPECT_EQ(zx::vmo::create(sizeof(tag), 0, &result.vmo), ZX_OK);
  if (result.vmo) {
    EXPECT_EQ(result.vmo.write(&tag, 0, sizeof(tag)), ZX_OK);
    result.koid = GetKoid(result.vmo, loc);
    EXPECT_NE(result.koid, ZX_KOID_INVALID);
  }
  return result;
}

zx_koid_t ExpectTaggedVmo(MockLoaderService& mock, std::string_view name, uint64_t tag,
                          std::source_location loc = std::source_location::current()) {
  ::testing::ScopedTrace trace(loc.file_name(), static_cast<int>(loc.line()), name);
  auto [vmo, koid] = MakeTaggedVmo(tag, loc);
  mock.ExpectLoadObject(name, zx::ok(std::move(vmo)));
  return koid;
}

// Verify both VMO KOID and readable payload through elfldltl::VmoFile.
template <class VmoFile>
void ExpectTaggedVmoFile(VmoFile& file, zx_koid_t expected_koid, uint64_t expected_tag,
                         std::source_location loc = std::source_location::current()) {
  ::testing::ScopedTrace trace(loc.file_name(), static_cast<int>(loc.line()),
                               "ExpectTaggedVmoFile");
  zx_info_handle_basic_t info = {};
  ASSERT_EQ(file.borrow()->get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr),
            ZX_OK);
  EXPECT_EQ(info.koid, expected_koid);

  uint64_t actual_tag = 0;
  ASSERT_EQ(file.borrow()->read(&actual_tag, 0, sizeof(actual_tag)), ZX_OK);
  EXPECT_EQ(actual_tag, expected_tag);
}

RawReply MakeRawReply(zx_txid_t txid, uint64_t ordinal, zx_status_t rv,
                      zx_handle_t object = FIDL_HANDLE_ABSENT) {
  RawReply msg{};
  fidl_init_txn_header(&msg.header, txid, ordinal, 0);
  msg.rv = rv;
  msg.object = object;
  return msg;
}

void WriteRawReply(const zx::channel& server, const RawReply& msg, zx::handle handle = {},
                   std::source_location loc = std::source_location::current()) {
  ::testing::ScopedTrace trace(loc.file_name(), static_cast<int>(loc.line()), "WriteRawReply");
  if (handle) {
    zx_handle_t raw = handle.release();
    ASSERT_EQ(server.write(0, &msg, sizeof(msg), &raw, 1), ZX_OK);
  } else {
    ASSERT_EQ(server.write(0, &msg, sizeof(msg), nullptr, 0), ZX_OK);
  }
}

void WriteLoadObjectReply(const zx::channel& server, uint8_t index, zx::result<zx::vmo> result,
                          std::source_location loc = std::source_location::current()) {
  if (result.is_ok()) {
    WriteRawReply(server,
                  MakeRawReply(kTestTxidBias + index, fuchsia_ldsvc::Loader::LoadObject::kOrdinal,
                               ZX_OK, FIDL_HANDLE_PRESENT),
                  std::move(*result), loc);
  } else {
    WriteRawReply(server,
                  MakeRawReply(kTestTxidBias + index, fuchsia_ldsvc::Loader::LoadObject::kOrdinal,
                               result.error_value()),
                  {}, loc);
  }
}

void WriteConfigReply(const zx::channel& server, zx_status_t rv = ZX_OK,
                      std::source_location loc = std::source_location::current()) {
  WriteRawReply(server, MakeRawReply(kTestConfigTxid, fuchsia_ldsvc::Loader::Config::kOrdinal, rv),
                {}, loc);
}

zx::handle MakeTestEvent(std::source_location loc = std::source_location::current()) {
  ::testing::ScopedTrace trace(loc.file_name(), static_cast<int>(loc.line()), "MakeTestEvent");
  zx::event event;
  EXPECT_EQ(zx::event::create(0, &event), ZX_OK);
  return event;
}

zx::handle MakeEmptyVmo(std::source_location loc = std::source_location::current()) {
  ::testing::ScopedTrace trace(loc.file_name(), static_cast<int>(loc.line()), "MakeEmptyVmo");
  zx::vmo vmo;
  EXPECT_EQ(zx::vmo::create(0, 0, &vmo), ZX_OK);
  return vmo;
}

// Probes a channel with a zero-byte read to check for ZX_ERR_SHOULD_WAIT
// (empty, peer alive) or ZX_ERR_PEER_CLOSED (empty, peer closed).
zx_status_t ChannelReadStatus(const zx::channel& channel) {
  uint32_t actual_bytes = 0, actual_handles = 0;
  return channel.read(0, nullptr, nullptr, 0, 0, &actual_bytes, &actual_handles);
}

TEST(LdTests, LoaderServiceObjectCallSyncAndPadding) {
  MockLoaderService mock;
  ASSERT_NO_FATAL_FAILURE(mock.Init());
  zx::channel channel = mock.client().TakeChannel();

  // Exercise every string length 0..17 (including empty string and exact
  // 8-byte multiples 8 and 16) and the 1024-byte FIDL limit.
  std::vector<std::string> names;
  for (size_t len = 0; len <= 17; ++len) {
    names.emplace_back(len, static_cast<char>('a' + (len % 26)));
  }
  names.emplace_back(1024, 'x');

  std::vector<zx_koid_t> expected_koids(names.size());
  for (size_t i = 0; i < names.size(); ++i) {
    expected_koids[i] = ExpectTaggedVmo(mock, names[i], i + 1);
  }
  mock.ExpectLoadObject("missing.so", zx::error{ZX_ERR_NOT_FOUND});
  mock.ExpectLoadObject("denied.so", zx::error{ZX_ERR_ACCESS_DENIED});
  mock.ExpectConfig("", zx::ok());
  const zx_koid_t empty_async_koid = ExpectTaggedVmo(mock, "", 99);

  for (size_t i = 0; i < names.size(); ++i) {
    SCOPED_TRACE("len=" + std::to_string(names[i].size()));
    auto result = ld::LoaderServiceObjectCall(channel.borrow(), names[i]);
    ASSERT_TRUE(result.is_ok()) << result.status_string();
    ASSERT_TRUE((*result).is_ok()) << (*result).status_string();
    EXPECT_EQ(GetKoid(**result), expected_koids[i]);
  }

  // Service errors must come back in the inner zx::result, not abort or fail
  // the outer transport result.
  constexpr std::pair<std::string_view, zx_status_t> kServiceErrors[] = {
      {"missing.so", ZX_ERR_NOT_FOUND},
      {"denied.so", ZX_ERR_ACCESS_DENIED},
  };
  for (auto [name, expected_status] : kServiceErrors) {
    SCOPED_TRACE(name);
    auto result = ld::LoaderServiceObjectCall(channel.borrow(), name);
    ASSERT_TRUE(result.is_ok()) << result.status_string();
    ASSERT_TRUE((*result).is_error());
    EXPECT_EQ((*result).error_value(), expected_status);
  }

  // Empty strings are valid FIDL string:1024 payloads for Config and async
  // LoadObject requests as well.
  {
    SCOPED_TRACE("empty async Config and LoadObject");
    ASSERT_TRUE(ld::LoaderServiceConfig(channel.borrow(), "").is_ok());
    ASSERT_TRUE(ld::LoaderServiceObjectRequest(channel.borrow(), 0, "").is_ok());
    auto reply = ld::LoaderServiceObjectReply(channel);
    ASSERT_TRUE(reply.is_ok()) << reply.status_string();
    EXPECT_EQ(reply->first, 0);
    ASSERT_TRUE(reply->second.is_ok());
    EXPECT_EQ(GetKoid(*reply->second), empty_async_koid);
  }

  // Over-length strings must fail locally before writing to the channel.
  const std::string too_long(1025, 'z');
  EXPECT_EQ(ld::LoaderServiceObjectCall(channel.borrow(), too_long).status_value(),
            ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(ld::LoaderServiceObjectRequest(channel.borrow(), 0, too_long).status_value(),
            ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(ld::LoaderServiceConfig(channel.borrow(), too_long).status_value(),
            ZX_ERR_INVALID_ARGS);
}

TEST(LdTests, LoaderServiceLowLevelAsyncPermutedWithConfig) {
  MockLoaderService mock(MockLoaderService::kDefaultAsyncDelay);
  ASSERT_NO_FATAL_FAILURE(mock.Init());
  zx::channel channel = mock.client().TakeChannel();

  constexpr size_t kCount = 10;
  mock.ExpectConfig("asan-ubsan", zx::ok());

  std::array<std::string, kCount> names;
  std::array<zx_koid_t, kCount> expected_koids{};
  for (size_t i = 0; i < kCount; ++i) {
    // Mix 8-byte-multiple and non-multiple lengths.
    names[i] =
        (i % 2 == 0) ? ("lib" + std::to_string(i) + ".so") : ("lib00" + std::to_string(i) + ".so");
    if (i == 3) {
      mock.ExpectLoadObject(names[i], zx::error{ZX_ERR_NOT_FOUND});
    } else {
      expected_koids[i] = ExpectTaggedVmo(mock, names[i], i + 100);
    }
  }

  ASSERT_TRUE(ld::LoaderServiceConfig(channel.borrow(), "asan-ubsan").is_ok());
  for (uint8_t i = 0; i < kCount; ++i) {
    // Include high indices up to 255 to verify the uint8_t txid round-trip.
    const uint8_t index = static_cast<uint8_t>(i == kCount - 1 ? 255 : i);
    ASSERT_TRUE(ld::LoaderServiceObjectRequest(channel.borrow(), index, names[i]).is_ok());
  }

  std::map<uint8_t, zx::result<zx::vmo>> replies;
  for (size_t received = 0; received < kCount; ++received) {
    auto reply = ld::LoaderServiceObjectReply(channel);
    ASSERT_TRUE(reply.is_ok()) << reply.status_string();
    auto [index, vmo_result] = *std::move(reply);
    auto [it, inserted] = replies.emplace(index, std::move(vmo_result));
    EXPECT_TRUE(inserted) << "duplicate index " << static_cast<int>(index);
  }
  EXPECT_TRUE(channel.is_valid());

  for (uint8_t i = 0; i < kCount; ++i) {
    SCOPED_TRACE(names[i]);
    const uint8_t index = static_cast<uint8_t>(i == kCount - 1 ? 255 : i);
    auto it = replies.find(index);
    ASSERT_NE(it, replies.end()) << "missing index " << static_cast<int>(index);
    if (i == 3) {
      ASSERT_TRUE(it->second.is_error());
      EXPECT_EQ(it->second.error_value(), ZX_ERR_NOT_FOUND);
    } else {
      ASSERT_TRUE(it->second.is_ok()) << it->second.status_string();
      EXPECT_EQ(GetKoid(*it->second), expected_koids[i]);
    }
  }
}

TEST(LdTests, LoaderServiceObjectReplyReadsBeforePeerClosed) {
  zx::channel client, server;
  ASSERT_EQ(zx::channel::create(0, &client, &server), ZX_OK);

  auto [vmo, expected_koid] = MakeTaggedVmo(42);
  ASSERT_NO_FATAL_FAILURE(WriteLoadObjectReply(server, 7, zx::ok(std::move(vmo))));

  // Close the server end BEFORE reading; both READABLE and PEER_CLOSED are now
  // asserted on `client`, and the queued reply must not be lost.
  server.reset();

  auto reply = ld::LoaderServiceObjectReply(client);
  ASSERT_TRUE(reply.is_ok()) << reply.status_string();
  EXPECT_EQ(reply->first, 7);
  ASSERT_TRUE(reply->second.is_ok());
  EXPECT_EQ(GetKoid(*reply->second), expected_koid);

  // Now the channel is empty and closed.
  auto eof = ld::LoaderServiceObjectReply(client);
  ASSERT_TRUE(eof.is_error());
  EXPECT_EQ(eof.error_value(), ZX_ERR_PEER_CLOSED);
}

TEST(LdTests, LoaderServiceObjectReplyProtocolViolations) {
  auto expect_io_invalid = [](std::string_view label, auto write_bad_reply,
                              std::source_location loc = std::source_location::current()) {
    ::testing::ScopedTrace trace(loc.file_name(), static_cast<int>(loc.line()), label);
    zx::channel client, server;
    ASSERT_EQ(zx::channel::create(0, &client, &server), ZX_OK);
    ASSERT_NO_FATAL_FAILURE(write_bad_reply(server));
    auto reply = ld::LoaderServiceObjectReply(client);
    ASSERT_TRUE(reply.is_error());
    EXPECT_EQ(reply.error_value(), ZX_ERR_IO_INVALID);
    EXPECT_FALSE(client.is_valid());
  };

  auto expect_bad_reply = [&](std::string_view label, auto mutate, zx::handle handle = {},
                              std::source_location loc = std::source_location::current()) {
    expect_io_invalid(
        label,
        [&](zx::channel& server) {
          RawReply msg =
              MakeRawReply(kTestTxidBias, fuchsia_ldsvc::Loader::LoadObject::kOrdinal,
                           ZX_ERR_NOT_FOUND, handle ? FIDL_HANDLE_PRESENT : FIDL_HANDLE_ABSENT);
          mutate(msg);
          WriteRawReply(server, msg, std::move(handle), loc);
        },
        loc);
  };

  expect_bad_reply("wrong magic", [](RawReply& m) { m.header.magic_number = 0xff; });
  expect_bad_reply("wrong ordinal", [](RawReply& m) { m.header.ordinal = kFidlOrdinalEpitaph; });
  expect_bad_reply("zero txid", [](RawReply& m) { m.header.txid = 0; });
  expect_bad_reply("out-of-range txid", [](RawReply& m) { m.header.txid = kTestConfigTxid + 1; });
  expect_bad_reply(
      "non-VMO handle on ZX_OK reply", [](RawReply& m) { m.rv = ZX_OK; }, MakeTestEvent());
  expect_bad_reply("non-ABSENT object placeholder on error reply",
                   [](RawReply& m) { m.object = 0x12345678; });
  expect_bad_reply(
      "Config reply with unexpected handle",
      [](RawReply& m) {
        m.header.txid = kTestConfigTxid;
        m.header.ordinal = fuchsia_ldsvc::Loader::Config::kOrdinal;
        m.rv = ZX_OK;
      },
      MakeEmptyVmo());
  expect_bad_reply("ZX_OK LoadObject reply missing VMO", [](RawReply& m) { m.rv = ZX_OK; });
  expect_bad_reply("error LoadObject reply with unexpected VMO", [](RawReply&) {}, MakeEmptyVmo());
  expect_bad_reply("Config txid with LoadObject ordinal", [](RawReply& m) {
    m.header.txid = kTestConfigTxid;
    m.rv = ZX_OK;
  });

  expect_io_invalid("oversized reply", [](zx::channel& server) {
    std::array<std::byte, sizeof(RawReply) + 8> big{};
    ASSERT_EQ(server.write(0, big.data(), static_cast<uint32_t>(big.size()), nullptr, 0), ZX_OK);
  });
  expect_io_invalid("empty 0-byte reply", [](zx::channel& server) {
    ASSERT_EQ(server.write(0, nullptr, 0, nullptr, 0), ZX_OK);
  });
  expect_io_invalid("header-only 16-byte reply", [](zx::channel& server) {
    fidl_message_header_t hdr{};
    fidl_init_txn_header(&hdr, kTestTxidBias, fuchsia_ldsvc::Loader::LoadObject::kOrdinal, 0);
    ASSERT_EQ(server.write(0, &hdr, sizeof(hdr), nullptr, 0), ZX_OK);
  });
}

TEST(LdTests, LoaderServiceObjectCallProtocolViolations) {
  auto expect_call_io_invalid = [](std::string_view label, auto reply_fn,
                                   std::source_location loc = std::source_location::current()) {
    ::testing::ScopedTrace trace(loc.file_name(), static_cast<int>(loc.line()), label);
    zx::channel client, server;
    ASSERT_EQ(zx::channel::create(0, &client, &server), ZX_OK);

    std::thread responder([server = std::move(server), reply_fn = std::move(reply_fn)] mutable {
      zx_signals_t pending = 0;
      ASSERT_EQ(server.wait_one(ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(),
                                &pending),
                ZX_OK);
      std::array<std::byte, 64> req{};
      uint32_t bytes = 0;
      uint32_t handles = 0;
      ASSERT_EQ(server.read(0, req.data(), nullptr, static_cast<uint32_t>(req.size()), 0, &bytes,
                            &handles),
                ZX_OK);
      ASSERT_GE(bytes, sizeof(fidl_message_header_t));
      fidl_message_header_t req_hdr{};
      memcpy(&req_hdr, req.data(), sizeof(req_hdr));
      reply_fn(server, req_hdr.txid);
    });

    auto result = ld::LoaderServiceObjectCall(client.borrow(), "bad.so");
    responder.join();
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.error_value(), ZX_ERR_IO_INVALID);
  };

  auto expect_call_bad_reply = [&](std::string_view label, auto mutate, zx::handle handle = {},
                                   std::source_location loc = std::source_location::current()) {
    expect_call_io_invalid(
        label,
        [mutate = std::move(mutate), handle = std::move(handle), loc](zx::channel& server,
                                                                      zx_txid_t txid) mutable {
          RawReply msg =
              MakeRawReply(txid, fuchsia_ldsvc::Loader::LoadObject::kOrdinal, ZX_ERR_NOT_FOUND,
                           handle ? FIDL_HANDLE_PRESENT : FIDL_HANDLE_ABSENT);
          mutate(msg);
          WriteRawReply(server, msg, std::move(handle), loc);
        },
        loc);
  };

  expect_call_bad_reply("wrong ordinal",
                        [](RawReply& m) { m.header.ordinal = kFidlOrdinalEpitaph; });
  expect_call_bad_reply("non-VMO handle", [](RawReply& m) { m.rv = ZX_OK; }, MakeTestEvent());
  expect_call_io_invalid("oversized reply", [](zx::channel& server, zx_txid_t txid) {
    std::array<std::byte, sizeof(RawReply) + 8> big{};
    fidl_message_header_t hdr{};
    fidl_init_txn_header(&hdr, txid, fuchsia_ldsvc::Loader::LoadObject::kOrdinal, 0);
    memcpy(big.data(), &hdr, sizeof(hdr));
    ASSERT_EQ(server.write(0, big.data(), static_cast<uint32_t>(big.size()), nullptr, 0), ZX_OK);
  });
}

TEST(LdTests, LoaderServiceClone) {
  MockLoaderService mock;
  ASSERT_NO_FATAL_FAILURE(mock.Init());
  zx::channel channel = mock.client().TakeChannel();

  // Successful Clone returns a working client channel bound to the mock server.
  mock.ExpectClone(zx::ok());
  const zx_koid_t cloned_koid = ExpectTaggedVmo(mock, "via-clone.so", 321);
  // Service error is reported in the inner zx::result and keeps the channel usable.
  mock.ExpectClone(zx::error{ZX_ERR_NOT_SUPPORTED});
  const zx_koid_t orig_koid = ExpectTaggedVmo(mock, "after-failed-clone.so", 322);

  {
    auto cloned = ld::LoaderServiceClone(channel.borrow());
    ASSERT_TRUE(cloned.is_ok()) << cloned.status_string();
    ASSERT_TRUE((*cloned).is_ok()) << (*cloned).status_string();
    ASSERT_TRUE((**cloned).is_valid());

    auto obj = ld::LoaderServiceObjectCall((**cloned).borrow(), "via-clone.so");
    ASSERT_TRUE(obj.is_ok()) << obj.status_string();
    ASSERT_TRUE((*obj).is_ok()) << (*obj).status_string();
    EXPECT_EQ(GetKoid(**obj), cloned_koid);
  }

  {
    auto failed = ld::LoaderServiceClone(channel.borrow());
    ASSERT_TRUE(failed.is_ok()) << failed.status_string();
    ASSERT_TRUE((*failed).is_error());
    EXPECT_EQ((*failed).error_value(), ZX_ERR_NOT_SUPPORTED);

    auto obj = ld::LoaderServiceObjectCall(channel.borrow(), "after-failed-clone.so");
    ASSERT_TRUE(obj.is_ok()) << obj.status_string();
    ASSERT_TRUE((*obj).is_ok()) << (*obj).status_string();
    EXPECT_EQ(GetKoid(**obj), orig_koid);
  }

  // Invalid channel fails locally with ZX_ERR_BAD_HANDLE.
  {
    zx::channel invalid;
    auto res = ld::LoaderServiceClone(invalid.borrow());
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value(), ZX_ERR_BAD_HANDLE);
  }

  // Peer-closed channel reports ZX_ERR_PEER_CLOSED as an outer transport error.
  {
    zx::channel client, server;
    ASSERT_EQ(zx::channel::create(0, &client, &server), ZX_OK);
    server.reset();
    auto res = ld::LoaderServiceClone(client.borrow());
    ASSERT_TRUE(res.is_error());
    EXPECT_EQ(res.error_value(), ZX_ERR_PEER_CLOSED);
  }

  // Protocol violations on Clone replies report ZX_ERR_IO_INVALID.
  auto expect_clone_io_invalid = [](std::string_view label, auto reply_fn,
                                    std::source_location loc = std::source_location::current()) {
    ::testing::ScopedTrace trace(loc.file_name(), static_cast<int>(loc.line()), label);
    zx::channel client, server;
    ASSERT_EQ(zx::channel::create(0, &client, &server), ZX_OK);

    std::thread responder([server = std::move(server), reply_fn = std::move(reply_fn)] mutable {
      zx_signals_t pending = 0;
      ASSERT_EQ(server.wait_one(ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(),
                                &pending),
                ZX_OK);
      std::array<std::byte, 64> req{};
      zx::handle cloned_server;
      uint32_t bytes = 0;
      uint32_t handles = 0;
      ASSERT_EQ(server.read(0, req.data(), cloned_server.reset_and_get_address(),
                            static_cast<uint32_t>(req.size()), 1, &bytes, &handles),
                ZX_OK);
      ASSERT_EQ(bytes, 24u);
      ASSERT_EQ(handles, 1u);
      fidl_message_header_t req_hdr{};
      memcpy(&req_hdr, req.data(), sizeof(req_hdr));
      EXPECT_EQ(req_hdr.ordinal, fuchsia_ldsvc::Loader::Clone::kOrdinal);
      reply_fn(server, req_hdr.txid);
    });

    auto result = ld::LoaderServiceClone(client.borrow());
    responder.join();
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.error_value(), ZX_ERR_IO_INVALID);
  };

  expect_clone_io_invalid("wrong ordinal", [](zx::channel& server, zx_txid_t txid) {
    RawReply msg = MakeRawReply(txid, kFidlOrdinalEpitaph, ZX_OK, FIDL_HANDLE_ABSENT);
    WriteRawReply(server, msg);
  });
  expect_clone_io_invalid("unexpected handle in reply", [](zx::channel& server, zx_txid_t txid) {
    RawReply msg =
        MakeRawReply(txid, fuchsia_ldsvc::Loader::Clone::kOrdinal, ZX_OK, FIDL_HANDLE_PRESENT);
    WriteRawReply(server, msg, MakeTestEvent());
  });
  expect_clone_io_invalid("oversized reply", [](zx::channel& server, zx_txid_t txid) {
    std::array<std::byte, sizeof(RawReply) + 8> big{};
    fidl_message_header_t hdr{};
    fidl_init_txn_header(&hdr, txid, fuchsia_ldsvc::Loader::Clone::kOrdinal, 0);
    memcpy(big.data(), &hdr, sizeof(hdr));
    ASSERT_EQ(server.write(0, big.data(), static_cast<uint32_t>(big.size()), nullptr, 0), ZX_OK);
  });
  expect_clone_io_invalid("header-only 16-byte reply", [](zx::channel& server, zx_txid_t txid) {
    fidl_message_header_t hdr{};
    fidl_init_txn_header(&hdr, txid, fuchsia_ldsvc::Loader::Clone::kOrdinal, 0);
    ASSERT_EQ(server.write(0, &hdr, sizeof(hdr), nullptr, 0), ZX_OK);
  });
}

TEST(LdTests, LoaderServiceConfigReplySkippedSynchronously) {
  // With synchronous MockLoaderService, the Config reply is guaranteed to
  // arrive before the LoadObject reply on every run/seed.
  MockLoaderService mock(MockLoaderService::kSynchronous);
  ASSERT_NO_FATAL_FAILURE(mock.Init());
  zx::channel channel = mock.client().TakeChannel();

  mock.ExpectConfig("asan", zx::ok());
  const zx_koid_t expected_koid = ExpectTaggedVmo(mock, "after-config.so", 55);

  ASSERT_TRUE(ld::LoaderServiceConfig(channel.borrow(), "asan").is_ok());
  ASSERT_TRUE(ld::LoaderServiceObjectRequest(channel.borrow(), 4, "after-config.so").is_ok());

  auto reply = ld::LoaderServiceObjectReply(channel);
  ASSERT_TRUE(reply.is_ok()) << reply.status_string();
  EXPECT_EQ(reply->first, 4);
  ASSERT_TRUE(reply->second.is_ok());
  EXPECT_EQ(GetKoid(*reply->second), expected_koid);
}

TEST(LdTests, LoaderServiceClientSingleSyncFastPath) {
  MockLoaderService mock(MockLoaderService::kDefaultAsyncDelay);
  ASSERT_NO_FATAL_FAILURE(mock.Init());

  const zx_koid_t expected_koid = ExpectTaggedVmo(mock, "single.so", 77);
  mock.ExpectLoadObject("missing-single.so", zx::error{ZX_ERR_NOT_FOUND});

  ld::LoaderServiceClient<TestModule&> client{mock.client().TakeChannel()};
  ld::PrefetchApi<Elf, ExpectOkDiagnostics, TestModule> auto prefetch = client.prefetch_function();
  ld::FetchApi<Elf, ExpectOkDiagnostics, TestModule, TestLoader, TestPhdrAllocator> auto fetch =
      client.fetch_function();

  {
    SCOPED_TRACE("sync success");
    auto diag = ExpectOkDiagnostics();
    TestModule mod{"single.so"};
    // more=false with nothing pending uses synchronous LoaderServiceObjectCall.
    ASSERT_TRUE(prefetch(diag, mod.soname(), mod, false));
    auto file = fetch(diag, mod.soname(), mod);
    ASSERT_TRUE(file.is_ok());
    ExpectTaggedVmoFile(*file, expected_koid, 77);
  }

  // Synchronous Call() invokes PrefetchFailure() immediately; with keep-going
  // diagnostics, Fetch() returns fit::error{true} without stalling.
  {
    SCOPED_TRACE("sync service error");
    ExpectedErrorList expected{
        ExpectReport{"cannot open dependency: ", "missing-single.so"},
    };
    TestModule missing{"missing-single.so"};
    ASSERT_TRUE(prefetch(expected, missing.soname(), missing, false));
    EXPECT_EQ(missing.failed_status_, ZX_ERR_NOT_FOUND);
    auto file = fetch(expected, missing.soname(), missing);
    ASSERT_TRUE(file.is_error());
    EXPECT_TRUE(file.error_value());
  }

  zx::channel returned = std::move(client).Finish();
  EXPECT_TRUE(returned.is_valid());

  // Synchronous Call() transport failure reports SystemError and fails channel.
  {
    SCOPED_TRACE("sync transport error");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);
    server_ch.reset();

    ld::LoaderServiceClient<TestModule&> closed_client{std::move(client_ch)};
    ExpectedErrorList expected{
        ExpectReport{"cannot make fuchsia.ldsvc.Loader call: ",
                     elfldltl::ZirconError{ZX_ERR_PEER_CLOSED}},
    };
    TestModule mod{"closed-single.so"};
    EXPECT_TRUE(closed_client.prefetch_function()(expected, mod.soname(), mod, false));
    auto file = closed_client.fetch_function()(expected, mod.soname(), mod);
    ASSERT_TRUE(file.is_error());
    EXPECT_FALSE(file.error_value());
    EXPECT_FALSE(std::move(closed_client).Finish().is_valid());
  }
}

template <ld::LoaderServiceClientModule ClientModule, uint8_t MaxPending>
void RunBatchPhase(MockLoaderService& mock, zx::channel& channel, std::string_view prefix,
                   size_t count, uint64_t tag_base, std::optional<std::string_view> config = {},
                   std::source_location loc = std::source_location::current()) {
  ::testing::ScopedTrace trace(loc.file_name(), static_cast<int>(loc.line()), prefix);
  if (config) {
    mock.ExpectConfig(*config, zx::ok());
  }

  std::vector<std::unique_ptr<TestModule>> modules;
  std::vector<zx_koid_t> expected_koids(count, ZX_KOID_INVALID);
  for (size_t i = 0; i < count; ++i) {
    // Include 8-byte-multiple names as well as unaligned lengths.
    std::string name = (i % 2 == 0) ? (std::string(prefix) + "0" + std::to_string(i) + ".so")
                                    : (std::string(prefix) + "dep-" + std::to_string(i) + ".so");
    modules.push_back(std::make_unique<TestModule>(std::move(name)));
    expected_koids[i] = ExpectTaggedVmo(mock, modules.back()->prefetch_name(), tag_base + i, loc);
  }

  ExpectOkDiagnostics diag;
  ld::LoaderServiceClient<ClientModule, MaxPending> client{std::move(channel)};

  auto run_batch = [&](auto prefetch) {
    ld::FetchApi<Elf, ExpectOkDiagnostics, TestModule, TestLoader, TestPhdrAllocator> auto fetch =
        client.fetch_function();
    for (size_t i = 0; i < count; ++i) {
      SCOPED_TRACE(modules[i]->prefetch_name());
      ASSERT_TRUE(prefetch(diag, modules[i]->soname(), *modules[i], i + 1 < count));
    }
    for (size_t i = 0; i < count; ++i) {
      SCOPED_TRACE(modules[i]->prefetch_name());
      auto file = fetch(diag, modules[i]->soname(), *modules[i]);
      ASSERT_TRUE(file.is_ok());
      ExpectTaggedVmoFile(*file, expected_koids[i], tag_base + i);
    }
  };
  if (config) {
    ASSERT_NO_FATAL_FAILURE(run_batch(client.prefetch_function(*config)));
  } else {
    ASSERT_NO_FATAL_FAILURE(run_batch(client.prefetch_function()));
  }

  channel = std::move(client).Finish();
  ASSERT_TRUE(channel.is_valid());
}

void RunPermutedBatchTest(zx::duration async_delay) {
  MockLoaderService mock(async_delay);
  ASSERT_NO_FATAL_FAILURE(mock.Init());
  zx::channel channel = mock.client().TakeChannel();

  // Phase 1: reference type (kReference == true, kTrivial == true) with
  // Config() + MaxPending=4 (< 12) to exercise backpressure and out-of-order
  // reply matching.
  ASSERT_NO_FATAL_FAILURE((RunBatchPhase<TestModule&, 4>(mock, channel, "lib", 12, 1, "asan")));

  // Phase 2: reuse the Finish()'d channel with move-only,
  // non-trivially-destructible TestModuleProxy (kReference == false, kTrivial == false).
  TestModuleProxy::live_count = 0;
  ASSERT_NO_FATAL_FAILURE((RunBatchPhase<TestModuleProxy, 3>(mock, channel, "nt-", 6, 200)));
  EXPECT_EQ(TestModuleProxy::live_count, 0);

  // Phase 3: reuse the channel again with trivially-destructible non-reference
  // RefProxy (kReference == false, kTrivial == true).
  ASSERT_NO_FATAL_FAILURE((RunBatchPhase<RefProxy, 3>(mock, channel, "tr-", 6, 400)));
}

TEST(LdTests, LoaderServiceClientSynchronousBatch) {
  RunPermutedBatchTest(MockLoaderService::kSynchronous);
}

TEST(LdTests, LoaderServiceClientPermutedAsyncBatch) {
  RunPermutedBatchTest(MockLoaderService::kDefaultAsyncDelay);
}

auto MakeCollectingDiagnostics(std::vector<std::string>& errors, bool multiple_errors) {
  auto report = [&errors](auto&&... args) {
    std::ostringstream os;
    elfldltl::OstreamDiagnosticsReport(os)(std::forward<decltype(args)>(args)...);
    std::string line = std::move(os).str();
    if (!line.empty() && line.back() == '\n') {
      line.pop_back();
    }
    errors.push_back(std::move(line));
    return true;
  };
  return elfldltl::Diagnostics{report,
                               elfldltl::DiagnosticsFlags{.multiple_errors = multiple_errors}};
}

TEST(LdTests, LoaderServiceClientPermutedOutOfOrderErrors) {
  MockLoaderService mock(MockLoaderService::kDefaultAsyncDelay);
  ASSERT_NO_FATAL_FAILURE(mock.Init());

  // Interleave valid modules, ZX_ERR_NOT_FOUND, and ZX_ERR_ACCESS_DENIED in a
  // batch larger than MaxPending so error replies arrive both during Prefetch
  // backpressure and out-of-order during Fetch.
  struct Entry {
    std::string name;
    zx_status_t status;
    zx_koid_t koid = ZX_KOID_INVALID;
    uint64_t tag = 0;
  };
  std::vector<Entry> entries = {
      {.name = "ok-0.so", .status = ZX_OK, .tag = 10},
      {.name = "miss-1.so", .status = ZX_ERR_NOT_FOUND},
      {.name = "ok-2.so", .status = ZX_OK, .tag = 12},
      {.name = "denied-3.so", .status = ZX_ERR_ACCESS_DENIED},
      {.name = "ok-4.so", .status = ZX_OK, .tag = 14},
      {.name = "miss-5.so", .status = ZX_ERR_NOT_FOUND},
      {.name = "ok-6.so", .status = ZX_OK, .tag = 16},
      {.name = "ok-7.so", .status = ZX_OK, .tag = 17},
  };

  std::vector<std::unique_ptr<TestModule>> modules;
  for (auto& e : entries) {
    modules.push_back(std::make_unique<TestModule>(e.name));
    if (e.status == ZX_OK) {
      e.koid = ExpectTaggedVmo(mock, e.name, e.tag);
    } else {
      mock.ExpectLoadObject(e.name, zx::error{e.status});
    }
  }

  // Because PrefetchFailure() is invoked as replies arrive, collect formatted
  // errors in a vector and compare sorted, while verifying every valid module
  // receives its exact VMO and every failed module records its exact status.
  std::vector<std::string> errors;
  auto diag = MakeCollectingDiagnostics(errors, /*multiple_errors=*/true);

  ld::LoaderServiceClient<TestModule&, 4> client{mock.client().TakeChannel()};
  ld::PrefetchApi<Elf, decltype(diag), TestModule> auto prefetch = client.prefetch_function();
  ld::FetchApi<Elf, decltype(diag), TestModule, TestLoader, TestPhdrAllocator> auto fetch =
      client.fetch_function();

  for (size_t i = 0; i < entries.size(); ++i) {
    ASSERT_TRUE(prefetch(diag, modules[i]->soname(), *modules[i], i + 1 < entries.size()));
  }

  for (size_t i = 0; i < entries.size(); ++i) {
    SCOPED_TRACE(entries[i].name);
    auto file = fetch(diag, modules[i]->soname(), *modules[i]);
    if (entries[i].status == ZX_OK) {
      ASSERT_TRUE(file.is_ok());
      ExpectTaggedVmoFile(*file, entries[i].koid, entries[i].tag);
      EXPECT_EQ(modules[i]->failed_status_, ZX_OK);
    } else {
      ASSERT_TRUE(file.is_error());
      EXPECT_TRUE(file.error_value());
      EXPECT_EQ(modules[i]->failed_status_, entries[i].status);
    }
  }

  std::ranges::sort(errors);
  const std::vector<std::string> expected_errors = {
      "cannot open dependency: miss-1.so",
      "cannot open dependency: miss-5.so",
      "fuchsia.ldsvc.Loader/LoadObject(\"denied-3.so\"): ZX_ERR_ACCESS_DENIED",
  };
  EXPECT_EQ(errors, expected_errors);
  EXPECT_TRUE(std::move(client).Finish().is_valid());
}

TEST(LdTests, LoaderServiceClientFailFastPrefetchFailureBailsOut) {
  MockLoaderService mock(MockLoaderService::kDefaultAsyncDelay);
  ASSERT_NO_FATAL_FAILURE(mock.Init());

  const zx_koid_t ok_koid = ExpectTaggedVmo(mock, "ok-fast.so", 91);
  mock.ExpectLoadObject("miss-fast.so", zx::error{ZX_ERR_NOT_FOUND});

  std::vector<std::string> errors;
  auto diag = MakeCollectingDiagnostics(errors, /*multiple_errors=*/false);

  ld::LoaderServiceClient<TestModule&> client{mock.client().TakeChannel()};
  TestModule ok_mod{"ok-fast.so"};
  TestModule miss_mod{"miss-fast.so"};
  ASSERT_TRUE(client.prefetch_function()(diag, ok_mod.soname(), ok_mod, true));
  ASSERT_TRUE(client.prefetch_function()(diag, miss_mod.soname(), miss_mod, false));

  // Either ok_mod returns ok and miss_mod bails out with false, or miss_mod
  // arrives first during Fetch(ok_mod) and bails out with false immediately.
  auto f0 = client.fetch_function()(diag, ok_mod.soname(), ok_mod);
  if (f0.is_ok()) {
    ExpectTaggedVmoFile(*f0, ok_koid, 91);
    auto f1 = client.fetch_function()(diag, miss_mod.soname(), miss_mod);
    ASSERT_TRUE(f1.is_error());
    EXPECT_FALSE(f1.error_value());
  } else {
    EXPECT_FALSE(f0.error_value());
    // Drain the still-in-flight ok_mod reply so Finish() succeeds cleanly.
    auto ok_diag = elfldltl::testing::ExpectOkDiagnostics();
    ASSERT_TRUE(client.Abort(ok_diag));
  }

  ASSERT_EQ(errors.size(), 1u);
  EXPECT_EQ(errors[0], "cannot open dependency: miss-fast.so");
  EXPECT_TRUE(std::move(client).Finish().is_valid());
}

TEST(LdTests, LoaderServiceClientAbortAndReuseChannel) {
  MockLoaderService mock(MockLoaderService::kDefaultAsyncDelay);
  ASSERT_NO_FATAL_FAILURE(mock.Init());

  constexpr size_t kAbortedCount = 6;
  std::vector<std::unique_ptr<TestModule>> aborted_modules;
  for (size_t i = 0; i < kAbortedCount; ++i) {
    aborted_modules.push_back(std::make_unique<TestModule>("aborted-" + std::to_string(i) + ".so"));
    if (i % 2 == 0) {
      ExpectTaggedVmo(mock, aborted_modules.back()->prefetch_name(), 300 + i);
    } else {
      mock.ExpectLoadObject(aborted_modules.back()->prefetch_name(), zx::error{ZX_ERR_NOT_FOUND});
    }
  }

  const zx_koid_t fresh_koid = ExpectTaggedVmo(mock, "fresh-after-abort.so", 999);

  TestModuleProxy::live_count = 0;
  auto diag = elfldltl::testing::ExpectOkDiagnostics();
  zx::channel channel;
  {
    ld::LoaderServiceClient<TestModuleProxy> client{mock.client().TakeChannel()};
    ld::PrefetchApi<Elf, ExpectOkDiagnostics, TestModule> auto prefetch =
        client.prefetch_function();
    for (size_t i = 0; i < kAbortedCount; ++i) {
      ASSERT_TRUE(
          prefetch(diag, aborted_modules[i]->soname(), *aborted_modules[i], i + 1 < kAbortedCount));
    }
    EXPECT_EQ(TestModuleProxy::live_count, static_cast<int>(kAbortedCount));

    // Abort drains all in-flight permuted replies and destroys stored proxies.
    ASSERT_TRUE(client.Abort(diag));
    EXPECT_EQ(TestModuleProxy::live_count, 0);
    channel = std::move(client).Finish();
  }
  ASSERT_TRUE(channel.is_valid());

  // Reusing the channel must receive the new reply with no stale leftovers.
  ld::LoaderServiceClient<TestModule&> client2{std::move(channel)};
  TestModule fresh{"fresh-after-abort.so"};
  ASSERT_TRUE(client2.prefetch_function()(diag, fresh.soname(), fresh, false));
  auto file = client2.fetch_function()(diag, fresh.soname(), fresh);
  ASSERT_TRUE(file.is_ok());
  ExpectTaggedVmoFile(*file, fresh_koid, 999);
  EXPECT_TRUE(std::move(client2).Finish().is_valid());
}

TEST(LdTests, LoaderServiceClientDestroyWithPendingAbandonsChannel) {
  auto verify_abandon = []<ld::LoaderServiceClientModule ClientModule>(
                            std::string_view label,
                            std::source_location loc = std::source_location::current()) {
    ::testing::ScopedTrace trace(loc.file_name(), static_cast<int>(loc.line()), label);
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    TestModuleProxy::live_count = 0;
    TestModule m0{"abandon-0.so"};
    TestModule m1{"abandon-1.so"};
    TestModule m2{"abandon-2.so"};
    {
      ld::LoaderServiceClient<ClientModule, 4> client{std::move(client_ch)};
      ExpectOkDiagnostics diag;
      ld::PrefetchApi<Elf, ExpectOkDiagnostics, TestModule> auto prefetch =
          client.prefetch_function();
      ASSERT_TRUE(prefetch(diag, m0.soname(), m0, true));
      ASSERT_TRUE(prefetch(diag, m1.soname(), m1, true));
      ASSERT_TRUE(prefetch(diag, m2.soname(), m2, false));
      if constexpr (std::is_same_v<ClientModule, TestModuleProxy>) {
        EXPECT_EQ(TestModuleProxy::live_count, 3);
      }
      // Destroy without calling Abort() or Finish().
    }
    if constexpr (std::is_same_v<ClientModule, TestModuleProxy>) {
      EXPECT_EQ(TestModuleProxy::live_count, 0);
    }
    zx_signals_t pending = 0;
    ASSERT_EQ(server_ch.wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), &pending),
              ZX_OK);
    EXPECT_TRUE(pending & ZX_CHANNEL_PEER_CLOSED);
  };

  ASSERT_NO_FATAL_FAILURE(verify_abandon.operator()<TestModule&>("TestModule&"));
  ASSERT_NO_FATAL_FAILURE(verify_abandon.operator()<TestModuleProxy>("TestModuleProxy"));
  ASSERT_NO_FATAL_FAILURE(verify_abandon.operator()<RefProxy>("RefProxy"));
}

TEST(LdTests, LoaderServiceClientPeerClosedMidBatch) {
  zx::channel client_ch, server_ch;
  ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

  TestModuleProxy::live_count = 0;
  TestModule mod0{"a.so"};
  TestModule mod1{"b.so"};
  {
    ld::LoaderServiceClient<TestModuleProxy> client{std::move(client_ch)};
    ExpectedErrorList expected{
        ExpectReport{"cannot read fuchsia.ldsvc.Loader reply: ",
                     elfldltl::ZirconError{ZX_ERR_PEER_CLOSED}},
    };
    ld::PrefetchApi<Elf, decltype(expected), TestModule> auto prefetch = client.prefetch_function();
    ld::FetchApi<Elf, decltype(expected), TestModule, TestLoader, TestPhdrAllocator> auto fetch =
        client.fetch_function();

    ASSERT_TRUE(prefetch(expected, mod0.soname(), mod0, true));
    ASSERT_TRUE(prefetch(expected, mod1.soname(), mod1, false));
    EXPECT_EQ(TestModuleProxy::live_count, 2);

    // Server dies without replying.
    server_ch.reset();

    auto file0 = fetch(expected, mod0.soname(), mod0);
    ASSERT_TRUE(file0.is_error());
    EXPECT_EQ(TestModuleProxy::live_count, 0);

    // A subsequent Fetch on mod1 must return immediately rather than hanging.
    auto file1 = fetch(expected, mod1.soname(), mod1);
    ASSERT_TRUE(file1.is_error());
    EXPECT_FALSE(file1.error_value());

    // Finish() must succeed cleanly and return an invalid channel.
    EXPECT_FALSE(std::move(client).Finish().is_valid());
  }
  EXPECT_EQ(TestModuleProxy::live_count, 0);
}

TEST(LdTests, LoaderServiceClientRefMemberProxySlotReuseAndMaxPendingOne) {
  MockLoaderService mock(MockLoaderService::kDefaultAsyncDelay);
  ASSERT_NO_FATAL_FAILURE(mock.Init());

  constexpr size_t kCount = 6;
  std::vector<std::unique_ptr<TestModule>> modules;
  std::array<zx_koid_t, kCount> koids{};
  for (size_t i = 0; i < kCount; ++i) {
    modules.push_back(std::make_unique<TestModule>("refproxy-" + std::to_string(i) + ".so"));
    koids[i] = ExpectTaggedVmo(mock, modules.back()->prefetch_name(), 500 + i);
  }

  ExpectOkDiagnostics diag;
  ld::LoaderServiceClient<RefProxy, 2> client{mock.client().TakeChannel()};
  {
    SCOPED_TRACE("RefProxy MaxPending=2");
    ld::PrefetchApi<Elf, ExpectOkDiagnostics, RefProxy> auto prefetch = client.prefetch_function();
    ld::FetchApi<Elf, ExpectOkDiagnostics, RefProxy, TestLoader, TestPhdrAllocator> auto fetch =
        client.fetch_function();
    for (size_t i = 0; i < kCount; ++i) {
      SCOPED_TRACE(modules[i]->prefetch_name());
      RefProxy proxy{*modules[i]};
      ASSERT_TRUE(prefetch(diag, modules[i]->soname(), proxy, i + 1 < kCount));
    }
    for (size_t i = 0; i < kCount; ++i) {
      SCOPED_TRACE(modules[i]->prefetch_name());
      RefProxy proxy{*modules[i]};
      auto file = fetch(diag, modules[i]->soname(), proxy);
      ASSERT_TRUE(file.is_ok());
      ExpectTaggedVmoFile(*file, koids[i], 500 + i);
    }
  }

  // Also test MaxPending=1 reusing the channel returned by Finish().
  {
    SCOPED_TRACE("TestModule& MaxPending=1");
    const zx_koid_t single_koid = ExpectTaggedVmo(mock, "max1-a.so", 601);
    const zx_koid_t second_koid = ExpectTaggedVmo(mock, "max1-b.so", 602);

    ld::LoaderServiceClient<TestModule&, 1> client1{std::move(client).Finish()};
    TestModule a{"max1-a.so"};
    TestModule b{"max1-b.so"};
    ASSERT_TRUE(client1.prefetch_function()(diag, a.soname(), a, true));
    ASSERT_TRUE(client1.prefetch_function()(diag, b.soname(), b, false));
    auto fa = client1.fetch_function()(diag, a.soname(), a);
    auto fb = client1.fetch_function()(diag, b.soname(), b);
    ASSERT_TRUE(fa.is_ok());
    ASSERT_TRUE(fb.is_ok());
    ExpectTaggedVmoFile(*fa, single_koid, 601);
    ExpectTaggedVmoFile(*fb, second_koid, 602);
    EXPECT_TRUE(std::move(client1).Finish().is_valid());
  }
}

TEST(LdTests, LoaderServiceClientTooLongNameFormatErrorKeepsChannelHealthy) {
  MockLoaderService mock(MockLoaderService::kDefaultAsyncDelay);
  ASSERT_NO_FATAL_FAILURE(mock.Init());

  const zx_koid_t ok_koid = ExpectTaggedVmo(mock, "after-toolong.so", 700);
  const zx_koid_t before_koid = ExpectTaggedVmo(mock, "sibling-before.so", 701);
  const zx_koid_t after_koid = ExpectTaggedVmo(mock, "sibling-after.so", 702);

  const std::string too_long_name(1025, 'q');
  ld::LoaderServiceClient<TestModule&> client{mock.client().TakeChannel()};

  // Sync fast path: over-length name reports FormatError and keeps channel valid.
  {
    SCOPED_TRACE("sync fast path");
    ExpectedErrorList expected{
        ExpectReport{"object name \"", too_long_name, "\" too long for fuchsia.ldsvc.Loader"},
    };
    TestModule too_long{too_long_name};
    ASSERT_TRUE(client.prefetch_function()(expected, too_long.soname(), too_long, false));
    auto bad_file = client.fetch_function()(expected, too_long.soname(), too_long);
    ASSERT_TRUE(bad_file.is_error());
    EXPECT_TRUE(bad_file.error_value());
  }

  // Channel is still valid for subsequent synchronous and async requests.
  {
    SCOPED_TRACE("subsequent healthy sync");
    auto ok_diag = elfldltl::testing::ExpectOkDiagnostics();
    TestModule ok_mod{"after-toolong.so"};
    ASSERT_TRUE(client.prefetch_function()(ok_diag, ok_mod.soname(), ok_mod, false));
    auto file = client.fetch_function()(ok_diag, ok_mod.soname(), ok_mod);
    ASSERT_TRUE(file.is_ok());
    ExpectTaggedVmoFile(*file, ok_koid, 700);
  }

  // Async batch: over-length name while another async request is already in
  // flight reports FormatError without breaking earlier or later siblings, and
  // Fetch() on the failed module drains the in-flight sibling replies.
  {
    SCOPED_TRACE("async batch with siblings");
    ExpectedErrorList expected{
        ExpectReport{"object name \"", too_long_name, "\" too long for fuchsia.ldsvc.Loader"},
    };
    TestModule before{"sibling-before.so"};
    TestModule too_long{too_long_name};
    TestModule after{"sibling-after.so"};
    ASSERT_TRUE(client.prefetch_function()(expected, before.soname(), before, true));
    ASSERT_TRUE(client.prefetch_function()(expected, too_long.soname(), too_long, true));
    ASSERT_TRUE(client.prefetch_function()(expected, after.soname(), after, false));

    auto bad_file = client.fetch_function()(expected, too_long.soname(), too_long);
    ASSERT_TRUE(bad_file.is_error());
    EXPECT_TRUE(bad_file.error_value());

    auto before_file = client.fetch_function()(expected, before.soname(), before);
    ASSERT_TRUE(before_file.is_ok());
    ExpectTaggedVmoFile(*before_file, before_koid, 701);

    auto after_file = client.fetch_function()(expected, after.soname(), after);
    ASSERT_TRUE(after_file.is_ok());
    ExpectTaggedVmoFile(*after_file, after_koid, 702);
  }

  EXPECT_TRUE(std::move(client).Finish().is_valid());
}

TEST(LdTests, LoaderServiceClientPrefetchBackpressurePeerClosedNoSpam) {
  zx::channel client_ch, server_ch;
  ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

  ld::LoaderServiceClient<TestModule&, 2> client{std::move(client_ch)};
  ExpectedErrorList expected{
      ExpectReport{"cannot read fuchsia.ldsvc.Loader reply: ",
                   elfldltl::ZirconError{ZX_ERR_PEER_CLOSED}},
  };

  TestModule m0{"bp0.so"};
  TestModule m1{"bp1.so"};
  TestModule m2{"bp2.so"};
  TestModule m3{"bp3.so"};

  ASSERT_TRUE(client.prefetch_function()(expected, m0.soname(), m0, true));
  ASSERT_TRUE(client.prefetch_function()(expected, m1.soname(), m1, true));

  // Server closes before replying; m2 hits backpressure (active_ == kAllActive)
  // and reports ZX_ERR_PEER_CLOSED once, while m3 sees !has_channel() and
  // returns false without emitting a spurious ZX_ERR_BAD_HANDLE diagnostic.
  server_ch.reset();
  EXPECT_TRUE(client.prefetch_function()(expected, m2.soname(), m2, true));
  EXPECT_FALSE(client.prefetch_function()(expected, m3.soname(), m3, false));
  EXPECT_FALSE(std::move(client).Finish().is_valid());
}

TEST(LdTests, LoaderServiceClientUnexpectedTxidInHandleReplyAndAbort) {
  // Unexpected txid during Fetch/HandleReply.
  {
    SCOPED_TRACE("Fetch/HandleReply");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    ld::LoaderServiceClient<TestModule&, 4> client{std::move(client_ch)};
    ExpectedErrorList expected{
        ExpectReport{"invalid transaction ID in fuchsia.ldsvc.Loader reply"},
    };
    TestModule m0{"u0.so"};
    ASSERT_TRUE(client.prefetch_function()(expected, m0.soname(), m0, true));

    // Reply with valid LoadObject framing but an inactive slot index (3 != 0).
    ASSERT_NO_FATAL_FAILURE(WriteLoadObjectReply(server_ch, 3, zx::error{ZX_ERR_NOT_FOUND}));

    auto file = client.fetch_function()(expected, m0.soname(), m0);
    ASSERT_TRUE(file.is_error());
    EXPECT_FALSE(std::move(client).Finish().is_valid());
  }

  // Unexpected txid during Abort.
  {
    SCOPED_TRACE("Abort");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    ld::LoaderServiceClient<TestModule&, 4> client{std::move(client_ch)};
    ExpectedErrorList expected{
        ExpectReport{"invalid transaction ID in fuchsia.ldsvc.Loader reply"},
    };
    TestModule m0{"u1.so"};
    ASSERT_TRUE(client.prefetch_function()(expected, m0.soname(), m0, true));

    ASSERT_NO_FATAL_FAILURE(WriteLoadObjectReply(server_ch, 10, zx::error{ZX_ERR_NOT_FOUND}));

    client.Abort(expected);
    EXPECT_FALSE(std::move(client).Finish().is_valid());
  }
}

TEST(LdTests, LoaderServiceClientConfigErrorFailsChannel) {
  // Peer closed during Config() with a non-trivial pending slot already
  // active: reports SystemError, closes channel, and destroys pending slots.
  {
    SCOPED_TRACE("peer closed during Config");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    TestModuleProxy::live_count = 0;
    TestModule m0{"cfg-pending.so"};
    TestModule m1{"cfg-trigger.so"};
    ExpectOkDiagnostics ok_diag;
    ld::LoaderServiceClient<TestModuleProxy, 4> client{std::move(client_ch)};
    ASSERT_TRUE(client.prefetch_function()(ok_diag, m0.soname(), m0, true));
    EXPECT_EQ(TestModuleProxy::live_count, 1);

    server_ch.reset();
    ExpectedErrorList expected{
        ExpectReport{"cannot send fuchsia.ldsvc.Loader request: ",
                     elfldltl::ZirconError{ZX_ERR_PEER_CLOSED}},
    };
    EXPECT_TRUE(client.prefetch_function("asan")(expected, m1.soname(), m1, false));
    EXPECT_EQ(TestModuleProxy::live_count, 0);
    EXPECT_FALSE(std::move(client).Finish().is_valid());
  }

  // Spurious Config reply when no Config() was sent is rejected as a protocol
  // violation.
  {
    SCOPED_TRACE("spurious Config reply");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    ld::LoaderServiceClient<TestModule&, 4> client{std::move(client_ch)};
    ExpectOkDiagnostics ok_diag;
    TestModule m0{"spurious-cfg-reply.so"};
    ASSERT_TRUE(client.prefetch_function()(ok_diag, m0.soname(), m0, true));

    ASSERT_NO_FATAL_FAILURE(WriteConfigReply(server_ch));

    ExpectedErrorList expected{
        ExpectReport{"cannot read fuchsia.ldsvc.Loader reply: ",
                     elfldltl::ZirconError{ZX_ERR_IO_INVALID}},
    };
    auto file = client.fetch_function()(expected, m0.soname(), m0);
    ASSERT_TRUE(file.is_error());
    EXPECT_FALSE(std::move(client).Finish().is_valid());
  }
}

TEST(LdTests, LoaderServiceClientNoChannel) {
  // Default-constructed client with no requests succeeds and returns invalid channel.
  {
    SCOPED_TRACE("default-constructed");
    ld::LoaderServiceClient<TestModule&, 4> client;
    ExpectOkDiagnostics diag;
    EXPECT_TRUE(client.Abort(diag));
    EXPECT_FALSE(std::move(client).Finish().is_valid());
  }

  // Invalid channel passed explicitly behaves the same.
  {
    SCOPED_TRACE("explicit invalid channel");
    ld::LoaderServiceClient<TestModule&, 4> client{zx::channel{}};
    ExpectOkDiagnostics diag;
    EXPECT_TRUE(client.Abort(diag));
    EXPECT_FALSE(std::move(client).Finish().is_valid());
  }

  // Prefetch without a channel reports once and suppresses follow-up spam.
  {
    SCOPED_TRACE("prefetch without channel");
    ld::LoaderServiceClient<TestModule&, 4> client;
    ExpectedErrorList expected{
        ExpectReport{"no fuchsia.ldsvc.Loader channel"},
    };
    TestModule m0{"no-chan-0.so"};
    TestModule m1{"no-chan-1.so"};
    EXPECT_TRUE(client.prefetch_function()(expected, m0.soname(), m0, true));
    EXPECT_FALSE(client.prefetch_function()(expected, m1.soname(), m1, false));
    auto file = client.fetch_function()(expected, m0.soname(), m0);
    ASSERT_TRUE(file.is_error());
    EXPECT_FALSE(file.error_value());
    EXPECT_FALSE(std::move(client).Finish().is_valid());
  }

  // Config prefetch after a prior FailChannel() does not emit a second diagnostic.
  {
    SCOPED_TRACE("config prefetch after FailChannel");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);
    server_ch.reset();

    ld::LoaderServiceClient<TestModule&, 4> client{std::move(client_ch)};
    ExpectedErrorList expected{
        ExpectReport{"cannot send fuchsia.ldsvc.Loader request: ",
                     elfldltl::ZirconError{ZX_ERR_PEER_CLOSED}},
    };
    TestModule m0{"fail-first.so"};
    TestModule m1{"fail-second.so"};
    EXPECT_TRUE(client.prefetch_function("asan")(expected, m0.soname(), m0, true));
    EXPECT_FALSE(client.prefetch_function("asan")(expected, m1.soname(), m1, false));
    EXPECT_FALSE(std::move(client).Finish().is_valid());
  }
}

TEST(LdTests, LoaderServiceClientDefaultConstructAndInit) {
  MockLoaderService mock(MockLoaderService::kDefaultAsyncDelay);
  ASSERT_NO_FATAL_FAILURE(mock.Init());

  // Exercise MaxPending=32 (full 32-bit active_ mask) with default construction +
  // Init() + Config + pipelined batch exceeding MaxPending.
  mock.ExpectConfig("asan", zx::ok());
  constexpr size_t kCount = 34;
  std::vector<std::unique_ptr<TestModule>> modules;
  std::vector<zx_koid_t> expected_koids(kCount, ZX_KOID_INVALID);
  for (size_t i = 0; i < kCount; ++i) {
    modules.push_back(std::make_unique<TestModule>("init-" + std::to_string(i) + ".so"));
    expected_koids[i] = ExpectTaggedVmo(mock, modules.back()->prefetch_name(), 800 + i);
  }

  ld::LoaderServiceClient<TestModule&, 32> client;
  client.Init(mock.client().TakeChannel());

  ExpectOkDiagnostics diag;
  auto prefetch = client.prefetch_function("asan");
  auto fetch = client.fetch_function();
  for (size_t i = 0; i < kCount; ++i) {
    SCOPED_TRACE(modules[i]->prefetch_name());
    ASSERT_TRUE(prefetch(diag, modules[i]->soname(), *modules[i], i + 1 < kCount));
  }
  for (size_t i = 0; i < kCount; ++i) {
    SCOPED_TRACE(modules[i]->prefetch_name());
    auto file = fetch(diag, modules[i]->soname(), *modules[i]);
    ASSERT_TRUE(file.is_ok());
    ExpectTaggedVmoFile(*file, expected_koids[i], 800 + i);
  }

  zx::channel returned = std::move(client).Finish();
  ASSERT_TRUE(returned.is_valid());
  EXPECT_EQ(ChannelReadStatus(returned), ZX_ERR_SHOULD_WAIT);
}

TEST(LdTests, LoaderServiceClientPrefetchConfig) {
  // A nonempty config is sent exactly once, just before the first request.
  // The mock's expectations are strictly ordered, so a missing, repeated, or
  // misplaced Config() fails the test.
  {
    SCOPED_TRACE("async batch");
    MockLoaderService mock(MockLoaderService::kDefaultAsyncDelay);
    ASSERT_NO_FATAL_FAILURE(mock.Init());

    zx::channel channel = mock.client().TakeChannel();
    ASSERT_NO_FATAL_FAILURE(
        (RunBatchPhase<TestModule&, 16>(mock, channel, "config-", 3, 900, "asan")));
    EXPECT_EQ(ChannelReadStatus(channel), ZX_ERR_SHOULD_WAIT);
  }

  // The same goes when the request takes the synchronous fast path.  Also
  // verify that moving the closure clears the moved-from source (so calling it
  // does not re-send Config()) and that Finish() drains the unread Config()
  // reply before returning the channel.
  {
    SCOPED_TRACE("sync fast path and moved closure");
    MockLoaderService mock(MockLoaderService::kDefaultAsyncDelay);
    ASSERT_NO_FATAL_FAILURE(mock.Init());

    mock.ExpectConfig("asan", zx::ok());
    const zx_koid_t expected_koid0 = ExpectTaggedVmo(mock, "config-sync-0.so", 910);
    const zx_koid_t expected_koid1 = ExpectTaggedVmo(mock, "config-sync-1.so", 911);

    ld::LoaderServiceClient<TestModule&> client{mock.client().TakeChannel()};
    ExpectOkDiagnostics diag;
    auto prefetch = client.prefetch_function("asan");
    auto moved_prefetch = std::move(prefetch);
    TestModule mod0{"config-sync-0.so"};
    TestModule mod1{"config-sync-1.so"};
    ASSERT_TRUE(moved_prefetch(diag, mod0.soname(), mod0, false));
    // Calling the moved-from closure must not send a second Config().
    ASSERT_TRUE(prefetch(diag, mod1.soname(), mod1, false));  // NOLINT(bugprone-use-after-move)
    auto file0 = client.fetch_function()(diag, mod0.soname(), mod0);
    ASSERT_TRUE(file0.is_ok());
    ExpectTaggedVmoFile(*file0, expected_koid0, 910);
    auto file1 = client.fetch_function()(diag, mod1.soname(), mod1);
    ASSERT_TRUE(file1.is_ok());
    ExpectTaggedVmoFile(*file1, expected_koid1, 911);

    zx::channel returned = std::move(client).Finish();
    ASSERT_TRUE(returned.is_valid());
    // Finish() must have drained the Config() reply left behind by zx_channel_call.
    EXPECT_EQ(ChannelReadStatus(returned), ZX_ERR_SHOULD_WAIT);
  }

  // The empty config is the default one, so no Config() is sent for it.
  {
    SCOPED_TRACE("empty config");
    MockLoaderService mock(MockLoaderService::kDefaultAsyncDelay);
    ASSERT_NO_FATAL_FAILURE(mock.Init());

    const zx_koid_t expected_koid = ExpectTaggedVmo(mock, "config-empty.so", 920);

    ld::LoaderServiceClient<TestModule&> client{mock.client().TakeChannel()};
    ExpectOkDiagnostics diag;
    auto prefetch = client.prefetch_function("");
    TestModule mod{"config-empty.so"};
    ASSERT_TRUE(prefetch(diag, mod.soname(), mod, true));
    auto file = client.fetch_function()(diag, mod.soname(), mod);
    ASSERT_TRUE(file.is_ok());
    ExpectTaggedVmoFile(*file, expected_koid, 920);
    EXPECT_TRUE(std::move(client).Finish().is_valid());
  }

  // When no request is ever made, nothing at all is sent on the channel.
  {
    SCOPED_TRACE("no request sends nothing");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    ld::LoaderServiceClient<TestModule&> client{std::move(client_ch)};
    std::ignore = client.prefetch_function("asan");
    zx::channel returned = std::move(client).Finish();
    EXPECT_TRUE(returned.is_valid());
    EXPECT_EQ(ChannelReadStatus(server_ch), ZX_ERR_SHOULD_WAIT);
  }
}

TEST(LdTests, LoaderServiceClientPrefetchConfigDrain) {
  // Finish() drains a Config() reply that arrives after all LoadObject replies.
  {
    SCOPED_TRACE("Finish drains delayed Config reply");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    ld::LoaderServiceClient<TestModule&, 4> client{std::move(client_ch)};
    ExpectOkDiagnostics diag;
    TestModule mod{"delayed-cfg.so"};
    ASSERT_TRUE(client.prefetch_function("asan")(diag, mod.soname(), mod, true));

    // Reply to LoadObject FIRST, leaving Config reply pending.
    auto [vmo, expected_koid] = MakeTaggedVmo(915);
    ASSERT_NO_FATAL_FAILURE(WriteLoadObjectReply(server_ch, 0, zx::ok(std::move(vmo))));

    auto file = client.fetch_function()(diag, mod.soname(), mod);
    ASSERT_TRUE(file.is_ok());
    ExpectTaggedVmoFile(*file, expected_koid, 915);

    // Now deliver the Config reply; Finish() must consume it cleanly.
    ASSERT_NO_FATAL_FAILURE(WriteConfigReply(server_ch));

    zx::channel returned = std::move(client).Finish();
    ASSERT_TRUE(returned.is_valid());
    EXPECT_EQ(ChannelReadStatus(returned), ZX_ERR_SHOULD_WAIT);
  }

  // If the peer closes before sending the outstanding Config() reply, Finish()
  // returns an invalid channel rather than a broken one.
  {
    SCOPED_TRACE("Finish invalidates channel on peer-closed Config reply");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    ld::LoaderServiceClient<TestModule&, 4> client{std::move(client_ch)};
    ExpectOkDiagnostics diag;
    TestModule mod{"missing-cfg-reply.so"};
    ASSERT_TRUE(client.prefetch_function("asan")(diag, mod.soname(), mod, true));

    ASSERT_NO_FATAL_FAILURE(WriteLoadObjectReply(server_ch, 0, zx::ok(MakeTaggedVmo(916).vmo)));
    ASSERT_TRUE(client.fetch_function()(diag, mod.soname(), mod).is_ok());

    server_ch.reset();
    EXPECT_FALSE(std::move(client).Finish().is_valid());
  }

  // Abort() also drains an outstanding Config() reply.
  {
    SCOPED_TRACE("Abort drains Config reply");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    ld::LoaderServiceClient<TestModule&, 4> client{std::move(client_ch)};
    ExpectOkDiagnostics diag;
    TestModule mod{"abort-cfg-reply.so"};
    ASSERT_TRUE(client.prefetch_function("asan")(diag, mod.soname(), mod, true));

    ASSERT_NO_FATAL_FAILURE(WriteLoadObjectReply(server_ch, 0, zx::error{ZX_ERR_NOT_FOUND}));
    ASSERT_NO_FATAL_FAILURE(WriteConfigReply(server_ch));

    ASSERT_TRUE(client.Abort(diag));
    zx::channel returned = std::move(client).Finish();
    ASSERT_TRUE(returned.is_valid());
    EXPECT_EQ(ChannelReadStatus(returned), ZX_ERR_SHOULD_WAIT);
  }

  // Abort() reports a failure if draining the outstanding Config() reply fails.
  {
    SCOPED_TRACE("Abort reports peer-closed Config reply");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    ld::LoaderServiceClient<TestModule&, 4> client{std::move(client_ch)};
    ExpectOkDiagnostics ok_diag;
    TestModule mod{"abort-cfg-fail.so"};
    ASSERT_TRUE(client.prefetch_function("asan")(ok_diag, mod.soname(), mod, true));

    ASSERT_NO_FATAL_FAILURE(WriteLoadObjectReply(server_ch, 0, zx::error{ZX_ERR_NOT_FOUND}));
    // Close without sending the Config reply so Abort()'s drain sees PEER_CLOSED.
    server_ch.reset();

    ExpectedErrorList expected{
        ExpectReport{"cannot read fuchsia.ldsvc.Loader reply: ",
                     elfldltl::ZirconError{ZX_ERR_PEER_CLOSED}},
    };
    EXPECT_TRUE(client.Abort(expected));
    EXPECT_FALSE(std::move(client).Finish().is_valid());
  }

  // Abort() skips an early Config() reply that arrives before LoadObject replies.
  {
    SCOPED_TRACE("Abort skips early Config reply");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    ld::LoaderServiceClient<TestModule&, 4> client{std::move(client_ch)};
    ExpectOkDiagnostics diag;
    TestModule mod{"abort-early-cfg.so"};
    ASSERT_TRUE(client.prefetch_function("asan")(diag, mod.soname(), mod, true));

    ASSERT_NO_FATAL_FAILURE(WriteConfigReply(server_ch));
    ASSERT_NO_FATAL_FAILURE(WriteLoadObjectReply(server_ch, 0, zx::error{ZX_ERR_NOT_FOUND}));

    ASSERT_TRUE(client.Abort(diag));
    zx::channel returned = std::move(client).Finish();
    ASSERT_TRUE(returned.is_valid());
    EXPECT_EQ(ChannelReadStatus(returned), ZX_ERR_SHOULD_WAIT);
  }

  // DrainConfigReply() rejects an unexpected LoadObject reply with ZX_ERR_IO_INVALID.
  {
    SCOPED_TRACE("DrainConfigReply rejects unexpected LoadObject reply");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    ld::LoaderServiceClient<TestModule&, 4> client{std::move(client_ch)};
    ExpectOkDiagnostics ok_diag;
    TestModule mod{"bad-cfg-drain.so"};
    ASSERT_TRUE(client.prefetch_function("asan")(ok_diag, mod.soname(), mod, true));

    ASSERT_NO_FATAL_FAILURE(WriteLoadObjectReply(server_ch, 0, zx::ok(MakeTaggedVmo(917).vmo)));
    ASSERT_TRUE(client.fetch_function()(ok_diag, mod.soname(), mod).is_ok());

    // Write a spurious LoadObject reply instead of the expected Config reply.
    ASSERT_NO_FATAL_FAILURE(WriteLoadObjectReply(server_ch, 0, zx::error{ZX_ERR_NOT_FOUND}));

    ExpectedErrorList expected{
        ExpectReport{"cannot read fuchsia.ldsvc.Loader reply: ",
                     elfldltl::ZirconError{ZX_ERR_IO_INVALID}},
    };
    EXPECT_TRUE(client.Abort(expected));
    EXPECT_FALSE(std::move(client).Finish().is_valid());
  }

  // A second prefetch_function(config) drains an unread Config() reply when idle.
  {
    SCOPED_TRACE("second Config drains prior Config reply while idle");
    MockLoaderService mock(MockLoaderService::kDefaultAsyncDelay);
    ASSERT_NO_FATAL_FAILURE(mock.Init());

    mock.ExpectConfig("asan", zx::ok());
    const zx_koid_t koid0 = ExpectTaggedVmo(mock, "reconfig-0.so", 930);
    mock.ExpectConfig("ubsan", zx::ok());
    const zx_koid_t koid1 = ExpectTaggedVmo(mock, "reconfig-1.so", 931);

    ld::LoaderServiceClient<TestModule&> client{mock.client().TakeChannel()};
    ExpectOkDiagnostics diag;
    TestModule m0{"reconfig-0.so"};
    TestModule m1{"reconfig-1.so"};

    // Sync fast path leaves the first Config() reply unread while active_ == 0.
    ASSERT_TRUE(client.prefetch_function("asan")(diag, m0.soname(), m0, false));
    auto f0 = client.fetch_function()(diag, m0.soname(), m0);
    ASSERT_TRUE(f0.is_ok());
    ExpectTaggedVmoFile(*f0, koid0, 930);

    // Second Config() must drain the unread first Config() reply before sending.
    ASSERT_TRUE(client.prefetch_function("ubsan")(diag, m1.soname(), m1, false));
    auto f1 = client.fetch_function()(diag, m1.soname(), m1);
    ASSERT_TRUE(f1.is_ok());
    ExpectTaggedVmoFile(*f1, koid1, 931);

    zx::channel returned = std::move(client).Finish();
    ASSERT_TRUE(returned.is_valid());
    EXPECT_EQ(ChannelReadStatus(returned), ZX_ERR_SHOULD_WAIT);
  }

  // A second prefetch_function(config) while active_ != 0 drains active replies
  // before draining the prior Config() reply so an in-flight LoadObject reply
  // arriving first does not break the channel.
  {
    SCOPED_TRACE("second Config drains active LoadObject before prior Config");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    ld::LoaderServiceClient<TestModule&, 4> client{std::move(client_ch)};
    ExpectOkDiagnostics diag;
    TestModule m0{"reconfig-active-0.so"};
    TestModule m1{"reconfig-active-1.so"};
    ASSERT_TRUE(client.prefetch_function("asan")(diag, m0.soname(), m0, true));

    // Deliver LoadObject(0) BEFORE the first Config() reply.
    auto [vmo0, koid0] = MakeTaggedVmo(932);
    ASSERT_NO_FATAL_FAILURE(WriteLoadObjectReply(server_ch, 0, zx::ok(std::move(vmo0))));
    ASSERT_NO_FATAL_FAILURE(WriteConfigReply(server_ch));

    // Second Config() drains m0 and the first Config() reply, then sends m1.
    ASSERT_TRUE(client.prefetch_function("ubsan")(diag, m1.soname(), m1, true));

    auto [vmo1, koid1] = MakeTaggedVmo(933);
    ASSERT_NO_FATAL_FAILURE(WriteConfigReply(server_ch));
    ASSERT_NO_FATAL_FAILURE(WriteLoadObjectReply(server_ch, 0, zx::ok(std::move(vmo1))));

    auto f0 = client.fetch_function()(diag, m0.soname(), m0);
    ASSERT_TRUE(f0.is_ok());
    ExpectTaggedVmoFile(*f0, koid0, 932);
    auto f1 = client.fetch_function()(diag, m1.soname(), m1);
    ASSERT_TRUE(f1.is_ok());
    ExpectTaggedVmoFile(*f1, koid1, 933);

    zx::channel returned = std::move(client).Finish();
    ASSERT_TRUE(returned.is_valid());
    EXPECT_EQ(ChannelReadStatus(returned), ZX_ERR_SHOULD_WAIT);
  }

  // If draining the prior Config() reply fails in Config(), report CannotReadReply
  // rather than CannotSendRequest.
  {
    SCOPED_TRACE("second Config drain failure reports CannotReadReply");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    ld::LoaderServiceClient<TestModule&, 4> client{std::move(client_ch)};
    ExpectOkDiagnostics ok_diag;
    TestModule m0{"reconfig-drain-fail-0.so"};
    TestModule m1{"reconfig-drain-fail-1.so"};
    ASSERT_TRUE(client.prefetch_function("asan")(ok_diag, m0.soname(), m0, true));

    ASSERT_NO_FATAL_FAILURE(WriteLoadObjectReply(server_ch, 0, zx::ok(MakeTaggedVmo(934).vmo)));
    ASSERT_TRUE(client.fetch_function()(ok_diag, m0.soname(), m0).is_ok());
    server_ch.reset();

    ExpectedErrorList expected{
        ExpectReport{"cannot read fuchsia.ldsvc.Loader reply: ",
                     elfldltl::ZirconError{ZX_ERR_PEER_CLOSED}},
    };
    EXPECT_TRUE(client.prefetch_function("ubsan")(expected, m1.soname(), m1, false));
    EXPECT_FALSE(std::move(client).Finish().is_valid());
  }

  // If draining an active LoadObject reply during a second Config() hits a
  // fail-fast service error, prefetch_function(config) returns false without
  // sending the new request while keeping the channel healthy.
  {
    SCOPED_TRACE("second Config active drain fail-fast service error");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    ld::LoaderServiceClient<TestModule&, 4> client{std::move(client_ch)};
    std::vector<std::string> errors;
    auto diag = MakeCollectingDiagnostics(errors, /*multiple_errors=*/false);
    TestModule m0{"reconfig-miss.so"};
    TestModule m1{"reconfig-unsent.so"};
    ASSERT_TRUE(client.prefetch_function("asan")(diag, m0.soname(), m0, true));

    ASSERT_NO_FATAL_FAILURE(WriteLoadObjectReply(server_ch, 0, zx::error{ZX_ERR_NOT_FOUND}));
    ASSERT_NO_FATAL_FAILURE(WriteConfigReply(server_ch));

    EXPECT_FALSE(client.prefetch_function("ubsan")(diag, m1.soname(), m1, false));
    EXPECT_EQ(m0.failed_status_, ZX_ERR_NOT_FOUND);
    EXPECT_EQ(errors, (std::vector<std::string>{"cannot open dependency: reconfig-miss.so"}));

    ExpectOkDiagnostics ok_diag;
    ASSERT_TRUE(client.Abort(ok_diag));
    zx::channel returned = std::move(client).Finish();
    ASSERT_TRUE(returned.is_valid());
    EXPECT_EQ(ChannelReadStatus(returned), ZX_ERR_SHOULD_WAIT);
  }
}

TEST(LdTests, LoaderServiceClientAsyncPrefetchErrors) {
  // Transport error in SendObjectRequest while active_ != 0 && active_ != kAllActive
  // reports CannotSendRequest, destroys pending slots, and fails the channel.
  {
    SCOPED_TRACE("SendObjectRequest peer-closed mid-batch");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    TestModuleProxy::live_count = 0;
    TestModule m0{"send-fail-0.so"};
    TestModule m1{"send-fail-1.so"};
    ExpectOkDiagnostics ok_diag;
    ld::LoaderServiceClient<TestModuleProxy, 4> client{std::move(client_ch)};
    ASSERT_TRUE(client.prefetch_function()(ok_diag, m0.soname(), m0, true));
    EXPECT_EQ(TestModuleProxy::live_count, 1);

    server_ch.reset();
    ExpectedErrorList expected{
        ExpectReport{"cannot send fuchsia.ldsvc.Loader request: ",
                     elfldltl::ZirconError{ZX_ERR_PEER_CLOSED}},
    };
    EXPECT_TRUE(client.prefetch_function()(expected, m1.soname(), m1, false));
    EXPECT_EQ(TestModuleProxy::live_count, 0);
    EXPECT_FALSE(std::move(client).Finish().is_valid());
  }

  // Backpressure HandleReply() hitting a fail-fast service error while
  // active_ == kAllActive returns false without sending the new request, while
  // keeping the channel healthy for Abort() and Finish().
  {
    SCOPED_TRACE("backpressure HandleReply fail-fast service error");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    ld::LoaderServiceClient<TestModule&, 2> client{std::move(client_ch)};
    std::vector<std::string> errors;
    auto diag = MakeCollectingDiagnostics(errors, /*multiple_errors=*/false);

    TestModule m0{"bp-miss.so"};
    TestModule m1{"bp-ok.so"};
    TestModule m2{"bp-unsent.so"};
    ASSERT_TRUE(client.prefetch_function()(diag, m0.soname(), m0, true));
    ASSERT_TRUE(client.prefetch_function()(diag, m1.soname(), m1, true));

    ASSERT_NO_FATAL_FAILURE(WriteLoadObjectReply(server_ch, 0, zx::error{ZX_ERR_NOT_FOUND}));
    ASSERT_NO_FATAL_FAILURE(WriteLoadObjectReply(server_ch, 1, zx::ok(MakeTaggedVmo(940).vmo)));

    // m2 hits backpressure (active_ == kAllActive); m0's fail-fast error bails
    // out immediately without sending m2.
    EXPECT_FALSE(client.prefetch_function()(diag, m2.soname(), m2, false));
    EXPECT_EQ(m0.failed_status_, ZX_ERR_NOT_FOUND);
    EXPECT_EQ(errors, (std::vector<std::string>{"cannot open dependency: bp-miss.so"}));

    ExpectOkDiagnostics ok_diag;
    ASSERT_TRUE(client.Abort(ok_diag));
    zx::channel returned = std::move(client).Finish();
    ASSERT_TRUE(returned.is_valid());
    EXPECT_EQ(ChannelReadStatus(returned), ZX_ERR_SHOULD_WAIT);
  }
}

TEST(LdTests, LoaderServiceClientPrefetchConfigErrors) {
  // Without a channel, the first call reports once and returns what the
  // diagnostics object said.  Later calls are silent.
  {
    SCOPED_TRACE("no channel");
    ld::LoaderServiceClient<TestModule&, 4> client;
    ExpectedErrorList expected{
        ExpectReport{"no fuchsia.ldsvc.Loader channel"},
    };
    TestModule m0{"config-no-chan-0.so"};
    TestModule m1{"config-no-chan-1.so"};
    auto prefetch = client.prefetch_function("asan");
    EXPECT_TRUE(prefetch(expected, m0.soname(), m0, true));
    EXPECT_FALSE(prefetch(expected, m1.soname(), m1, false));
    EXPECT_FALSE(std::move(client).Finish().is_valid());
  }

  // A Config() that can't be sent is likewise reported once.  The peer is
  // alive here, so it can observe that no request followed the failure: the
  // channel was closed with nothing ever written to it.
  {
    SCOPED_TRACE("too-long config keep-going");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    ld::LoaderServiceClient<TestModule&, 4> client{std::move(client_ch)};
    ExpectedErrorList expected{
        ExpectReport{"cannot send fuchsia.ldsvc.Loader request: ",
                     elfldltl::ZirconError{ZX_ERR_INVALID_ARGS}},
    };
    const std::string too_long(1025, 'z');
    TestModule m0{"config-too-long-0.so"};
    TestModule m1{"config-too-long-1.so"};
    auto prefetch = client.prefetch_function(too_long);
    EXPECT_TRUE(prefetch(expected, m0.soname(), m0, true));
    EXPECT_FALSE(prefetch(expected, m1.soname(), m1, true));
    EXPECT_FALSE(std::move(client).Finish().is_valid());
    EXPECT_EQ(ChannelReadStatus(server_ch), ZX_ERR_PEER_CLOSED);
  }

  // With fail-fast diagnostics, the first call returns false right away.
  {
    SCOPED_TRACE("too-long config fail-fast");
    zx::channel client_ch, server_ch;
    ASSERT_EQ(zx::channel::create(0, &client_ch, &server_ch), ZX_OK);

    std::vector<std::string> errors;
    auto diag = MakeCollectingDiagnostics(errors, /*multiple_errors=*/false);
    ld::LoaderServiceClient<TestModule&, 4> client{std::move(client_ch)};
    const std::string too_long(1025, 'z');
    TestModule m0{"config-fail-fast.so"};
    auto prefetch = client.prefetch_function(too_long);
    EXPECT_FALSE(prefetch(diag, m0.soname(), m0, true));
    EXPECT_EQ(errors, (std::vector<std::string>{
                          "cannot send fuchsia.ldsvc.Loader request: ZX_ERR_INVALID_ARGS",
                      }));
    EXPECT_FALSE(std::move(client).Finish().is_valid());
    EXPECT_EQ(ChannelReadStatus(server_ch), ZX_ERR_PEER_CLOSED);
  }
}

}  // namespace
