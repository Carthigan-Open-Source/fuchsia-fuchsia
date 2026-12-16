// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.serversuite/cpp/common_types.h>
#include <lib/zx/channel.h>
#include <zircon/errors.h>

#include "src/lib/testing/predicates/status.h"
#include "src/tests/fidl/dynsuite/channel_util/bytes.h"
#include "src/tests/fidl/dynsuite/channel_util/channel.h"
#include "src/tests/fidl/dynsuite/server_suite/harness/harness.h"
#include "src/tests/fidl/dynsuite/server_suite/harness/ordinals.h"

namespace server_suite {
namespace {

using namespace ::channel_util;

// The server should handle multiple sequential two-way calls on the same channel.
CLOSED_SERVER_TEST(178, MultipleSequentialTwoWayCalls) {
  for (uint32_t i = 0; i < 3; ++i) {
    Bytes bytes = {
        Header{.txid = kTwoWayTxid + i, .ordinal = kOrdinal_ClosedTarget_TwoWayStructPayload},
        {int8(static_cast<int8_t>(i + 1)), padding(7)},
    };
    ASSERT_OK(client_end().write(bytes));
    ASSERT_OK(client_end().read_and_check(bytes));
  }
}

// The server should handle multiple pipelined two-way calls written before
// reading any replies.
CLOSED_SERVER_TEST(179, PipelinedTwoWayCalls) {
  std::vector<Bytes> messages;
  for (uint32_t i = 0; i < 3; ++i) {
    messages.push_back(Bytes{
        Header{.txid = kTwoWayTxid + i, .ordinal = kOrdinal_ClosedTarget_TwoWayStructPayload},
        {int8(static_cast<int8_t>(i + 1)), padding(7)},
    });
    ASSERT_OK(client_end().write(messages.back()));
  }
  for (const auto& expected : messages) {
    ASSERT_OK(client_end().read_and_check(expected));
  }
}

// An open server should remain healthy and continue serving known methods
// after handling an unknown flexible one-way method.
OPEN_SERVER_TEST(180, ServerHealthyAfterUnknownFlexibleOneWay) {
  Bytes unknown_request = Header{
      .txid = 0,
      .dynamic_flags = kDynamicFlagsFlexible,
      .ordinal = kOrdinalFakeUnknownMethod,
  };
  ASSERT_OK(client_end().write(unknown_request));
  ASSERT_RUNNER_EVENT(RunnerEvent::kOnReceivedUnknownMethod);
  auto info = std::get<fidl_serversuite::UnknownMethodInfo>(runner_event_payload());
  ASSERT_EQ(info.ordinal(), kOrdinalFakeUnknownMethod);
  ASSERT_EQ(info.unknown_method_type(), fidl_serversuite::UnknownMethodType::kOneWay);

  Bytes known_request = Header{
      .txid = kTwoWayTxid,
      .ordinal = kOrdinal_OpenTarget_StrictTwoWay,
  };
  ASSERT_OK(client_end().write(known_request));
  ASSERT_OK(client_end().read_and_check(known_request));
}

// An open server should remain healthy and continue serving known methods
// after handling an unknown flexible two-way method.
OPEN_SERVER_TEST(181, ServerHealthyAfterUnknownFlexibleTwoWay) {
  Header unknown_header = {
      .txid = kTwoWayTxid,
      .dynamic_flags = kDynamicFlagsFlexible,
      .ordinal = kOrdinalFakeUnknownMethod,
  };
  Bytes unknown_response = {
      unknown_header,
      union_ordinal(kResultUnionFrameworkError),
      inline_envelope(framework_err_unknown_method()),
  };
  ASSERT_OK(client_end().write(Bytes(unknown_header)));
  ASSERT_OK(client_end().read_and_check(unknown_response));
  ASSERT_RUNNER_EVENT(RunnerEvent::kOnReceivedUnknownMethod);
  auto info = std::get<fidl_serversuite::UnknownMethodInfo>(runner_event_payload());
  ASSERT_EQ(info.ordinal(), kOrdinalFakeUnknownMethod);
  ASSERT_EQ(info.unknown_method_type(), fidl_serversuite::UnknownMethodType::kTwoWay);

  Bytes known_request = Header{
      .txid = kTwoWayTxid + 1,
      .ordinal = kOrdinal_OpenTarget_StrictTwoWay,
  };
  ASSERT_OK(client_end().write(known_request));
  ASSERT_OK(client_end().read_and_check(known_request));
}

// The server should support concurrent deferred two-way calls replied to out of
// order, preserving each call's txid and payload.
CLOSED_SERVER_TEST(182, ConcurrentDeferredTwoWayOutOfOrderReplies) {
  const zx_txid_t txid_a = kTwoWayTxid;
  const zx_txid_t txid_b = kTwoWayTxid + 1;
  Bytes req_1 = {
      Header{.txid = txid_a, .ordinal = kOrdinal_ClosedTarget_DeferredTwoWay},
      {uint32(1), padding(4)},
  };
  Bytes req_2 = {
      Header{.txid = txid_b, .ordinal = kOrdinal_ClosedTarget_DeferredTwoWay},
      {uint32(2), padding(4)},
  };

  ASSERT_OK(client_end().write(req_1));
  ASSERT_RUNNER_EVENT(RunnerEvent::kOnReceivedDeferredTwoWay);
  ASSERT_EQ(std::get<uint32_t>(runner_event_payload()), 1u);

  ASSERT_OK(client_end().write(req_2));
  ASSERT_RUNNER_EVENT(RunnerEvent::kOnReceivedDeferredTwoWay);
  ASSERT_EQ(std::get<uint32_t>(runner_event_payload()), 2u);

  // Complete call 2 before call 1.
  ASSERT_RESULT_OK(runner()->CompleteDeferredTwoWay({2}));
  ASSERT_OK(client_end().read_and_check(req_2));

  ASSERT_RESULT_OK(runner()->CompleteDeferredTwoWay({1}));
  ASSERT_OK(client_end().read_and_check(req_1));
}

// The server should be able to send an event while a deferred two-way call is
// in flight, then complete the deferred call cleanly.
CLOSED_SERVER_TEST(183, InterleavedEventDuringDeferredTwoWay) {
  Bytes req = {
      Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_DeferredTwoWay},
      {uint32(1), padding(4)},
  };
  ASSERT_OK(client_end().write(req));
  ASSERT_RUNNER_EVENT(RunnerEvent::kOnReceivedDeferredTwoWay);
  ASSERT_EQ(std::get<uint32_t>(runner_event_payload()), 1u);

