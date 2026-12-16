// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.clientsuite/cpp/common_types.h>
#include <fidl/fidl.clientsuite/cpp/natural_types.h>
#include <lib/zx/event.h>
#include <zircon/syscalls/object.h>
#include <zircon/types.h>

#include "src/tests/fidl/dynsuite/channel_util/bytes.h"
#include "src/tests/fidl/dynsuite/channel_util/channel.h"
#include "src/tests/fidl/dynsuite/client_suite/harness/harness.h"
#include "src/tests/fidl/dynsuite/client_suite/harness/ordinals.h"

namespace client_suite {
namespace {

using namespace ::channel_util;

// Three sequential two-way calls on one persistent session must use nonzero txids,
// with MSB=0 for async bindings and MSB=1 for sync bindings (zx_channel_call).
CLIENT_TEST(108, SequentialTwoWayCalls) {
  auto session = CreateClosedSession(/*with_reporter=*/false);
  ASSERT_TRUE(session.client.is_valid());

  for (int32_t i = 0; i < 3; i++) {
    Header header = {.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayStructPayload};
    fidl_clientsuite::NonEmptyPayload payload = {{.some_field = 100 + i}};
    Bytes expected_request = header;
    Bytes response = {header, encode(payload)};

    std::optional<fidl_clientsuite::NonEmptyResultClassification> call_result;
    session.client->CallTwoWayStructPayload().Then([&](auto result) {
      ASSERT_TRUE(result.is_ok()) << result.error_value();
      call_result = std::move(result.value());
    });

    ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
    zx_txid_t txid = response.txid();
    ASSERT_NE(txid, 0u);
    if (IsSync()) {
      EXPECT_NE(txid & 0x80000000u, 0u) << "Sync bindings should use kernel txids (MSB=1)";
    } else {
      EXPECT_EQ(txid & 0x80000000u, 0u) << "Async bindings should use userspace txids (MSB=0)";
    }

    ASSERT_OK(server_end().write(response));
    WAIT_UNTIL([&]() { return call_result.has_value(); });
    ASSERT_TRUE(call_result->success().has_value());
    EXPECT_EQ(call_result->success().value(), payload);
  }

  // Note: The FIDL wire format allows bindings to reuse completed txids sequentially (for example,
  // via a LIFO free-list such as in rust_next). Distinctness of concurrently in-flight txids is
  // verified in ConcurrentTwoWayCallsOutOfOrderReplies (#109).

  auto close_result = WaitFor(session.client->Close());
  ASSERT_TRUE(close_result.is_ok()) << close_result.error_value();
}

// Async clients must support multiple concurrent two-way calls and match out-of-order replies by
// txid.
CLIENT_TEST(109, ConcurrentTwoWayCallsOutOfOrderReplies) {
  if (IsSync()) {
    GTEST_SKIP() << "Sync bindings cannot issue concurrent two-way calls";
  }

  auto session = CreateClosedSession(/*with_reporter=*/false);
  ASSERT_TRUE(session.client.is_valid());

  std::optional<fidl_clientsuite::NonEmptyResultClassification> result1;
  std::optional<fidl_clientsuite::NonEmptyResultClassification> result2;

  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayStructPayload};
  zx_txid_t txid1 = 0;
  zx_txid_t txid2 = 0;

  // Read request #1 before issuing call #2 so txid1 deterministically matches result1 even if the
  // runner dispatches session calls concurrently.
  session.client->CallTwoWayStructPayload().Then([&](auto result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    result1 = std::move(result.value());
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &txid1));
  ASSERT_NE(txid1, 0u);

  session.client->CallTwoWayStructPayload().Then([&](auto result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    result2 = std::move(result.value());
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &txid2));
  ASSERT_NE(txid2, 0u);
  ASSERT_NE(txid1, txid2);

  fidl_clientsuite::NonEmptyPayload payload1 = {{.some_field = 111}};
  fidl_clientsuite::NonEmptyPayload payload2 = {{.some_field = 222}};

