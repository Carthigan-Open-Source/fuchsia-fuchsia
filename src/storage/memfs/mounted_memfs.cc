// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/storage/memfs/mounted_memfs.h"

#include <fidl/fuchsia.io/cpp/wire.h>
#include <lib/async/default.h>
#include <lib/async/dispatcher.h>
#include <lib/fdio/namespace.h>
#include <lib/fidl/cpp/wire/channel.h>
#include <lib/fit/defer.h>
#include <lib/sync/completion.h>
#include <lib/zx/result.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <string_view>
#include <utility>

#include "src/storage/memfs/memfs.h"
#include "src/storage/memfs/vnode_dir.h"  // IWYU pragma: keep

namespace {

void ShutdownMemfs(memfs::Memfs& memfs) {
  ZX_ASSERT_MSG(memfs.dispatcher() != async_get_default_dispatcher(),
                "MountedMemfs must not be shut down on its own dispatcher thread");
  sync_completion_t completion;
  zx_status_t status = ZX_ERR_CANCELED;
  // Use `fit::defer` so `completion` is signaled even if the dispatcher is already shut down or
  // cancels the shutdown task (in which case `status` remains `ZX_ERR_CANCELED`).
  auto signal = fit::defer([&completion] { sync_completion_signal(&completion); });
  memfs.Shutdown([&status, signal = std::move(signal)](zx_status_t s) mutable {
    status = s;
    signal.call();
  });
  sync_completion_wait(&completion, ZX_TIME_INFINITE);
  ZX_ASSERT_MSG(status == ZX_OK, "MountedMemfs shutdown failed: %s", zx_status_get_string(status));
}

}  // namespace

MountedMemfs::MountedMemfs(MountedMemfs&& other) noexcept
    : memfs_(std::move(other.memfs_)),
      ns_(std::exchange(other.ns_, nullptr)),
      path_(std::move(other.path_)) {}

MountedMemfs& MountedMemfs::operator=(MountedMemfs&& other) noexcept {
  if (this != &other) {
    Reset();
    memfs_ = std::move(other.memfs_);
    ns_ = std::exchange(other.ns_, nullptr);
    path_ = std::move(other.path_);
  }
  return *this;
}

MountedMemfs::~MountedMemfs() { Reset(); }

void MountedMemfs::Reset() {
  if (ns_ != nullptr) {
    [[maybe_unused]] zx_status_t status = fdio_ns_unbind(ns_, path_.c_str());
    ns_ = nullptr;
  }
  if (memfs_) {
    ShutdownMemfs(*memfs_);
    memfs_.reset();
  }
}

zx::result<MountedMemfs> MountedMemfs::Create(async_dispatcher_t* dispatcher, const char* path) {
  if (path == nullptr) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  if (std::string_view{path}.empty()) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  fdio_ns_t* ns;
  if (zx_status_t status = fdio_ns_get_installed(&ns); status != ZX_OK) {
    return zx::error(status);
  }

  zx::result result = memfs::Memfs::Create(dispatcher, "<tmp>");
  if (result.is_error()) {
    return result.take_error();
  }
  auto& [memfs, root] = result.value();

  auto [client, server] = fidl::Endpoints<fuchsia_io::Directory>::Create();

  if (zx_status_t status = memfs->ServeDirectory(std::move(root), std::move(server));
      status != ZX_OK) {
    return zx::error(status);
  }

  if (zx_status_t status = fdio_ns_bind(ns, path, client.TakeChannel().release());
      status != ZX_OK) {
    ShutdownMemfs(*memfs);
    return zx::error(status);
  }

  return zx::ok(MountedMemfs(std::move(memfs), ns, path));
}
