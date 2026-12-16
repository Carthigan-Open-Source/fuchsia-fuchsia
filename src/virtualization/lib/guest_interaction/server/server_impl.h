// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_VIRTUALIZATION_LIB_GUEST_INTERACTION_SERVER_SERVER_IMPL_H_
#define SRC_VIRTUALIZATION_LIB_GUEST_INTERACTION_SERVER_SERVER_IMPL_H_

#include <mutex>

#include <grpc/support/log.h>

#include "src/virtualization/lib/guest_interaction/common.h"
#include "src/virtualization/lib/guest_interaction/proto/guest_interaction.grpc.pb.h"
#include "src/virtualization/lib/guest_interaction/server/server_operation_state.h"

#include <grpc++/grpc++.h>

// Defined in Linux:include/uapi/linux/vm_sockets.h
#define VMADDR_CID_HOST 2U

template <class T>
class ServerImpl {
 public:
  ~ServerImpl() { Shutdown(); }

  T& platform_interface() { return platform_interface_; }

  void Shutdown() {
    grpc::Server* server = nullptr;
    grpc::ServerCompletionQueue* cq = nullptr;
    {
      std::scoped_lock lock(mu_);
      if (shutdown_) {
        return;
      }
      shutdown_ = true;
      server = server_.get();
      cq = cq_.get();
    }
    if (server) {
      server->Shutdown();
    }
    if (cq) {
      cq->Shutdown();
    }
  }

  void Run() {
    {
      std::scoped_lock lock(mu_);
      if (shutdown_) {
        return;
      }
    }

    // Connect to host vsock for gRPC-based interactions.
    int host_fd = platform_interface_.GetStubFD(VMADDR_CID_HOST, GUEST_INTERACTION_PORT);
    if (host_fd < 0) {
      std::cout << "Host listener unavailable (errno=" << strerror(-host_fd) << "); exiting."
                << std::endl;
      return;
    }

    // Initialize and begin serving gRPC completion queue.
    grpc::ServerCompletionQueue* cq = nullptr;
    {
      std::scoped_lock lock(mu_);
      if (shutdown_) {
        platform_interface_.CloseFile(host_fd);
        return;
      }
      grpc::ServerBuilder builder;
      builder.RegisterService(&service_);
      cq_ = builder.AddCompletionQueue();
      server_ = builder.BuildAndStart();
      cq = cq_.get();

      new ExecCallData<T>(&service_, cq);
      new GetCallData<T>(&service_, cq);
      new PutCallData<T>(&service_, cq);

      std::cout << "Connected to host listener on fd=" << host_fd << std::endl;
      grpc::AddInsecureChannelFromFd(server_.get(), host_fd);
    }

    // Begin the main gRPC loop.
    void* tag;
    bool ok;
    while (cq->Next(&tag, &ok)) {
      static_cast<CallData*>(tag)->Proceed(ok);
    }
  }

 private:
  std::mutex mu_;
  bool shutdown_ = false;
  std::unique_ptr<grpc::ServerCompletionQueue> cq_;
  GuestInteractionService::AsyncService service_;
  std::unique_ptr<grpc::Server> server_;
  T platform_interface_;
};

#endif  // SRC_VIRTUALIZATION_LIB_GUEST_INTERACTION_SERVER_SERVER_IMPL_H_