  // Reply to call #2 FIRST, before call #1.
  Bytes response2 = {Header{.txid = txid2, .ordinal = kOrdinal_ClosedTarget_TwoWayStructPayload},
                     encode(payload2)};
  ASSERT_OK(server_end().write(response2));
  WAIT_UNTIL([&]() { return result2.has_value(); });
  ASSERT_FALSE(result1.has_value());
  ASSERT_TRUE(result2->success().has_value());
  EXPECT_EQ(result2->success().value(), payload2);

  // Now reply to call #1.
  Bytes response1 = {Header{.txid = txid1, .ordinal = kOrdinal_ClosedTarget_TwoWayStructPayload},
                     encode(payload1)};
  ASSERT_OK(server_end().write(response1));
  WAIT_UNTIL([&]() { return result1.has_value(); });
  ASSERT_TRUE(result1->success().has_value());
  EXPECT_EQ(result1->success().value(), payload1);

  auto close_result = WaitFor(session.client->Close());
  ASSERT_TRUE(close_result.is_ok()) << close_result.error_value();
}

// Receiving a second response with a txid that was already answered must cause an unexpected
// message error and close the channel.
CLIENT_TEST(110, DuplicateResponseTxid) {
  if (IsSync()) {
    GTEST_SKIP() << "Sync bindings cannot issue concurrent two-way calls";
  }

  auto session = CreateClosedSession(/*with_reporter=*/false);
  ASSERT_TRUE(session.client.is_valid());

  std::optional<fidl_clientsuite::EmptyResultClassification> result1;
  std::optional<fidl_clientsuite::EmptyResultClassification> result2;

  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  zx_txid_t txid1 = 0;
  zx_txid_t txid2 = 0;

  // Read request #1 before issuing call #2 so txid1 deterministically matches result1 even if the
  // runner dispatches session calls concurrently.
  session.client->CallTwoWayNoPayload().Then([&](auto result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    result1 = std::move(result.value());
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &txid1));
  ASSERT_NE(txid1, 0u);

  session.client->CallTwoWayNoPayload().Then([&](auto result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    result2 = std::move(result.value());
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &txid2));
  ASSERT_NE(txid2, 0u);
  ASSERT_NE(txid1, txid2);

  // Reply twice using txid1; the first completes call #1, the second is an unknown txid.
  Bytes dup_response = Header{.txid = txid1, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  ASSERT_OK(server_end().write(dup_response));
  ASSERT_OK(server_end().write(dup_response));

  WAIT_UNTIL([&]() { return result1.has_value() && result2.has_value(); });
  ASSERT_TRUE(result1->success().has_value());
  ASSERT_TRUE(result2->fidl_error().has_value());
  EXPECT_EQ(result2->fidl_error().value(), fidl_clientsuite::FidlErrorKind::kUnexpectedMessage);
  ASSERT_OK(server_end().wait_for_signal(ZX_CHANNEL_PEER_CLOSED));

  auto close_result = WaitFor(session.client->Close());
  ASSERT_TRUE(close_result.is_ok()) << close_result.error_value();
}

// An event sent by the server while a two-way call is in-flight must be delivered alongside the
// two-way reply without interfering with it.
CLIENT_TEST(111, EventInterleavedDuringTwoWayCall) {
  if (IsSync()) {
    GTEST_SKIP() << "Sync bindings do not dispatch events concurrently with two-way calls";
  }

  auto session = CreateClosedSession(/*with_reporter=*/true);
  ASSERT_TRUE(session.client.is_valid());
  ASSERT_NE(session.reporter, nullptr);

  std::optional<fidl_clientsuite::EmptyResultClassification> call_result;
  session.client->CallTwoWayNoPayload().Then([&](auto result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    call_result = std::move(result.value());
  });

  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  Bytes reply = expected_request;
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &reply.txid()));
  ASSERT_NE(reply.txid(), 0u);

  // Send an event BEFORE replying to the in-flight two-way call.
  Bytes event = Header{.txid = kOneWayTxid, .ordinal = kOrdinal_ClosedTarget_OnEventNoPayload};
  ASSERT_OK(server_end().write(event));
  WAIT_UNTIL([&]() { return session.reporter->NumReceivedEvents() == 1u; });
  auto reporter_event = session.reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.on_event_no_payload().has_value());
  ASSERT_FALSE(call_result.has_value());

  // Now send the reply to the two-way call.
  ASSERT_OK(server_end().write(reply));
  WAIT_UNTIL([&]() { return call_result.has_value(); });
  ASSERT_TRUE(call_result->success().has_value());

  auto close_result = WaitFor(session.client->Close());
  ASSERT_TRUE(close_result.is_ok()) << close_result.error_value();
}

