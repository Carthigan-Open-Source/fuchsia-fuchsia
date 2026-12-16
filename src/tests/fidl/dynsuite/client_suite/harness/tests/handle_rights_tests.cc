// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.clientsuite/cpp/common_types.h>
#include <fidl/fidl.clientsuite/cpp/natural_types.h>
#include <lib/zx/event.h>
#include <lib/zx/eventpair.h>
#include <lib/zx/port.h>
#include <zircon/rights.h>
#include <zircon/types.h>

#include <cstring>

#include "src/tests/fidl/dynsuite/channel_util/bytes.h"
#include "src/tests/fidl/dynsuite/channel_util/channel.h"
#include "src/tests/fidl/dynsuite/client_suite/harness/harness.h"
#include "src/tests/fidl/dynsuite/client_suite/harness/ordinals.h"

namespace client_suite {
namespace {

using namespace ::channel_util;

// The client should fail with a decoding error when the response is missing a handle.
CLIENT_TEST(85, ServerSendsTooFewHandles) {
  Header header = {.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_ReceiveSignalableEvent};
  Bytes expected_request = header;
  Bytes response = {header, handle_present(), padding(4)};
  runner()
      ->CallReceiveSignalableEvent({{.target = TakeClosedClient()}})
      .ThenExactlyOnce([&](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().fidl_error().has_value());
        EXPECT_EQ(result.value().fidl_error().value(),
                  fidl_clientsuite::FidlErrorKind::kDecodingError);
      });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response.txid()));
  ASSERT_NE(response.txid(), 0u);
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should fail with a decoding error and close all handles when the response has too many
// handles.
CLIENT_TEST(86, ServerSendsTooManyHandles) {
  zx::eventpair ep1a, ep1b, ep2a, ep2b;
  ASSERT_OK(zx::eventpair::create(0, &ep1a, &ep1b));
  ASSERT_OK(zx::eventpair::create(0, &ep2a, &ep2b));

  Header header = {.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_ReceivePlainHandle};
  Bytes expected_request = header;
  Bytes response_bytes = {header, handle_present(), padding(4)};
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
      Handles{
          {.handle = ep1a.release(), .type = ZX_OBJ_TYPE_EVENTPAIR},
          {.handle = ep2a.release(), .type = ZX_OBJ_TYPE_EVENTPAIR},
      },
  };
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
  ASSERT_OK(ep1b.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::deadline_after(kWaitTimeout), nullptr));
  ASSERT_OK(ep2b.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::deadline_after(kWaitTimeout), nullptr));
}

// The client should fail with a decoding error and close the handle when the response has the wrong
// handle type.
CLIENT_TEST(87, ServerSendsWrongHandleType) {
  zx::eventpair ep1, ep2;
  ASSERT_OK(zx::eventpair::create(0, &ep1, &ep2));

  Header header = {.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_ReceiveSignalableEvent};
  Bytes expected_request = header;
  Bytes response_bytes = {header, handle_present(), padding(4)};
  runner()
      ->CallReceiveSignalableEvent({{.target = TakeClosedClient()}})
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

// When the server sends a handle with more rights than declared, the client must attenuate rights
// to the declared set (ZX_RIGHT_SIGNAL).
CLIENT_TEST(88, ServerSendsTooManyRights) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));

  zx_info_handle_basic_t info;
  ASSERT_OK(event.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
  ASSERT_EQ(info.rights, ZX_DEFAULT_EVENT_RIGHTS);
  static_assert(ZX_DEFAULT_EVENT_RIGHTS & ZX_RIGHT_SIGNAL);
  static_assert(ZX_DEFAULT_EVENT_RIGHTS & ~ZX_RIGHT_SIGNAL);

  Header header = {.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_ReceiveSignalableEvent};
  Bytes expected_request = header;
  Bytes response_bytes = {header, handle_present(), padding(4)};
  runner()
      ->CallReceiveSignalableEvent({{.target = TakeClosedClient()}})
      .ThenExactlyOnce([&](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().success().has_value());
        EXPECT_EQ(result.value().success().value(), ZX_RIGHT_SIGNAL);
      });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response_bytes.txid()));
  ASSERT_NE(response_bytes.txid(), 0u);
  Message response = {
      response_bytes,
      Handles{{.handle = event.release(), .type = ZX_OBJ_TYPE_EVENT}},
  };
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should fail with a decoding error when the server sends a handle with too few rights.
CLIENT_TEST(89, ServerSendsTooFewRights) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));
  zx::event reduced_rights_event;
  ASSERT_OK(event.replace(ZX_RIGHT_TRANSFER, &reduced_rights_event));

  Header header = {.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_ReceiveSignalableEvent};
  Bytes expected_request = header;
  Bytes response_bytes = {header, handle_present(), padding(4)};
  runner()
      ->CallReceiveSignalableEvent({{.target = TakeClosedClient()}})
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
      Handles{{.handle = reduced_rights_event.release(), .type = ZX_OBJ_TYPE_EVENT}},
  };
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should accept any object type and preserve all rights for a plain zx.Handle.
CLIENT_TEST(90, ServerSendsObjectOverPlainHandle) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));

  Header header = {.txid = kTxidNotKnown, .ordinal = kOrdinal_ClosedTarget_ReceivePlainHandle};
  Bytes expected_request = header;
  Bytes response_bytes = {header, handle_present(), padding(4)};
  runner()
      ->CallReceivePlainHandle({{.target = TakeClosedClient()}})
      .ThenExactlyOnce([&](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().success().has_value());
        EXPECT_EQ(result.value().success().value(), ZX_DEFAULT_EVENT_RIGHTS);
      });
  ASSERT_OK(server_end().read_and_check_unknown_txid(expected_request, &response_bytes.txid()));
  ASSERT_NE(response_bytes.txid(), 0u);
  Message response = {
      response_bytes,
      Handles{{.handle = event.release(), .type = ZX_OBJ_TYPE_EVENT}},
  };
  ASSERT_OK(server_end().write(response));
  WAIT_UNTIL_CALLBACK_RUN();
}

