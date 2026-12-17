// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "lib/ld/fuchsia-ldsvc.h"

#include <fidl/fuchsia.ldsvc/cpp/wire.h>
#include <lib/fidl/txn_header.h>
#include <zircon/assert.h>
#include <zircon/fidl.h>
#include <zircon/types.h>

#include <array>
#include <cassert>
#include <cstddef>
#include <limits>
#include <optional>
#include <utility>

namespace ld {
namespace {

using LoadObjectRequestTraits = fidl::TypeTraits<fuchsia_ldsvc::wire::LoaderLoadObjectRequest>;
using LoadObjectResponseTraits = fidl::TypeTraits<fuchsia_ldsvc::wire::LoaderLoadObjectResponse>;
using ConfigRequestTraits = fidl::TypeTraits<fuchsia_ldsvc::wire::LoaderConfigRequest>;
using ConfigResponseTraits = fidl::TypeTraits<fuchsia_ldsvc::wire::LoaderConfigResponse>;
using CloneRequestTraits = fidl::TypeTraits<fuchsia_ldsvc::wire::LoaderCloneRequest>;
using CloneResponseTraits = fidl::TypeTraits<fuchsia_ldsvc::wire::LoaderCloneResponse>;

static_assert(LoadObjectRequestTraits::kMaxOutOfLine == ConfigRequestTraits::kMaxOutOfLine);
constexpr size_t kMaxStringSize = LoadObjectRequestTraits::kMaxOutOfLine;

// The txid values in requests have a fixed relationship to the caller indices.
// The txid zero is special in FIDL, so it should not be used here for requests
// where the service sends a reply.  The txid for a LoadObject request is made
// by adding the bias to the caller's uint8_t index.
constexpr zx_txid_t kTxidBias = 1u << 8u;
constexpr zx_txid_t kConfigTxid = 1u << 9u;

constexpr bool ValidTxid(zx_txid_t txid) {
  return txid == kConfigTxid ||
         (txid >= kTxidBias && txid <= kTxidBias + std::numeric_limits<uint8_t>::max());
}

struct RequestFixed {
  fidl_message_header_t header;
  alignas(FIDL_ALIGNMENT) fidl_string_t string;
};
static_assert(sizeof(RequestFixed) ==
              FIDL_ALIGN(sizeof(fidl_message_header_t) + LoadObjectRequestTraits::kPrimarySize));
static_assert(sizeof(RequestFixed) ==
              FIDL_ALIGN(sizeof(fidl_message_header_t) + ConfigRequestTraits::kPrimarySize));

struct CloneRequestFixed {
  fidl_message_header_t header;
  alignas(FIDL_ALIGNMENT) zx_handle_t loader;
};
static_assert(sizeof(CloneRequestFixed) ==
              FIDL_ALIGN(sizeof(fidl_message_header_t) + CloneRequestTraits::kPrimarySize));
static_assert(CloneRequestTraits::kMaxOutOfLine == 0);
static_assert(CloneRequestTraits::kMaxNumHandles == 1);

struct ReplyFixed {
  fidl_message_header_t header;
  zx_status_t rv;
  zx_handle_t object;
};
static_assert(sizeof(ReplyFixed) ==
              FIDL_ALIGN(sizeof(fidl_message_header_t) + LoadObjectResponseTraits::kPrimarySize));
static_assert(sizeof(ReplyFixed) ==
              FIDL_ALIGN(sizeof(fidl_message_header_t) + ConfigResponseTraits::kPrimarySize));
static_assert(sizeof(ReplyFixed) ==
              FIDL_ALIGN(sizeof(fidl_message_header_t) + CloneResponseTraits::kPrimarySize));
static_assert(LoadObjectResponseTraits::kMaxOutOfLine == 0);
static_assert(ConfigResponseTraits::kMaxOutOfLine == 0);
static_assert(CloneResponseTraits::kMaxOutOfLine == 0);
static_assert(LoadObjectResponseTraits::kMaxNumHandles == 1);
static_assert(ConfigResponseTraits::kMaxNumHandles == 0);
static_assert(CloneResponseTraits::kMaxNumHandles == 0);

bool ValidateLoadObjectReply(const ReplyFixed& reply, uint32_t bytes, uint32_t handles,
                             zx_obj_type_t handle_type) {
  if (bytes != sizeof(reply) || fidl_validate_txn_header(&reply.header) != ZX_OK ||
      reply.header.ordinal != fuchsia_ldsvc::Loader::LoadObject::kOrdinal) [[unlikely]] {
    return false;
  }
  if (reply.rv == ZX_OK) {
    return handles == 1 && reply.object == FIDL_HANDLE_PRESENT && handle_type == ZX_OBJ_TYPE_VMO;
  }
  return handles == 0 && reply.object == FIDL_HANDLE_ABSENT;
}

class Request {
 public:
  Request(uint64_t ordinal, std::string_view string, zx_txid_t txid) : string_{string} {
    assert(string.size() <= kMaxStringSize);
    fidl_init_txn_header(&fixed_.header, txid, ordinal, 0);
    fixed_.string = {
        .size = string.size(),
        .data = reinterpret_cast<char*>(FIDL_ALLOC_PRESENT),
    };
  }