// Known events sent when no event handler is registered must be ignored (closing any handles in
// them), leaving the client healthy for subsequent calls.
CLIENT_TEST(112, UnhandledKnownEventIgnored) {
  if (IsSync()) {
    GTEST_SKIP() << "Sync bindings do not read events unless explicitly polled";
  }

  auto session = CreateClosedSession(/*with_reporter=*/false);
  ASSERT_TRUE(session.client.is_valid());

  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));
  zx::event dup;
  ASSERT_OK(event.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup));

  // Send two known events: one without handles, one with a signalable event handle.
  Bytes event_no_payload =
      Header{.txid = kOneWayTxid, .ordinal = kOrdinal_ClosedTarget_OnEventNoPayload};
  Message event_with_handle = {
      Bytes{
          Header{.txid = kOneWayTxid, .ordinal = kOrdinal_ClosedTarget_OnEventSignalableEvent},
          handle_present(),
          padding(4),
      },
      Handles{{.handle = dup.release(), .type = ZX_OBJ_TYPE_EVENT}},
  };
  ASSERT_OK(server_end().write(event_no_payload));
  ASSERT_OK(server_end().write(event_with_handle));

  // Verify the handle sent in the unhandled event is closed by the client.
  WAIT_UNTIL([&]() {
    zx_info_handle_count_t info = {};
    return event.get_info(ZX_INFO_HANDLE_COUNT, &info, sizeof(info), nullptr, nullptr) == ZX_OK &&
           info.handle_count == 1u;
  });

  // Verify the client is still healthy and can make a subsequent two-way call.
  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  Bytes reply = expected_request;
  std::optional<fidl_clientsuite::EmptyResultClassification> call_result;
  session.client->CallTwoWayNoPayload().Then([&](auto result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    call_result = std::move(result.value());
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &reply.txid()));
  ASSERT_NE(reply.txid(), 0u);
  ASSERT_OK(server_end().write(reply));
  WAIT_UNTIL([&]() { return call_result.has_value(); });
  ASSERT_TRUE(call_result->success().has_value());

  auto close_result = WaitFor(session.client->Close());
  ASSERT_TRUE(close_result.is_ok()) << close_result.error_value();
}

// Receiving an unknown-method framework error on a flexible two-way method must NOT tear down the
// channel; subsequent calls on the same client must succeed.
CLIENT_TEST(113, SessionHealthyAfterUnknownFlexibleMethod) {
  auto session = CreateOpenSession(/*with_reporter=*/false);
  ASSERT_TRUE(session.client.is_valid());

  // Call FlexibleTwoWay and reply with UNKNOWN_METHOD framework error.
  Header flex_header = {
      .txid = kTxidNotKnown,
      .dynamic_flags = kDynamicFlagsFlexible,
      .ordinal = kOrdinal_OpenTarget_FlexibleTwoWay,
  };
  Bytes expected_flex_request = flex_header;
  Bytes flex_response = {
      flex_header,
      union_ordinal(kResultUnionFrameworkError),
      inline_envelope(int32(ZX_ERR_NOT_SUPPORTED)),
  };
  std::optional<fidl_clientsuite::EmptyResultClassification> flex_result;
  session.client->CallFlexibleTwoWay().Then([&](auto result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    flex_result = std::move(result.value());
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_flex_request, &flex_response.txid()));
  ASSERT_NE(flex_response.txid(), 0u);
  ASSERT_OK(server_end().write(flex_response));
  WAIT_UNTIL([&]() { return flex_result.has_value(); });
  ASSERT_TRUE(flex_result->fidl_error().has_value());
  EXPECT_EQ(flex_result->fidl_error().value(), fidl_clientsuite::FidlErrorKind::kUnknownMethod);

  // Subsequent StrictTwoWay call on the same session must succeed.
  Bytes expected_strict_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_OpenTarget_StrictTwoWay};
  Bytes strict_response = expected_strict_request;
  std::optional<fidl_clientsuite::EmptyResultClassification> strict_result;
  session.client->CallStrictTwoWay().Then([&](auto result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    strict_result = std::move(result.value());
  });
  ASSERT_OK(
      server_end().read_and_check_unknown_txid(expected_strict_request, &strict_response.txid()));
  ASSERT_NE(strict_response.txid(), 0u);
  ASSERT_OK(server_end().write(strict_response));
  WAIT_UNTIL([&]() { return strict_result.has_value(); });
  ASSERT_TRUE(strict_result->success().has_value());

  auto close_result = WaitFor(session.client->Close());
  ASSERT_TRUE(close_result.is_ok()) << close_result.error_value();
}

