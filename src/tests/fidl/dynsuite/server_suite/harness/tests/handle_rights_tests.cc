// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.serversuite/cpp/common_types.h>
#include <lib/zx/event.h>
#include <lib/zx/eventpair.h>
#include <lib/zx/port.h>

#include "src/lib/testing/predicates/status.h"
#include "src/tests/fidl/dynsuite/channel_util/channel.h"
#include "src/tests/fidl/dynsuite/server_suite/harness/harness.h"
#include "src/tests/fidl/dynsuite/server_suite/harness/ordinals.h"

namespace server_suite {
namespace {

using namespace ::channel_util;

// The server should tear down when the request is missing a handle.
CLOSED_SERVER_TEST(16, ClientSendsTooFewHandles) {
  Bytes request = {
      Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_GetSignalableEventRights},
      {handle_present(), padding(4)},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kDecodeFailure);
}

// The server should tear down when it receives the wrong handle type.
CLOSED_SERVER_TEST(17, ClientSendsWrongHandleType) {
  zx::port port;
  ASSERT_OK(zx::port::create(0, &port));

  Message request = {
      Bytes{
          Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_GetSignalableEventRights},
          {handle_present(), padding(4)},
      },
      Handles{
          {.handle = port.release(), .type = ZX_OBJ_TYPE_PORT},
      },
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kDecodeFailure);
}

// When a handle with too many rights is sent, the rights should be reduced.
CLOSED_SERVER_TEST(18, ClientSendsTooManyRights) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));

  // Validate that more rights than just ZX_RIGHT_SIGNAL are present.
  zx_info_handle_basic_t info;
  ASSERT_OK(event.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof info, nullptr, nullptr));
  ASSERT_EQ(info.rights, ZX_DEFAULT_EVENT_RIGHTS);
  static_assert(ZX_DEFAULT_EVENT_RIGHTS & ZX_RIGHT_SIGNAL);
  static_assert(ZX_DEFAULT_EVENT_RIGHTS & ~ZX_RIGHT_SIGNAL);

  Header header = {.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_GetSignalableEventRights};
  Message request = {
      Bytes{header, handle_present(), padding(4)},
      Handles{{.handle = event.release(), .type = ZX_OBJ_TYPE_EVENT}},
  };
  ExpectedMessage expected_response = {
      Bytes{header, uint32(ZX_RIGHT_SIGNAL), padding(4)},
      ExpectedHandles{},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_OK(client_end().read_and_check(expected_response));
}

// The server should tear down when it receives a handle with too few rights.
CLOSED_SERVER_TEST(19, ClientSendsTooFewRights) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));
  zx::event reduced_rights_event;
  ASSERT_OK(event.replace(ZX_RIGHT_TRANSFER, &reduced_rights_event));

  Message request = {
      Bytes{
          Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_GetSignalableEventRights},
          {handle_present(), padding(4)},
      },
      Handles{
          {.handle = reduced_rights_event.release(), .type = ZX_OBJ_TYPE_EVENT},
      },
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kDecodeFailure);
}

// The server should handle ZX_OBJ_TYPE_NONE and ZX_RIGHT_SAME_RIGHTS correctly.
// ZX_OBJ_TYPE_NONE means "any object type is allowed".
// ZX_RIGHT_SAME_RIGHTS means "any rights are allowed".
CLOSED_SERVER_TEST(20, ClientSendsObjectOverPlainHandle) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));

  Header header = {.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_GetHandleRights};
  Message request = {
      Bytes{header, handle_present(), padding(4)},
      Handles{{.handle = event.release(), .type = ZX_OBJ_TYPE_EVENT}},
  };
  ExpectedMessage expected_response = {
      Bytes{header, uint32(ZX_DEFAULT_EVENT_RIGHTS), padding(4)},
      ExpectedHandles{},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_OK(client_end().read_and_check(expected_response));
}

