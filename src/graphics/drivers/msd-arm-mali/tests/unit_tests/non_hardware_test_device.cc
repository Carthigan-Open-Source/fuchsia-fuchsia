// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.gpu.mali/cpp/driver/wire.h>
#include <lib/driver/power/cpp/types.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/fdf/testing.h>
#include <lib/fdio/directory.h>
#include <lib/fit/defer.h>
#include <lib/inspect/cpp/reader.h>
#include <lib/magma_service/mock/mock_bus_mapper.h>
#include <lib/magma_service/mock/mock_mmio.h>

#include <condition_variable>
#include <mutex>

#include <gtest/gtest.h>

#include "driver_logger_harness.h"
#include "magma_vendor_queries.h"
#include "src/graphics/drivers/msd-arm-mali/src/msd_arm_device.h"
#include "src/graphics/drivers/msd-arm-mali/src/msd_arm_driver.h"
#include "src/graphics/drivers/msd-arm-mali/src/parent_device.h"
#include "src/graphics/drivers/msd-arm-mali/src/registers.h"

namespace {
class MaliMockMmioBase : public magma::PlatformMmio {
 public:
  virtual ~MaliMockMmioBase() {
    free(reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(addr())));
  }

  uint64_t physical_address() override { return 0; }

 protected:
  MaliMockMmioBase(void* addr, size_t size)
      : magma::PlatformMmio(reinterpret_cast<MMIO_PTR void*>(reinterpret_cast<uintptr_t>(addr)),
                            size) {}
};

using MaliMockMmio = mali::RegisterIoAdapter<MaliMockMmioBase>;

std::unique_ptr<MaliMockMmio> CreateMockMmio(size_t size) {
  void* data = calloc(1, size);
  return std::make_unique<MaliMockMmio>(data, size);
}

class FakePlatformInterrupt : public magma::PlatformInterrupt {
 public:
  void Signal() override {
    std::lock_guard<std::mutex> lock(lock_);
    signaled_ = true;
    cond_.notify_all();
  }
  bool Wait() override {
    std::unique_lock<std::mutex> lock(lock_);
    cond_.wait(lock, [this]() { return signaled_; });

    return true;
  }
  uint64_t global_id() const override { return 0; }
  void Complete() override {}
  void Ack() override {}
  bool Bind(magma::PlatformPort* port, uint64_t key) override { return true; }
  bool Unbind(magma::PlatformPort* port) override { return true; }

  uint64_t GetMicrosecondsSinceLastInterrupt() override { return 0; }

 private:
  std::mutex lock_;
  std::condition_variable cond_;
  bool signaled_ = false;
};

class FakeParentDevice : public ParentDevice {
 public:
  explicit FakeParentDevice(bool suspend_enabled = false) : suspend_enabled_(suspend_enabled) {}

  bool SetThreadRole(const char* role_name) override { return true; }
  zx::bti GetBusTransactionInitiator() override { return zx::bti(); }

  std::unique_ptr<magma::PlatformMmio> CpuMapMmio(unsigned int index) override {
    auto mmio = CreateMockMmio(1024 * 1024);

    // Initialize with the S905D3 GPU ID so protected memory can be enabled.
    registers::GpuId::Get().FromValue(1888681984).WriteTo(mmio.get());
    // Initialize MMIO with enough correct values that the driver can load.
    mmio->Write32(0xff, GpuFeatures::kAsPresentOffset);
    return mmio;
  }

  std::unique_ptr<magma::PlatformInterrupt> RegisterInterrupt(unsigned int index) override {
    return std::make_unique<FakePlatformInterrupt>();
  }
  zx::result<fdf::ClientEnd<fuchsia_hardware_gpu_mali::ArmMali>> ConnectToMaliRuntimeProtocol()
      override {
    return zx::error(ZX_ERR_INTERNAL);
  }
  bool suspend_enabled() override { return suspend_enabled_; }
  void set_suspend_enabled(bool enabled) { suspend_enabled_ = enabled; }
  std::shared_ptr<fdf::Namespace> incoming() override { return nullptr; }
  magma::PlatformDevice* GetPlatformDevice() override { return nullptr; }

 private:
  fidl::WireSyncClient<fuchsia_hardware_platform_device::Device> pdev_;
  bool suspend_enabled_ = false;
};

