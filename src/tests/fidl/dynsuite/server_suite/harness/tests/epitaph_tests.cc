// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fidl.serversuite/cpp/common_types.h>
#include <zircon/errors.h>

#include "src/lib/testing/predicates/status.h"
#include "src/tests/fidl/dynsuite/server_suite/harness/harness.h"
#include "src/tests/fidl/dynsuite/server_suite/harness/ordinals.h"

namespace server_suite {
namespace {

using namespace ::channel_util;

// The server should be able to send an epitaph.
CLOSED_SERVER_TEST(24, ServerSendsEpitaph) {
  zx_status_t epitaph = 456;
  Bytes expected = {
      Header{.txid = 0, .ordinal = kOrdinalEpitaph},
      {int32(epitaph), padding(4)},
  };
  ASSERT_RESULT_OK(runner()->ShutdownWithEpitaph({epitaph}));
  ASSERT_OK(client_end().read_and_check(expected));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kVoluntaryShutdown);
}

// It is not permissible to send epitaphs to servers.
CLOSED_SERVER_TEST(25, ServerReceivesEpitaphInvalid) {
  Bytes request = {
      Header{.txid = 0, .ordinal = kOrdinalEpitaph},
      {int32(456), padding(4)},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kUnexpectedMessage);
}

// Voluntary server shutdown without an epitaph should close the channel with
// no readable message and report VOLUNTARY_SHUTDOWN.
CLOSED_SERVER_TEST(148, CloseWithoutEpitaph) {
  ASSERT_RESULT_OK(runner()->CloseWithoutEpitaph());
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kVoluntaryShutdown);
}

// The server should be able to send a ZX_OK (0) epitaph.
CLOSED_SERVER_TEST(149, ServerSendsEpitaphOk) {
  ASSERT_RESULT_OK(runner()->ShutdownWithEpitaph({ZX_OK}));
  ASSERT_OK(client_end().read_and_check(epitaph_message(ZX_OK)));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kVoluntaryShutdown);
}

// The server should be able to send a negative error status epitaph.
CLOSED_SERVER_TEST(150, ServerSendsEpitaphError) {
  ASSERT_RESULT_OK(runner()->ShutdownWithEpitaph({ZX_ERR_BAD_STATE}));
  ASSERT_OK(client_end().read_and_check(epitaph_message(ZX_ERR_BAD_STATE)));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kVoluntaryShutdown);
}

// An open protocol server should be able to send an epitaph.
OPEN_SERVER_TEST(151, ServerSendsEpitaphOpenProtocol) {
  ASSERT_RESULT_OK(runner()->ShutdownWithEpitaph({ZX_ERR_BAD_STATE}));
  ASSERT_OK(client_end().read_and_check(epitaph_message(ZX_ERR_BAD_STATE)));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kVoluntaryShutdown);
}

// An ajar protocol server should be able to send an epitaph.
AJAR_SERVER_TEST(152, ServerSendsEpitaphAjarProtocol) {
  ASSERT_RESULT_OK(runner()->ShutdownWithEpitaph({ZX_ERR_BAD_STATE}));
  ASSERT_OK(client_end().read_and_check(epitaph_message(ZX_ERR_BAD_STATE)));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kVoluntaryShutdown);
}

// Sending an epitaph after the peer has closed should tear down cleanly without
// reporting a write failure or crashing.
CLOSED_SERVER_TEST(153, ServerSendsEpitaphAfterPeerClosed) {
  client_end().reset();
  ASSERT_RESULT_OK(runner()->ShutdownWithEpitaph({ZX_ERR_BAD_STATE}));
  ASSERT_SERVER_TEARDOWN_ANY(fidl_serversuite::TeardownReason::kPeerClosed |
                             fidl_serversuite::TeardownReason::kVoluntaryShutdown);
}

// The server should reject an epitaph sent with a nonzero txid.
CLOSED_SERVER_TEST(154, ServerReceivesEpitaphWithNonZeroTxid) {
  Bytes request = {
      Header{.txid = kTwoWayTxid, .ordinal = kOrdinalEpitaph},
      {int32(ZX_ERR_BAD_STATE), padding(4)},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kUnexpectedMessage);
}

// An open protocol server must reject an epitaph even if the flexible dynamic
// flag is set, and must not invoke OnReceivedUnknownMethod.
OPEN_SERVER_TEST(155, ServerReceivesEpitaphFlexibleOpenProtocol) {
  Bytes request = {
      Header{
          .txid = 0,
          .dynamic_flags = kDynamicFlagsFlexible,
          .ordinal = kOrdinalEpitaph,
      },
      {int32(ZX_ERR_BAD_STATE), padding(4)},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kUnexpectedMessage);
}

// An ajar protocol server must reject an epitaph even if the flexible dynamic
// flag is set, and must not invoke OnReceivedUnknownMethod.
AJAR_SERVER_TEST(156, ServerReceivesEpitaphFlexibleAjarProtocol) {
  Bytes request = {
      Header{
          .txid = 0,
          .dynamic_flags = kDynamicFlagsFlexible,
          .ordinal = kOrdinalEpitaph,
      },
      {int32(ZX_ERR_BAD_STATE), padding(4)},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kUnexpectedMessage);
}

// An open protocol server must reject an epitaph with nonzero txid and the
// flexible dynamic flag, and must not auto-reply UNKNOWN_METHOD or invoke
// OnReceivedUnknownMethod.
OPEN_SERVER_TEST(157, ServerReceivesEpitaphFlexibleTwoWayOpenProtocol) {
  Bytes request = {
      Header{
          .txid = kTwoWayTxid,
          .dynamic_flags = kDynamicFlagsFlexible,
          .ordinal = kOrdinalEpitaph,
      },
      {int32(ZX_ERR_BAD_STATE), padding(4)},
  };
  ASSERT_OK(client_end().write(request));
  ASSERT_SERVER_TEARDOWN(fidl_serversuite::TeardownReason::kUnexpectedMessage);
}

}  // namespace
}  // namespace server_suite
