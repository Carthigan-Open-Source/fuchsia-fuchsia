// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/tests/fidl/dynsuite/channel_util/channel.h"

#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>
#include <zircon/types.h>

#include <algorithm>
#include <cstring>
#include <print>
#include <utility>

namespace channel_util {

namespace {

void close_handles(std::vector<zx_handle_info_t>& handles) {
  for (auto& h : handles) {
    if (h.handle != ZX_HANDLE_INVALID) {
      zx_handle_close(h.handle);
      h.handle = ZX_HANDLE_INVALID;
    }
  }
}

bool compare_bytes(const char* log_prefix, const std::vector<uint8_t>& actual,
                   const Bytes& expected, bool ignore_txid_bytes) {
  bool ok = true;
  if (actual.size() != expected.size()) {
    ok = false;
    std::println("{}: compare_bytes: actual size ({} bytes) != expected size ({} bytes)",
                 log_prefix, actual.size(), expected.size());
  }
  for (size_t i = 0; i < std::min(expected.size(), actual.size()); i++) {
    auto txid_offset = offsetof(fidl_message_header_t, txid);
    if (ignore_txid_bytes && i >= txid_offset &&
        i < txid_offset + sizeof(fidl_message_header_t::txid)) {
      continue;
    }
    if (actual[i] != expected.data()[i]) {
      ok = false;
      std::println("{}: compare_bytes: actual[{}] != expected[{}]: 0x{:x} != 0x{:x}", log_prefix, i,
                   i, actual[i], expected.data()[i]);
    }
  }
  return ok;
}

bool compare_handles(const char* log_prefix, const std::vector<zx_handle_info_t>& actual,
                     const std::vector<ExpectedHandle>& expected) {
  bool ok = true;
  if (actual.size() != expected.size()) {
    ok = false;
    std::println("{}: compare_handles: actual size ({} handles) != expected size ({} handles)",
                 log_prefix, actual.size(), expected.size());
  }
  for (size_t i = 0; i < std::min(expected.size(), actual.size()); i++) {
    // These should always be true for a handle received on a channel.
    ZX_ASSERT(actual[i].handle != ZX_HANDLE_INVALID);
    ZX_ASSERT(actual[i].unused == 0);
    if (expected[i].koid != ZX_KOID_INVALID) {
      zx_info_handle_basic_t info;
      zx_status_t status = zx_object_get_info(actual[i].handle, ZX_INFO_HANDLE_BASIC, &info,
                                              sizeof info, nullptr, nullptr);
      if (status != ZX_OK) {
        ok = false;
        std::println("{}: compare_handles: zx_object_get_info() returned status: {}", log_prefix,
                     zx_status_get_string(status));
      } else if (info.koid != expected[i].koid) {
        ok = false;
        std::println("{}: compare_handles: actual[{}].koid ({:x}) != expected[{}].koid ({:x})",
                     log_prefix, i, info.koid, i, expected[i].koid);
      }
    }
    if (actual[i].type != expected[i].type) {
      ok = false;
      std::println("{}: compare_handles: actual[{}].type != expected[{}].type: 0x{:x} != 0x{:x}",
                   log_prefix, i, i, actual[i].type, expected[i].type);
    }
    if (actual[i].rights != expected[i].rights) {
      ok = false;
      std::println(
          "{}: compare_handles: actual[{}].rights != expected[{}].rights: 0x{:x} != "
          "0x{:x}",
          log_prefix, i, i, actual[i].rights, expected[i].rights);
    }
  }
  return ok;
}

}  // namespace

ReceivedMessage::~ReceivedMessage() { close_handles(handles); }

ReceivedMessage::ReceivedMessage(ReceivedMessage&& other) noexcept
    : bytes(std::move(other.bytes)), handles(std::move(other.handles)) {
  other.handles.clear();
}

ReceivedMessage& ReceivedMessage::operator=(ReceivedMessage&& other) noexcept {
  if (this != &other) {
    close_handles(handles);
    bytes = std::move(other.bytes);
    handles = std::move(other.handles);
    other.handles.clear();
  }
  return *this;
}

zx::handle ReceivedMessage::take_handle(size_t i) {
  ZX_ASSERT_MSG(i < handles.size(), "take_handle index %zu out of bounds (size %zu)", i,
                handles.size());
  return zx::handle(std::exchange(handles[i].handle, ZX_HANDLE_INVALID));
}

zx_txid_t ReceivedMessage::txid() const {
  ZX_ASSERT_MSG(bytes.size() >= sizeof(fidl_message_header_t),
                "message body is smaller than FIDL message header");
  fidl_message_header_t hdr;
  memcpy(&hdr, bytes.data(), sizeof(hdr));
  return hdr.txid;
}

zx_status_t Channel::write(const Message& message) {
  return write_impl(message, /*check_alignment=*/true);
}

zx_status_t Channel::write_unaligned(const Message& message) {
  return write_impl(message, /*check_alignment=*/false);
}

zx_status_t Channel::write_impl(const Message& message, bool check_alignment) {
  if (check_alignment) {
    ZX_ASSERT_MSG(message.bytes.size() % FIDL_ALIGNMENT == 0, "bytes must be 8-byte aligned");
  }
  std::vector<zx_handle_disposition_t> handles;
  handles.reserve(message.handles.size());
  for (auto h : message.handles) {
    handles.push_back(zx_handle_disposition_t{
        .operation = ZX_HANDLE_OP_MOVE,
        .handle = h.handle,
        .type = h.type,
        .rights = h.rights,
        .result = ZX_OK,
    });
  }
  return channel_.write_etc(0, message.bytes.data(), static_cast<uint32_t>(message.bytes.size()),
                            handles.data(), static_cast<uint32_t>(handles.size()));
}

zx::result<ReceivedMessage> Channel::read_raw() { return read_raw_impl("read_raw"); }

zx::result<ReceivedMessage> Channel::read_raw_impl(const char* log_prefix) {
  zx_status_t status = channel_.wait_one(ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
                                         zx::deadline_after(kWaitTimeout), nullptr);
  if (status != ZX_OK) {
    std::println("{}: object_wait_one() returned status: {}", log_prefix,
                 zx_status_get_string(status));
    return zx::error(status);
  }
  std::vector<uint8_t> bytes(ZX_CHANNEL_MAX_MSG_BYTES);
  std::vector<zx_handle_info_t> handles(ZX_CHANNEL_MAX_MSG_HANDLES);
  uint32_t actual_bytes = 0;
  uint32_t actual_handles = 0;
  status = channel_.read_etc(0, bytes.data(), handles.data(), static_cast<uint32_t>(bytes.size()),
                             static_cast<uint32_t>(handles.size()), &actual_bytes, &actual_handles);
  if (status != ZX_OK) {
    std::println("{}: channel_read_etc() returned status: {}", log_prefix,
                 zx_status_get_string(status));
    return zx::error(status);
  }
  bytes.resize(actual_bytes);
  handles.resize(actual_handles);
  ReceivedMessage msg;
  msg.bytes = std::move(bytes);
  msg.handles = std::move(handles);
  return zx::ok(std::move(msg));
}

zx_status_t Channel::read_and_check_impl(const char* log_prefix, const ExpectedMessage& expected,
                                         zx_txid_t* out_unknown_txid) {
  ZX_ASSERT_MSG(expected.bytes.size() % 8 == 0, "bytes must be 8-byte aligned");
  zx::result<ReceivedMessage> result = read_raw_impl(log_prefix);
  if (result.is_error()) {
    return result.error_value();
  }
  ReceivedMessage& msg = result.value();
  if (out_unknown_txid != nullptr) {
    // If out_unknown_txid is non-null, we need to retrieve the txid.
    if (msg.bytes.size() < sizeof(fidl_message_header_t)) {
      std::println("{}: message body is smaller than FIDL message header", log_prefix);
      return ZX_ERR_INVALID_ARGS;
    }
    *out_unknown_txid = msg.txid();
  }
  zx_status_t status = ZX_OK;
  if (!compare_bytes(log_prefix, msg.bytes, expected.bytes, out_unknown_txid != nullptr)) {
    status = ZX_ERR_INVALID_ARGS;
  }
  if (!compare_handles(log_prefix, msg.handles, expected.handles)) {
    status = ZX_ERR_INVALID_ARGS;
  }
  return status;
}

}  // namespace channel_util