  zx::result<> Send(zx::unowned_channel channel) const {
    auto [iov, count] = MakeIov();
    return zx::make_result(channel->write_etc(  //
        ZX_CHANNEL_WRITE_USE_IOVEC, iov.data(), count, nullptr, 0));
  }

  zx::result<zx::result<zx::vmo>> Call(zx::unowned_channel channel) const {
    auto [iov, count] = MakeIov();
    ReplyFixed reply{};
    zx_handle_info_t handle{};
    zx_channel_call_etc_args_t args = {
        .wr_bytes = iov.data(),
        .rd_bytes = &reply,
        .rd_handles = &handle,
        .wr_num_bytes = count,
        .rd_num_bytes = sizeof(reply),
        .rd_num_handles = 1,
    };
    uint32_t bytes = 0;
    uint32_t handles = 0;
    zx_status_t status = channel->call_etc(ZX_CHANNEL_WRITE_USE_IOVEC, zx::time::infinite(), &args,
                                           &bytes, &handles);
    // The kernel returns ZX_ERR_BUFFER_TOO_SMALL if the service sent more than
    // sizeof(reply) bytes or more than 1 handle, which violates the protocol.
    if (status == ZX_ERR_BUFFER_TOO_SMALL) [[unlikely]] {
      return zx::error{ZX_ERR_IO_INVALID};
    }
    if (status != ZX_OK) [[unlikely]] {
      return zx::error{status};
    }
    zx::vmo vmo{handles == 1 ? handle.handle : ZX_HANDLE_INVALID};
    if (!ValidateLoadObjectReply(reply, bytes, handles, handle.type)) [[unlikely]] {
      return zx::error{ZX_ERR_IO_INVALID};
    }
    if (reply.rv != ZX_OK) {
      // Transport and encoding OK, return error from the service.
      return zx::ok(zx::error{reply.rv});
    }
    return zx::ok(zx::ok(std::move(vmo)));
  }

 private:
  std::pair<std::array<zx_channel_iovec_t, 3>, uint32_t> MakeIov() const {
    static constexpr std::byte kZeroPadding[FIDL_ALIGNMENT - 1] = {};
    std::array<zx_channel_iovec_t, 3> iov{};
    iov[0] = {.buffer = &fixed_, .capacity = sizeof(fixed_)};
    if (string_.empty()) [[unlikely]] {
      return {iov, 1};
    }
    iov[1] = {
        .buffer = string_.data(),
        .capacity = static_cast<uint32_t>(string_.size()),
    };
    const uint32_t pad = static_cast<uint32_t>((-string_.size()) & (FIDL_ALIGNMENT - 1));
    if (pad == 0) {
      return {iov, 2};
    }
    iov[2] = {
        .buffer = kZeroPadding,
        .capacity = pad,
    };
    return {iov, 3};
  }

  RequestFixed fixed_{};
  std::string_view string_;
};

// Reads and validates one reply message from `channel`, blocking until
// readable or peer-closed.  On protocol violation, resets `channel` and
// returns ZX_ERR_IO_INVALID.  Returns std::nullopt for a validated Config
// reply (when `allow_config` is true), or {index, vmo_result} for a validated
// LoadObject reply.
zx::result<std::optional<std::pair<uint8_t, zx::result<zx::vmo>>>> ReadReplyMessage(
    zx::channel& channel, bool allow_config) {
  while (true) {
    ReplyFixed reply{};
    zx_handle_info_t handle{};
    uint32_t bytes = 0;
    uint32_t handles = 0;
    zx_status_t status = channel.read_etc(0, &reply, &handle, sizeof(reply), 1, &bytes, &handles);
    if (status == ZX_ERR_SHOULD_WAIT) {
      zx_signals_t pending = 0;
      status = channel.wait_one(  //
          ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), &pending);
      if (status != ZX_OK) [[unlikely]] {
        return zx::error{status};
      }
      if (!(pending & ZX_CHANNEL_READABLE)) [[unlikely]] {
        return zx::error{ZX_ERR_PEER_CLOSED};
      }
      continue;
    }
    // The kernel returns ZX_ERR_BUFFER_TOO_SMALL if the service sent more than
    // sizeof(reply) bytes or more than 1 handle, which violates the protocol.
    if (status == ZX_ERR_BUFFER_TOO_SMALL) [[unlikely]] {
      channel.reset();
      return zx::error{ZX_ERR_IO_INVALID};
    }
    if (status != ZX_OK) [[unlikely]] {
      return zx::error{status};
    }
    zx::vmo vmo{handles == 1 ? handle.handle : ZX_HANDLE_INVALID};
    if (bytes != sizeof(reply) || !ValidTxid(reply.header.txid) ||
        fidl_validate_txn_header(&reply.header) != ZX_OK) [[unlikely]] {
      channel.reset();
      return zx::error{ZX_ERR_IO_INVALID};
    }
    if (reply.header.txid == kConfigTxid) {
      // Config replies carry only zx_status_t rv (padded to 24 bytes) and no handles.
      if (!allow_config || handles != 0 ||
          reply.header.ordinal != fuchsia_ldsvc::Loader::Config::kOrdinal) [[unlikely]] {
        channel.reset();
        return zx::error{ZX_ERR_IO_INVALID};
      }
      return zx::ok(std::nullopt);
    }
    if (!ValidateLoadObjectReply(reply, bytes, handles, handle.type)) [[unlikely]] {
      channel.reset();
      return zx::error{ZX_ERR_IO_INVALID};
    }
    // Transport and encoding OK.  Return error or success from the service.
    return zx::ok(std::make_pair(static_cast<uint8_t>(reply.header.txid - kTxidBias),
                                 zx::make_result(reply.rv, std::move(vmo))));
  }
}

}  // namespace