class ArmMaliServer : public fdf::WireServer<fuchsia_hardware_gpu_mali::ArmMali> {
 public:
  void GetProperties(fdf::Arena& arena, GetPropertiesCompleter::Sync& completer) override {
    completer.buffer(arena).Reply(fuchsia_hardware_gpu_mali::wire::MaliProperties::Builder(arena)
                                      .supports_protected_mode(true)
                                      .use_protected_mode_callbacks(use_protected_mode_callbacks_)
                                      .Build());
  }
  void EnterProtectedMode(fdf::Arena& arena,
                          EnterProtectedModeCompleter::Sync& completer) override {
    got_enter_protected_mode_ = true;
    if (fail_enter_protected_mode_) {
      completer.buffer(arena).ReplyError(ZX_ERR_INTERNAL);
      return;
    }
    if (register_io_ && set_protected_mode_active_) {
      registers::GpuStatus::Get().FromValue(0).set_protected_mode_active(1).WriteTo(register_io_);
    }
    completer.buffer(arena).ReplySuccess();
  }
  void StartExitProtectedMode(fdf::Arena& arena,
                              StartExitProtectedModeCompleter::Sync& completer) override {
    got_start_exit_protected_mode_ = true;
    if (fail_start_exit_protected_mode_) {
      completer.buffer(arena).ReplyError(ZX_ERR_INTERNAL);
      return;
    }
    if (register_io_) {
      registers::GpuStatus::Get().FromValue(0).set_protected_mode_active(0).WriteTo(register_io_);
    }
    completer.buffer(arena).ReplySuccess();
  }
  void FinishExitProtectedMode(fdf::Arena& arena,
                               FinishExitProtectedModeCompleter::Sync& completer) override {
    got_finish_exit_protected_mode_ = true;
    completer.buffer(arena).ReplySuccess();
  }

  bool use_protected_mode_callbacks_ = false;
  bool fail_enter_protected_mode_ = false;
  bool fail_start_exit_protected_mode_ = false;
  bool set_protected_mode_active_ = true;
  mali::RegisterIo* register_io_ = nullptr;

  bool got_enter_protected_mode_ = false;
  bool got_start_exit_protected_mode_ = false;
  bool got_finish_exit_protected_mode_ = false;
};

class FakeParentDeviceWithProtocol : public FakeParentDevice {
 public:
  explicit FakeParentDeviceWithProtocol(fdf_dispatcher_t* dispatcher, ArmMaliServer* server)
      : dispatcher_(dispatcher), server_(server) {}

  zx::result<fdf::ClientEnd<fuchsia_hardware_gpu_mali::ArmMali>> ConnectToMaliRuntimeProtocol()
      override {
    auto endpoints =
        fdf::CreateEndpoints<fuchsia_hardware_gpu_mali::Service::ArmMali::ProtocolType>();
    if (!endpoints.is_ok()) {
      return endpoints.take_error();
    }

    fdf::BindServer(dispatcher_, std::move(endpoints->server), server_);
    return zx::ok(std::move(endpoints->client));
  }

 private:
  fdf_dispatcher_t* dispatcher_{};
  ArmMaliServer* server_;
};

}  // namespace

// These tests are unit testing the functionality of MsdArmDevice.
// All of these tests instantiate the device in test mode, that is without the device thread active,
// and with no hardware backing it.
class TestNonHardwareMsdArmDevice {
 public:
  static std::tuple<std::unique_ptr<MsdArmDevice>, std::unique_ptr<FakeParentDevice>>
  MakeTestDevice() {
    auto device = std::make_unique<MsdArmDevice>();
    auto parent = std::make_unique<FakeParentDevice>();
    device->Init(parent.get(), std::make_unique<MockBusMapper>());
    return {std::move(device), std::move(parent)};
  }

  void MockDump() {
    auto reg_io = std::make_unique<mali::RegisterIo>(MockMmio::Create(1024 * 1024));

    uint32_t offset = static_cast<uint32_t>(registers::CoreReadyState::CoreType::kShader) +
                      static_cast<uint32_t>(registers::CoreReadyState::StatusType::kReady);
    reg_io->Write32(2, offset);
    reg_io->Write32(5, offset + 4);

    static constexpr uint64_t kFaultAddress = 0xffffffff88888888lu;
    registers::GpuFaultAddress::Get().FromValue(kFaultAddress).WriteTo(reg_io.get());
    registers::GpuFaultStatus::Get().FromValue(5).WriteTo(reg_io.get());
    registers::JobIrqFlags::GetRawStat().FromValue(0).set_failed_slots(1).WriteTo(reg_io.get());

    registers::AsRegisters(7).Status().FromValue(5).WriteTo(reg_io.get());
    registers::AsRegisters(7).FaultStatus().FromValue(12).WriteTo(reg_io.get());
    registers::AsRegisters(7).FaultAddress().FromValue(kFaultAddress).WriteTo(reg_io.get());
    registers::JobSlotRegisters(2).Status().FromValue(10).WriteTo(reg_io.get());
    registers::JobSlotRegisters(1).Head().FromValue(9).WriteTo(reg_io.get());
    registers::JobSlotRegisters(0).Tail().FromValue(8).WriteTo(reg_io.get());
    registers::JobSlotRegisters(0).Config().FromValue(7).WriteTo(reg_io.get());

    MsdArmDevice::DumpState dump_state;
    GpuFeatures features;
    features.address_space_count = 9;
    features.job_slot_count = 7;
    MsdArmDevice::DumpRegisters(features, reg_io.get(), &dump_state);
    bool found = false;
    for (auto& pstate : dump_state.power_states) {
      if (std::string("Shader") == pstate.core_type && std::string("Ready") == pstate.status_type) {
        EXPECT_EQ(0x500000002ul, pstate.bitmask);
        found = true;
      }
    }
    EXPECT_EQ(5u, dump_state.gpu_fault_status);
    EXPECT_EQ(kFaultAddress, dump_state.gpu_fault_address);
    EXPECT_EQ(5u, dump_state.address_space_status[7].status);
    EXPECT_EQ(12u, dump_state.address_space_status[7].fault_status);
    EXPECT_EQ(kFaultAddress, dump_state.address_space_status[7].fault_address);
    EXPECT_EQ(10u, dump_state.job_slot_status[2].status);
    EXPECT_EQ(9u, dump_state.job_slot_status[1].head);
    EXPECT_EQ(8u, dump_state.job_slot_status[0].tail);
    EXPECT_EQ(7u, dump_state.job_slot_status[0].config);
    EXPECT_TRUE(found);
    EXPECT_EQ(1u << 16, dump_state.job_irq_rawstat);
  }

