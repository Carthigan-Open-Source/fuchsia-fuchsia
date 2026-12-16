// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.clientsuite/cpp/common_types.h>
#include <fidl/fidl.clientsuite/cpp/natural_types.h>
#include <lib/zx/eventpair.h>
#include <zircon/types.h>

#include "src/tests/fidl/dynsuite/channel_util/bytes.h"
#include "src/tests/fidl/dynsuite/channel_util/channel.h"
#include "src/tests/fidl/dynsuite/client_suite/harness/harness.h"
#include "src/tests/fidl/dynsuite/client_suite/harness/ordinals.h"

namespace client_suite {
namespace {

using namespace ::channel_util;

// The client should tear down when it receives an event with an invalid magic number.
CLIENT_TEST(60, ReceiveEventBadMagicNumber) {
  Bytes event = Header{
      .txid = 0,
      .magic_number = kBadMagicNumber,
      .ordinal = kOrdinal_ClosedTarget_OnEventNoPayload,
  };
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(event));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  ASSERT_EQ(reporter_event.fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);

  // TODO(https://fxbug.dev/42159083, https://fxbug.dev/42153903): Clients should close the channel
  // when an error occurs, but many of them don't actually.
  // ASSERT_TRUE(server_end().is_signal_present(ZX_CHANNEL_PEER_CLOSED));
}

// The client should tear down when it receives an event with nonzero txid.
CLIENT_TEST(61, ReceiveEventUnexpectedTxid) {
  Bytes event = Header{.txid = 123, .ordinal = kOrdinal_ClosedTarget_OnEventNoPayload};
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(event));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  ASSERT_EQ(reporter_event.fidl_error().value(),
            fidl_clientsuite::FidlErrorKind::kUnexpectedMessage);

  // TODO(https://fxbug.dev/42159083, https://fxbug.dev/42153903): Clients should close the channel
  // when an error occurs, but many of them don't actually.
  // ASSERT_TRUE(server_end().is_signal_present(ZX_CHANNEL_PEER_CLOSED));
}

// The client should tear down when it receives an event with an unknown ordinal.
CLIENT_TEST(62, ReceiveEventUnknownOrdinal) {
  Bytes event = Header{.txid = 0, .ordinal = kOrdinalFakeUnknownMethod};
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(event));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  ASSERT_EQ(reporter_event.fidl_error().value(),
            fidl_clientsuite::FidlErrorKind::kUnexpectedMessage);

  // TODO(https://fxbug.dev/42159083, https://fxbug.dev/42153903): Clients should close the channel
  // when an error occurs, but many of them don't actually.
  // ASSERT_TRUE(server_end().is_signal_present(ZX_CHANNEL_PEER_CLOSED));
}

