// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.clientsuite/cpp/markers.h>
#include <lib/zx/event.h>
#include <lib/zx/eventpair.h>
#include <zircon/fidl.h>
#include <zircon/syscalls/object.h>

#include "src/tests/fidl/dynsuite/channel_util/bytes.h"
#include "src/tests/fidl/dynsuite/client_suite/harness/harness.h"
#include "src/tests/fidl/dynsuite/client_suite/harness/ordinals.h"

namespace client_suite {
namespace {

using namespace ::channel_util;

// The client should reject V1 messages (no payload).
CLIENT_TEST(40, V1TwoWayNoPayload) {
  Bytes expected_request = Header{
      .txid = kTxidNotKnown,
      .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload,
  };
  Bytes response = Header{
      .txid = kTxidNotKnown,
      .at_rest_flags = {0, 0},  // at-rest flags without V2 bit set
      .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload,
  };
  runner()->CallTwoWayNoPayload({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().fidl_error().has_value());
    ASSERT_EQ(result.value().fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should reject V1 messages (struct payload).
CLIENT_TEST(41, V1TwoWayStructPayload) {
  Bytes expected_request = Header{
      .txid = kTxidNotKnown,
      .ordinal = kOrdinal_ClosedTarget_TwoWayStructPayload,
  };
  Bytes response = {
      Header{
          .txid = kTxidNotKnown,
          .at_rest_flags = {0, 0},  // at-rest flags without V2 bit set
          .ordinal = kOrdinal_ClosedTarget_TwoWayStructPayload,
      },
      {int32(42), padding(4)},
  };
  runner()
      ->CallTwoWayStructPayload({{.target = TakeClosedClient()}})
      .ThenExactlyOnce([&](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().fidl_error().has_value());
        ASSERT_EQ(result.value().fidl_error().value(),
                  fidl_clientsuite::FidlErrorKind::kDecodingError);
      });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should reject V1 events (no payload).
CLIENT_TEST(133, V1EventNoPayload) {
  Bytes event = Header{
      .txid = kOneWayTxid,
      .at_rest_flags = {0, 0},  // at-rest flags without V2 bit set
      .ordinal = kOrdinal_ClosedTarget_OnEventNoPayload,
  };
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(event));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  EXPECT_EQ(reporter_event.fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
}

// The client should reject V1 events (struct payload).
CLIENT_TEST(134, V1EventStructPayload) {
  Bytes event = {
      Header{
          .txid = kOneWayTxid,
          .at_rest_flags = {0, 0},  // at-rest flags without V2 bit set
          .ordinal = kOrdinal_ClosedTarget_OnEventStructPayload,
      },
      {int32(42), padding(4)},
  };
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(event));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  EXPECT_EQ(reporter_event.fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
}

// The client should reject a response with invalid payload encoding (non-zero padding) and close
// any handles in the message.
CLIENT_TEST(135, ReceiveResponseBadPayloadEncoding) {
  zx::eventpair ep1, ep2;
  ASSERT_OK(zx::eventpair::create(0, &ep1, &ep2));

  Header header = {.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_ReceivePlainHandle};
  Bytes expected_request = header;
  // Non-zero trailing padding bytes (bytes 20..23) after the 4-byte handle presence indicator.
  Bytes response_bytes = {header, handle_present(), repeat(0xff).times(4)};
  runner()
      ->CallReceivePlainHandle({{.target = TakeClosedClient()}})
      .ThenExactlyOnce([&](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().fidl_error().has_value());
        EXPECT_EQ(result.value().fidl_error().value(),
                  fidl_clientsuite::FidlErrorKind::kDecodingError);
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

// The client should reject an event with invalid payload encoding (non-zero padding) and close any
// handles in the message.
CLIENT_TEST(136, ReceiveEventBadPayloadEncoding) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));
  zx::event dup;
  ASSERT_OK(event.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup));

  // Non-zero trailing padding bytes (bytes 20..23) after the 4-byte handle presence indicator.
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  Message event_msg = {
      Bytes{
          Header{.txid = kOneWayTxid, .ordinal = kOrdinal_ClosedTarget_OnEventSignalableEvent},
          handle_present(),
          repeat(0xff).times(4),
      },
      Handles{{.handle = dup.release(), .type = ZX_OBJ_TYPE_EVENT}},
  };
  ASSERT_OK(server_end().write(event_msg));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  EXPECT_EQ(reporter_event.fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
  WAIT_UNTIL([&]() {
    zx_info_handle_count_t info = {};
    return event.get_info(ZX_INFO_HANDLE_COUNT, &info, sizeof(info), nullptr, nullptr) == ZX_OK &&
           info.handle_count == 1u;
  });
}

}  // namespace
}  // namespace client_suite
