// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_TESTS_FIDL_DYNSUITE_CLIENT_SUITE_RUNNERS_HLCPP_UTIL_ERROR_UTIL_H_
#define SRC_TESTS_FIDL_DYNSUITE_CLIENT_SUITE_RUNNERS_HLCPP_UTIL_ERROR_UTIL_H_

#include <fidl/clientsuite/cpp/fidl.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/types.h>

namespace clienttest_util {

inline fidl::clientsuite::FidlErrorKind ClassifyError(zx_status_t status) {
  ZX_ASSERT(status != ZX_OK);
  switch (status) {
    case ZX_ERR_PEER_CLOSED:
      return fidl::clientsuite::FidlErrorKind::CHANNEL_PEER_CLOSED;
    case ZX_ERR_INVALID_ARGS:
    case ZX_ERR_PROTOCOL_NOT_SUPPORTED:
    case ZX_ERR_BUFFER_TOO_SMALL:
      return fidl::clientsuite::FidlErrorKind::DECODING_ERROR;
    case ZX_ERR_NOT_SUPPORTED:
    case ZX_ERR_NOT_FOUND:
      return fidl::clientsuite::FidlErrorKind::UNEXPECTED_MESSAGE;
    default:
      return fidl::clientsuite::FidlErrorKind::OTHER_ERROR;
  }
}

// HLCPP's error_handler only passes a bare zx_status_t without distinguishing local errors from
// server-sent epitaphs, and ZX_ERR_PEER_CLOSED epitaphs are reported as CHANNEL_PEER_CLOSED per
// RFC-0053. Match the non-PEER_CLOSED epitaph status values exercised by the suite (ZX_OK,
// ZX_ERR_UNAVAILABLE, and positive application-defined statuses).
inline bool IsEpitaphStatus(zx_status_t status) {
  return status == ZX_OK || status == ZX_ERR_UNAVAILABLE || status > 0;
}

template <typename ResultUnion>
inline ResultUnion ClassifyErrorOrEpitaph(zx_status_t status) {
  if (IsEpitaphStatus(status)) {
    return ResultUnion::WithEpitaph(static_cast<int32_t>(status));
  }
  return ResultUnion::WithFidlError(ClassifyError(status));
}

}  // namespace clienttest_util

#endif  // SRC_TESTS_FIDL_DYNSUITE_CLIENT_SUITE_RUNNERS_HLCPP_UTIL_ERROR_UTIL_H_
