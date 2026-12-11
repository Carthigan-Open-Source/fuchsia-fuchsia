// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_ADB_BIN_ADB_FAKE_ENDPOINT_SERVER_H_
#define SRC_DEVELOPER_ADB_BIN_ADB_FAKE_ENDPOINT_SERVER_H_

#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.request/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/fit/function.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/vmo.h>
#include <zircon/compiler.h>

#include <algorithm>
#include <condition_variable>
#include <cstddef>
#include <cstdint>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <queue>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

namespace adb {

// Shared base for fake USB Endpoint servers with condition-variable synchronization in unit tests.
// Derived classes must call `Close()` in their destructors before member destruction so the
// virtual `OnResetLocked()` hook runs while derived state is still alive.
class FakeEndpointServerBase : public fidl::Server<fuchsia_hardware_usb_endpoint::Endpoint> {
 public:
  explicit FakeEndpointServerBase(fit::closure on_state_changed = nullptr)
      : on_state_changed_(std::move(on_state_changed)) {}

  void Bind(async_dispatcher_t* dispatcher,
            fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server) {
    Close();
    auto unbound = std::make_shared<libsync::Completion>();
    {
      std::lock_guard<std::mutex> lock(mutex_);
      OnResetLocked();
      vmos_.clear();
      unbound_ = unbound;
      binding_.emplace(
          fidl::BindServer(dispatcher, std::move(server), this,
                           [unbound](FakeEndpointServerBase* self, fidl::UnbindInfo,
                                     fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint>) {
                             {
                               std::lock_guard<std::mutex> lock(self->mutex_);
                               self->OnResetLocked();
                             }
                             self->cv_.notify_all();
                             unbound->Signal();
                           }));
    }
    cv_.notify_all();
    NotifyStateChanged();
  }

  void Close() {
    std::shared_ptr<libsync::Completion> unbound;
    {
      std::lock_guard<std::mutex> lock(mutex_);
      OnResetLocked();
      if (binding_.has_value()) {
        binding_->Unbind();
        binding_.reset();
      }
      unbound = std::move(unbound_);
    }
    cv_.notify_all();
    if (unbound) {
      unbound->Wait();
    }
  }

  void set_supports_scatter_gather(bool enabled) {
    std::lock_guard<std::mutex> lock(mutex_);
    supports_scatter_gather_ = enabled;
  }

  void set_get_info_status(zx_status_t status) {
    std::lock_guard<std::mutex> lock(mutex_);
    get_info_status_ = status;
  }

  void set_fail_register_vmos(bool fail) {
    std::lock_guard<std::mutex> lock(mutex_);
    fail_register_vmos_ = fail;
  }

  void GetInfo(GetInfoCompleter::Sync& completer) override {
    bool sg = true;
    zx_status_t status = ZX_OK;
    {
      std::lock_guard<std::mutex> lock(mutex_);
      sg = supports_scatter_gather_;
      status = get_info_status_;
    }
    if (status != ZX_OK) {
      completer.Reply(fit::error(status));
      return;
    }
    fuchsia_hardware_usb_endpoint::BulkEndpointInfo bulk;
    bulk.supports_scatter_gather(sg);
    completer.Reply(
        fit::ok(fuchsia_hardware_usb_endpoint::EndpointInfo::WithBulk(std::move(bulk))));
  }

  void GetAlignmentInfo(GetAlignmentInfoCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }

  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override {
    std::vector<fuchsia_hardware_usb_endpoint::VmoHandle> handles;
    {
      std::lock_guard<std::mutex> lock(mutex_);
      if (fail_register_vmos_) {
        completer.Reply({});
        return;
      }
      for (const auto& info : request.vmo_ids()) {
        EXPECT_TRUE(info.size().has_value());
        EXPECT_TRUE(info.id().has_value());
        if (!info.size().has_value() || !info.id().has_value()) {
          continue;
        }
        zx::vmo vmo;
        if (zx_status_t status = zx::vmo::create(*info.size(), 0, &vmo); status != ZX_OK) {
          ADD_FAILURE() << "zx::vmo::create failed: " << status;
          continue;
        }
        zx::vmo dup;
        if (zx_status_t status = vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup); status != ZX_OK) {
          ADD_FAILURE() << "vmo.duplicate failed: " << status;
          continue;
        }
        vmos_[*info.id()] = std::move(vmo);
        fuchsia_hardware_usb_endpoint::VmoHandle handle;
        handle.id(*info.id());
        handle.vmo(std::move(dup));
        handles.push_back(std::move(handle));
      }
    }
    completer.Reply(std::move(handles));
  }

