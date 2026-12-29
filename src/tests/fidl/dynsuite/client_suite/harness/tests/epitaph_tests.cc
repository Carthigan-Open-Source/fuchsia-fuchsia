// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.clientsuite/cpp/common_types.h>
#include <fidl/fidl.clientsuite/cpp/natural_types.h>
#include <lib/zx/eventpair.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include "src/tests/fidl/dynsuite/channel_util/bytes.h"
#include "src/tests/fidl/dynsuite/channel_util/channel.h"
#include "src/tests/fidl/dynsuite/client_suite/harness/harness.h"
#include "src/tests/fidl/dynsuite/client_suite/harness/ordinals.h"

namespace client_suite {
namespace {

using namespace ::channel_util;

// The client should receive a ZX_OK epitaph during an in-flight two-way call.
CLIENT_TEST(68, ReceiveEpitaphDuringTwoWayCallOk) {
  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  runner()->CallTwoWayNoPayload({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().epitaph().has_value());
    EXPECT_EQ(result.value().epitaph().value(), ZX_OK);
  });
  zx_txid_t txid = 0;
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &txid));
  ASSERT_NE(txid, 0u);
  ASSERT_OK(server_end().write(epitaph_message(ZX_OK)));
  server_end().reset();
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should receive an error epitaph during an in-flight two-way call.
CLIENT_TEST(69, ReceiveEpitaphDuringTwoWayCallError) {
  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  runner()->CallTwoWayNoPayload({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().epitaph().has_value());
    EXPECT_EQ(result.value().epitaph().value(), ZX_ERR_UNAVAILABLE);
  });
  zx_txid_t txid = 0;
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &txid));
  ASSERT_NE(txid, 0u);
  ASSERT_OK(server_end().write(epitaph_message(ZX_ERR_UNAVAILABLE)));
  server_end().reset();
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should receive a pre-queued epitaph written before a two-way call is issued.
CLIENT_TEST(70, ReceiveEpitaphBeforeTwoWayCall) {
  ASSERT_OK(server_end().write(epitaph_message(ZX_ERR_UNAVAILABLE)));
  server_end().reset();
  runner()->CallTwoWayNoPayload({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().epitaph().has_value());
    EXPECT_EQ(result.value().epitaph().value(), ZX_ERR_UNAVAILABLE);
  });
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should receive a ZX_OK epitaph on its event stream.
CLIENT_TEST(71, ReceiveEpitaphOnEventStreamOk) {
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(epitaph_message(ZX_OK)));
  server_end().reset();
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.epitaph().has_value());
  EXPECT_EQ(reporter_event.epitaph().value(), ZX_OK);
}

// The client should receive an error epitaph on its event stream.
CLIENT_TEST(72, ReceiveEpitaphOnEventStreamError) {
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(epitaph_message(ZX_ERR_UNAVAILABLE)));
  server_end().reset();
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.epitaph().has_value());
  EXPECT_EQ(reporter_event.epitaph().value(), ZX_ERR_UNAVAILABLE);
}

// The client should receive an epitaph on an open protocol.
CLIENT_TEST(73, ReceiveEpitaphOpenProtocol) {
  auto reporter = ReceiveOpenEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(epitaph_message(ZX_ERR_UNAVAILABLE)));
  server_end().reset();
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.epitaph().has_value());
  EXPECT_EQ(reporter_event.epitaph().value(), ZX_ERR_UNAVAILABLE);
}

// The client should receive an epitaph on an ajar protocol.
CLIENT_TEST(74, ReceiveEpitaphAjarProtocol) {
  auto reporter = ReceiveAjarEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(epitaph_message(ZX_ERR_UNAVAILABLE)));
  server_end().reset();
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.epitaph().has_value());
  EXPECT_EQ(reporter_event.epitaph().value(), ZX_ERR_UNAVAILABLE);
}

// Per RFC-0053, an epitaph must be the last message processed on a channel: the client must close
// immediately and ignore any trailing messages written after the epitaph.
CLIENT_TEST(75, ReceiveEpitaphClosesImmediatelyIgnoringTrailingMessages) {
  Bytes trailing_event =
      Header{.txid = kOneWayTxid, .ordinal = kOrdinal_ClosedTarget_OnEventNoPayload};
  // Queue both messages before starting the runner's event loop so the trailing event is
  // deterministically present behind the epitaph and cannot race with the client closing the
  // channel after reading the epitaph.
  ASSERT_OK(server_end().write(epitaph_message(ZX_ERR_UNAVAILABLE)));
  ASSERT_OK(server_end().write(trailing_event));

  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);

  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.epitaph().has_value());
  EXPECT_EQ(reporter_event.epitaph().value(), ZX_ERR_UNAVAILABLE);

  ASSERT_OK(server_end().wait_for_signal(ZX_CHANNEL_PEER_CLOSED));
  // Round-trip through the runner and drain the local loop so any trailing ReportEvent sent
  // asynchronously would arrive before asserting no further events were reported.
  ASSERT_TRUE(WaitFor(runner()->CheckAlive()).is_ok());
  RunLoopUntilIdle();
  ASSERT_EQ(reporter->NumReceivedEvents(), 0u);
}