// The client should fail when attempting to send a handle of the wrong object type.
CLIENT_TEST(91, ClientSendsWrongHandleType) {
  zx::port port;
  ASSERT_OK(zx::port::create(0, &port));

  runner()
      ->CallSendTransferableSignalableEvent(
          {{.target = TakeClosedClient(), .handle = zx::handle(port.release())}})
      .ThenExactlyOnce([&](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().fidl_error().has_value());
        EXPECT_EQ(result.value().fidl_error().value(),
                  fidl_clientsuite::FidlErrorKind::kOtherError);
      });
  WAIT_UNTIL_CALLBACK_RUN();
}

// When the client sends a handle with more rights than declared, the outgoing rights must be
// attenuated to TRANSFER | SIGNAL on the same kernel object (same KOID).
CLIENT_TEST(92, ClientSendsTooManyRights) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));

  zx_info_handle_basic_t info;
  ASSERT_OK(event.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
  ASSERT_EQ(info.rights, ZX_DEFAULT_EVENT_RIGHTS);
  static_assert((ZX_DEFAULT_EVENT_RIGHTS & (ZX_RIGHT_TRANSFER | ZX_RIGHT_SIGNAL)) ==
                (ZX_RIGHT_TRANSFER | ZX_RIGHT_SIGNAL));
  static_assert(ZX_DEFAULT_EVENT_RIGHTS & ~(ZX_RIGHT_TRANSFER | ZX_RIGHT_SIGNAL));

  Header header = {.txid = kTxidNotKnown,
                   .ordinal = kOrdinal_ClosedTarget_SendTransferableSignalableEvent};
  ExpectedMessage expected_request = {
      Bytes{header, handle_present(), padding(4)},
      ExpectedHandles{{
          .koid = info.koid,
          .type = ZX_OBJ_TYPE_EVENT,
          .rights = ZX_RIGHT_TRANSFER | ZX_RIGHT_SIGNAL,
      }},
  };
  Bytes response = header;

  runner()
      ->CallSendTransferableSignalableEvent(
          {{.target = TakeClosedClient(), .handle = zx::handle(event.release())}})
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

// The client should fail when attempting to send a handle with too few rights.
CLIENT_TEST(93, ClientSendsTooFewRights) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));
  zx::event reduced_rights_event;
  ASSERT_OK(event.replace(ZX_RIGHT_TRANSFER, &reduced_rights_event));

  runner()
      ->CallSendTransferableSignalableEvent(
          {{.target = TakeClosedClient(), .handle = zx::handle(reduced_rights_event.release())}})
      .ThenExactlyOnce([&](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().fidl_error().has_value());
        EXPECT_EQ(result.value().fidl_error().value(),
                  fidl_clientsuite::FidlErrorKind::kOtherError);
      });
  WAIT_UNTIL_CALLBACK_RUN();
}

// When an event carries a handle with more rights than declared, the client must attenuate rights
// to ZX_RIGHT_SIGNAL.
CLIENT_TEST(94, EventHandleRightsAttenuated) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));

  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  Message event_msg = {
      Bytes{
          Header{.txid = kOneWayTxid, .ordinal = kOrdinal_ClosedTarget_OnEventSignalableEvent},
          handle_present(),
          padding(4),
      },
      Handles{{.handle = event.release(), .type = ZX_OBJ_TYPE_EVENT}},
  };
  ASSERT_OK(server_end().write(event_msg));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.on_event_signalable_event().has_value());
  EXPECT_EQ(reporter_event.on_event_signalable_event().value(), ZX_RIGHT_SIGNAL);
}