// The server should tear down when it tries to send the wrong handle type.
CLOSED_SERVER_TEST(21, ServerSendsWrongHandleType) {
  zx::port port;
  ASSERT_OK(zx::port::create(0, &port));

  Message request = {
      Bytes{
          Header{.txid = kTwoWayTxid,
                 .ordinal = kOrdinal_ClosedTarget_EchoAsTransferableSignalableEvent},
          {handle_present(), padding(4)},
      },
      Handles{
          {.handle = port.release(), .type = ZX_OBJ_TYPE_PORT},
      },
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kWriteFailure);
}

// When the server sends a handle with too many rights, the rights should be reduced.
CLOSED_SERVER_TEST(22, ServerSendsTooManyRights) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));

  // Validate that more rights than just ZX_RIGHT_SIGNAL are present.
  zx_info_handle_basic_t info;
  ASSERT_OK(event.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
  ASSERT_EQ(ZX_DEFAULT_EVENT_RIGHTS, info.rights);
  static_assert(ZX_DEFAULT_EVENT_RIGHTS & ZX_RIGHT_SIGNAL);
  static_assert(ZX_DEFAULT_EVENT_RIGHTS & ~ZX_RIGHT_SIGNAL);

  Bytes bytes = {
      Header{.txid = kTwoWayTxid,
             .ordinal = kOrdinal_ClosedTarget_EchoAsTransferableSignalableEvent},
      {handle_present(), padding(4)},
  };
  Message request = {
      bytes,
      Handles{{.handle = event.release(), .type = ZX_OBJ_TYPE_EVENT}},
  };
  ExpectedMessage expected_response = {
      bytes,
      ExpectedHandles{{
          .koid = info.koid,
          .type = ZX_OBJ_TYPE_EVENT,
          .rights = ZX_RIGHT_SIGNAL | ZX_RIGHT_TRANSFER,
      }},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_OK(client_end().read_and_check(expected_response));
}

// The server should tear down when it tries to send a handle with too few rights.
CLOSED_SERVER_TEST(23, ServerSendsTooFewRights) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));
  zx::event reduced_rights_event;
  ASSERT_OK(event.replace(ZX_RIGHT_TRANSFER, &reduced_rights_event));

  Message request = {
      Bytes{
          Header{.txid = kTwoWayTxid,
                 .ordinal = kOrdinal_ClosedTarget_EchoAsTransferableSignalableEvent},
          {handle_present(), padding(4)},
      },
      Handles{
          {.handle = reduced_rights_event.release(), .type = ZX_OBJ_TYPE_EVENT},
      },
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kWriteFailure);
}

// The server should tear down with DECODE_FAILURE and close all handles when
// the client sends more handles than the schema expects.
CLOSED_SERVER_TEST(140, ClientSendsTooManyHandles) {
  zx::eventpair ep1a, ep1b, ep2a, ep2b;
  ASSERT_OK(zx::eventpair::create(0, &ep1a, &ep1b));
  ASSERT_OK(zx::eventpair::create(0, &ep2a, &ep2b));

  Message request = {
      Bytes{
          Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_GetHandleRights},
          {handle_present(), padding(4)},
      },
      Handles{
          {.handle = ep1a.release(), .type = ZX_OBJ_TYPE_EVENTPAIR},
          {.handle = ep2a.release(), .type = ZX_OBJ_TYPE_EVENTPAIR},
      },
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kDecodeFailure);
  ASSERT_OK(ep1b.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::deadline_after(kWaitTimeout), nullptr));
  ASSERT_OK(ep2b.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::deadline_after(kWaitTimeout), nullptr));
}

// The server should tear down with WRITE_FAILURE when it tries to reply with a
// handle that lacks ZX_RIGHT_TRANSFER.
CLOSED_SERVER_TEST(141, ServerSendsHandleMissingTransferRight) {
  Bytes request = Header{
      .txid = kTwoWayTxid,
      .ordinal = kOrdinal_ClosedTarget_CreateEventWithoutTransferRight,
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kWriteFailure);
}

