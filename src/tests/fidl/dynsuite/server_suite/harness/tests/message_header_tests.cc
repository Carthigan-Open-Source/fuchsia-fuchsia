// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/zx/eventpair.h>
#include <zircon/fidl.h>
#include <zircon/types.h>

#include "src/lib/testing/predicates/status.h"
#include "src/tests/fidl/dynsuite/channel_util/bytes.h"
#include "src/tests/fidl/dynsuite/channel_util/channel.h"
#include "src/tests/fidl/dynsuite/server_suite/harness/harness.h"
#include "src/tests/fidl/dynsuite/server_suite/harness/ordinals.h"

namespace server_suite {
namespace {

using namespace ::channel_util;

// The server should tear down when it receives a one-way request with nonzero txid.
CLOSED_SERVER_TEST(9, OneWayWithNonZeroTxid) {
  Bytes request = Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_OneWayNoPayload};
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kUnexpectedMessage);
}

// The server should tear down when it receives a two-way request with zero txid.
CLOSED_SERVER_TEST(10, TwoWayNoPayloadWithZeroTxid) {
  Bytes request = Header{.txid = 0, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload};
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kUnexpectedMessage);
}

// The closed server should tear down when it receives a request with an unknown ordinal.
CLOSED_SERVER_TEST(11, UnknownOrdinalCausesClose) {
  Bytes request = Header{.txid = 0, .ordinal = kOrdinalFakeUnknownMethod};
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kUnexpectedMessage);
}

// The server should tear down when it receives a request with an invalid magic number.
CLOSED_SERVER_TEST(12, BadMagicNumberCausesClose) {
  Bytes request = Header{
      .txid = kTwoWayTxid,
      .magic_number = kBadMagicNumber,
      .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload,
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kIncompatibleFormat);
}

// The server should ignore unrecognized at-rest flags.
CLOSED_SERVER_TEST(13, IgnoresUnrecognizedAtRestFlags) {
  Bytes request = Header{
      .txid = kTwoWayTxid,
      .at_rest_flags = {0xff, 0xff},
      .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload,
  };
  Bytes expected_response = Header{
      .txid = kTwoWayTxid,
      .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload,
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_OK(client_end().read_and_check(expected_response));
}

// The server should ignore unrecognized dynamic flags.
CLOSED_SERVER_TEST(14, IgnoresUnrecognizedDynamicFlags) {
  Bytes request = Header{
      .txid = kTwoWayTxid,
      .dynamic_flags = 0x7f,  // all bits set except FLEXIBLE (most significant bit)
      .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload,
  };
  Bytes expected_response = Header{
      .txid = kTwoWayTxid,
      .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload,
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_OK(client_end().read_and_check(expected_response));
}

// The server should tear down with DECODE_FAILURE on an empty (0-byte) message.
CLOSED_SERVER_TEST(121, EmptyMessage) {
  ASSERT_OK(client_end().write(Bytes(std::vector<uint8_t>{})));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kDecodeFailure);
}

// The server should tear down with DECODE_FAILURE on a message shorter than the
// 16-byte transaction header.
CLOSED_SERVER_TEST(122, ShortHeaderMessage) {
  Bytes request = {
      uint32(kTwoWayTxid), uint8(0x02), uint8(0x00), uint8(0x00), uint8(1),
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kDecodeFailure);
}

// The server should tear down with DECODE_FAILURE on a message whose byte length
// is not 8-byte aligned (17 bytes).
CLOSED_SERVER_TEST(123, NonEightByteAlignedMessage) {
  Bytes request = {
      Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload},
      uint8(0x00),
  };
  ASSERT_EQ(request.size(), 17u);
  ASSERT_OK(client_end().write_unaligned(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kDecodeFailure);
}

// The server should tear down with DECODE_FAILURE when a one-way no-payload
// request has trailing extra bytes.
CLOSED_SERVER_TEST(124, OneWayNoPayloadExtraBytes) {
  Bytes request = {
      Header{.txid = 0, .ordinal = kOrdinal_ClosedTarget_OneWayNoPayload},
      padding(8),
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kDecodeFailure);
}

// The server should tear down with DECODE_FAILURE when a two-way no-payload
// request has trailing extra bytes.
CLOSED_SERVER_TEST(125, TwoWayNoPayloadExtraBytes) {
  Bytes request = {
      Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload},
      padding(8),
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kDecodeFailure);
}

// The server should tear down with DECODE_FAILURE and close the extra handle
// when a one-way no-payload request includes a handle.
CLOSED_SERVER_TEST(126, OneWayNoPayloadExtraHandle) {
  zx::eventpair event1, event2;
  ASSERT_OK(zx::eventpair::create(0, &event1, &event2));

  Message request = {
      Bytes{Header{.txid = 0, .ordinal = kOrdinal_ClosedTarget_OneWayNoPayload}},
      Handles{{.handle = event1.release(), .type = ZX_OBJ_TYPE_EVENTPAIR}},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kDecodeFailure);
  ASSERT_OK(event2.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::deadline_after(kWaitTimeout), nullptr));
}