  void ProcessRequest() {
    auto [device, parent] = MakeTestDevice();
    ASSERT_NE(device, nullptr);

    class TestRequest : public DeviceRequest {
     public:
      TestRequest(std::shared_ptr<bool> processing_complete)
          : processing_complete_(processing_complete) {}

     protected:
      magma::Status Process(MsdArmDevice* device) override {
        *processing_complete_ = true;
        return MAGMA_STATUS_OK;
      }

     private:
      std::shared_ptr<bool> processing_complete_;
    };

    auto processing_complete = std::make_shared<bool>(false);

    auto request = std::make_unique<TestRequest>(processing_complete);
    request->ProcessAndReply(device.get());

    EXPECT_TRUE(processing_complete);
  }

  // Check that if there's a waiting request for the device thread and it's
  // descheduled for a long time for some reason that it doesn't immediately
  // think the GPU's hung before processing the request.
  void HangTimerRequest() {
    auto [device, parent] = MakeTestDevice();

    ASSERT_NE(device, nullptr);

    class FakeJobScheduler : public JobScheduler {
     public:
      FakeJobScheduler(Owner* owner) : JobScheduler(owner, 3) {}
      ~FakeJobScheduler() override {}
      Clock::time_point GetCurrentTimeoutPoint() override {
        if (got_timeout_check_)
          return Clock::time_point::max();
        got_timeout_check_ = true;
        return Clock::now() - std::chrono::seconds(1);
      }
      void HandleTimedOutAtoms() override {
        // The first hang check should be aborted since the semaphore pretended to
        // be scheduled.
        EXPECT_TRUE(false);
      }

     private:
      bool got_timeout_check_ = false;
    };
    device->scheduler_ = std::make_unique<FakeJobScheduler>(device.get());
    device->timeout_sources_.clear();
    device->timeout_sources_.push_back(device->scheduler_.get());

    class FakeSemaphore : public magma::PlatformSemaphore {
     public:
      FakeSemaphore() : real_semaphore_(magma::PlatformSemaphore::Create()) {}
      void Signal() override {
        if (signal_count_++ > 0) {
          // After the first one we need to pass through a signal to ensure
          // the device thread receives its shutdown signal.
          real_semaphore_->Signal();
        }
      }

      void Reset() override {}

      magma::Status WaitNoReset(uint64_t timeout_ms) override {
        // After one time through the loop, pretend that the semaphore is signaled.
        real_semaphore_->Signal();
        return MAGMA_STATUS_OK;
      }

      magma::Status Wait(uint64_t timeout_ms) override { return MAGMA_STATUS_OK; }

      bool WaitAsync(magma::PlatformPort* port, uint64_t key) override {
        return real_semaphore_->WaitAsync(port, key);
      }

      void set_local_id(uint64_t id) override {}

      uint64_t id() const override { return real_semaphore_->id(); }
      uint64_t global_id() const override { return real_semaphore_->global_id(); }

      bool duplicate_handle(uint32_t* handle_out) const override {
        return real_semaphore_->duplicate_handle(handle_out);
      }
#if defined(__Fuchsia__)
      bool duplicate_handle(zx::handle* handle_out) const override {
        return real_semaphore_->duplicate_handle(handle_out);
      }
      zx_signals_t GetZxSignal() const override { return real_semaphore_->GetZxSignal(); }
#endif

     private:
      std::unique_ptr<magma::PlatformSemaphore> real_semaphore_;
      uint32_t signal_count_ = 0;
    };
    auto semaphore = std::make_unique<FakeSemaphore>();
    device->device_request_semaphore_ = std::move(semaphore);

    class TestRequest : public DeviceRequest {
     public:
      TestRequest(std::shared_ptr<std::atomic_bool> processing_complete)
          : processing_complete_(processing_complete) {}
      ~TestRequest() {}

     protected:
      magma::Status Process(MsdArmDevice* device) override {
        *processing_complete_ = true;
        return MAGMA_STATUS_OK;
      }

     private:
      std::shared_ptr<std::atomic_bool> processing_complete_;
    };

    auto processing_complete = std::make_shared<std::atomic_bool>(false);

    std::thread device_thread([&device = device]() { device->DeviceThreadLoop(); });
    auto request = std::make_unique<TestRequest>(processing_complete);
    device->EnqueueDeviceRequest(std::move(request));
    while (!*processing_complete)
      ;
    device->device_thread_quit_flag_ = true;
    device->device_request_semaphore_->Signal();
    device_thread.join();
    device.reset();

    EXPECT_TRUE(processing_complete);
  }

