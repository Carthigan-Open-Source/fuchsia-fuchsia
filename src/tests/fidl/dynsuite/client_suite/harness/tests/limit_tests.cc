// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.clientsuite/cpp/common_types.h>
#include <fidl/fidl.clientsuite/cpp/natural_types.h>
#include <lib/zx/event.h>
#include <lib/zx/eventpair.h>
#include <zircon/fidl.h>
#include <zircon/rights.h>
#include <zircon/types.h>

#include <vector>

#include "src/tests/fidl/dynsuite/channel_util/bytes.h"
#include "src/tests/fidl/dynsuite/channel_util/channel.h"
#include "src/tests/fidl/dynsuite/client_suite/harness/harness.h"
#include "src/tests/fidl/dynsuite/client_suite/harness/ordinals.h"

namespace client_suite {
namespace {

using namespace ::channel_util;

constexpr uint32_t kMaxVecBytesInMsg =
    ZX_CHANNEL_MAX_MSG_BYTES - sizeof(fidl_message_header_t) - sizeof(fidl_vector_t);
constexpr uint32_t kMaxVecHandlesInMsg = ZX_CHANNEL_MAX_MSG_HANDLES;
// struct { bytes vector<uint8>; handles vector<zx.Handle:EVENT>; }
constexpr uint32_t kMaxCombinedVecBytesInMsg =
    ZX_CHANNEL_MAX_MSG_BYTES - sizeof(fidl_message_header_t) - 2 * sizeof(fidl_vector_t) -
    kMaxVecHandlesInMsg * sizeof(zx_handle_t);

static_assert(kMaxVecBytesInMsg % FIDL_ALIGNMENT == 0);
static_assert(kMaxCombinedVecBytesInMsg % FIDL_ALIGNMENT == 0);

// The client should be able to send a request matching the maximum channel byte limit.
CLIENT_TEST(98, RequestMatchesByteLimit) {
  uint32_t count = kMaxVecBytesInMsg;
  Header header = {.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_SendByteVector};
  Bytes expected_request = {header, vector_header(count), repeat(0x00).times(count)};
  Bytes response = header;
  runner()
      ->CallSendNByteVector({{.target = TakeClosedClient(), .n = count}})
      .ThenExactlyOnce([&](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().success().has_value());
      });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should fail when attempting to send a request exceeding the channel byte limit.
CLIENT_TEST(99, RequestExceedsByteLimit) {
  uint32_t count = kMaxVecBytesInMsg + 1;
  runner()
      ->CallSendNByteVector({{.target = TakeClosedClient(), .n = count}})
      .ThenExactlyOnce([&](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().fidl_error().has_value());
        EXPECT_EQ(result.value().fidl_error().value(),
                  fidl_clientsuite::FidlErrorKind::kOtherError);
      });
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should be able to send a request matching the maximum channel handle limit.
CLIENT_TEST(100, RequestMatchesHandleLimit) {
  uint32_t count = kMaxVecHandlesInMsg;
  ExpectedHandles expected_handles;
  expected_handles.reserve(count);
  for (uint32_t i = 0; i < count; i++) {
    expected_handles.push_back(ExpectedHandle{
        .type = ZX_OBJ_TYPE_EVENT,
        .rights = ZX_DEFAULT_EVENT_RIGHTS,
    });
  }

  Header header = {.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_SendHandleVector};
  ExpectedMessage expected_request = {
      Bytes{header, vector_header(count), repeat(0xff).times(count * sizeof(zx_handle_t))},
      expected_handles,
  };
  Bytes response = header;
  runner()
      ->CallSendNHandleVector({{.target = TakeClosedClient(), .n = count}})
      .ThenExactlyOnce([&](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().success().has_value());
      });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should fail when attempting to send a request exceeding the channel handle limit.
CLIENT_TEST(101, RequestExceedsHandleLimit) {
  uint32_t count = kMaxVecHandlesInMsg + 1;
  runner()
      ->CallSendNHandleVector({{.target = TakeClosedClient(), .n = count}})
      .ThenExactlyOnce([&](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().fidl_error().has_value());
        EXPECT_EQ(result.value().fidl_error().value(),
                  fidl_clientsuite::FidlErrorKind::kOtherError);
      });
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should be able to receive a response matching the maximum channel byte limit.
CLIENT_TEST(102, ResponseMatchesByteLimit) {
  uint32_t count = kMaxVecBytesInMsg;
  Header header = {.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_ReceiveByteVector};
  Bytes expected_request = header;
  Bytes response = {header, vector_header(count), repeat(0x00).times(count)};
  runner()
      ->CallReceiveByteVector({{.target = TakeClosedClient()}})
      .ThenExactlyOnce([this, count](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().success().has_value());
        EXPECT_EQ(result.value().success().value(), count);
      });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should be able to receive a response matching the maximum channel handle limit.
CLIENT_TEST(103, ResponseMatchesHandleLimit) {
  uint32_t count = kMaxVecHandlesInMsg;
  std::vector<zx::event> events(count);
  for (uint32_t i = 0; i < count; i++) {
    ASSERT_OK(zx::event::create(0, &events[i]));
  }

  Header header = {.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_ReceiveHandleVector};
  Bytes expected_request = header;
  Bytes response_bytes = {header, vector_header(count),
                          repeat(0xff).times(count * sizeof(zx_handle_t))};
  runner()
      ->CallReceiveHandleVector({{.target = TakeClosedClient()}})
      .ThenExactlyOnce([this, count](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().success().has_value());
        EXPECT_EQ(result.value().success().value(), count);
      });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response_bytes.txid()));
  ASSERT_NE(response_bytes.txid(), 0u);
  Handles handles;
  handles.reserve(count);
  for (auto& event : events) {
    handles.push_back(Handle{.handle = event.release(), .type = ZX_OBJ_TYPE_EVENT});
  }
  Message response = {response_bytes, handles};
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should be able to send a request hitting both the maximum byte and handle limits.
CLIENT_TEST(104, RequestMatchesCombinedByteAndHandleLimit) {
  uint32_t n_bytes = kMaxCombinedVecBytesInMsg;
  uint32_t n_handles = kMaxVecHandlesInMsg;
  ExpectedHandles expected_handles;
  expected_handles.reserve(n_handles);
  for (uint32_t i = 0; i < n_handles; i++) {
    expected_handles.push_back(ExpectedHandle{
        .type = ZX_OBJ_TYPE_EVENT,
        .rights = ZX_DEFAULT_EVENT_RIGHTS,
    });
  }

  Header header = {.txid = kTxidNotKnown,
                   .ordinal = kOrdinal_ClosedTarget_SendByteAndHandleVectors};
  ExpectedMessage expected_request = {
      Bytes{
          header,
          vector_header(n_bytes),
          vector_header(n_handles),
          repeat(0x00).times(n_bytes),
          repeat(0xff).times(n_handles * sizeof(zx_handle_t)),
      },
      expected_handles,
  };
  ASSERT_EQ(expected_request.bytes.size(), static_cast<size_t>(ZX_CHANNEL_MAX_MSG_BYTES));
  Bytes response = header;
  runner()
      ->CallSendNByteAndMHandleVectors(
          {{.target = TakeClosedClient(), .n_bytes = n_bytes, .n_handles = n_handles}})
      .ThenExactlyOnce([&](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().success().has_value());
      });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should be able to receive a response hitting both the maximum byte and handle limits.