zx::result<> LoaderServiceConfig(  //
    zx::unowned_channel channel, std::string_view name) {
  if (name.size() > kMaxStringSize) [[unlikely]] {
    return zx::error{ZX_ERR_INVALID_ARGS};
  }
  return Request{fuchsia_ldsvc::Loader::Config::kOrdinal, name, kConfigTxid}.Send(
      channel->borrow());
}

zx::result<> LoaderServiceObjectRequest(  //
    zx::unowned_channel channel, uint8_t index, std::string_view name) {
  if (name.size() > kMaxStringSize) [[unlikely]] {
    return zx::error{ZX_ERR_INVALID_ARGS};
  }
  return Request{fuchsia_ldsvc::Loader::LoadObject::kOrdinal, name, kTxidBias + index}.Send(
      channel->borrow());
}

zx::result<zx::result<zx::vmo>> LoaderServiceObjectCall(  //
    zx::unowned_channel channel, std::string_view name) {
  if (name.size() > kMaxStringSize) [[unlikely]] {
    return zx::error{ZX_ERR_INVALID_ARGS};
  }
  return Request{fuchsia_ldsvc::Loader::LoadObject::kOrdinal, name, 0}.Call(channel->borrow());
}

zx::result<zx::result<zx::channel>> LoaderServiceClone(zx::unowned_channel channel) {
  if (!channel->is_valid()) [[unlikely]] {
    return zx::error{ZX_ERR_BAD_HANDLE};
  }
  zx::channel client, server;
  if (zx_status_t status = zx::channel::create(0, &client, &server); status != ZX_OK) [[unlikely]] {
    return zx::error{status};
  }

  CloneRequestFixed req{};
  fidl_init_txn_header(&req.header, 0, fuchsia_ldsvc::Loader::Clone::kOrdinal, 0);
  req.loader = FIDL_HANDLE_PRESENT;

  zx_handle_disposition_t wr_handle = {
      .operation = ZX_HANDLE_OP_MOVE,
      .handle = server.release(),
      .type = ZX_OBJ_TYPE_CHANNEL,
      .rights = ZX_RIGHT_SAME_RIGHTS,
      .result = ZX_OK,
  };
  ReplyFixed reply{};
  zx_channel_call_etc_args_t args = {
      .wr_bytes = &req,
      .wr_handles = &wr_handle,
      .rd_bytes = &reply,
      .rd_handles = nullptr,
      .wr_num_bytes = sizeof(req),
      .wr_num_handles = 1,
      .rd_num_bytes = sizeof(reply),
      .rd_num_handles = 0,
  };
  uint32_t bytes = 0;
  uint32_t handles = 0;
  zx_status_t status = channel->call_etc(0, zx::time::infinite(), &args, &bytes, &handles);
  if (status == ZX_ERR_BUFFER_TOO_SMALL) [[unlikely]] {
    return zx::error{ZX_ERR_IO_INVALID};
  }
  if (status != ZX_OK) [[unlikely]] {
    return zx::error{status};
  }
  if (bytes != sizeof(reply) || handles != 0 || fidl_validate_txn_header(&reply.header) != ZX_OK ||
      reply.header.ordinal != fuchsia_ldsvc::Loader::Clone::kOrdinal) [[unlikely]] {
    return zx::error{ZX_ERR_IO_INVALID};
  }
  if (reply.rv != ZX_OK) {
    // Transport and encoding OK, return error from the service.
    return zx::ok(zx::error{reply.rv});
  }
  return zx::ok(zx::ok(std::move(client)));
}