  void MockExecuteAtom() {
    auto [device, parent] = MakeTestDevice();
    EXPECT_NE(device, nullptr);
    auto reg_io = device->register_io_.get();
    auto connection = MsdArmConnection::Create(0, device.get());

    auto null_atom =
        std::make_unique<MsdArmAtom>(connection, 0, 0, 0, magma_arm_mali_user_data(), 0);
    device->scheduler_->EnqueueAtom(std::move(null_atom));
    device->scheduler_->TryToSchedule();

    // Atom has 0 job chain address and should be thrown out.
    EXPECT_EQ(0u, device->scheduler_->GetAtomListSize());

    MsdArmAtom atom(connection, 5, 0, 0, magma_arm_mali_user_data(), 0);
    atom.set_require_cycle_counter();
    device->ExecuteAtomOnDevice(&atom, reg_io);
    EXPECT_EQ(registers::GpuCommand::kCmdCycleCountStart,
              reg_io->Read32(registers::GpuCommand::kOffset));

    constexpr uint32_t kJobSlot = 1;
    auto connection1 = MsdArmConnection::Create(0, device.get());
    MsdArmAtom atom1(connection1, 100, kJobSlot, 0, magma_arm_mali_user_data(), 0);

    device->ExecuteAtomOnDevice(&atom1, reg_io);

    registers::JobSlotRegisters regs(kJobSlot);
    EXPECT_EQ(0xffffffffffffffffu, regs.AffinityNext().ReadFrom(reg_io).reg_value());
    EXPECT_EQ(100u, regs.HeadNext().ReadFrom(reg_io).reg_value());
    constexpr uint32_t kCommandStart = registers::JobSlotCommand::kCommandStart;
    EXPECT_EQ(kCommandStart, regs.CommandNext().ReadFrom(reg_io).reg_value());
    auto config_next = regs.ConfigNext().ReadFrom(reg_io);

    // connection should get address slot 0, and connection1 should get
    // slot 1.
    EXPECT_EQ(1u, config_next.address_space());
    EXPECT_EQ(1u, config_next.start_flush_clean());
    EXPECT_EQ(1u, config_next.start_flush_invalidate());
    EXPECT_EQ(0u, config_next.job_chain_flag());
    EXPECT_EQ(1u, config_next.end_flush_clean());
    EXPECT_EQ(1u, config_next.end_flush_invalidate());
    EXPECT_EQ(0u, config_next.enable_flush_reduction());
    EXPECT_EQ(0u, config_next.disable_descriptor_write_back());
    EXPECT_EQ(8u, config_next.thread_priority());

    EXPECT_EQ(registers::GpuCommand::kCmdCycleCountStart,
              reg_io->Read32(registers::GpuCommand::kOffset));
    device->AtomCompleted(&atom, kArmMaliResultSuccess);
    EXPECT_EQ(registers::GpuCommand::kCmdCycleCountStop,
              reg_io->Read32(registers::GpuCommand::kOffset));
  }

  void MockInitializeQuirks() {
    auto reg_io = std::make_unique<mali::RegisterIo>(MockMmio::Create(1024 * 1024));
    GpuFeatures features;
    features.gpu_id.set_reg_value(0x72120000);

    MsdArmDevice::InitializeHardwareQuirks(&features, reg_io.get());
    EXPECT_EQ(1u << 17, reg_io->Read32(0xf04));
    features.gpu_id.set_reg_value(0x08201000);  // T820 R1P0
    MsdArmDevice::InitializeHardwareQuirks(&features, reg_io.get());
    EXPECT_EQ(1u << 16, reg_io->Read32(0xf04));
    features.gpu_id.set_reg_value(0x9990000);
    MsdArmDevice::InitializeHardwareQuirks(&features, reg_io.get());
    EXPECT_EQ(0u, reg_io->Read32(0xf04));
  }