CLIENT_TEST(105, ResponseMatchesCombinedByteAndHandleLimit) {
  uint32_t n_bytes = kMaxCombinedVecBytesInMsg;
  uint32_t n_handles = kMaxVecHandlesInMsg;
  std::vector<zx::event> events(n_handles);
  for (uint32_t i = 0; i < n_handles; i++) {
    ASSERT_OK(zx::event::create(0, &events[i]));
  }

  Header header = {.txid = kTxidNotKnown,
                   .ordinal = kOrdinal_ClosedTarget_ReceiveByteAndHandleVectors};
  Bytes expected_request = header;
  Bytes response_bytes = {
      header,
      vector_header(n_bytes),
      vector_header(n_handles),
      repeat(0x00).times(n_bytes),
      repeat(0xff).times(n_handles * sizeof(zx_handle_t)),
  };
  ASSERT_EQ(response_bytes.size(), static_cast<size_t>(ZX_CHANNEL_MAX_MSG_BYTES));

  runner()
      ->CallReceiveByteAndHandleVectors({{.target = TakeClosedClient()}})
      .ThenExactlyOnce([this, n_bytes, n_handles](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().success().has_value());
        EXPECT_EQ(result.value().success().value().byte_count(), n_bytes);
        EXPECT_EQ(result.value().success().value().handle_count(), n_handles);
      });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response_bytes.txid()));
  ASSERT_NE(response_bytes.txid(), 0u);
  Handles handles;
  handles.reserve(n_handles);
  for (auto& event : events) {
    handles.push_back(Handle{.handle = event.release(), .type = ZX_OBJ_TYPE_EVENT});
  }
  Message response = {response_bytes, handles};
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should decode a flexible table response whose unknown field exceeds the table's
// static max size and contains an unknown handle, closing that unknown handle.
CLIENT_TEST(106, FlexibleTableResponseExceedsStaticMaxSize) {
  constexpr int32_t kKnownFieldValue = 42;
  constexpr uint32_t kUnknownFieldBytes = 2048;

  zx::eventpair ep1, ep2;
  ASSERT_OK(zx::eventpair::create(0, &ep1, &ep2));

  Header header = {.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayTablePayload};
  Bytes expected_request = header;
  Bytes response_bytes = {
      header,
      table_max_ordinal(2),
      pointer_present(),
      inline_envelope(int32(kKnownFieldValue)),
      out_of_line_envelope(kUnknownFieldBytes, 1),
      repeat(0xab).times(kUnknownFieldBytes),
  };

  fidl_clientsuite::TablePayload expected_payload = {{.some_field = kKnownFieldValue}};
  runner()
      ->CallTwoWayTablePayload({{.target = TakeClosedClient()}})
      .ThenExactlyOnce([this, expected_payload](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().success().has_value());
        EXPECT_EQ(result.value().success().value(), expected_payload);
      });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response_bytes.txid()));
  ASSERT_NE(response_bytes.txid(), 0u);
  Message response = {
      response_bytes,
      Handles{{.handle = ep1.release(), .type = ZX_OBJ_TYPE_EVENTPAIR}},
  };
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
  ASSERT_OK(ep2.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::deadline_after(kWaitTimeout), nullptr));
}