// The client should tear down when it receives a response with an invalid magic number.
CLIENT_TEST(63, ReceiveResponseBadMagicNumber) {
  Bytes expected_request = Header{
      .txid = kTxidNotKnown,
      .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload,
  };
  Bytes response = Header{
      .txid = kTxidNotKnown,
      .magic_number = kBadMagicNumber,
      .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload,
  };
  runner()->CallTwoWayNoPayload({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().fidl_error().has_value());
    EXPECT_EQ(result.value().fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();

  // TODO(https://fxbug.dev/42159083, https://fxbug.dev/42153903): Clients should close the channel
  // when an error occurs, but many of them don't actually.
  // ASSERT_TRUE(server_end().is_signal_present(ZX_CHANNEL_PEER_CLOSED));
}

// The client should tear down when it receives a response with an unexpected txid.
CLIENT_TEST(64, ReceiveResponseUnexpectedTxid) {
  if (WaitFor(runner()->GetBindingsProperties()).value().io_style() ==
      fidl_clientsuite::IoStyle::kSync) {
    GTEST_SKIP() << "Skipping because sync bindings use zx_channel_call, so the thread would "
                    "remain blocked if we respond with a different txid";
  }

  // Note: The client won't choose wrong_txid (i.e. the test isn't flaky)
  // because async binding use incrementing txids from 1, and sync bindings use
  // zx_channel_call which uses a txid with the high bit set.
  zx_txid_t right_txid;
  zx_txid_t wrong_txid = 123;

  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  Bytes response = Header{.txid = wrong_txid, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  runner()->CallTwoWayNoPayload({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().fidl_error().has_value());
    EXPECT_EQ(result.value().fidl_error().value(),
              fidl_clientsuite::FidlErrorKind::kUnexpectedMessage);
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &right_txid));
  ASSERT_NE(right_txid, 0u);
  ASSERT_NE(right_txid, wrong_txid);
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();

  // TODO(https://fxbug.dev/42159083, https://fxbug.dev/42153903): Clients should close the channel
  // when an error occurs, but many of them don't actually.
  // ASSERT_TRUE(server_end().is_signal_present(ZX_CHANNEL_PEER_CLOSED));
}

// The client should tear down when it receives a response with an ordinal
// that is known but different from the request ordinal.
CLIENT_TEST(65, ReceiveResponseWrongOrdinalKnown) {
  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  Bytes response =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayStructPayload};
  runner()->CallTwoWayNoPayload({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().fidl_error().has_value());
    EXPECT_EQ(result.value().fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();

  // TODO(https://fxbug.dev/42159083, https://fxbug.dev/42153903): Clients should close the channel
  // when an error occurs, but many of them don't actually.
  // ASSERT_TRUE(server_end().is_signal_present(ZX_CHANNEL_PEER_CLOSED));
}

// The client should tear down when it receives a response with an unknown ordinal.
CLIENT_TEST(67, ReceiveResponseWrongOrdinalUnknown) {
  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  Bytes response = Header{.txid = kTxidNotKnown, .ordinal = kOrdinalFakeUnknownMethod};
  runner()->CallTwoWayNoPayload({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().fidl_error().has_value());
    EXPECT_EQ(result.value().fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();

  // TODO(https://fxbug.dev/42159083, https://fxbug.dev/42153903): Clients should close the channel
  // when an error occurs, but many of them don't actually.
  // ASSERT_TRUE(server_end().is_signal_present(ZX_CHANNEL_PEER_CLOSED));
}

// The client should ignore unrecognized at-rest flags in responses (preserving the V2 flag).
CLIENT_TEST(121, ReceiveResponseIgnoresUnrecognizedAtRestFlags) {
  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  Bytes response = Header{
      .txid = kTxidNotKnown,
      .at_rest_flags = {0x02 | 0x04, 0x80},
      .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload,
  };
  runner()->CallTwoWayNoPayload({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().success().has_value());
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should ignore unrecognized dynamic flags in responses.
CLIENT_TEST(122, ReceiveResponseIgnoresUnrecognizedDynamicFlags) {
  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  Bytes response = Header{
      .txid = kTxidNotKnown,
      .dynamic_flags = 0x7f,
      .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload,
  };
  runner()->CallTwoWayNoPayload({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().success().has_value());
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should ignore unrecognized at-rest flags in events (preserving the V2 flag).
CLIENT_TEST(123, ReceiveEventIgnoresUnrecognizedAtRestFlags) {
  Bytes event = Header{
      .txid = kOneWayTxid,
      .at_rest_flags = {0x02 | 0x04, 0x80},
      .ordinal = kOrdinal_ClosedTarget_OnEventNoPayload,
  };
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(event));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.on_event_no_payload().has_value());
}

// The client should ignore unrecognized dynamic flags in events.
CLIENT_TEST(124, ReceiveEventIgnoresUnrecognizedDynamicFlags) {
  Bytes event = Header{
      .txid = kOneWayTxid,
      .dynamic_flags = 0x7f,
      .ordinal = kOrdinal_ClosedTarget_OnEventNoPayload,
  };
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write(event));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.on_event_no_payload().has_value());
}

// Replying to an in-flight two-way call with txid=0 and the method ordinal must fail as an
// unexpected message.
CLIENT_TEST(125, ReceiveResponseWithZeroTxid) {
  if (IsSync()) {
    GTEST_SKIP() << "Skipping because sync bindings use zx_channel_call, which ignores txid=0 "
                    "messages and would block indefinitely";
  }

  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  Bytes response = Header{.txid = 0, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  runner()->CallTwoWayNoPayload({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().fidl_error().has_value());
    EXPECT_EQ(result.value().fidl_error().value(),
              fidl_clientsuite::FidlErrorKind::kUnexpectedMessage);
  });
  zx_txid_t txid = 0;
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &txid));
  ASSERT_NE(txid, 0u);
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// A response truncated below the 16-byte transactional header size (8 bytes) must fail to decode.
CLIENT_TEST(126, ReceiveResponseTruncated) {
  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  runner()->CallTwoWayNoPayload({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().fidl_error().has_value());
    EXPECT_EQ(result.value().fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
  });
  zx_txid_t txid = 0;
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &txid));
  ASSERT_NE(txid, 0u);
  // First 4 bytes carry the matching txid so sync zx_channel_call also receives the truncated msg.
  Bytes truncated_response = {uint32(txid), uint32(0)};
  ASSERT_EQ(truncated_response.size(), 8u);
  ASSERT_OK(server_end().write_unaligned(truncated_response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// A response whose length is not a multiple of 8 bytes (17 bytes) must fail to decode.
CLIENT_TEST(127, ReceiveResponseNonAligned) {
  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  Bytes response = {
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload},
      uint8(0),
  };
  ASSERT_EQ(response.size(), 17u);
  runner()->CallTwoWayNoPayload({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().fidl_error().has_value());
    EXPECT_EQ(result.value().fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write_unaligned(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// A header-only response with extra trailing bytes must fail to decode.
CLIENT_TEST(128, ReceiveResponseNoPayloadExtraBytes) {
  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  Bytes response = {
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload},
      padding(8),
  };
  runner()->CallTwoWayNoPayload({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().fidl_error().has_value());
    EXPECT_EQ(result.value().fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
  });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// A header-only response carrying an unexpected handle must fail to decode and close the handle.
CLIENT_TEST(129, ReceiveResponseNoPayloadExtraHandle) {
  zx::eventpair ep1, ep2;
  ASSERT_OK(zx::eventpair::create(0, &ep1, &ep2));

  Bytes expected_request =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  Bytes response_bytes =
      Header{.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  runner()->CallTwoWayNoPayload({{.target = TakeClosedClient()}}).ThenExactlyOnce([&](auto result) {
    MarkCallbackRun();
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result.value().fidl_error().has_value());
    EXPECT_EQ(result.value().fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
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

// An event truncated below the 16-byte transactional header size (8 bytes) must fail to decode.
CLIENT_TEST(130, ReceiveEventTruncated) {
  Bytes truncated_event = {uint32(kOneWayTxid), uint32(0)};
  ASSERT_EQ(truncated_event.size(), 8u);
  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  ASSERT_OK(server_end().write_unaligned(truncated_event));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  EXPECT_EQ(reporter_event.fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
}

// A header-only event with extra trailing bytes must fail to decode.
CLIENT_TEST(131, ReceiveEventNoPayloadExtraBytes) {
  Bytes event = {
      Header{.txid = kOneWayTxid, .ordinal = kOrdinal_ClosedTarget_OnEventNoPayload},
      padding(8),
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

// A header-only event carrying an unexpected handle must fail to decode and close the handle.
CLIENT_TEST(132, ReceiveEventNoPayloadExtraHandle) {
  zx::eventpair ep1, ep2;
  ASSERT_OK(zx::eventpair::create(0, &ep1, &ep2));

  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  Message event = {
      Bytes{Header{.txid = kOneWayTxid, .ordinal = kOrdinal_ClosedTarget_OnEventNoPayload}},
      Handles{{.handle = ep1.release(), .type = ZX_OBJ_TYPE_EVENTPAIR}},
  };
  ASSERT_OK(server_end().write(event));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  EXPECT_EQ(reporter_event.fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
  ASSERT_OK(ep2.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::deadline_after(kWaitTimeout), nullptr));
}

}  // namespace
}  // namespace client_suite