  void Inspect() {
    auto driver = MsdArmDriver::MsdCreate();
    auto parent = std::make_unique<FakeParentDevice>();
    auto device = driver->CreateDeviceForTesting(parent.get(), std::make_unique<MockBusMapper>());
    ASSERT_TRUE(device);

    constexpr uint64_t kClientId = 123456;
    auto connection = device->MsdOpen(kClientId);
    ASSERT_TRUE(connection);
    auto hierarchy = inspect::ReadFromVmo(driver->MsdDuplicateInspector()->DuplicateVmo());
    auto* dev_node = hierarchy.value().GetByPath({"msd-arm-mali", "device"});
    ASSERT_TRUE(dev_node);
    const auto& children = dev_node->children();
    ASSERT_LE(1u, children.size());
    bool found_child = false;
    for (auto& child : children) {
      if (child.name().find("connection-") != std::string::npos) {
        auto client_id_prop = child.node().get_property<inspect::UintPropertyValue>("client_id");
        ASSERT_TRUE(client_id_prop);
        EXPECT_EQ(kClientId, client_id_prop->value());
        found_child = true;
        break;
      }
    }
    EXPECT_TRUE(found_child);
  }

  void MaliProtocol() {
    auto driver = MsdArmDriver::MsdCreate();
    auto parent = std::make_unique<FakeParentDevice>();
    auto device = driver->CreateDeviceForTesting(parent.get(), std::make_unique<MockBusMapper>());
    ASSERT_TRUE(device);
    EXPECT_FALSE(device->NdtIsProtectedModeSupported());

    ArmMaliServer server;
    libsync::Completion server_completion;
    auto dispatcher = fdf::SynchronizedDispatcher::Create(
        {}, "mali_server_test", [&](fdf_dispatcher_t*) { server_completion.Signal(); });
    ASSERT_FALSE(dispatcher.is_error()) << dispatcher.status_string();

    auto parent_with_protocol =
        std::make_unique<FakeParentDeviceWithProtocol>(dispatcher->get(), &server);
    device = driver->CreateDeviceForTesting(parent_with_protocol.get(),
                                            std::make_unique<MockBusMapper>());
    EXPECT_TRUE(device->NdtIsProtectedModeSupported());
    dispatcher->ShutdownAsync();
    server_completion.Wait();
    device.reset();
  }

  void ResetOnStart() {
    auto driver = MsdArmDriver::MsdCreate();
    auto parent = std::make_unique<FakeParentDevice>();
    auto device = driver->CreateDeviceForTesting(parent.get(), std::make_unique<MockBusMapper>());
    ASSERT_TRUE(device);

    EXPECT_EQ(registers::GpuCommand::kCmdSoftReset,
              device->register_io_->Read32(registers::GpuCommand::kOffset));
  }

  void ProtectedCallbacks() {
    auto driver = MsdArmDriver::MsdCreate();
    ArmMaliServer server;
    server.use_protected_mode_callbacks_ = true;
    libsync::Completion server_completion;
    auto dispatcher = fdf::SynchronizedDispatcher::Create(
        {}, "mali_server_test", [&](fdf_dispatcher_t*) { server_completion.Signal(); });
    ASSERT_FALSE(dispatcher.is_error()) << dispatcher.status_string();

    auto parent_with_protocol =
        std::make_unique<FakeParentDeviceWithProtocol>(dispatcher->get(), &server);
    auto device = driver->CreateDeviceForTesting(parent_with_protocol.get(),
                                                 std::make_unique<MockBusMapper>());
    ASSERT_TRUE(device);
    EXPECT_TRUE(device->NdtIsProtectedModeSupported());
    EXPECT_TRUE(server.got_start_exit_protected_mode_);
    EXPECT_TRUE(device->exiting_protected_mode_flag_);
    device->HandleResetInterrupt();
    EXPECT_FALSE(device->exiting_protected_mode_flag_);
    EXPECT_TRUE(server.got_finish_exit_protected_mode_);
    // Callbacks should have been used instead of a soft stop command.
    EXPECT_EQ(0u, device->register_io_->Read32(registers::GpuCommand::kOffset));
    dispatcher->ShutdownAsync();
    server_completion.Wait();
  }

  void DevicePropertiesQuery() {
    auto [device, parent] = MakeTestDevice();
    uint32_t handle;
    auto result = device->NdtQueryReturnsBuffer(kMsdArmVendorQueryDeviceProperties, &handle);
    EXPECT_EQ(MAGMA_STATUS_OK, result);

    zx::vmo vmo(handle);
    size_t size;
    EXPECT_EQ(ZX_OK, vmo.get_size(&size));
    zx_vaddr_t vaddr;
    // Check that mapping for write doesn't work.
    EXPECT_NE(ZX_OK, zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0, size,
                                                &vaddr));