  void UnregisterVmos(UnregisterVmosRequest& request,
                      UnregisterVmosCompleter::Sync& completer) override {
    {
      std::lock_guard<std::mutex> lock(mutex_);
      for (uint64_t id : request.vmo_ids()) {
        vmos_.erase(id);
      }
    }
    completer.Reply({{}, {}});
  }

  void CancelAll(CancelAllCompleter::Sync& completer) override { completer.Reply(fit::ok()); }

 protected:
  virtual void OnResetLocked() __TA_REQUIRES(mutex_) = 0;

  static void SendCompletion(
      const fidl::ServerBindingRef<fuchsia_hardware_usb_endpoint::Endpoint>& binding,
      std::optional<fuchsia_hardware_usb_request::Request> req, zx_status_t status,
      size_t transfer_size) {
    fuchsia_hardware_usb_endpoint::Completion completion;
    if (req.has_value()) {
      completion.request(std::move(*req));
    }
    completion.status(status);
    completion.transfer_size(status == ZX_OK ? transfer_size : 0);
    std::vector<fuchsia_hardware_usb_endpoint::Completion> completions;
    completions.push_back(std::move(completion));
    auto result = fidl::SendEvent(binding)->OnCompletion(std::move(completions));
    EXPECT_TRUE(result.is_ok() || result.error_value().is_canceled());
  }

  void NotifyStateChanged() {
    if (on_state_changed_) {
      on_state_changed_();
    }
  }

  fit::closure on_state_changed_;
  mutable std::mutex mutex_;
  std::condition_variable cv_;
  bool supports_scatter_gather_ __TA_GUARDED(mutex_) = true;
  zx_status_t get_info_status_ __TA_GUARDED(mutex_) = ZX_OK;
  bool fail_register_vmos_ __TA_GUARDED(mutex_) = false;
  std::shared_ptr<libsync::Completion> unbound_ __TA_GUARDED(mutex_);
  std::optional<fidl::ServerBindingRef<fuchsia_hardware_usb_endpoint::Endpoint>> binding_
      __TA_GUARDED(mutex_);
  std::map<uint64_t, zx::vmo> vmos_ __TA_GUARDED(mutex_);
};

// Fake bulk OUT (RX) USB Endpoint server with condition-variable synchronization for unit tests.
class FakeRxEndpointServer : public FakeEndpointServerBase {
 public:
  explicit FakeRxEndpointServer(fit::closure on_state_changed = nullptr)
      : FakeEndpointServerBase(std::move(on_state_changed)) {}
  ~FakeRxEndpointServer() override { Close(); }

