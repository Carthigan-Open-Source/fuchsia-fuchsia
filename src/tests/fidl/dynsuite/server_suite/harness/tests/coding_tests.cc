// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.serversuite/cpp/common_types.h>
#include <lib/zx/eventpair.h>

#include "src/lib/testing/predicates/status.h"
#include "src/tests/fidl/dynsuite/channel_util/bytes.h"
#include "src/tests/fidl/dynsuite/server_suite/harness/harness.h"
#include "src/tests/fidl/dynsuite/server_suite/harness/ordinals.h"

namespace server_suite {
namespace {

using namespace ::channel_util;

// The server should tear down when it fails to decode a request.
CLOSED_SERVER_TEST(15, BadPayloadEncoding) {
  Bytes request = {
      Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_TwoWayResult},
      // Ordinal 3 is unknown in the FIDL schema, and the union is strict.
      union_ordinal(3),
      out_of_line_envelope(0),
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kDecodeFailure);
}

// The server should reject V1 messages (no payload).
CLOSED_SERVER_TEST(105, V1TwoWayNoPayload) {
  Bytes request = Header{
      .txid = kTwoWayTxid,
      .at_rest_flags = {0, 0},  // at-rest flags without V2 bit set
      .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload,
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kIncompatibleFormat);
}

// The server should reject V1 messages (struct payload).
CLOSED_SERVER_TEST(106, V1TwoWayStructPayload) {
  Bytes request = {
      Header{
          .txid = kTwoWayTxid,
          .at_rest_flags = {0, 0},  // at-rest flags without V2 bit set
          .ordinal = kOrdinal_ClosedTarget_TwoWayStructPayload,
      },
      {int8(0), padding(7)},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kIncompatibleFormat);
}

// The server should reject V1 one-way messages (no payload).
CLOSED_SERVER_TEST(132, V1OneWayNoPayload) {
  Bytes request = Header{
      .txid = 0,
      .at_rest_flags = {0, 0},  // at-rest flags without V2 bit set
      .ordinal = kOrdinal_ClosedTarget_OneWayNoPayload,
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kIncompatibleFormat);
}

// The server should reject V1 messages (table payload with V1 16-byte envelope).
CLOSED_SERVER_TEST(133, V1TwoWayTablePayload) {
  Bytes request = {
      Header{
          .txid = kTwoWayTxid,
          .at_rest_flags = {0, 0},  // at-rest flags without V2 bit set
          .ordinal = kOrdinal_ClosedTarget_TwoWayTablePayload,
      },
      table_max_ordinal(1),
      pointer_present(),
      // V1 16-byte envelope: num_bytes=8, num_handles=0, presence=present.
      uint32(8),
      uint32(0),
      pointer_present(),
      // Out-of-line int8 field value.
      {uint8(0xab), padding(7)},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kIncompatibleFormat);
}

// The server should reject V1 unknown flexible two-way messages with
// INCOMPATIBLE_FORMAT and must not emit OnReceivedUnknownMethod or reply.
OPEN_SERVER_TEST(134, V1UnknownFlexibleTwoWay) {
  Bytes request = Header{
      .txid = kTwoWayTxid,
      .at_rest_flags = {0, 0},  // at-rest flags without V2 bit set
      .dynamic_flags = kDynamicFlagsFlexible,
      .ordinal = kOrdinalFakeUnknownMethod,
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kIncompatibleFormat);
}

// The server should close attached handles when decoding an invalid payload fails.
CLOSED_SERVER_TEST(135, BadPayloadEncodingClosesHandles) {
  zx::eventpair event1, event2;
  ASSERT_OK(zx::eventpair::create(0, &event1, &event2));

  Message request = {
      Bytes{
          Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_HandleVectorSize},
          // Invalid non-nullable vector with non-zero length and null pointer.
          vector_length(1),
          pointer_absent(),
      },
      Handles{
          {.handle = event1.release(), .type = ZX_OBJ_TYPE_EVENTPAIR},
      },
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kDecodeFailure);
  ASSERT_OK(event2.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::deadline_after(kWaitTimeout), nullptr));
}

// Decoding a flexible union with an unknown variant must succeed, and
// attempting to re-encode it must fail and tear down the server.
CLOSED_SERVER_TEST(136, ReencodeUnknownFlexibleUnionFails) {
  Bytes request = {
      Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_TwoWayUnionPayload},
      union_ordinal(99),
      inline_envelope(uint8(0xab)),
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kEncodeFailure);
}

}  // namespace
}  // namespace server_suite