    // magma::PlatformBuffer::MapCpu always maps R+W, so we need to use raw zx primitives instead.
    EXPECT_EQ(ZX_OK, zx::vmar::root_self()->map(ZX_VM_PERM_READ, 0, vmo, 0, size, &vaddr));
    auto header = reinterpret_cast<magma_arm_mali_device_properties_return_header*>(vaddr);
    EXPECT_EQ(header->header_size, sizeof(*header));
    EXPECT_LT(0u, header->entry_count);
    auto entries = reinterpret_cast<magma_arm_mali_device_properties_return_entry*>(header + 1);

    // Check that entries are sorted.
    for (size_t i = 1; i < header->entry_count; i++) {
      EXPECT_LT(entries[i - 1].id, entries[i].id);
    }

    EXPECT_EQ(ZX_OK, zx::vmar::root_self()->unmap(vaddr, size));
  }

  void EnterProtectedModeErrorHandling() {
    auto [unsupported_device, parent] = MakeTestDevice();
    ASSERT_NE(unsupported_device, nullptr);
    EXPECT_FALSE(unsupported_device->EnterProtectedMode());
    EXPECT_FALSE(unsupported_device->perf_counters_->force_disabled());

    auto driver = MsdArmDriver::MsdCreate();
    ArmMaliServer server;
    server.use_protected_mode_callbacks_ = true;
    ArmMaliServer non_callback_server;
    non_callback_server.use_protected_mode_callbacks_ = false;
    libsync::Completion server_completion;
    auto dispatcher = fdf::SynchronizedDispatcher::Create(
        {}, "mali_server_test", [&](fdf_dispatcher_t*) { server_completion.Signal(); });
    ASSERT_FALSE(dispatcher.is_error()) << dispatcher.status_string();
    auto shutdown_dispatcher = fit::defer([&] {
      dispatcher->ShutdownAsync();
      server_completion.Wait();
    });

    // Declared before |device| so the RegisterIo hook owned by |device| never holds dangling
    // pointers during teardown (including on early ASSERT failures).
    bool allow_shader_ready = false;
    uint32_t cache_clean_count = 0;
    uint32_t shader_power_off_count = 0;

    auto parent_with_protocol =
        std::make_unique<FakeParentDeviceWithProtocol>(dispatcher->get(), &server);
    auto device = driver->CreateDeviceForTesting(parent_with_protocol.get(),
                                                 std::make_unique<MockBusMapper>());
    ASSERT_TRUE(device);
    device->power_manager_ = std::make_unique<PowerManager>(device.get(), 1);
    server.register_io_ = device->register_io_.get();

    static constexpr uint32_t kShaderReadyOffset =
        static_cast<uint32_t>(registers::CoreReadyState::CoreType::kShader) +
        static_cast<uint32_t>(registers::CoreReadyState::StatusType::kReady);
    static constexpr uint32_t kShaderPowerOnOffset =
        static_cast<uint32_t>(registers::CoreReadyState::CoreType::kShader) +
        static_cast<uint32_t>(registers::CoreReadyState::ActionType::kActionPowerOn);
    static constexpr uint32_t kShaderPowerOffOffset =
        static_cast<uint32_t>(registers::CoreReadyState::CoreType::kShader) +
        static_cast<uint32_t>(registers::CoreReadyState::ActionType::kActionPowerOff);

    auto expect_enter_fails = [&](bool expect_smc) {
      server.got_enter_protected_mode_ = false;
      server.got_start_exit_protected_mode_ = false;
      cache_clean_count = 0;
      shader_power_off_count = 0;
      EXPECT_FALSE(device->EnterProtectedMode());
      EXPECT_EQ(expect_smc, server.got_enter_protected_mode_);
      EXPECT_TRUE(server.got_start_exit_protected_mode_);
      EXPECT_FALSE(device->IsInProtectedMode());
      EXPECT_FALSE(device->perf_counters_->force_disabled());
    };

    // 1. PowerDownShaders() fails (still attempts FlushL2() before ResetDevice()), 2. FlushL2()
    // fails.
    device->register_io_->Write32(0, registers::GpuCommand::kOffset);
    device->register_io_->Write32(1, kShaderReadyOffset);
    expect_enter_fails(false);
    EXPECT_EQ(registers::GpuCommand::kCmdCleanAndInvalidateCaches,
              device->register_io_->Read32(registers::GpuCommand::kOffset));
    device->register_io_->Write32(0, kShaderReadyOffset);
    expect_enter_fails(false);

    // Simulate GPU hardware responses for MMIO commands under MockMmio, where no GPU or IRQ thread
    // is running: signal cache_clean_semaphore_ when FlushL2() issues a cache clean command, clear
    // shader ready state on power-off, and optionally mark shaders ready when EnableAllCores()
    // powers them on.
    class ProtectedModeHook : public magma::RegisterIo::Hook {
     public:
      ProtectedModeHook(MsdArmDevice* dev, bool* allow_ready, uint32_t* cache_clean_count,
                        uint32_t* shader_power_off_count)
          : dev_(dev),
            allow_ready_(allow_ready),
            cache_clean_count_(cache_clean_count),
            shader_power_off_count_(shader_power_off_count) {}
      void Write32(uint32_t val, uint32_t offset) override {
        if (offset == registers::GpuCommand::kOffset &&
            val == registers::GpuCommand::kCmdCleanAndInvalidateCaches) {
          (*cache_clean_count_)++;
          dev_->cache_clean_semaphore_->Signal();
        } else if (offset == kShaderPowerOffOffset) {
          (*shader_power_off_count_)++;
          dev_->register_io_->mmio()->Write32(0, kShaderReadyOffset);
        } else if (offset == kShaderPowerOnOffset && *allow_ready_) {
          dev_->register_io_->mmio()->Write32(val, kShaderReadyOffset);
        }
      }
      void Read32(uint32_t val, uint32_t offset) override {}
      void Read64(uint64_t val, uint32_t offset) override {}
      MsdArmDevice* dev_;
      bool* allow_ready_;
      uint32_t* cache_clean_count_;
      uint32_t* shader_power_off_count_;
    };

    device->register_io_->InstallHook(std::make_unique<ProtectedModeHook>(
        device.get(), &allow_shader_ready, &cache_clean_count, &shader_power_off_count));

    // 3. EnterProtectedMode IPC fails -> ResetDevice() runs without a second FlushL2().
    server.fail_enter_protected_mode_ = true;
    expect_enter_fails(true);
    EXPECT_EQ(1u, cache_clean_count);

    // 4. WaitForShaderReady() fails after IPC succeeds -> full ExitProtectedMode() runs FlushL2()
    // again before StartExitProtectedMode().
    server.fail_enter_protected_mode_ = false;
    expect_enter_fails(true);
    EXPECT_EQ(2u, cache_clean_count);

    // 5. WaitForProtectedMode(true) times out after IPC and WaitForShaderReady() succeed -> full
    // ExitProtectedMode() powers down shaders and flushes L2 again before StartExitProtectedMode().
    allow_shader_ready = true;
    server.set_protected_mode_active_ = false;
    expect_enter_fails(true);
    EXPECT_EQ(2u, cache_clean_count);
    EXPECT_EQ(1u, shader_power_off_count);

    // 6. EnterProtectedMode IPC fails and recovery StartExitProtectedMode() also fails ->
    // exiting_protected_mode_flag_ is cleared, shaders are re-enabled, and perf counters are
    // restored while still unprotected.
    server.fail_enter_protected_mode_ = true;
    server.fail_start_exit_protected_mode_ = true;
    allow_shader_ready = true;
    device->register_io_->Write32(1, kShaderReadyOffset);
    expect_enter_fails(true);
    EXPECT_FALSE(device->exiting_protected_mode_flag_);
    EXPECT_EQ(1u, device->register_io_->Read32(kShaderReadyOffset));
    server.fail_enter_protected_mode_ = false;
    server.fail_start_exit_protected_mode_ = false;

    // 7. All steps succeed: enters protected mode without triggering failure reset.
    server.set_protected_mode_active_ = true;
    server.got_enter_protected_mode_ = false;
    server.got_start_exit_protected_mode_ = false;
    cache_clean_count = 0;
    shader_power_off_count = 0;
    EXPECT_TRUE(device->EnterProtectedMode());
    EXPECT_TRUE(server.got_enter_protected_mode_);
    EXPECT_FALSE(server.got_start_exit_protected_mode_);
    EXPECT_EQ(1u, cache_clean_count);
    EXPECT_EQ(1u, shader_power_off_count);
    EXPECT_TRUE(device->IsInProtectedMode());
    EXPECT_TRUE(device->perf_counters_->force_disabled());

    // 8. ExitProtectedMode() fails when StartExitProtectedMode() fails -> clears
    // exiting_protected_mode_flag_, re-enables shaders, and keeps perf counters force-disabled
    // while still in protected mode; subsequent ExitProtectedMode() succeeds.
    server.fail_start_exit_protected_mode_ = true;
    EXPECT_FALSE(device->ExitProtectedMode());
    EXPECT_FALSE(device->exiting_protected_mode_flag_);
    EXPECT_EQ(1u, device->register_io_->Read32(kShaderReadyOffset));
    EXPECT_TRUE(device->IsInProtectedMode());
    EXPECT_TRUE(device->perf_counters_->force_disabled());

    server.fail_start_exit_protected_mode_ = false;
    EXPECT_TRUE(device->ExitProtectedMode());
    EXPECT_FALSE(device->IsInProtectedMode());
    EXPECT_FALSE(device->perf_counters_->force_disabled());

    // 9. Non-callback path: WaitForProtectedMode(true) times out -> clears cached address
    // mappings and soft-resets hardware; then succeeds when protected_mode_active is set.
    auto non_callback_parent =
        std::make_unique<FakeParentDeviceWithProtocol>(dispatcher->get(), &non_callback_server);
    auto non_callback_device = driver->CreateDeviceForTesting(non_callback_parent.get(),
                                                              std::make_unique<MockBusMapper>());
    ASSERT_TRUE(non_callback_device);

    auto connection = non_callback_device->NdtOpenArmConnection(1);
    ASSERT_TRUE(connection);
    {
      auto mapping =
          non_callback_device->address_manager_->AllocateMappingForAddressSpace(connection);
      ASSERT_TRUE(mapping);
      EXPECT_EQ(0u, mapping->slot_number());
    }
    EXPECT_NE(0u, registers::AsRegisters(0)
                      .TranslationTable()
                      .ReadFrom(non_callback_device->register_io_.get())
                      .reg_value());

    EXPECT_FALSE(non_callback_device->EnterProtectedMode());
    EXPECT_EQ(registers::GpuCommand::kCmdSoftReset,
              non_callback_device->register_io_->Read32(registers::GpuCommand::kOffset));
    EXPECT_EQ(0u, registers::AsRegisters(0)
                      .TranslationTable()
                      .ReadFrom(non_callback_device->register_io_.get())
                      .reg_value());
    EXPECT_FALSE(non_callback_device->IsInProtectedMode());
    EXPECT_FALSE(non_callback_device->perf_counters_->force_disabled());

    // Simulate GPU hardware transitioning into protected mode when kCmdSetProtectedMode is
    // written under MockMmio so WaitForProtectedMode(true) succeeds on the non-callback path.
    class NonCallbackProtectedModeHook : public magma::RegisterIo::Hook {
     public:
      explicit NonCallbackProtectedModeHook(MsdArmDevice* dev) : dev_(dev) {}
      void Write32(uint32_t val, uint32_t offset) override {
        if (offset == registers::GpuCommand::kOffset &&
            val == registers::GpuCommand::kCmdSetProtectedMode) {
          dev_->register_io_->mmio()->Write32(
              registers::GpuStatus::Get().FromValue(0).set_protected_mode_active(1).reg_value(),
              registers::GpuStatus::Get().addr());
        }
      }
      void Read32(uint32_t val, uint32_t offset) override {}
      void Read64(uint64_t val, uint32_t offset) override {}
      MsdArmDevice* dev_;
    };
    non_callback_device->register_io_->InstallHook(
        std::make_unique<NonCallbackProtectedModeHook>(non_callback_device.get()));
    EXPECT_TRUE(non_callback_device->EnterProtectedMode());
    EXPECT_EQ(registers::GpuCommand::kCmdSetProtectedMode,
              non_callback_device->register_io_->Read32(registers::GpuCommand::kOffset));
    EXPECT_TRUE(non_callback_device->IsInProtectedMode());
    EXPECT_TRUE(non_callback_device->perf_counters_->force_disabled());
  }
};