  bool expectations_empty() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return expect_receive_.empty();
  }

  bool is_armed() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return !pending_reqs_.empty();
  }

  void WaitForArmed() {
    std::unique_lock<std::mutex> lock(mutex_);
    cv_.wait(lock, [this]() __TA_REQUIRES(mutex_) { return !pending_reqs_.empty(); });
  }

  void ExpectReceive(std::vector<uint8_t> data) { QueueExpectation(ZX_OK, std::move(data)); }

  void ExpectReceiveError(zx_status_t status) { QueueExpectation(status, {}); }

  void SendMissingRequestCompletion(zx_status_t status) {
    std::optional<fidl::ServerBindingRef<fuchsia_hardware_usb_endpoint::Endpoint>> binding;
    {
      std::lock_guard<std::mutex> lock(mutex_);
      ASSERT_FALSE(pending_reqs_.empty());
      pending_reqs_.pop();
      binding = binding_;
    }
    ASSERT_TRUE(binding.has_value());
    SendCompletion(*binding, std::nullopt, status, 0);
    cv_.notify_all();
    NotifyStateChanged();
  }

  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    {
      std::lock_guard<std::mutex> lock(mutex_);
      for (auto& req : request.req()) {
        if (!expect_receive_.empty()) {
          RxExpectation item = std::move(expect_receive_.front());
          expect_receive_.pop();
          FulfillLocked(std::move(req), item.status, item.data);
        } else {
          pending_reqs_.push(std::move(req));
        }
      }
    }
    cv_.notify_all();
    NotifyStateChanged();
  }

 private:
  struct RxExpectation {
    zx_status_t status = ZX_OK;
    std::vector<uint8_t> data;
  };

  void OnResetLocked() override __TA_REQUIRES(mutex_) {
    while (!pending_reqs_.empty()) {
      pending_reqs_.pop();
    }
    while (!expect_receive_.empty()) {
      expect_receive_.pop();
    }
  }

  void QueueExpectation(zx_status_t status, std::vector<uint8_t> data) {
    {
      std::lock_guard<std::mutex> lock(mutex_);
      if (!pending_reqs_.empty() && binding_.has_value()) {
        fuchsia_hardware_usb_request::Request req = std::move(pending_reqs_.front());
        pending_reqs_.pop();
        FulfillLocked(std::move(req), status, data);
      } else {
        expect_receive_.push(RxExpectation{.status = status, .data = std::move(data)});
      }
    }
    cv_.notify_all();
    NotifyStateChanged();
  }

  void FulfillLocked(fuchsia_hardware_usb_request::Request req, zx_status_t status,
                     const std::vector<uint8_t>& vec) __TA_REQUIRES(mutex_) {
    if (status == ZX_OK) {
      ASSERT_TRUE(req.data().has_value());
      ASSERT_EQ(req.data()->size(), 1u);
      const auto& region = (*req.data())[0];
      EXPECT_EQ(region.offset().value_or(0), 0u);
      ASSERT_TRUE(region.vmo_id().has_value());
      auto it = vmos_.find(region.vmo_id().value());
      ASSERT_NE(it, vmos_.end());
      if (!vec.empty()) {
        ASSERT_EQ(it->second.write(vec.data(), region.offset().value_or(0), vec.size()), ZX_OK);
      }
    }

    ASSERT_TRUE(binding_.has_value());
    SendCompletion(*binding_, std::move(req), status, vec.size());
  }

  std::queue<fuchsia_hardware_usb_request::Request> pending_reqs_ __TA_GUARDED(mutex_);
  std::queue<RxExpectation> expect_receive_ __TA_GUARDED(mutex_);
};

// Fake bulk IN (TX) USB Endpoint server with condition-variable synchronization for unit tests.
class FakeTxEndpointServer : public FakeEndpointServerBase {
 public:
  explicit FakeTxEndpointServer(fit::closure on_state_changed = nullptr)
      : FakeEndpointServerBase(std::move(on_state_changed)) {}
  ~FakeTxEndpointServer() override { Close(); }

  void set_auto_complete_tx(bool enabled) {
    std::lock_guard<std::mutex> lock(mutex_);
    auto_complete_tx_ = enabled;
  }

  void set_hold_tx(bool hold) {
    std::lock_guard<std::mutex> lock(mutex_);
    hold_tx_ = hold;
  }

  void set_ignore_tx_predicate(fit::function<bool(const std::vector<uint8_t>&)> predicate) {
    std::lock_guard<std::mutex> lock(mutex_);
    ignore_tx_predicate_ = std::move(predicate);
  }

  void set_next_tx_error(zx_status_t status, fit::closure on_error = nullptr) {
    std::lock_guard<std::mutex> lock(mutex_);
    next_tx_error_ = status;
    on_next_tx_error_ = std::move(on_error);
  }

