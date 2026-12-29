// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/zxio/cpp/transitional.h>
#include <lib/zxio/types.h>
#include <lib/zxio/zxio.h>
#include <limits.h>
#include <poll.h>
#include <sys/socket.h>
#include <zircon/types.h>

#include <algorithm>

#include <fbl/alloc_checker.h>
#include <fbl/inline_array.h>

namespace {

constexpr size_t kInlineIovCount = 16;

// Converts `msg->msg_iov` into an array of `zx_iovec_t` and invokes `fn(vector, count)`.
// Allocates inline on the stack for up to `kInlineIovCount` entries and falls back to the heap
// for larger counts up to `IOV_MAX`.
template <typename Fn>
zx_status_t WithZxIov(const struct msghdr* msg, Fn&& fn) {
  if (msg->msg_iovlen < 0 || msg->msg_iovlen > IOV_MAX) {
    return ZX_ERR_INVALID_ARGS;
  }

  // Allocate at least 1 entry even when msg_iovlen is 0 so zx_iov.get() is non-nullptr (for
  // example, to avoid failure due to vector nullptr when calling zx_stream_writev() or
  // zx_stream_readv() further down; more generally so implementations further down don't need to
  // worry about allowing zx_iovec_t* nullptr only when vector_count == 0). The 1 entry is unused
  // when msg->msg_iovlen == 0.
  const size_t iov_count = static_cast<size_t>(msg->msg_iovlen);
  fbl::AllocChecker ac;
  fbl::InlineArray<zx_iovec_t, kInlineIovCount> zx_iov(&ac, std::max<size_t>(iov_count, 1));
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }

  for (size_t i = 0; i < iov_count; ++i) {
    const iovec& iov = msg->msg_iov[i];
    zx_iov[i] = {
        .buffer = iov.iov_base,
        .capacity = iov.iov_len,
    };
  }

  return fn(zx_iov.get(), iov_count);
}

}  // namespace

zx_status_t zxio_sendmsg_inner(zxio_t* io, const struct msghdr* msg, int flags,
                               size_t* out_actual) {
  if (flags) {
    // TODO(https://fxbug.dev/42146893): support MSG_OOB
    return ZX_ERR_NOT_SUPPORTED;
  }

  return WithZxIov(msg, [&](const zx_iovec_t* zx_iov, size_t count) {
    return zxio_writev(io, zx_iov, count, 0, out_actual);
  });
}

zx_status_t zxio_recvmsg_inner(zxio_t* io, struct msghdr* msg, int flags, size_t* out_actual) {
  zxio_flags_t zxio_flags = 0;
  if (flags & MSG_PEEK) {
    zxio_flags |= ZXIO_PEEK;
    flags &= ~MSG_PEEK;
  }
  // Fuchsia has neither exec nor signals.
  flags &= ~(MSG_CMSG_CLOEXEC | MSG_NOSIGNAL);
  // TODO(https://fxbug.dev/42146893): support MSG_TRUNC and MSG_CTRUNC used by
  // android. For now just ignore the flags.
  flags &= ~(MSG_TRUNC | MSG_CTRUNC);
  if (flags) {
    // TODO(https://fxbug.dev/42146893): support MSG_OOB
    return ZX_ERR_NOT_SUPPORTED;
  }

  return WithZxIov(msg, [&](const zx_iovec_t* zx_iov, size_t count) {
    // This never has ancillary data.
    msg->msg_controllen = 0;
    return zxio_readv(io, zx_iov, count, zxio_flags, out_actual);
  });
}

// TODO(https://fxbug.dev/42122379): This is mainly used by pipes. Consider merging this with the
// POSIX-to-zxio signal translation in |remote::wait_begin|.
// TODO(https://fxbug.dev/42123845): Do not change the signal mapping here and in |wait_end|
// until linked issue is resolved.
void zxio_wait_begin_inner(zxio_t* io, uint32_t events, zx_signals_t signals,
                           zx_handle_t* out_handle, zx_signals_t* out_signals) {
  if (events & POLLIN) {
    signals |= ZXIO_SIGNAL_READABLE | ZXIO_SIGNAL_PEER_CLOSED | ZXIO_SIGNAL_READ_DISABLED;
  }
  if (events & POLLOUT) {
    signals |= ZXIO_SIGNAL_WRITABLE | ZXIO_SIGNAL_WRITE_DISABLED;
  }
  if (events & POLLRDHUP) {
    signals |= ZXIO_SIGNAL_READ_DISABLED | ZXIO_SIGNAL_PEER_CLOSED;
  }
  zxio_wait_begin(io, signals, out_handle, out_signals);
}

void zxio_wait_end_inner(zxio_t* io, zx_signals_t signals, uint32_t* out_events,
                         zx_signals_t* out_signals) {
  zxio_signals_t zxio_signals;
  zxio_wait_end(io, signals, &zxio_signals);
  if (out_signals) {
    *out_signals = zxio_signals;
  }

  uint32_t events = 0;
  if (zxio_signals & (ZXIO_SIGNAL_READABLE | ZXIO_SIGNAL_PEER_CLOSED | ZXIO_SIGNAL_READ_DISABLED)) {
    events |= POLLIN;
  }
  if (zxio_signals & (ZXIO_SIGNAL_WRITABLE | ZXIO_SIGNAL_WRITE_DISABLED)) {
    events |= POLLOUT;
  }
  if (zxio_signals & (ZXIO_SIGNAL_READ_DISABLED | ZXIO_SIGNAL_PEER_CLOSED)) {
    events |= POLLRDHUP;
  }
  *out_events = events;
}