// The client should reject an event carrying the wrong handle type and close the handle.
CLIENT_TEST(95, EventWrongHandleType) {
  zx::eventpair ep1, ep2;
  ASSERT_OK(zx::eventpair::create(0, &ep1, &ep2));

  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  Message event_msg = {
      Bytes{
          Header{.txid = kOneWayTxid, .ordinal = kOrdinal_ClosedTarget_OnEventSignalableEvent},
          handle_present(),
          padding(4),
      },
      Handles{{.handle = ep1.release(), .type = ZX_OBJ_TYPE_EVENTPAIR}},
  };
  ASSERT_OK(server_end().write(event_msg));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  EXPECT_EQ(reporter_event.fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
  ASSERT_OK(ep2.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::deadline_after(kWaitTimeout), nullptr));
}

// The client should reject an event carrying a handle with too few rights.
CLIENT_TEST(96, EventTooFewRights) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));
  zx::event reduced_rights_event;
  ASSERT_OK(event.replace(ZX_RIGHT_TRANSFER, &reduced_rights_event));

  auto reporter = ReceiveClosedEvents();
  ASSERT_NE(reporter, nullptr);
  Message event_msg = {
      Bytes{
          Header{.txid = kOneWayTxid, .ordinal = kOrdinal_ClosedTarget_OnEventSignalableEvent},
          handle_present(),
          padding(4),
      },
      Handles{{.handle = reduced_rights_event.release(), .type = ZX_OBJ_TYPE_EVENT}},
  };
  ASSERT_OK(server_end().write(event_msg));
  WAIT_UNTIL([reporter]() { return reporter->NumReceivedEvents(); });
  ASSERT_EQ(reporter->NumReceivedEvents(), 1u);
  auto reporter_event = reporter->TakeNextEvent();
  ASSERT_TRUE(reporter_event.fidl_error().has_value());
  EXPECT_EQ(reporter_event.fidl_error().value(), fidl_clientsuite::FidlErrorKind::kDecodingError);
}

// The client should support protocol pipelining: sending a ChildTarget server_end via OpenChild
// and immediately calling Echo(42) on the client_end before the server reads OpenChild.
CLIENT_TEST(97, ProtocolPipelining) {
  constexpr int32_t kEchoValue = 42;
  fidl_clientsuite::NonEmptyPayload expected_payload = {{.some_field = kEchoValue}};
  runner()
      ->CallPipelinedChild({{.target = TakeClosedClient(), .v = kEchoValue}})
      .ThenExactlyOnce([this, expected_payload](auto result) {
        MarkCallbackRun();
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        ASSERT_TRUE(result.value().success().has_value());
        EXPECT_EQ(result.value().success().value(), expected_payload);
      });

  // Read OpenChild from parent channel and extract the ChildTarget server_end handle.
  auto open_msg = server_end().read_raw();
  ASSERT_OK(open_msg.status_value());
  Bytes expected_open_bytes = {
      Header{.txid = kOneWayTxid, .ordinal = kOrdinal_ClosedTarget_OpenChild},
      handle_present(),
      padding(4),
  };
  ASSERT_EQ(open_msg->bytes.size(), expected_open_bytes.size());
  ASSERT_EQ(memcmp(open_msg->bytes.data(), expected_open_bytes.data(), expected_open_bytes.size()),
            0);
  ASSERT_EQ(open_msg->handles.size(), 1u);
  ASSERT_EQ(open_msg->handles[0].type, ZX_OBJ_TYPE_CHANNEL);
  ASSERT_EQ(open_msg->handles[0].rights, ZX_DEFAULT_CHANNEL_RIGHTS);

  Channel child_server(zx::channel(open_msg->take_handle(0).release()));

  Header echo_header = {.txid = kTxidNotKnown, .ordinal = kOrdinal_ChildTarget_Echo};
  Bytes expected_echo_req = {echo_header, int32(kEchoValue), padding(4)};
  Bytes echo_reply = {echo_header, int32(kEchoValue), padding(4)};
  ASSERT_OK(child_server.read_and_check_unknown_txid(expected_echo_req, &echo_reply.txid()));
  ASSERT_NE(echo_reply.txid(), 0u);
  ASSERT_OK(child_server.write(echo_reply));

  WAIT_UNTIL_CALLBACK_RUN();
}

}  // namespace
}  // namespace client_suite
