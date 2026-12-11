// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_DEBUG_AGENT_MOCK_PROCESS_HANDLE_H_
#define SRC_DEVELOPER_DEBUG_DEBUG_AGENT_MOCK_PROCESS_HANDLE_H_

#include <lib/fit/function.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <memory>
#include <string>
#include <utility>

#include "src/developer/debug/debug_agent/mock_thread_handle.h"
#include "src/developer/debug/debug_agent/process_handle.h"
#include "src/developer/debug/debug_agent/process_handle_observer.h"
#include "src/developer/debug/ipc/records.h"
#include "src/developer/debug/shared/mock_memory.h"

namespace debug_agent {

class MockProcessHandle : public ProcessHandle {
 public:
  static constexpr uint64_t kLoaderBreakpointAddress = 0x8000'0000;

  struct MemoryWrite {
    MemoryWrite(uint64_t a, std::vector<uint8_t> d) : address(a), data(std::move(d)) {}

    uint64_t address = 0;
    std::vector<uint8_t> data;
  };

  explicit MockProcessHandle(zx_koid_t process_koid, std::string name = std::string());

  void set_name(std::string n) { name_ = std::move(n); }
  void set_job_koid(zx_koid_t koid) { job_koid_ = koid; }

  // Sets the threads. These will be copied since we need to return a new unique_ptr for each call
  // to GetChildThreads().
  void set_threads(std::vector<MockThreadHandle> threads);

  void set_modules(std::vector<debug_ipc::Module> modules) { modules_ = std::move(modules); }
  void set_shared_address_space(std::optional<debug_ipc::AddressRegion> shared_aspace) {
    shared_address_space_ = std::move(shared_aspace);
  }

  // Instead of injecting the threads directly into the respective objects, this method takes the
  // given thread handle, adds it to our list of threads, and then sends a
  // ProcessHandleObserver::OnThreadStarting event to the registered |observer_|, if present.
  void AddThreadAndSendEvent(MockThreadHandle thread);

  // Use to set mcoked memory values to read. The MockMemory is only used for ReadMemory calls.
  // WriteMemory calls come out in memory_writes().
  debug::MockMemory& mock_memory() { return mock_memory_; }
  std::vector<MemoryWrite>& memory_writes() { return memory_writes_; }

  // Value to return from Kill().
  void set_kill_status(debug::Status s) { kill_status_ = std::move(s); }
  // Value to return from Attach() when claiming the exception channel.
  void set_claim_exception_channel_status(debug::Status s) {
    claim_exception_channel_status_ = std::move(s);
  }

  int suspend_count() const { return *suspend_count_; }

  // Optional test hooks shared across copies of this handle.
  void set_on_get_child_threads(fit::function<void(std::vector<MockThreadHandle>&)> cb) {
    *on_get_child_threads_ = std::move(cb);
  }
  void set_on_suspend(fit::function<void(zx_koid_t)> cb) { *on_suspend_ = std::move(cb); }
  void set_on_resume(fit::function<void(zx_koid_t)> cb) { *on_resume_ = std::move(cb); }
  void set_on_kill(fit::function<void()> cb) { *on_kill_ = std::move(cb); }
  void set_on_save_minidump(fit::function<void(const std::vector<DebuggedThread*>&)> cb) {
    *on_save_minidump_ = std::move(cb);
  }
  void set_suspend_fails(bool fails) { *suspend_fails_ = fails; }
  void set_supports_suspend_time_thread_discovery(bool supports) {
    *supports_suspend_time_thread_discovery_ = supports;
  }

  // ProcessHandle implementation.
  const NativeProcessHandle& GetNativeHandle() const override { return null_handle_; }
  NativeProcessHandle& GetNativeHandle() override { return null_handle_; }
  std::unique_ptr<ProcessHandle> Duplicate() const override;
  zx_koid_t GetKoid() const override { return process_koid_; }
  std::string GetName() const override { return name_; }
  std::vector<std::unique_ptr<ThreadHandle>> GetChildThreads() const override;
  bool SupportsSuspendTimeThreadDiscovery() const override {
    return *supports_suspend_time_thread_discovery_;
  }
  std::unique_ptr<SuspendHandle> Suspend() override;
  zx_koid_t GetJobKoid() const override { return job_koid_; }
  debug::Status Kill() override;
  int64_t GetReturnCode() const override;
  debug::Status Attach(ProcessHandleObserver* observer, AttachConfig config) override;
  bool IsAttached() const override { return is_attached_; }
  void Detach() override;
  uint64_t GetLoaderBreakpointAddress() override;
  std::vector<debug_ipc::AddressRegion> GetAddressSpace(uint64_t address) const override;
  std::optional<debug_ipc::AddressRegion> GetSharedAddressSpace() const override;
  std::vector<debug_ipc::Module> GetModules() const override;
  fit::result<debug::Status, std::vector<debug_ipc::InfoHandle>> GetHandles() const override;
  debug::Status ReadMemory(uintptr_t address, void* buffer, size_t len,
                           size_t* actual) const override;
  debug::Status WriteMemory(uintptr_t address, const void* buffer, size_t len,
                            size_t* actual) override;
  std::vector<debug_ipc::MemoryBlock> ReadMemoryBlocks(uint64_t address,
                                                       uint32_t size) const override;
  debug::Status SaveMinidump(const std::vector<DebuggedThread*>& threads,
                             std::vector<uint8_t>* core_data) override;

 private:
  // Always null, for returning only from the getters above.
  // TODO(brettw) Remove this when the ThreadHandle no longer exposes a zx::thread getter.
  static NativeProcessHandle null_handle_;

  zx_koid_t process_koid_;
  zx_koid_t job_koid_ = ZX_KOID_INVALID;
  std::string name_;

  bool is_attached_ = false;

  ProcessHandleObserver* observer_ = nullptr;
  mutable std::vector<MockThreadHandle> threads_;
  std::vector<debug_ipc::Module> modules_;
  std::optional<debug_ipc::AddressRegion> shared_address_space_;

  debug::MockMemory mock_memory_;
  std::vector<MemoryWrite> memory_writes_;

  debug::Status kill_status_;
  debug::Status claim_exception_channel_status_;
  std::shared_ptr<int> suspend_count_ = std::make_shared<int>(0);
  std::shared_ptr<fit::function<void(std::vector<MockThreadHandle>&)>> on_get_child_threads_ =
      std::make_shared<fit::function<void(std::vector<MockThreadHandle>&)>>();
  std::shared_ptr<fit::function<void(zx_koid_t)>> on_suspend_ =
      std::make_shared<fit::function<void(zx_koid_t)>>();
  std::shared_ptr<fit::function<void(zx_koid_t)>> on_resume_ =
      std::make_shared<fit::function<void(zx_koid_t)>>();
  std::shared_ptr<fit::function<void()>> on_kill_ = std::make_shared<fit::function<void()>>();
  std::shared_ptr<fit::function<void(const std::vector<DebuggedThread*>&)>> on_save_minidump_ =
      std::make_shared<fit::function<void(const std::vector<DebuggedThread*>&)>>();
  std::shared_ptr<bool> suspend_fails_ = std::make_shared<bool>(false);
  std::shared_ptr<bool> supports_suspend_time_thread_discovery_ = std::make_shared<bool>(true);
};

}  // namespace debug_agent

#endif  // SRC_DEVELOPER_DEBUG_DEBUG_AGENT_MOCK_PROCESS_HANDLE_H_
