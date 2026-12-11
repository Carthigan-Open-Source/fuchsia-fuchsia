// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_VIRTUALIZATION_LIB_GUEST_INTERACTION_CLIENT_CLIENT_IMPL_H_
#define SRC_VIRTUALIZATION_LIB_GUEST_INTERACTION_CLIENT_CLIENT_IMPL_H_

#include <fidl/fuchsia.io/cpp/fidl.h>
#include <lib/fdio/fd.h>
#include <lib/fdio/fdio.h>
#include <lib/fit/function.h>
#include <threads.h>
#include <zircon/compiler.h>
#include <zircon/status.h>

#include <atomic>
#include <filesystem>
#include <memory>
#include <mutex>
#include <unordered_set>

#include "src/virtualization/lib/grpc/fdio_util.h"
#include "src/virtualization/lib/guest_interaction/client/client_operation_state.h"
#include "src/virtualization/lib/guest_interaction/platform_interface/platform_interface.h"
#include "src/virtualization/lib/guest_interaction/proto/guest_interaction.grpc.pb.h"

template <class T>
class ClientImpl {
 public:
  // The gRPC channel internals take responsibility for closing the supplied vsock_fd.
  explicit ClientImpl(int vsock_fd)
      : stub_(GuestInteractionService::NewStub(
            grpc::CreateInsecureChannelFromFd("vsock", vsock_fd))) {}

  // If a worker thread was started with Start(), the caller must stop it (via Stop() or
  // Shutdown()) and join it before destroying the client.
  ~ClientImpl() {
    Shutdown();
    void* tag;
    bool ok;
    while (cq_.Next(&tag, &ok)) {
      static_cast<CallData*>(tag)->Proceed(ok);
    }
  }

  void Run() {
    running_ = true;
    worker_running_ = true;
    run();
  }

  bool IsRunning() const { return worker_running_; }

  [[nodiscard]] int Start(thrd_t& thread) {
    running_ = true;
    worker_running_ = true;

    int ret = thrd_create_with_name(
        &thread,
        [](void* ctx) {
          ClientImpl& self = *static_cast<ClientImpl*>(ctx);
          self.run();
          return 0;
        },
        this, "ClientImpl");
    if (ret != thrd_success) {
      running_ = false;
      worker_running_ = false;
    }
    return ret;
  }

  // Pauses the worker loop. In-flight operations resume if Run() or Start() is called again.
  void Stop() { running_ = false; }

  // Permanently stops the client: cancels every in-flight operation and rejects new ones. A
  // running worker thread keeps processing until every operation has reported its result, then
  // exits.
  void Shutdown() {
    bool shutdown_cq = false;
    {
      std::lock_guard<std::mutex> lock(mu_);
      shutting_down_ = true;
      for (grpc::ClientContext* ctx : active_contexts_) {
        ctx->TryCancel();
      }
      shutdown_cq = MaybeBeginCqShutdownLocked();
    }
    if (shutdown_cq) {
      cq_.Shutdown();
    }
  }

  void Get(const std::string& source, fidl::ClientEnd<fuchsia_io::File> local_file,
           TransferCallback callback) {
    std::shared_ptr<grpc::ClientContext> ctx = TryCreateContext();
    if (!ctx) {
      local_file.reset();
      callback(translate_rpc_status(OperationStatus::GRPC_FAILURE));
      return;
    }

    int32_t fd;
    zx_status_t status = fdio_fd_create(local_file.TakeHandle().release(), &fd);
    if (status != ZX_OK) {
      ctx.reset();
      callback(translate_rpc_status(OperationStatus::CLIENT_CREATE_FILE_FAILURE));
      return;
    }

    GetRequest get_request;
    get_request.set_source(source);

    GetCallData<T>* call_data = new GetCallData<T>(fd, std::move(callback), std::move(ctx));
    call_data->reader_ = stub_->PrepareAsyncGet(call_data->ctx_.get(), get_request, &cq_);
    call_data->reader_->StartCall(call_data);
  }

  void Put(fidl::ClientEnd<fuchsia_io::File> local_file, const std::string& destination,
           TransferCallback callback) {
    std::shared_ptr<grpc::ClientContext> ctx = TryCreateContext();
    if (!ctx) {
      local_file.reset();
      callback(translate_rpc_status(OperationStatus::GRPC_FAILURE));
      return;
    }

    int32_t fd;
    zx_status_t status = fdio_fd_create(local_file.TakeHandle().release(), &fd);
    if (status != ZX_OK) {
      ctx.reset();
      callback(translate_rpc_status(OperationStatus::CLIENT_FILE_READ_FAILURE));
      return;
    }

    PutCallData<T>* call_data =
        new PutCallData<T>(fd, destination, std::move(callback), std::move(ctx));
    call_data->writer_ = stub_->PrepareAsyncPut(call_data->ctx_.get(), &call_data->response_, &cq_);
    call_data->writer_->StartCall(call_data);
  }