// Receiving an unknown flexible event on an open protocol must NOT tear down the channel; a
// subsequent known event must also be received and reported.
CLIENT_TEST(114, SessionHealthyAfterUnknownFlexibleEvent) {
  auto reporter = ReceiveOpenEvents();
  ASSERT_NE(reporter, nullptr);

  Bytes unknown_event = Header{
      .txid = kOneWayTxid,
      .dynamic_flags = kDynamicFlagsFlexible,
      .ordinal = kOrdinalFakeUnknownMethod,
  };
  Bytes strict_event = Header{.txid = kOneWayTxid, .ordinal = kOrdinal_OpenTarget_StrictEvent};
  ASSERT_OK(server_end().write(unknown_event));
  ASSERT_OK(server_end().write(strict_event));

  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents() == 2u; });
  auto first = reporter->TakeNextEvent();
  ASSERT_TRUE(first.unknown_event().has_value());
  EXPECT_EQ(first.unknown_event().value(),
            fidl_clientsuite::UnknownEvent(kOrdinalFakeUnknownMethod));

  auto second = reporter->TakeNextEvent();
  ASSERT_TRUE(second.strict_event().has_value());
  ASSERT_FALSE(server_end().is_signal_present(ZX_CHANNEL_PEER_CLOSED));
}