class NonHardwareMsdArmDevice : public testing::Test {
  void SetUp() override { logger_harness_ = DriverLoggerHarness::Create(); }
  std::unique_ptr<DriverLoggerHarness> logger_harness_;
};

TEST_F(NonHardwareMsdArmDevice, MockDump) {
  TestNonHardwareMsdArmDevice test;
  test.MockDump();
}

TEST_F(NonHardwareMsdArmDevice, ProcessRequest) {
  TestNonHardwareMsdArmDevice test;
  test.ProcessRequest();
}

TEST_F(NonHardwareMsdArmDevice, HangTimerRequest) {
  TestNonHardwareMsdArmDevice test;
  test.HangTimerRequest();
}

TEST_F(NonHardwareMsdArmDevice, MockExecuteAtom) {
  TestNonHardwareMsdArmDevice test;
  test.MockExecuteAtom();
}

TEST_F(NonHardwareMsdArmDevice, MockInitializeQuirks) {
  TestNonHardwareMsdArmDevice test;
  test.MockInitializeQuirks();
}

TEST_F(NonHardwareMsdArmDevice, Inspect) {
  TestNonHardwareMsdArmDevice test;
  test.Inspect();
}

TEST_F(NonHardwareMsdArmDevice, MaliProtocol) {
  TestNonHardwareMsdArmDevice test;
  test.MaliProtocol();
}

TEST_F(NonHardwareMsdArmDevice, ResetOnStart) {
  TestNonHardwareMsdArmDevice test;
  test.ResetOnStart();
}

TEST_F(NonHardwareMsdArmDevice, ProtectedCallbacks) {
  TestNonHardwareMsdArmDevice test;
  test.ProtectedCallbacks();
}

TEST_F(NonHardwareMsdArmDevice, DevicePropertiesQuery) {
  TestNonHardwareMsdArmDevice test;
  test.DevicePropertiesQuery();
}

TEST_F(NonHardwareMsdArmDevice, EnterProtectedModeErrorHandling) {
  TestNonHardwareMsdArmDevice test;
  test.EnterProtectedModeErrorHandling();
}