// The server should tear down with DECODE_FAILURE and close the extra handle
// when a two-way no-payload request includes a handle.
CLOSED_SERVER_TEST(127, TwoWayNoPayloadExtraHandle) {
  zx::eventpair event1, event2;
  ASSERT_OK(zx::eventpair::create(0, &event1, &event2));

  Message request = {
      Bytes{Header{.txid = kTwoWayTxid, .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload}},
      Handles{{.handle = event1.release(), .type = ZX_OBJ_TYPE_EVENTPAIR}},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kDecodeFailure);
  ASSERT_OK(event2.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::deadline_after(kWaitTimeout), nullptr));
}

// The server should tear down with DECODE_FAILURE when a request for a method
// expecting a payload contains only the 16-byte transaction header.
CLOSED_SERVER_TEST(196, HeaderOnlyWithPayloadExpected) {
  Bytes request = Header{
      .txid = kTwoWayTxid,
      .ordinal = kOrdinal_ClosedTarget_TwoWayStructPayload,
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kDecodeFailure);
}

// The server should tear down when it receives a two-way request with a struct
// payload and a zero txid.
CLOSED_SERVER_TEST(128, TwoWayStructPayloadWithZeroTxid) {
  Bytes request = {
      Header{.txid = 0, .ordinal = kOrdinal_ClosedTarget_TwoWayStructPayload},
      {uint8(0xab), padding(7)},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kUnexpectedMessage);
}

// The server should echo a two-way txid with the high bit set verbatim.
CLOSED_SERVER_TEST(129, TwoWayHighBitTxid) {
  Bytes bytes = Header{
      .txid = kHighBitTwoWayTxid,
      .ordinal = kOrdinal_ClosedTarget_TwoWayNoPayload,
  };
  ASSERT_OK(client_end().write(bytes));
  ASSERT_OK(client_end().read_and_check(bytes));
}

// The server should tear down with INCOMPATIBLE_FORMAT on a bad magic number in
// a one-way request without delivering the request.
CLOSED_SERVER_TEST(130, BadMagicNumberOnOneWay) {
  Bytes request = Header{
      .txid = 0,
      .magic_number = kBadMagicNumber,
      .ordinal = kOrdinal_ClosedTarget_OneWayNoPayload,
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kIncompatibleFormat);
}

// The server should tear down with INCOMPATIBLE_FORMAT on a bad magic number in
// an unknown flexible request and must not emit OnReceivedUnknownMethod.
OPEN_SERVER_TEST(131, BadMagicNumberOnUnknownFlexible) {
  Bytes request = Header{
      .txid = 0,
      .dynamic_flags = kDynamicFlagsFlexible,
      .magic_number = kBadMagicNumber,
      .ordinal = kOrdinalFakeUnknownMethod,
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kIncompatibleFormat);
}

// The open server should tear down with UNEXPECTED_MESSAGE when a known flexible
// one-way request carries a non-zero txid, without replying UNKNOWN_METHOD or
// emitting OnReceivedOpenTargetFlexibleOneWay / OnReceivedUnknownMethod.
OPEN_SERVER_TEST(189, OpenTargetFlexibleOneWayWithNonZeroTxid) {
  Bytes request = Header{
      .txid = kTwoWayTxid,
      .dynamic_flags = kDynamicFlagsFlexible,
      .ordinal = kOrdinal_OpenTarget_FlexibleOneWay,
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kUnexpectedMessage);
}

// The open server should tear down with UNEXPECTED_MESSAGE when a known flexible
// two-way request carries a zero txid, without emitting OnReceivedUnknownMethod.
OPEN_SERVER_TEST(190, OpenTargetFlexibleTwoWayWithZeroTxid) {
  Bytes request = Header{
      .txid = 0,
      .dynamic_flags = kDynamicFlagsFlexible,
      .ordinal = kOrdinal_OpenTarget_FlexibleTwoWay,
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kUnexpectedMessage);
}

// The ajar server should tear down with UNEXPECTED_MESSAGE when a known strict
// one-way request carries a non-zero txid and flexible dynamic flags.
AJAR_SERVER_TEST(191, AjarTargetStrictOneWayWithNonZeroTxid) {
  Bytes request = Header{
      .txid = kTwoWayTxid,
      .dynamic_flags = kDynamicFlagsFlexible,
      .ordinal = kOrdinal_AjarTarget_StrictOneWay,
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kUnexpectedMessage);
}

// The ajar server should tear down with UNEXPECTED_MESSAGE when a known strict
// two-way request carries a zero txid and flexible dynamic flags.
AJAR_SERVER_TEST(192, AjarTargetStrictTwoWayWithZeroTxid) {
  Bytes request = Header{
      .txid = 0,
      .dynamic_flags = kDynamicFlagsFlexible,
      .ordinal = kOrdinal_AjarTarget_StrictTwoWay,
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kUnexpectedMessage);
}

}  // namespace
}  // namespace server_suite
