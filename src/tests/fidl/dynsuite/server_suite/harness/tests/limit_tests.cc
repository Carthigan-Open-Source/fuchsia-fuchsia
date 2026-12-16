// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.serversuite/cpp/common_types.h>
#include <lib/zx/event.h>
#include <lib/zx/eventpair.h>

#include <vector>

#include "src/lib/testing/predicates/status.h"
#include "src/tests/fidl/dynsuite/channel_util/channel.h"
#include "src/tests/fidl/dynsuite/server_suite/harness/harness.h"
#include "src/tests/fidl/dynsuite/server_suite/harness/ordinals.h"

namespace server_suite {
namespace {

using namespace ::channel_util;

const uint32_t kMaxVecBytesInMsg =
    ZX_CHANNEL_MAX_MSG_BYTES - sizeof(fidl_message_header_t) - sizeof(fidl_vector_t);
const uint32_t kMaxVecHandlesInMsg = ZX_CHANNEL_MAX_MSG_HANDLES;

// The server should accept a request with the maximum number of bytes.
CLOSED_SERVER_TEST(26, RequestMatchesByteLimit) {
  uint32_t count = kMaxVecBytesInMsg;
  Header header = {.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_ByteVectorSize};
  Bytes request = {header, vector_header(count), repeat(0x00).times(count)};
  Bytes expected_response = {header, uint32(count), padding(4)};
  ASSERT_OK(client_end().write(request));
  ASSERT_OK(client_end().read_and_check(expected_response));
}

// The serve should accept a request with the maximum number of handles.
CLOSED_SERVER_TEST(27, RequestMatchesHandleLimit) {
  uint32_t count = kMaxVecHandlesInMsg;
  Handles handles;
  for (uint32_t i = 0; i < count; i++) {
    zx::event event;
    ASSERT_OK(zx::event::create(0, &event));
    handles.push_back(Handle{.handle = event.release(), .type = ZX_OBJ_TYPE_EVENT});
  }

  Header header = {.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_HandleVectorSize};
  Message request = {
      Bytes{
          header,
          vector_header(count),
          repeat(0xff).times(count * sizeof(zx_handle_t)),
      },
      handles,
  };
  ExpectedMessage expected_response = {
      {header, uint32(count), padding(4)},
      ExpectedHandles{},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_OK(client_end().read_and_check(expected_response));
}

// The server should be able to send a response with the maximum number of bytes.
CLOSED_SERVER_TEST(28, ResponseMatchesByteLimit) {
  uint32_t count = kMaxVecBytesInMsg;
  Header header = {.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_CreateNByteVector};
  Bytes request = {header, uint32(count), padding(4)};
  Bytes expected_response = {header, vector_header(count), repeat(0x00).times(count)};
  ASSERT_OK(client_end().write(request));
  ASSERT_OK(client_end().read_and_check(expected_response));
}

// The server should tear down when it tries to send a response with too many bytes.
CLOSED_SERVER_TEST(30, ResponseExceedsByteLimit) {
  uint32_t count = kMaxVecBytesInMsg + 1;
  Bytes request = {
      Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_CreateNByteVector},
      {uint32(count), padding(4)},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kWriteFailure);
}

// The server should be able to send a response with the maximum number of handles.
CLOSED_SERVER_TEST(29, ResponseMatchesHandleLimit) {
  uint32_t count = kMaxVecHandlesInMsg;
  ExpectedHandles expected_handles;
  for (uint32_t i = 0; i < count; i++) {
    expected_handles.push_back(ExpectedHandle{
        .type = ZX_OBJ_TYPE_EVENT,
        .rights = ZX_DEFAULT_EVENT_RIGHTS,
    });
  }

  Header header = {.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_CreateNHandleVector};
  Message request = {
      Bytes{header, uint32(count), padding(4)},
      Handles{},
  };
  ExpectedMessage expected_response = {
      Bytes{
          header,
          vector_header(count),
          repeat(0xff).times(count * sizeof(zx_handle_t)),
      },
      expected_handles,
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_OK(client_end().read_and_check(expected_response));
}

// The server should tear down when it tries to send a response with too many handles.
CLOSED_SERVER_TEST(31, ResponseExceedsHandleLimit) {
  uint32_t count = kMaxVecHandlesInMsg + 1;
  Bytes request = {
      Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_CreateNHandleVector},
      {uint32(count), padding(4)},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kWriteFailure);
}

// The server should accept a one-way request with the maximum number of bytes.
CLOSED_SERVER_TEST(158, OneWayRequestMatchesByteLimit) {
  uint32_t count = kMaxVecBytesInMsg;
  Bytes request = {
      Header{.txid = 0, .ordinal = kOrdinal_ClosedTarget_OneWayByteVector},
      vector_header(count),
      repeat(0x00).times(count),
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_RUNNER_EVENT(RunnerEvent::kOnReceivedClosedTargetOneWay);
  auto payload = std::get<fidl_serversuite::OneWayPayload>(runner_event_payload());
  ASSERT_EQ(payload.Which(), fidl_serversuite::OneWayPayload::Tag::kCount);
  ASSERT_EQ(payload.count().value(), count);
}

// The server should accept a one-way request with the maximum number of handles.
CLOSED_SERVER_TEST(159, OneWayRequestMatchesHandleLimit) {
  uint32_t count = kMaxVecHandlesInMsg;
  std::vector<zx::event> events(count);
  for (uint32_t i = 0; i < count; i++) {
    ASSERT_OK(zx::event::create(0, &events[i]));
  }

  Handles handles;
  handles.reserve(count);
  for (auto& event : events) {
    handles.push_back(Handle{.handle = event.release(), .type = ZX_OBJ_TYPE_EVENT});
  }
  Message request = {
      Bytes{
          Header{.txid = 0, .ordinal = kOrdinal_ClosedTarget_OneWayHandleVector},
          vector_header(count),
          repeat(0xff).times(count * sizeof(zx_handle_t)),
      },
      handles,
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_RUNNER_EVENT(RunnerEvent::kOnReceivedClosedTargetOneWay);
  auto payload = std::get<fidl_serversuite::OneWayPayload>(runner_event_payload());
  ASSERT_EQ(payload.Which(), fidl_serversuite::OneWayPayload::Tag::kCount);
  ASSERT_EQ(payload.count().value(), count);
}

// The server should be able to send an event with the maximum number of bytes.
CLOSED_SERVER_TEST(160, EventMatchesByteLimit) {
  uint32_t count = kMaxVecBytesInMsg;
  Bytes expected_event = {
      Header{.txid = 0, .ordinal = kOrdinal_ClosedTarget_OnEventByteVector},
      vector_header(count),
      repeat(0x00).times(count),
  };
  ASSERT_RESULT_OK(runner()->SendClosedTargetByteVectorEvent({count}));
  ASSERT_OK(client_end().read_and_check(expected_event));
}

// The server should tear down when it tries to send an event with too many bytes.
CLOSED_SERVER_TEST(161, EventExceedsByteLimit) {
  uint32_t count = kMaxVecBytesInMsg + 1;
  ASSERT_RESULT_OK(runner()->SendClosedTargetByteVectorEvent({count}));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kWriteFailure);
}

// The server should be able to send an event with the maximum number of handles.
CLOSED_SERVER_TEST(162, EventMatchesHandleLimit) {
  uint32_t count = kMaxVecHandlesInMsg;
  ExpectedHandles expected_handles;
  for (uint32_t i = 0; i < count; i++) {
    expected_handles.push_back(ExpectedHandle{
        .type = ZX_OBJ_TYPE_EVENT,
        .rights = ZX_DEFAULT_EVENT_RIGHTS,
    });
  }

  ExpectedMessage expected_event = {
      Bytes{
          Header{.txid = 0, .ordinal = kOrdinal_ClosedTarget_OnEventHandleVector},
          vector_header(count),
          repeat(0xff).times(count * sizeof(zx_handle_t)),
      },
      expected_handles,
  };
  ASSERT_RESULT_OK(runner()->SendClosedTargetHandleVectorEvent({count}));
  ASSERT_OK(client_end().read_and_check(expected_event));
}

// The server should tear down when it tries to send an event with too many handles.
CLOSED_SERVER_TEST(163, EventExceedsHandleLimit) {
  uint32_t count = kMaxVecHandlesInMsg + 1;
  ASSERT_RESULT_OK(runner()->SendClosedTargetHandleVectorEvent({count}));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kWriteFailure);
}

// The server should accept a request matching both the maximum byte and handle limits
// simultaneously.
CLOSED_SERVER_TEST(164, RequestMatchesCombinedByteAndHandleLimit) {
  const uint32_t num_handles = kMaxVecHandlesInMsg;
  const uint32_t num_bytes = ZX_CHANNEL_MAX_MSG_BYTES - sizeof(fidl_message_header_t) -
                             2 * sizeof(fidl_vector_t) - num_handles * sizeof(zx_handle_t);
  static_assert(num_bytes % 8 == 0);

  std::vector<zx::event> events(num_handles);
  for (uint32_t i = 0; i < num_handles; i++) {
    ASSERT_OK(zx::event::create(0, &events[i]));
  }

  Header header = {.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_ByteAndHandleVectorSize};
  Bytes request_bytes = {
      header,
      vector_header(num_bytes),
      vector_header(num_handles),
      repeat(0x00).times(num_bytes),
      repeat(0xff).times(num_handles * sizeof(zx_handle_t)),
  };
  ASSERT_EQ(request_bytes.size(), ZX_CHANNEL_MAX_MSG_BYTES);
  ExpectedMessage expected_response = {
      Bytes{header, uint32(num_bytes), uint32(num_handles)},
      ExpectedHandles{},
  };
  Handles handles;
  handles.reserve(num_handles);
  for (auto& event : events) {
    handles.push_back(Handle{.handle = event.release(), .type = ZX_OBJ_TYPE_EVENT});
  }
  Message request = {request_bytes, handles};
  ASSERT_OK(client_end().write(request));
  ASSERT_OK(client_end().read_and_check(expected_response));
}

// The server should be able to send a response matching both the maximum byte
// and handle limits simultaneously.
CLOSED_SERVER_TEST(165, ResponseMatchesCombinedByteAndHandleLimit) {
  const uint32_t num_handles = kMaxVecHandlesInMsg;
  const uint32_t num_bytes = ZX_CHANNEL_MAX_MSG_BYTES - sizeof(fidl_message_header_t) -
                             2 * sizeof(fidl_vector_t) - num_handles * sizeof(zx_handle_t);
  static_assert(num_bytes % 8 == 0);

  ExpectedHandles expected_handles;
  for (uint32_t i = 0; i < num_handles; i++) {
    expected_handles.push_back(ExpectedHandle{
        .type = ZX_OBJ_TYPE_EVENT,
        .rights = ZX_DEFAULT_EVENT_RIGHTS,
    });
  }

  Header header = {
      .txid = kTwoWayTxid,
      .ordinal = kOrdinal_ClosedTarget_CreateNByteAndHandleVector,
  };
  Bytes request = {header, uint32(num_bytes), uint32(num_handles)};
  ExpectedMessage expected_response = {
      Bytes{
          header,
          vector_header(num_bytes),
          vector_header(num_handles),
          repeat(0x00).times(num_bytes),
          repeat(0xff).times(num_handles * sizeof(zx_handle_t)),
      },
      expected_handles,
  };
  ASSERT_EQ(expected_response.bytes.size(), ZX_CHANNEL_MAX_MSG_BYTES);
  ASSERT_OK(client_end().write(request));
  ASSERT_OK(client_end().read_and_check(expected_response));
}

// A flexible table request with a large unknown field (exceeding the table's
// static max size) and an unknown handle should decode cleanly, reply with the
// known field, and close the unknown handle.
CLOSED_SERVER_TEST(166, FlexibleTableUnknownFieldExceedsStaticMaxSize) {
  zx::eventpair event1, event2;
  ASSERT_OK(zx::eventpair::create(0, &event1, &event2));

  Header header = {.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_TwoWayTablePayload};
  constexpr uint32_t kUnknownFieldBytes = 1024;
  Message request = {
      Bytes{
          header,
          table_max_ordinal(2),
          pointer_present(),
          inline_envelope(uint8(0xab)),
          out_of_line_envelope(kUnknownFieldBytes, 1),
          repeat(0x00).times(kUnknownFieldBytes),
      },
      Handles{{.handle = event1.release(), .type = ZX_OBJ_TYPE_EVENTPAIR}},
  };
  ExpectedMessage expected_response = {
      Bytes{
          header,
          table_max_ordinal(1),
          pointer_present(),
          inline_envelope(uint8(0xab)),
      },
      ExpectedHandles{},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_OK(client_end().read_and_check(expected_response));
  ASSERT_OK(event2.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::deadline_after(kWaitTimeout), nullptr));
}

}  // namespace
}  // namespace server_suite