  bool expectations_empty() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return expect_tx_.empty();
  }

  std::vector<std::vector<uint8_t>> sent_packets() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return sent_packets_;
  }

  void clear_sent_packets() {
    std::lock_guard<std::mutex> lock(mutex_);
    sent_packets_.clear();
  }

  void ExpectTx(std::vector<uint8_t> expected, zx_status_t status = ZX_OK) {
    {
      std::lock_guard<std::mutex> lock(mutex_);
      expect_tx_.push(TxExpectation{.status = status, .expected = std::move(expected)});
    }
    cv_.notify_all();
    NotifyStateChanged();
  }

  void WaitForHeldTxCount(size_t count) {
    std::unique_lock<std::mutex> lock(mutex_);
    cv_.wait(lock,
             [this, count]() __TA_REQUIRES(mutex_) { return held_requests_.size() >= count; });
  }

  void CompleteHeldTx(zx_status_t status) {
    std::optional<HeldTx> held;
    std::optional<fidl::ServerBindingRef<fuchsia_hardware_usb_endpoint::Endpoint>> binding;
    {
      std::lock_guard<std::mutex> lock(mutex_);
      ASSERT_FALSE(held_requests_.empty());
      held.emplace(std::move(held_requests_.front()));
      held_requests_.pop();
      binding = binding_;
    }
    if (binding.has_value()) {
      SendCompletion(*binding, std::move(held->req), status, held->len);
    }
    cv_.notify_all();
    NotifyStateChanged();
  }

  void WaitForSentCount(size_t count) {
    std::unique_lock<std::mutex> lock(mutex_);
    cv_.wait(lock, [this, count]() __TA_REQUIRES(mutex_) { return sent_packets_.size() >= count; });
  }

  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    for (auto& req : request.req()) {
      std::optional<TxExpectation> expect;
      std::vector<uint8_t> actual;
      std::optional<fidl::ServerBindingRef<fuchsia_hardware_usb_endpoint::Endpoint>> binding;
      zx_status_t injected_error = ZX_OK;
      fit::closure on_error;
      bool held = false;
      {
        std::lock_guard<std::mutex> lock(mutex_);
        ASSERT_TRUE(req.data().has_value());
        ASSERT_EQ(req.data()->size(), 1u);
        const auto& region = (*req.data())[0];
        size_t len = region.size().value_or(0);
        uint64_t offset = region.offset().value_or(0);
        EXPECT_EQ(offset, 0u);
        actual.resize(len);
        ASSERT_TRUE(region.vmo_id().has_value());
        auto it = vmos_.find(region.vmo_id().value());
        ASSERT_NE(it, vmos_.end());
        if (len > 0) {
          ASSERT_EQ(it->second.read(actual.data(), offset, len), ZX_OK);
        }
        sent_packets_.push_back(actual);

        if (next_tx_error_ != ZX_OK) {
          injected_error = next_tx_error_;
          next_tx_error_ = ZX_OK;
          on_error = std::move(on_next_tx_error_);
        } else if (ignore_tx_predicate_ && ignore_tx_predicate_(actual)) {
          // Complete ignored packets without consuming |expect_tx_|.
        } else if (!expect_tx_.empty()) {
          expect.emplace(std::move(expect_tx_.front()));
          expect_tx_.pop();
        } else {
          ASSERT_TRUE(auto_complete_tx_ || hold_tx_);
        }

        if (hold_tx_) {
          held_requests_.push(HeldTx{.req = std::move(req), .len = actual.size()});
          held = true;
        } else {
          binding = binding_;
        }
      }

      if (expect.has_value()) {
        EXPECT_EQ(actual.size(), expect->expected.size());
        EXPECT_TRUE(std::equal(actual.begin(), actual.end(), expect->expected.begin(),
                               expect->expected.end()));
      }

      if (!held && binding.has_value()) {
        const zx_status_t status = injected_error != ZX_OK
                                       ? injected_error
                                       : (expect.has_value() ? expect->status : ZX_OK);
        SendCompletion(*binding, std::move(req), status, actual.size());
      }
      if (on_error) {
        on_error();
      }
      cv_.notify_all();
      NotifyStateChanged();
    }
  }

 private:
  struct TxExpectation {
    zx_status_t status = ZX_OK;
    std::vector<uint8_t> expected;
  };

  struct HeldTx {
    fuchsia_hardware_usb_request::Request req;
    size_t len = 0;
  };

  void OnResetLocked() override __TA_REQUIRES(mutex_) {
    while (!held_requests_.empty()) {
      held_requests_.pop();
    }
    while (!expect_tx_.empty()) {
      expect_tx_.pop();
    }
    next_tx_error_ = ZX_OK;
    on_next_tx_error_ = nullptr;
  }

  bool auto_complete_tx_ __TA_GUARDED(mutex_) = false;
  bool hold_tx_ __TA_GUARDED(mutex_) = false;
  fit::function<bool(const std::vector<uint8_t>&)> ignore_tx_predicate_ __TA_GUARDED(mutex_);
  zx_status_t next_tx_error_ __TA_GUARDED(mutex_) = ZX_OK;
  fit::closure on_next_tx_error_ __TA_GUARDED(mutex_);
  std::vector<std::vector<uint8_t>> sent_packets_ __TA_GUARDED(mutex_);
  std::queue<HeldTx> held_requests_ __TA_GUARDED(mutex_);
  std::queue<TxExpectation> expect_tx_ __TA_GUARDED(mutex_);
};

}  // namespace adb

#endif  // SRC_DEVELOPER_ADB_BIN_ADB_FAKE_ENDPOINT_SERVER_H_