  void Exec(const std::string& command, const std::map<std::string, std::string>& env_vars,
            zx::socket std_in, zx::socket std_out, zx::socket std_err,
            fidl::ServerEnd<fuchsia_virtualization_guest_interaction::CommandListener> req) {
    std::shared_ptr<grpc::ClientContext> ctx = TryCreateContext();
    if (!ctx) {
      std_in.reset();
      std_out.reset();
      std_err.reset();
      SendOnStarted(req, ZX_ERR_INTERNAL);
      SendOnTerminated(req, translate_rpc_status(OperationStatus::GRPC_FAILURE), 0);
      return;
    }

    // Convert the provided zx::sockets into FDs.
    auto convert = [](zx::socket socket) {
      fbl::unique_fd fd;
      if (socket.is_valid()) {
        zx_status_t status = fdio_fd_create(socket.release(), fd.reset_and_get_address());
        if (status != ZX_OK) {
          FX_LOGS(FATAL) << "Failed to create file descriptor: " << zx_status_get_string(status);
        }
      } else {
        *fd.reset_and_get_address() = fdio_fd_create_null();
      }
      int result = SetNonBlocking(fd);
      if (result != 0) {
        FX_LOGS(FATAL) << "Failed to set non-blocking: " << strerror(result);
      }
      return std::move(fd);
    };
    fbl::unique_fd stdin_fd = convert(std::move(std_in));
    fbl::unique_fd stdout_fd = convert(std::move(std_out));
    fbl::unique_fd stderr_fd = convert(std::move(std_err));

    ExecCallData<T>* call_data =
        new ExecCallData<T>(command, env_vars, stdin_fd.release(), stdout_fd.release(),
                            stderr_fd.release(), std::move(req), std::move(ctx));
    call_data->rw_ = stub_->PrepareAsyncExec(call_data->ctx_.get(), &cq_);
    call_data->rw_->StartCall(call_data);
  }

 private:
  // Returns a context for a new operation, or nullptr once Shutdown() has been called. Every
  // context is tracked until the last operation state referencing it is destroyed, so the
  // completion queue is shut down only after no operation can enqueue further work onto it.
  std::shared_ptr<grpc::ClientContext> TryCreateContext() {
    std::lock_guard<std::mutex> lock(mu_);
    if (shutting_down_) {
      return nullptr;
    }
    auto* ctx = new grpc::ClientContext();
    active_contexts_.insert(ctx);
    return std::shared_ptr<grpc::ClientContext>(ctx, [this](grpc::ClientContext* context) {
      bool shutdown_cq = false;
      {
        std::lock_guard<std::mutex> lock(mu_);
        active_contexts_.erase(context);
        shutdown_cq = MaybeBeginCqShutdownLocked();
      }
      delete context;
      if (shutdown_cq) {
        cq_.Shutdown();
      }
    });
  }

  bool MaybeBeginCqShutdownLocked() __TA_REQUIRES(mu_) {
    if (shutting_down_ && active_contexts_.empty() && !cq_shutdown_) {
      cq_shutdown_ = true;
      return true;
    }
    return false;
  }

  void run() {
    void* tag;
    bool ok;
    constexpr gpr_timespec deadline = {
        .tv_nsec = 100 * 1000 * 1000,  // 100ms.
        .clock_type = GPR_TIMESPAN,
    };

    // After Shutdown(), keep draining past Stop() until the completion queue reports SHUTDOWN.
    while (running_ || shutting_down_) {
      switch (cq_.AsyncNext(&tag, &ok, deadline)) {
        case grpc::CompletionQueue::SHUTDOWN:
          running_ = false;
          worker_running_ = false;
          return;
        case grpc::CompletionQueue::GOT_EVENT:
          static_cast<CallData*>(tag)->Proceed(ok);
          break;
        case grpc::CompletionQueue::TIMEOUT:
          break;
      };
    }
    worker_running_ = false;
  }

  grpc::CompletionQueue cq_;
  const std::unique_ptr<GuestInteractionService::Stub> stub_;

  std::atomic<bool> running_ = false;
  std::atomic<bool> worker_running_ = false;
  std::atomic<bool> shutting_down_ = false;

  std::mutex mu_;
  bool cq_shutdown_ __TA_GUARDED(mu_) = false;
  std::unordered_set<grpc::ClientContext*> active_contexts_ __TA_GUARDED(mu_);
};

#endif  // SRC_VIRTUALIZATION_LIB_GUEST_INTERACTION_CLIENT_CLIENT_IMPL_H_
