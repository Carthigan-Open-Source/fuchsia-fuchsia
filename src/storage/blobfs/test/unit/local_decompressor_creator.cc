// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "local_decompressor_creator.h"

#include <fidl/fuchsia.blobfs.internal/cpp/wire.h>
#include <lib/async/cpp/task.h>
#include <lib/fidl/cpp/wire/channel.h>
#include <lib/fit/defer.h>
#include <lib/sync/completion.h>
#include <lib/zx/result.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/time.h>
#include <zircon/types.h>

#include <functional>
#include <memory>
#include <utility>

#include "src/storage/blobfs/compression/external_decompressor.h"

namespace blobfs {
namespace {

class LambdaConnector : public DecompressorCreatorConnector {
 public:
  using Callback =
      std::function<zx_status_t(fidl::ServerEnd<fuchsia_blobfs_internal::DecompressorCreator>)>;
  explicit LambdaConnector(Callback callback);

  // ExternalDecompressorCreatorConnector interface.
  zx_status_t ConnectToDecompressorCreator(
      fidl::ServerEnd<fuchsia_blobfs_internal::DecompressorCreator> server_end) final;

 private:
  Callback callback_;
};

LambdaConnector::LambdaConnector(Callback callback) : callback_(std::move(callback)) {}

zx_status_t LambdaConnector::ConnectToDecompressorCreator(
    fidl::ServerEnd<fuchsia_blobfs_internal::DecompressorCreator> server_end) {
  return callback_(std::move(server_end));
}

}  // namespace

zx::result<std::unique_ptr<LocalDecompressorCreator>> LocalDecompressorCreator::Create() {
  std::unique_ptr<LocalDecompressorCreator> decompressor(new LocalDecompressorCreator());
  decompressor->connector_ = std::make_unique<LambdaConnector>(
      [decompressor = decompressor.get()](
          fidl::ServerEnd<fuchsia_blobfs_internal::DecompressorCreator> remote_channel) {
        return decompressor->RegisterChannel(std::move(remote_channel));
      });
  return zx::ok(std::move(decompressor));
}

LocalDecompressorCreator::~LocalDecompressorCreator() {
  // Unbind everything from the server thread and prevent future bindings, then shut down the loop
  // on the server thread before destroying `bindings_` and `decompressor_`.
  ZX_ASSERT(ZX_OK == async::PostTask(loop_.dispatcher(), [this]() {
              this->shutting_down_ = true;
              this->bindings_.RemoveAll();
            }));
  loop_.Shutdown();
}

zx_status_t LocalDecompressorCreator::RegisterChannel(
    fidl::ServerEnd<fuchsia_blobfs_internal::DecompressorCreator> channel) {
  // Pushing binding management onto the server thread since the bindings are not thread safe.
  zx_status_t bind_status = ZX_ERR_CANCELED;
  sync_completion_t done;
  // Use `fit::defer` so `done` is signaled even if the task is canceled during loop shutdown (in
  // which case `bind_status` remains `ZX_ERR_CANCELED`).
  auto signal = fit::defer([&done] { sync_completion_signal(&done); });
  zx_status_t post_status = async::PostTask(
      loop_.dispatcher(),
      [this, &bind_status, channel = std::move(channel), signal = std::move(signal)] mutable {
        if (!this->shutting_down_) {
          this->RegisterChannelOnServerThread(std::move(channel));
          bind_status = ZX_OK;
        }
        signal.call();
      });
  if (post_status != ZX_OK) {
    return post_status;
  }

  sync_completion_wait(&done, ZX_TIME_INFINITE);
  return bind_status;
}

void LocalDecompressorCreator::RegisterChannelOnServerThread(
    fidl::ServerEnd<fuchsia_blobfs_internal::DecompressorCreator> channel) {
  bindings_.AddBinding(loop_.dispatcher(), std::move(channel), &decompressor_,
                       fidl::kIgnoreBindingClosure);
}

}  // namespace blobfs