// An epitaph with a nonzero txid is malformed and must be rejected as an error, not an epitaph.
CLIENT_TEST(76, ReceiveEpitaphNonZeroTxid) {
  Bytes bad_epitaph = {
      Header{.txid = kTwoWayTxid, .ordinal = kOrdinalEpitaph},
      int32(ZX_ERR_UNAVAILABLE),
      padding(4),
  };
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(bad_epitaph));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_FALSE(reporter_event.epitaph().has_value());
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  EXPECT_TRUE(
      reporter_event.fidl_error().value() == fidl_clientsuite::FidlErrorKind::kDecodingError ||
      reporter_event.fidl_error().value() == fidl_clientsuite::FidlErrorKind::kUnexpectedMessage);
}

// An epitaph shorter than 24 bytes (e.g. 20 bytes) is malformed and must be rejected.
CLIENT_TEST(77, ReceiveEpitaphTooShort) {
  Bytes bad_epitaph = {
      Header{.txid = kOneWayTxid, .ordinal = kOrdinalEpitaph},
      int32(ZX_ERR_UNAVAILABLE),
  };
  ASSERT_EQ(bad_epitaph.size(), 20u);
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write_unaligned(bad_epitaph));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_FALSE(reporter_event.epitaph().has_value());
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  EXPECT_EQ(reporter_event.fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
}

// A header-only epitaph (16 bytes, missing the error body) is malformed and must be rejected.
CLIENT_TEST(157, ReceiveEpitaphHeaderOnly) {
  Bytes bad_epitaph = Header{.txid = kOneWayTxid, .ordinal = kOrdinalEpitaph};
  ASSERT_EQ(bad_epitaph.size(), 16u);
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(bad_epitaph));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_FALSE(reporter_event.epitaph().has_value());
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  EXPECT_EQ(reporter_event.fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
}

// An epitaph longer than 24 bytes (e.g. 32 bytes) is malformed and must be rejected.
CLIENT_TEST(78, ReceiveEpitaphExtraBytes) {
  Bytes bad_epitaph = {
      Header{.txid = kOneWayTxid, .ordinal = kOrdinalEpitaph},
      int32(ZX_ERR_UNAVAILABLE),
      padding(12),
  };
  ASSERT_EQ(bad_epitaph.size(), 32u);
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(bad_epitaph));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_FALSE(reporter_event.epitaph().has_value());
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  EXPECT_EQ(reporter_event.fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
}

// An epitaph carrying a handle is malformed; the client must reject it and close the handle.
CLIENT_TEST(79, ReceiveEpitaphWithHandle) {
  zx::eventpair ep1, ep2;
  ASSERT_OK(zx::eventpair::create(0, &ep1, &ep2));
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  Message bad_epitaph = {
      epitaph_message(ZX_ERR_UNAVAILABLE),
      Handles{{.handle = ep1.release(), .type = ZX_OBJ_TYPE_EVENTPAIR}},
  };
  ASSERT_OK(server_end().write(bad_epitaph));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_FALSE(reporter_event.epitaph().has_value());
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  EXPECT_EQ(reporter_event.fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
  ASSERT_OK(ep2.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::deadline_after(kWaitTimeout), nullptr));
}

// An epitaph with nonzero trailing padding bytes (bytes 20..23) is malformed and must be rejected.
CLIENT_TEST(80, ReceiveEpitaphNonZeroPadding) {
  Bytes bad_epitaph = {
      Header{.txid = kOneWayTxid, .ordinal = kOrdinalEpitaph},
      int32(ZX_ERR_UNAVAILABLE),
      repeat(0xff).times(4),
  };
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(bad_epitaph));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_FALSE(reporter_event.epitaph().has_value());
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  EXPECT_EQ(reporter_event.fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
}

// An epitaph with an invalid magic number must be rejected as a decoding error.
CLIENT_TEST(81, ReceiveEpitaphBadMagicNumber) {
  Bytes bad_epitaph = {
      Header{.txid = kOneWayTxid, .magic_number = kBadMagicNumber, .ordinal = kOrdinalEpitaph},
      int32(ZX_ERR_UNAVAILABLE),
      padding(4),
  };
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(bad_epitaph));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_FALSE(reporter_event.epitaph().has_value());
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  EXPECT_EQ(reporter_event.fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
}

