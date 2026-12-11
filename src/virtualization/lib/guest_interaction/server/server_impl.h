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
#define VMADDR_CID_ANY (-1U)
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
    grpc::ServerCompletionQueue* cq = nullptr;
    grpc::Server* server = nullptr;
    {
      std::scoped_lock lock(mu_);
      if (shutdown_) {
        return;
      }
      grpc::ServerBuilder builder;
      builder.RegisterService(&service_);
      cq_ = builder.AddCompletionQueue();
      server_ = builder.BuildAndStart();
      cq = cq_.get();
      server = server_.get();

      new ExecCallData<T>(&service_, cq);
      new GetCallData<T>(&service_, cq);
      new PutCallData<T>(&service_, cq);
    }

    void* tag;
    bool ok;
    // Attempt to dial a pre-registered host vsock listener so the host learns the daemon is ready
    // without polling. Fall back to listening when no host listener is present.
    int host_fd = platform_interface_.GetStubFD(VMADDR_CID_HOST, GUEST_INTERACTION_PORT);
    if (host_fd >= 0) {
      std::cout << "Connected to host listener on fd=" << host_fd << std::endl;
      grpc::AddInsecureChannelFromFd(server, host_fd);
      while (cq->Next(&tag, &ok)) {
        static_cast<CallData*>(tag)->Proceed(ok);
      }
      return;
    }
    std::cerr << "Failed to connect to host listener: " << strerror(-host_fd)
              << "; falling back to listening" << std::endl;

    int sockfd = platform_interface_.GetServerFD(VMADDR_CID_ANY, GUEST_INTERACTION_PORT);
    std::cout << "Listening on fd=" << sockfd << std::endl;

    constexpr gpr_timespec deadline = {
        .tv_nsec = 100 * 1000 * 1000,  // 100ms.
        .clock_type = GPR_TIMESPAN,
    };

    while (true) {
      if (int fd = platform_interface_.Accept(sockfd); fd < 0) {
        if (errno != EAGAIN) {
          std::cerr << "Accept failed"
                    << " fd=" << fd << " errno=" << strerror(errno) << std::endl;
        }
      } else {
        std::cout << "Serving on fd=" << fd << std::endl;
        grpc::AddInsecureChannelFromFd(server, fd);
      }

      switch (cq->AsyncNext(&tag, &ok, deadline)) {
        case grpc::CompletionQueue::SHUTDOWN:
          std::cerr << "completion queue shutdown" << std::endl;
          abort();
        case grpc::CompletionQueue::GOT_EVENT:
          static_cast<CallData*>(tag)->Proceed(ok);
          break;
        case grpc::CompletionQueue::TIMEOUT:
          break;
      };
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