// The client should decode a flexible table event whose unknown field exceeds the table's static
// max size and contains an unknown handle, closing that unknown handle.
CLIENT_TEST(107, FlexibleTableEventExceedsStaticMaxSize) {
  constexpr int32_t kKnownFieldValue = 42;
  constexpr uint32_t kUnknownFieldBytes = 2048;

  zx::eventpair ep1, ep2;
  ASSERT_OK(zx::eventpair::create(0, &ep1, &ep2));

  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  Message event_msg = {
      Bytes{
          Header{.txid = kOneWayTxid, .ordinal = kOrdinal_ClosedTarget_OnEventTablePayload},
          table_max_ordinal(2),
          pointer_present(),
          inline_envelope(int32(kKnownFieldValue)),
          out_of_line_envelope(kUnknownFieldBytes, 1),
          repeat(0xab).times(kUnknownFieldBytes),
      },
      Handles{{.handle = ep1.release(), .type = ZX_OBJ_TYPE_EVENTPAIR}},
  };
  ASSERT_OK(server_end().write(event_msg));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.on_event_table_payload().has_value());
  fidl_clientsuite::TablePayload expected_payload = {{.some_field = kKnownFieldValue}};
  EXPECT_EQ(reporter_event.on_event_table_payload().value(), expected_payload);
  ASSERT_OK(ep2.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::deadline_after(kWaitTimeout), nullptr));
}

}  // namespace
}  // namespace client_suite