// An async client must close the channel immediately upon receiving a response with an invalid
// magic number (verified while the persistent session is still open).
CLIENT_TEST(115, AsyncClientClosesChannelOnBadMagicResponse) {
  if (IsSync()) {
    GTEST_SKIP() << "Async channel teardown check";
  }

  auto session = CreateClosedSession(/*with_reporter=*/false);
  ASSERT_TRUE(session.client.is_valid());

  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  Bytes response = Header{
      .txid = kTxidNotKnown,
      .magic_number = kBadMagicNumber,
      .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload,
  };
  std::optional<fidl_clientsuite::EmptyResultClassification> call_result;
  session.client->CallTwoWayNoPayload().Then([&](auto result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    call_result = std::move(result.value());
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write(response));

  WAIT_UNTIL([&]() { return call_result.has_value(); });
  ASSERT_TRUE(call_result->fidl_error().has_value());
  EXPECT_EQ(call_result->fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);

  ASSERT_OK(server_end().wait_for_signal(ZX_CHANNEL_PEER_CLOSED));

  auto close_result = WaitFor(session.client->Close());
  ASSERT_TRUE(close_result.is_ok()) << close_result.error_value();
}

// An async client must close the channel immediately upon receiving a response with an unexpected
// txid (verified while the persistent session is still open).
CLIENT_TEST(116, AsyncClientClosesChannelOnUnexpectedTxid) {
  if (IsSync()) {
    GTEST_SKIP() << "Async channel teardown check";
  }

  auto session = CreateClosedSession(/*with_reporter=*/false);
  ASSERT_TRUE(session.client.is_valid());

  zx_txid_t right_txid = 0;
  constexpr zx_txid_t kWrongTxid = 123;
  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  Bytes response = Header{.txid = kWrongTxid, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  std::optional<fidl_clientsuite::EmptyResultClassification> call_result;
  session.client->CallTwoWayNoPayload().Then([&](auto result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    call_result = std::move(result.value());
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &right_txid));
  ASSERT_NE(right_txid, 0u);
  ASSERT_NE(right_txid, kWrongTxid);
  ASSERT_OK(server_end().write(response));

  WAIT_UNTIL([&]() { return call_result.has_value(); });
  ASSERT_TRUE(call_result->fidl_error().has_value());
  EXPECT_EQ(call_result->fidl_error().value(), fidl_clientsuite::FidlErrorKind::kUnexpectedMessage);

  ASSERT_OK(server_end().wait_for_signal(ZX_CHANNEL_PEER_CLOSED));

  auto close_result = WaitFor(session.client->Close());
  ASSERT_TRUE(close_result.is_ok()) << close_result.error_value();
}

// An async client must close the channel immediately upon receiving a response with the wrong
// ordinal (verified while the persistent session is still open).
CLIENT_TEST(117, AsyncClientClosesChannelOnWrongOrdinal) {
  if (IsSync()) {
    GTEST_SKIP() << "Async channel teardown check";
  }

  auto session = CreateClosedSession(/*with_reporter=*/false);
  ASSERT_TRUE(session.client.is_valid());

  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  Bytes response = Header{.txid = kTxidNotKnown, .ordinal = kOrdinalFakeUnknownMethod};
  std::optional<fidl_clientsuite::EmptyResultClassification> call_result;
  session.client->CallTwoWayNoPayload().Then([&](auto result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    call_result = std::move(result.value());
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write(response));

  WAIT_UNTIL([&]() { return call_result.has_value(); });
  ASSERT_TRUE(call_result->fidl_error().has_value());
  EXPECT_EQ(call_result->fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);

  ASSERT_OK(server_end().wait_for_signal(ZX_CHANNEL_PEER_CLOSED));

  auto close_result = WaitFor(session.client->Close());
  ASSERT_TRUE(close_result.is_ok()) << close_result.error_value();
}

// An async client must close the channel immediately upon receiving an unknown strict event
// (verified while the persistent session is still open).
CLIENT_TEST(118, AsyncClientClosesChannelOnUnknownStrictEvent) {
  if (IsSync()) {
    GTEST_SKIP() << "Async channel teardown check";
  }

  auto session = CreateOpenSession(/*with_reporter=*/true);
  ASSERT_TRUE(session.client.is_valid());
  ASSERT_NE(session.reporter, nullptr);

  Bytes event = Header{.txid = kOneWayTxid, .ordinal = kOrdinalFakeUnknownMethod};
  ASSERT_OK(server_end().write(event));

  WAIT_UNTIL([&]() { return session.reporter->NumReceivedEvents() == 1u; });
  auto reporter_event = session.reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  EXPECT_EQ(reporter_event.fidl_error().value(),
            fidl_clientsuite::FidlErrorKind::kUnexpectedMessage);

  ASSERT_OK(server_end().wait_for_signal(ZX_CHANNEL_PEER_CLOSED));

  auto close_result = WaitFor(session.client->Close());
  ASSERT_TRUE(close_result.is_ok()) << close_result.error_value();
}

// An async client must close the channel immediately upon receiving a response with malformed
// payload encoding (verified while the persistent session is still open).
CLIENT_TEST(119, AsyncClientClosesChannelOnBadPayloadEncoding) {
  if (IsSync()) {
    GTEST_SKIP() << "Async channel teardown check";
  }

  auto session = CreateClosedSession(/*with_reporter=*/false);
  ASSERT_TRUE(session.client.is_valid());

  Header header = {.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayStructPayload};
  Bytes expected_request = header;
  // Non-zero trailing padding bytes (20..23) in NonEmptyPayload (struct { int32; }).
  Bytes bad_response = {header, int32(42), repeat(0xff).times(4)};
  std::optional<fidl_clientsuite::NonEmptyResultClassification> call_result;
  session.client->CallTwoWayStructPayload().Then([&](auto result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    call_result = std::move(result.value());
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &bad_response.txid()));
  ASSERT_NE(bad_response.txid(), 0u);
  ASSERT_OK(server_end().write(bad_response));

  WAIT_UNTIL([&]() { return call_result.has_value(); });
  ASSERT_TRUE(call_result->fidl_error().has_value());
  EXPECT_EQ(call_result->fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);

  ASSERT_OK(server_end().wait_for_signal(ZX_CHANNEL_PEER_CLOSED));

  auto close_result = WaitFor(session.client->Close());
  ASSERT_TRUE(close_result.is_ok()) << close_result.error_value();
}

// Closing/unbinding an async client while a two-way call is still in-flight must close the target
// channel cleanly without hanging or crashing the runner.
CLIENT_TEST(120, CloseSessionWhileTwoWayInFlight) {
  if (IsSync()) {
    GTEST_SKIP() << "Sync bindings cannot close a session while a two-way call is blocked";
  }

  auto session = CreateClosedSession(/*with_reporter=*/false);
  ASSERT_TRUE(session.client.is_valid());

  session.client->CallTwoWayNoPayload().Then([](auto result) {
    // Call may complete with an error or be canceled when the session closes.
  });

  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  zx_txid_t txid = 0;
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &txid));
  ASSERT_NE(txid, 0u);

  // Close the session without replying to the in-flight two-way request.
  auto close_result = WaitFor(session.client->Close());
  ASSERT_TRUE(close_result.is_ok()) << close_result.error_value();

  ASSERT_OK(server_end().wait_for_signal(ZX_CHANNEL_PEER_CLOSED));
}

// Multiple events staged back-to-back ahead of a two-way reply must all be queued and delivered
// in FIFO order alongside the two-way call completing successfully.
CLIENT_TEST(155, MultipleEventsInterleavedDuringTwoWayCall) {
  if (IsSync()) {
    GTEST_SKIP() << "Sync bindings do not dispatch events concurrently with two-way calls";
  }

  auto session = CreateClosedSession(/*with_reporter=*/true);
  ASSERT_TRUE(session.client.is_valid());
  ASSERT_NE(session.reporter, nullptr);

  std::optional<fidl_clientsuite::EmptyResultClassification> call_result;
  session.client->CallTwoWayNoPayload().Then([&](auto result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    call_result = std::move(result.value());
  });

  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  Bytes reply = expected_request;
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &reply.txid()));
  ASSERT_NE(reply.txid(), 0u);

  // Stage 3 events and the two-way reply back-to-back without waiting between writes.
  for (int32_t v = 1; v <= 3; v++) {
    fidl_clientsuite::NonEmptyPayload payload = {{.some_field = v}};
    Bytes event = {
        Header{.txid = kOneWayTxid, .ordinal = kOrdinal_ClosedTarget_OnEventStructPayload},
        encode(payload),
    };
    ASSERT_OK(server_end().write(event));
  }
  ASSERT_OK(server_end().write(reply));

  WAIT_UNTIL(
      [&]() { return call_result.has_value() && session.reporter->NumReceivedEvents() == 3u; });
  ASSERT_TRUE(call_result->success().has_value());
  ASSERT_EQ(session.reporter->NumReceivedEvents(), 3u);
  for (int32_t v = 1; v <= 3; v++) {
    auto reporter_event = session.reporter->TakeNextEvent();
    ASSERT_TRUE(reporter_event.on_event_struct_payload().has_value());
    EXPECT_EQ(reporter_event.on_event_struct_payload()->some_field(), v);
  }

  auto close_result = WaitFor(session.client->Close());
  ASSERT_TRUE(close_result.is_ok()) << close_result.error_value();
}

// An owning async client must close the channel immediately upon a transport write failure
// (verified while the persistent session is still open).
CLIENT_TEST(156, AsyncClientClosesChannelOnWriteFailure) {
  if (IsSync()) {
    GTEST_SKIP() << "Async channel teardown check";
  }

  auto session = CreateClosedSession(/*with_reporter=*/false);
  ASSERT_TRUE(session.client.is_valid());

  auto call_result = WaitFor(session.client->CallSendNByteVector({{.n = 65537}}));
  ASSERT_TRUE(call_result.is_ok()) << call_result.error_value();
  ASSERT_TRUE(call_result->fidl_error().has_value());
  EXPECT_EQ(call_result->fidl_error().value(), fidl_clientsuite::FidlErrorKind::kOtherError);

  ASSERT_OK(server_end().wait_for_signal(ZX_CHANNEL_PEER_CLOSED));

  auto close_result = WaitFor(session.client->Close());
  ASSERT_TRUE(close_result.is_ok()) << close_result.error_value();
}

}  // namespace
}  // namespace client_suite