zx::result<std::pair<uint8_t, zx::result<zx::vmo>>> LoaderServiceObjectReply(zx::channel& channel) {
  while (true) {
    auto result = ReadReplyMessage(channel, /*allow_config=*/true);
    if (result.is_error()) [[unlikely]] {
      return result.take_error();
    }
    if (result.value()) [[likely]] {
      return zx::ok(*std::move(result.value()));
    }
  }
}

LoaderServiceClientBase::ChannelHandle::ChannelHandle(zx::channel channel)
    : bits_{channel.release()} {
  assert(bits_ == ZX_HANDLE_INVALID || IsValidLive(bits_));
}

LoaderServiceClientBase::ChannelHandle::~ChannelHandle() { reset(); }

void LoaderServiceClientBase::ChannelHandle::reset() {
  if (is_valid()) {
    take().reset();
  } else {
    bits_ = ZX_HANDLE_INVALID;
  }
}

void LoaderServiceClientBase::ChannelHandle::mark_failed() {
  if (is_valid()) {
    take().reset();
  }
  bits_ = kFailed;
}

LoaderServiceClientBase::LoaderServiceClientBase(zx::channel channel)
    : handle_{std::move(channel)} {}

LoaderServiceClientBase::~LoaderServiceClientBase() = default;

void LoaderServiceClientBase::Init(zx::channel channel) {
  assert(handle_.is_empty());
  assert(active_ == 0);
  handle_.emplace(std::move(channel));
}

void LoaderServiceClientBase::FailChannelHandle() { handle_.mark_failed(); }

zx::channel LoaderServiceClientBase::Finish() && {
  ZX_ASSERT(active_ == 0);
  if (!handle_.is_valid()) {
    handle_.reset();
    return {};
  }
  if (handle_.config_pending() && DrainConfigReply().is_error()) [[unlikely]] {
    handle_.reset();
    return {};
  }
  assert(!handle_.config_pending());
  return handle_.take();
}

zx::result<> LoaderServiceClientBase::SendConfig(std::string_view conf) {
  assert(handle_.is_valid());
  assert(!handle_.config_pending());
  auto result = LoaderServiceConfig(handle_.borrow(), conf);
  if (result.is_error()) [[unlikely]] {
    handle_.mark_failed();
    return result;
  }
  handle_.set_config_pending();
  return zx::ok();
}

zx::result<> LoaderServiceClientBase::SendObjectRequest(uint8_t index, std::string_view name) {
  assert(handle_.is_valid());
  auto result = LoaderServiceObjectRequest(handle_.borrow(), index, name);
  if (result.is_error() && result.error_value() != ZX_ERR_INVALID_ARGS) [[unlikely]] {
    handle_.mark_failed();
  }
  return result;
}

zx::result<zx::result<zx::vmo>> LoaderServiceClientBase::SyncObjectCall(std::string_view name) {
  assert(handle_.is_valid());
  auto result = LoaderServiceObjectCall(handle_.borrow(), name);
  if (result.is_error() && result.error_value() != ZX_ERR_INVALID_ARGS) [[unlikely]] {
    handle_.mark_failed();
  }
  return result;
}

zx::result<std::pair<uint8_t, zx::result<zx::vmo>>> LoaderServiceClientBase::ReadObjectReply() {
  assert(handle_.is_valid());
  bool pending_config = handle_.config_pending();
  zx::channel ch = handle_.take();
  while (true) {
    auto result = ReadReplyMessage(ch, /*allow_config=*/pending_config);
    if (result.is_error()) [[unlikely]] {
      ch.reset();
      handle_.mark_failed();
      return result.take_error();
    }
    if (!result.value()) {
      pending_config = false;
      continue;
    }
    handle_.emplace(std::move(ch), pending_config);
    return zx::ok(*std::move(result.value()));
  }
}

zx::result<> LoaderServiceClientBase::DrainConfigReply() {
  assert(handle_.is_valid());
  assert(active_ == 0);
  assert(handle_.config_pending());
  zx::channel ch = handle_.take();
  auto result = ReadReplyMessage(ch, /*allow_config=*/true);
  if (result.is_error()) [[unlikely]] {
    ch.reset();
    handle_.mark_failed();
    return result.take_error();
  }
  if (result.value()) [[unlikely]] {
    // Received an unexpected LoadObject reply while expecting only Config.
    ch.reset();
    handle_.mark_failed();
    return zx::error{ZX_ERR_IO_INVALID};
  }
  handle_.emplace(std::move(ch));
  return zx::ok();
}

}  // namespace ld