  Bytes expected_event = Header{.txid = 0, .ordinal = kOrdinal_ClosedTarget_OnEventNoPayload};
  ASSERT_RESULT_OK(runner()->SendClosedTargetNoPayloadEvent());
  ASSERT_OK(client_end().read_and_check(expected_event));

  ASSERT_RESULT_OK(runner()->CompleteDeferredTwoWay({1}));
  ASSERT_OK(client_end().read_and_check(req));
}

// Shutting down with an epitaph while a deferred two-way call is in flight
// should write the epitaph, close the channel, and tear down cleanly.
CLOSED_SERVER_TEST(184, ShutdownWithEpitaphWhileTwoWayInFlight) {
  Bytes req = {
      Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_DeferredTwoWay},
      {uint32(1), padding(4)},
  };
  ASSERT_OK(client_end().write(req));
  ASSERT_RUNNER_EVENT(RunnerEvent::kOnReceivedDeferredTwoWay);
  ASSERT_EQ(std::get<uint32_t>(runner_event_payload()), 1u);

  ASSERT_RESULT_OK(runner()->ShutdownWithEpitaph({ZX_ERR_BAD_STATE}));
  ASSERT_OK(client_end().read_and_check(epitaph_message(ZX_ERR_BAD_STATE)));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kVoluntaryShutdown);
}

// Closing the server without an epitaph while a deferred two-way call is in
// flight should close the channel without writing a reply or epitaph.
CLOSED_SERVER_TEST(185, CloseWithoutEpitaphWhileTwoWayInFlight) {
  Bytes req = {
      Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_DeferredTwoWay},
      {uint32(1), padding(4)},
  };
  ASSERT_OK(client_end().write(req));
  ASSERT_RUNNER_EVENT(RunnerEvent::kOnReceivedDeferredTwoWay);
  ASSERT_EQ(std::get<uint32_t>(runner_event_payload()), 1u);

  ASSERT_RESULT_OK(runner()->CloseWithoutEpitaph());
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kVoluntaryShutdown);
}

// Closing the client channel while a deferred two-way call is in flight should
// cause the server to tear down cleanly with PEER_CLOSED without crashing.
CLOSED_SERVER_TEST(186, PeerClosedWhileTwoWayInFlight) {
  Bytes req = {
      Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_DeferredTwoWay},
      {uint32(1), padding(4)},
  };
  ASSERT_OK(client_end().write(req));
  ASSERT_RUNNER_EVENT(RunnerEvent::kOnReceivedDeferredTwoWay);
  ASSERT_EQ(std::get<uint32_t>(runner_event_payload()), 1u);

  client_end().reset();
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kPeerClosed);
}

// Dropping an async two-way completer/responder without replying should tear
// down the server channel so the client does not hang indefinitely.
CLOSED_SERVER_TEST(187, DropCompleterWithoutReplying) {
  Bytes req = {
      Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_DeferredTwoWay},
      {uint32(1), padding(4)},
  };
  ASSERT_OK(client_end().write(req));
  ASSERT_RUNNER_EVENT(RunnerEvent::kOnReceivedDeferredTwoWay);
  ASSERT_EQ(std::get<uint32_t>(runner_event_payload()), 1u);

  ASSERT_RESULT_OK(runner()->DropDeferredTwoWay({1}));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kVoluntaryShutdown);
}

// The server should support protocol pipelining: a client can queue requests on
// a child channel before sending its server_end in OpenChild.
CLOSED_SERVER_TEST(188, ProtocolPipelining) {
  zx::channel child_client, child_server;
  ASSERT_OK(zx::channel::create(0, &child_client, &child_server));
  Channel child_channel(std::move(child_client));

  Bytes echo_msg = {
      Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ChildTarget_Echo},
      {int32(42), padding(4)},
  };
  ASSERT_OK(child_channel.write(echo_msg));

  Message open_child_request = {
      Bytes{
          Header{.txid = 0, .ordinal = kOrdinal_ClosedTarget_OpenChild},
          {handle_present(), padding(4)},
      },
      Handles{{.handle = child_server.release(), .type = ZX_OBJ_TYPE_CHANNEL}},
  };
  ASSERT_OK(client_end().write(open_child_request));
  ASSERT_OK(child_channel.read_and_check(echo_msg));
}

}  // namespace
}  // namespace server_suite
