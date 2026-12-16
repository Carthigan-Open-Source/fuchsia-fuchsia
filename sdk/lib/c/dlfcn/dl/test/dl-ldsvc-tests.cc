// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <dlfcn.h>
#include <fidl/fuchsia.ldsvc/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/fit/defer.h>
#include <lib/zx/channel.h>
#include <lib/zx/thread.h>
#include <zircon/dlfcn.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>

#include <atomic>
#include <condition_variable>
#include <mutex>
#include <thread>

#include <gtest/gtest.h>

namespace {

class BlockingLoaderServer : public fidl::WireServer<fuchsia_ldsvc::Loader> {
 public:
  explicit BlockingLoaderServer(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  bool WaitForLoadObject() {
    std::unique_lock lock(mu_);
    cv_.wait(lock, [this] { return in_load_object_ || aborted_; });
    return in_load_object_;
  }

  void ReleaseLoadObject() {
    {
      std::scoped_lock lock(mu_);
      release_load_object_ = true;
    }
    cv_.notify_all();
  }

  void AbortWait() {
    {
      std::scoped_lock lock(mu_);
      aborted_ = true;
      release_load_object_ = true;
    }
    cv_.notify_all();
  }

  void Done(DoneCompleter::Sync& completer) override { completer.Close(ZX_OK); }

  void LoadObject(LoadObjectRequestView request, LoadObjectCompleter::Sync& completer) override {
    std::unique_lock lock(mu_);
    in_load_object_ = true;
    cv_.notify_all();
    cv_.wait(lock, [this] { return release_load_object_; });
    completer.Reply(ZX_ERR_NOT_FOUND, {});
  }

  void Config(ConfigRequestView request, ConfigCompleter::Sync& completer) override {
    completer.Reply(ZX_OK);
  }

  void Clone(CloneRequestView request, CloneCompleter::Sync& completer) override {
    fidl::BindServer(dispatcher_, std::move(request->loader), this);
    completer.Reply(ZX_OK);
  }

 private:
  async_dispatcher_t* dispatcher_;
  std::mutex mu_;
  std::condition_variable cv_;
  bool in_load_object_ = false;
  bool release_load_object_ = false;
  bool aborted_ = false;
};

TEST(DlLdsvcTests, CloneConcurrentWithDlopen) {
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  ASSERT_EQ(loop.StartThread(), ZX_OK);

  BlockingLoaderServer server(loop.dispatcher());
  auto shutdown_loop = fit::defer([&loop] { loop.Shutdown(); });
  auto endpoints = fidl::CreateEndpoints<fuchsia_ldsvc::Loader>();
  ASSERT_EQ(endpoints.status_value(), ZX_OK);
  fidl::BindServer(loop.dispatcher(), std::move(endpoints->server), &server);

  zx_handle_t old = dl_set_loader_service(endpoints->client.TakeChannel().release());
  auto restore_ldsvc = fit::defer([old] {
    zx_handle_t prev = dl_set_loader_service(old);
    zx_handle_close(prev);
  });
  ASSERT_NE(old, ZX_HANDLE_INVALID);

  // Create clone_thread before dlopen() acquires the thread-creation inhibit
  // lock, parked until dlopen() is blocked in LoadObject().
  std::mutex clone_mu;
  std::condition_variable clone_cv;
  zx::thread clone_thread_handle;
  zx_status_t clone_dup_status = ZX_ERR_INTERNAL;
  bool clone_ready = false;
  bool start_clone = false;
  bool abort_clone = false;
  std::atomic<bool> clone_calling{false};
  std::atomic<bool> clone_done{false};
  zx_status_t clone_status = ZX_ERR_INTERNAL;
  zx_handle_t cloned = ZX_HANDLE_INVALID;

  std::thread clone_thread([&] {
    {
      std::scoped_lock lock(clone_mu);
      clone_dup_status = zx::thread::self()->duplicate(ZX_RIGHT_INSPECT, &clone_thread_handle);
      clone_ready = true;
    }
    clone_cv.notify_all();

    {
      std::unique_lock lock(clone_mu);
      clone_cv.wait(lock, [&] { return start_clone || abort_clone; });
      if (abort_clone) {
        return;
      }
    }
    clone_calling.store(true, std::memory_order_release);
    clone_status = dl_clone_loader_service(&cloned);
    clone_done.store(true, std::memory_order_release);
  });

  {
    std::unique_lock lock(clone_mu);
    clone_cv.wait(lock, [&] { return clone_ready; });
  }

  void* dlopen_result = reinterpret_cast<void*>(1);
  bool dlerror_nonnull = false;
  std::thread dlopen_thread([&] {
    dlopen_result = dlopen("missing-concurrent-clone.so", RTLD_LOCAL);
    dlerror_nonnull = dlerror() != nullptr;
    server.AbortWait();
  });

  const bool saw_load = server.WaitForLoadObject();
  bool clone_blocked = false;
  zx_status_t poll_info_status = ZX_OK;
  if (saw_load && clone_dup_status == ZX_OK) {
    {
      std::scoped_lock lock(clone_mu);
      start_clone = true;
    }
    clone_cv.notify_all();

    // Wait until clone_thread has exited clone_cv.wait() and blocks on the
    // dlfcn lock (futex) while dlopen_thread holds the write lock and borrows
    // the loader service channel, or exits early / hits the deadline.
    const zx_time_t poll_deadline = zx_deadline_after(ZX_SEC(10));
    while (!clone_done.load(std::memory_order_acquire) &&
           zx_clock_get_monotonic() < poll_deadline) {
      if (clone_calling.load(std::memory_order_acquire)) {
        zx_info_thread_t info = {};
        poll_info_status =
            clone_thread_handle.get_info(ZX_INFO_THREAD, &info, sizeof(info), nullptr, nullptr);
        if (poll_info_status != ZX_OK) {
          break;
        }
        if (info.state == ZX_THREAD_STATE_BLOCKED_FUTEX) {
          clone_blocked = true;
          break;
        }
      }
      zx_nanosleep(zx_deadline_after(ZX_USEC(100)));
    }
  } else {
    {
      std::scoped_lock lock(clone_mu);
      abort_clone = true;
    }
    clone_cv.notify_all();
  }

  server.ReleaseLoadObject();
  dlopen_thread.join();
  clone_thread.join();
  zx::channel cloned_channel(cloned);

  ASSERT_EQ(clone_dup_status, ZX_OK);
  ASSERT_TRUE(saw_load);
  EXPECT_EQ(poll_info_status, ZX_OK);
  EXPECT_TRUE(clone_blocked);
  EXPECT_EQ(dlopen_result, nullptr);
  EXPECT_TRUE(dlerror_nonnull);
  EXPECT_EQ(clone_status, ZX_OK);
  EXPECT_TRUE(cloned_channel.is_valid());
}

}  // namespace