// The server should tear down when a one-way request contains the wrong handle type.
CLOSED_SERVER_TEST(142, OneWayClientSendsWrongHandleType) {
  zx::port port;
  ASSERT_OK(zx::port::create(0, &port));

  Message request = {
      Bytes{
          Header{.txid = 0, .ordinal = kOrdinal_ClosedTarget_OneWaySignalableEvent},
          {handle_present(), padding(4)},
      },
      Handles{
          {.handle = port.release(), .type = ZX_OBJ_TYPE_PORT},
      },
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kDecodeFailure);
}

// When a one-way request handle has too many rights, the rights should be reduced.
CLOSED_SERVER_TEST(143, OneWayClientSendsTooManyRights) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));

  zx_info_handle_basic_t info;
  ASSERT_OK(event.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
  ASSERT_EQ(info.rights, ZX_DEFAULT_EVENT_RIGHTS);

  Message request = {
      Bytes{
          Header{.txid = 0, .ordinal = kOrdinal_ClosedTarget_OneWaySignalableEvent},
          {handle_present(), padding(4)},
      },
      Handles{{.handle = event.release(), .type = ZX_OBJ_TYPE_EVENT}},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_RUNNER_EVENT(RunnerEvent::kOnReceivedClosedTargetOneWay);
  auto payload = std::get<fidl_serversuite::OneWayPayload>(runner_event_payload());
  ASSERT_EQ(payload.Which(), fidl_serversuite::OneWayPayload::Tag::kRights);
  ASSERT_EQ(payload.rights().value(), ZX_RIGHT_SIGNAL);
}

// The server should tear down when a one-way request handle has too few rights.
CLOSED_SERVER_TEST(144, OneWayClientSendsTooFewRights) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));
  zx::event reduced_rights_event;
  ASSERT_OK(event.replace(ZX_RIGHT_TRANSFER, &reduced_rights_event));

  Message request = {
      Bytes{
          Header{.txid = 0, .ordinal = kOrdinal_ClosedTarget_OneWaySignalableEvent},
          {handle_present(), padding(4)},
      },
      Handles{
          {.handle = reduced_rights_event.release(), .type = ZX_OBJ_TYPE_EVENT},
      },
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kDecodeFailure);
}

// The server should tear down when it tries to send an event with the wrong handle type.
CLOSED_SERVER_TEST(145, EventSendsWrongHandleType) {
  zx::port port;
  ASSERT_OK(zx::port::create(0, &port));

  ASSERT_RESULT_OK(
      runner()->SendClosedTargetTransferableSignalableEvent({zx::handle(port.release())}));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kWriteFailure);
}

// When the server sends an event handle with too many rights, the rights should be reduced.
CLOSED_SERVER_TEST(146, EventSendsTooManyRights) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));

  zx_info_handle_basic_t info;
  ASSERT_OK(event.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
  ASSERT_EQ(ZX_DEFAULT_EVENT_RIGHTS, info.rights);

  ExpectedMessage expected_event = {
      Bytes{
          Header{.txid = 0, .ordinal = kOrdinal_ClosedTarget_OnEventTransferableSignalableEvent},
          {handle_present(), padding(4)},
      },
      ExpectedHandles{{
          .koid = info.koid,
          .type = ZX_OBJ_TYPE_EVENT,
          .rights = ZX_RIGHT_SIGNAL | ZX_RIGHT_TRANSFER,
      }},
  };
  ASSERT_RESULT_OK(
      runner()->SendClosedTargetTransferableSignalableEvent({zx::handle(event.release())}));
  ASSERT_OK(client_end().read_and_check(expected_event));
}

// The server should tear down when it tries to send an event handle with too few rights.
CLOSED_SERVER_TEST(147, EventSendsTooFewRights) {
  zx::event event;
  ASSERT_OK(zx::event::create(0, &event));
  zx::event reduced_rights_event;
  ASSERT_OK(event.replace(ZX_RIGHT_TRANSFER, &reduced_rights_event));

  ASSERT_RESULT_OK(runner()->SendClosedTargetTransferableSignalableEvent(
      {zx::handle(reduced_rights_event.release())}));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kWriteFailure);
}

}  // namespace
}  // namespace server_suite
