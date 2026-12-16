// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.clientsuite/cpp/common_types.h>
#include <fidl/fidl.clientsuite/cpp/natural_types.h>

#include "src/tests/fidl/dynsuite/channel_util/bytes.h"
#include "src/tests/fidl/dynsuite/channel_util/channel.h"
#include "src/tests/fidl/dynsuite/client_suite/harness/harness.h"
#include "src/tests/fidl/dynsuite/client_suite/harness/ordinals.h"

namespace client_suite {
namespace {

using namespace ::channel_util;

// When making a one-way call, if channel_write returns PEER_CLOSED, the bindings
// should hide it and return successfully. This helps prevent race conditions.
CLIENT_TEST(59, OneWayCallDoNotReportPeerClosed) {
  server_end().get().reset();
  runner()->CallOneWayNoRequest({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().success().has_value());
  });
  WAIT_UNTIL_CALLBACK_RUN();
}

// If the server writes a valid two-way response and immediately closes the channel, the client must
// deliver the queued response rather than failing with PEER_CLOSED.
CLIENT_TEST(137, ReceiveQueuedResponseAfterPeerClose) {
  Header header = {.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayStructPayload};
  fidl_clientsuite::NonEmptyPayload payload = {{.some_field = 42}};
  Bytes expected_request = header;
  Bytes response = {header, encode(payload)};
  runner()
      ->CallTwoWayStructPayload({{.target = TakeClosedClient()}})
      .ThenExactlyOnce([this, payload](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().success().has_value());
        EXPECT_EQ(result.value().success().value(), payload);
      });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write(response));
  server_end().reset();
  WAIT_UNTIL_CALLBACK_RUN();
}

// If the server writes an event and closes the channel before the client starts receiving events,
// the client must deliver the queued event before reporting PEER_CLOSED.
CLIENT_TEST(138, ReceiveQueuedEventAfterPeerClose) {
  fidl_clientsuite::NonEmptyPayload payload = {{.some_field = 42}};
  Bytes event = {
      Header{.txid = kOneWayTxid, .ordinal = kOrdinal_ClosedTarget_OnEventStructPayload},
      encode(payload),
  };
  ASSERT_OK(server_end().write(event));
  server_end().reset();

  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents() >= 2u; });
  auto first = reporter->TakeNextEvent();
  ASSERT_TRUE(first.on_event_struct_payload().has_value());
  EXPECT_EQ(first.on_event_struct_payload().value(), payload);

  auto second = reporter->TakeNextEvent();
  ASSERT_TRUE(second.fidl_error().has_value());
  EXPECT_EQ(second.fidl_error().value(), fidl_clientsuite::FidlErrorKind::kChannelPeerClosed);
}

// If the server closes the channel while a two-way call is in-flight, the client must report
// CHANNEL_PEER_CLOSED.
CLIENT_TEST(139, PeerClosedWhileTwoWayInFlight) {
  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  runner()->CallTwoWayNoPayload({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().fidl_error().has_value());
    EXPECT_EQ(result.value().fidl_error().value(),
              fidl_clientsuite::FidlErrorKind::kChannelPeerClosed);
  });
  zx_txid_t txid = 0;
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &txid));
  ASSERT_NE(txid, 0u);
  server_end().reset();
  WAIT_UNTIL_CALLBACK_RUN();
}

// A one-way call with a payload must also hide PEER_CLOSED and return success.
CLIENT_TEST(140, OneWayWithPayloadDoNotReportPeerClosed) {
  server_end().reset();
  fidl_clientsuite::NonEmptyPayload payload = {{.some_field = 42}};
  runner()
      ->CallOneWayStructRequest({{.target = TakeClosedClient(), .request = payload}})
      .ThenExactlyOnce([&](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().success().has_value());
      });
  WAIT_UNTIL_CALLBACK_RUN();
}

// A flexible one-way call on an open protocol must also hide PEER_CLOSED and return success.
CLIENT_TEST(141, FlexibleOneWayDoNotReportPeerClosed) {
  server_end().reset();
  runner()->CallFlexibleOneWay({{.target = TakeOpenClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().success().has_value());
  });
  WAIT_UNTIL_CALLBACK_RUN();
}

}  // namespace
}  // namespace client_suite