// An epitaph encoded in the V1 wire format must be rejected as a decoding error.
CLIENT_TEST(82, ReceiveEpitaphV1) {
  Bytes bad_epitaph = {
      Header{.txid = kOneWayTxid, .at_rest_flags = {0, 0}, .ordinal = kOrdinalEpitaph},
      int32(ZX_ERR_UNAVAILABLE),
      padding(4),
  };
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(bad_epitaph));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_FALSE(reporter_event.epitaph().has_value());
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  EXPECT_EQ(reporter_event.fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
}

// One-way calls issued after receiving an epitaph must hide peer-closed/epitaph and succeed.
CLIENT_TEST(83, OneWayCallAfterEpitaph) {
  auto session = CreateClosedSession(/*with_reporter=*/false);
  ASSERT_TRUE(session.client.is_valid());

  ASSERT_OK(server_end().write(epitaph_message(ZX_ERR_UNAVAILABLE)));
  server_end().reset();

  // First perform a two-way call so the client observes and records the epitaph.
  auto two_way = WaitFor(session.client->CallTwoWayNoPayload());
  ASSERT_TRUE(two_way.is_ok()) << two_way.error_value();
  if (!IsSync()) {
    ASSERT_TRUE(two_way->epitaph().has_value());
    EXPECT_EQ(two_way->epitaph().value(), ZX_ERR_UNAVAILABLE);
  } else if (two_way->epitaph().has_value()) {
    EXPECT_EQ(two_way->epitaph().value(), ZX_ERR_UNAVAILABLE);
  } else {
    ASSERT_TRUE(two_way->fidl_error().has_value());
    EXPECT_EQ(two_way->fidl_error().value(), fidl_clientsuite::FidlErrorKind::kChannelPeerClosed);
  }

  // Subsequent one-way call should hide the closure/epitaph and return success.
  auto one_way = WaitFor(session.client->CallOneWayNoRequest());
  ASSERT_TRUE(one_way.is_ok()) << one_way.error_value();
  ASSERT_TRUE(one_way->success().has_value());

  auto close_result = WaitFor(session.client->Close());
  ASSERT_TRUE(close_result.is_ok()) << close_result.error_value();
}

// An epitaph must be delivered to all concurrent in-flight two-way calls and the event stream.
CLIENT_TEST(84, EpitaphBroadcastToConcurrentTwoWayCalls) {
  if (IsSync()) {
    GTEST_SKIP() << "Sync bindings cannot issue concurrent two-way calls";
  }

  auto session = CreateClosedSession(/*with_reporter=*/true);
  ASSERT_TRUE(session.client.is_valid());
  ASSERT_NE(session.reporter, nullptr);

  std::optional<fidl_clientsuite::EmptyResultClassification> result1;
  std::optional<fidl_clientsuite::NonEmptyResultClassification> result2;

  session.client->CallTwoWayNoPayload().Then([&](auto result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    result1 = std::move(result.value());
  });
  session.client->CallTwoWayStructPayload().Then([&](auto result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    result2 = std::move(result.value());
  });

  // Read both requests so both calls are guaranteed in-flight before sending the epitaph.
  auto req1 = server_end().read_raw();
  ASSERT_OK(req1.status_value());
  auto req2 = server_end().read_raw();
  ASSERT_OK(req2.status_value());
  ASSERT_NE(req1->txid(), 0u);
  ASSERT_NE(req2->txid(), 0u);
  ASSERT_NE(req1->txid(), req2->txid());

  ASSERT_OK(server_end().write(epitaph_message(ZX_ERR_UNAVAILABLE)));
  server_end().reset();

  WAIT_UNTIL([&]() {
    return result1.has_value() && result2.has_value() && session.reporter->NumReceivedEvents() >= 1;
  });

  ASSERT_TRUE(result1->epitaph().has_value());
  EXPECT_EQ(result1->epitaph().value(), ZX_ERR_UNAVAILABLE);
  ASSERT_TRUE(result2->epitaph().has_value());
  EXPECT_EQ(result2->epitaph().value(), ZX_ERR_UNAVAILABLE);

  auto reporter_event = session.reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.epitaph().has_value());
  EXPECT_EQ(reporter_event.epitaph().value(), ZX_ERR_UNAVAILABLE);

  auto close_result = WaitFor(session.client->Close());
  ASSERT_TRUE(close_result.is_ok()) << close_result.error_value();
}

}  // namespace
}  // namespace client_suite
