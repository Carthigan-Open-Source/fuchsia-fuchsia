// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/i2c/drivers/intel-i2c/intel-i2c-controller.h"

#include <fidl/fuchsia.driver.metadata/cpp/wire.h>
#include <fidl/fuchsia.hardware.acpi/cpp/wire.h>
#include <fidl/fuchsia.hardware.i2c.businfo/cpp/fidl.h>
#include <fidl/fuchsia.hardware.i2cimpl/cpp/driver/wire.h>
#include <fidl/fuchsia.hardware.pci/cpp/wire.h>
#include <fidl/fuchsia.io/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/default.h>
#include <lib/async_patterns/testing/cpp/dispatcher_bound.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/ddk/driver.h>
#include <lib/driver/mmio/cpp/mmio-buffer.h>
#include <lib/driver/pci/cpp/pci.h>
#include <lib/driver/runtime/testing/cpp/sync_helpers.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/fit/function.h>
#include <lib/zx/clock.h>
#include <lib/zx/interrupt.h>
#include <lib/zx/time.h>
#include <lib/zx/vmo.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/syscalls/object.h>
#include <zircon/types.h>

#include <cstddef>
#include <cstdint>
#include <memory>
#include <optional>
#include <string>
#include <vector>

#include <ddktl/metadata_server.h>
#include <gtest/gtest.h>

#include "src/devices/i2c/drivers/intel-i2c/binding.h"
#include "src/devices/lib/acpi/mock/mock-acpi.h"
#include "src/devices/pci/testing/pci_protocol_fake.h"
#include "src/devices/testing/mock-ddk/mock-device.h"
#include "src/lib/testing/predicates/status.h"

namespace intel_i2c {
namespace {

constexpr size_t kBar0Size = 0x1000;
constexpr const char* kMetadataServiceName =
    fuchsia_hardware_i2c_businfo::I2CBusMetadata::kSerializableName;

enum class MetadataMode : uint8_t {
  // Parent does not register the I2CBusMetadata service at all.
  kNotRegistered,
  // Parent exposes a directory without the I2CBusMetadata server, causing
  // GetPersistedMetadata() to fail with ZX_ERR_PEER_CLOSED.
  kPeerClosed,
  // Parent serves an unset MetadataServer whose GetPersistedMetadata() replies ZX_ERR_NOT_FOUND.
  kUnsetServer,
  // Parent serves valid I2CBusMetadata.
  kPresent,
  // Parent metadata server replies with ZX_ERR_INTERNAL.
  kServerError,
};

class ErrorMetadataServer final : public fidl::WireServer<fuchsia_driver_metadata::Metadata> {
 public:
  void GetPersistedMetadata(GetPersistedMetadataCompleter::Sync& completer) override {
    completer.ReplyError(ZX_ERR_INTERNAL);
  }
};

class IncomingNamespace {
 public:
  void Init(uint16_t device_id, MetadataMode metadata_mode,
            std::optional<fuchsia_hardware_i2c_businfo::I2CBusMetadata> metadata) {
    async_dispatcher_t* dispatcher = async_get_default_dispatcher();

    acpi_.SetEvaluateObject([](acpi::mock::Device::EvaluateObjectRequestView request,
                               acpi::mock::Device::EvaluateObjectCompleter::Sync& completer) {
      completer.ReplyError(fuchsia_hardware_acpi::wire::Status::kNotFound);
    });

    fuchsia_hardware_acpi::Service::InstanceHandler acpi_handler({
        .device = acpi_bindings_.CreateHandler(&acpi_, dispatcher, fidl::kIgnoreBindingClosure),
    });
    ZX_ASSERT(
        outgoing_.AddService<fuchsia_hardware_acpi::Service>(std::move(acpi_handler)).is_ok());

    pci_.SetDeviceInfo({
        .vendor_id = INTEL_VID,
        .device_id = device_id,
    });
    zx::vmo& bar0 = pci_.CreateBar(0, kBar0Size, /*is_mmio=*/true);
    zx::vmo bar0_dup;
    ZX_ASSERT(bar0.duplicate(ZX_RIGHT_SAME_RIGHTS, &bar0_dup) == ZX_OK);
    zx::result bar0_mmio =
        fdf::MmioBuffer::Create(0, kBar0Size, std::move(bar0_dup), ZX_CACHE_POLICY_UNCACHED_DEVICE);
    ZX_ASSERT(bar0_mmio.is_ok());
    bar0_mmio_ = std::move(*bar0_mmio);

    irq_ = &pci_.AddMsiInterrupt();

    fuchsia_hardware_pci::Service::InstanceHandler pci_handler({
        .device = pci_bindings_.CreateHandler(&pci_, dispatcher, fidl::kIgnoreBindingClosure),
    });
    ZX_ASSERT(outgoing_.AddService<fuchsia_hardware_pci::Service>(std::move(pci_handler)).is_ok());

    if (metadata_mode == MetadataMode::kPresent) {
      ZX_ASSERT(metadata.has_value());
      ZX_ASSERT(metadata_server_.SetMetadata(*metadata) == ZX_OK);
      ZX_ASSERT(metadata_server_.Serve(outgoing_, dispatcher) == ZX_OK);
    } else if (metadata_mode == MetadataMode::kUnsetServer) {
      ZX_ASSERT(metadata_server_.Serve(outgoing_, dispatcher) == ZX_OK);
    } else if (metadata_mode == MetadataMode::kServerError) {
      fuchsia_driver_metadata::Service::InstanceHandler handler({
          .metadata = error_metadata_bindings_.CreateHandler(&error_metadata_, dispatcher,
                                                             fidl::kIgnoreBindingClosure),
      });
      ZX_ASSERT(outgoing_.AddService(std::move(handler), kMetadataServiceName).is_ok());
    }
  }

  fidl::ClientEnd<fuchsia_io::Directory> ServeDirectory() {
    auto endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
    ZX_ASSERT(outgoing_.Serve(std::move(endpoints.server)).is_ok());
    return std::move(endpoints.client);
  }

  void TriggerStopDetectedIrq() {
    ZX_ASSERT(bar0_mmio_.has_value());
    bar0_mmio_->Write32(1u << kIntrStopDetection, offsetof(I2cRegs, intr_stat));
    ZX_ASSERT(TriggerIrq() == ZX_OK);
  }

  zx_status_t TriggerIrq() const {
    ZX_ASSERT(irq_ != nullptr);
    return irq_->trigger(0, zx::clock::get_boot());
  }

  bool AllMappedInterruptsFreed() const {
    ZX_ASSERT(irq_ != nullptr);
    zx_info_handle_count_t info{};
    ZX_ASSERT(irq_->get_info(ZX_INFO_HANDLE_COUNT, &info, sizeof(info), nullptr, nullptr) == ZX_OK);
    // Only FakePciProtocol's own interrupt handle should remain open.
    return info.handle_count == 1;
  }

 private:
  acpi::mock::Device acpi_;
  fidl::ServerBindingGroup<fuchsia_hardware_acpi::Device> acpi_bindings_;

  pci::FakePciProtocol pci_;
  std::optional<fdf::MmioBuffer> bar0_mmio_;
  zx::interrupt* irq_ = nullptr;
  fidl::ServerBindingGroup<fuchsia_hardware_pci::Device> pci_bindings_;

  ddk::MetadataServer<fuchsia_hardware_i2c_businfo::I2CBusMetadata> metadata_server_;
  ErrorMetadataServer error_metadata_;
  fidl::ServerBindingGroup<fuchsia_driver_metadata::Metadata> error_metadata_bindings_;

  // Declared last so the VFS tears down before the binding groups and server implementations.
  component::OutgoingDirectory outgoing_{async_get_default_dispatcher()};
};

class TestIntelI2cController : public IntelI2cController {
 public:
  explicit TestIntelI2cController(
      zx_device_t* parent,
      fit::function<zx_status_t(TestIntelI2cController&, const ddk::DeviceAddArgs&)>
          add_device_hook = nullptr)
      : IntelI2cController(parent), add_device_hook_(std::move(add_device_hook)) {}

  using IntelI2cController::Init;

  const std::vector<std::string>& fidl_service_offers() const { return fidl_service_offers_; }
  const std::vector<std::string>& runtime_service_offers() const { return runtime_service_offers_; }
  uint32_t device_flags() const { return device_flags_; }

 protected:
  zx_status_t AddDevice(const ddk::DeviceAddArgs& args) override {
    fidl_service_offers_.clear();
    for (size_t i = 0; i < args.get().fidl_service_offer_count; ++i) {
      fidl_service_offers_.emplace_back(args.get().fidl_service_offers[i]);
    }
    runtime_service_offers_.clear();
    for (size_t i = 0; i < args.get().runtime_service_offer_count; ++i) {
      runtime_service_offers_.emplace_back(args.get().runtime_service_offers[i]);
    }
    device_flags_ = args.get().flags;
    if (add_device_hook_) {
      return add_device_hook_(*this, args);
    }
    return IntelI2cController::AddDevice(args);
  }

 private:
  fit::function<zx_status_t(TestIntelI2cController&, const ddk::DeviceAddArgs&)> add_device_hook_;
  std::vector<std::string> fidl_service_offers_;
  std::vector<std::string> runtime_service_offers_;
  uint32_t device_flags_ = 0;
};

zx::result<fuchsia_hardware_i2c_businfo::I2CBusMetadata> ReadOutgoingMetadata(
    fidl::UnownedClientEnd<fuchsia_io::Directory> outgoing_dir) {
  const std::string path = std::string("svc/") + kMetadataServiceName + "/default/" +
                           fuchsia_driver_metadata::Service::Metadata::Name;
  zx::result client_end =
      component::ConnectAt<fuchsia_driver_metadata::Metadata>(outgoing_dir, path);
  if (client_end.is_error()) {
    return client_end.take_error();
  }
  fidl::WireSyncClient client(std::move(*client_end));
  fidl::WireResult result = client->GetPersistedMetadata();
  if (!result.ok()) {
    return zx::error(result.status());
  }
  if (result->is_error()) {
    return zx::error(result->error_value());
  }
  fit::result unpersisted = fidl::Unpersist<fuchsia_hardware_i2c_businfo::I2CBusMetadata>(
      result.value()->persisted_metadata.get());
  if (unpersisted.is_error()) {
    return zx::error(unpersisted.error_value().status());
  }
  return zx::ok(std::move(*unpersisted));
}

class IntelI2cControllerTest : public ::testing::Test {
 protected:
  void SetUp() override { ASSERT_OK(incoming_loop_.StartThread("intel-i2c-incoming")); }

  void TearDown() override { UnbindAndReleaseAllChildren(); }

  void SetupIncoming(
      uint16_t device_id, MetadataMode metadata_mode,
      std::optional<fuchsia_hardware_i2c_businfo::I2CBusMetadata> metadata = std::nullopt) {
    incoming_namespace_.SyncCall(&IncomingNamespace::Init, device_id, metadata_mode,
                                 std::move(metadata));
    parent_->AddFidlService(fuchsia_hardware_acpi::Service::Name,
                            incoming_namespace_.SyncCall(&IncomingNamespace::ServeDirectory),
                            "acpi");
    const char* pci_service_name = fuchsia_hardware_pci::Service::Name;
    parent_->AddFidlService(pci_service_name,
                            incoming_namespace_.SyncCall(&IncomingNamespace::ServeDirectory),
                            fdf::Pci::kFragmentName);
    if (metadata_mode != MetadataMode::kNotRegistered) {
      parent_->AddFidlService(kMetadataServiceName,
                              incoming_namespace_.SyncCall(&IncomingNamespace::ServeDirectory),
                              "default");
    }
  }

  void UnbindAndReleaseAllChildren() {
    while (parent_->child_count() > 0) {
      MockDevice* child = parent_->GetLatestChild();
      ASSERT_OK(fdf::RunOnDispatcherSync(driver_dispatcher_->async_dispatcher(), [&]() {
        child->UnbindOp();
        ASSERT_OK(child->WaitUntilUnbindReplyCalled());
        child->ReleaseOp();
      }));
    }
  }

  MockDevice* parent() { return parent_.get(); }
  async_patterns::TestDispatcherBound<IncomingNamespace>& incoming_namespace() {
    return incoming_namespace_;
  }
  async_dispatcher_t* driver_dispatcher() { return driver_dispatcher_->async_dispatcher(); }

 private:
  std::shared_ptr<MockDevice> parent_ = MockDevice::FakeRootParent();
  async::Loop incoming_loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
  async_patterns::TestDispatcherBound<IncomingNamespace> incoming_namespace_{
      incoming_loop_.dispatcher(), std::in_place};
  fdf::UnownedSynchronizedDispatcher driver_dispatcher_ =
      fdf_testing::DriverRuntime::GetInstance()->StartBackgroundDispatcher();
};

TEST_F(IntelI2cControllerTest, CreateWithAbsentMetadataService) {
  SetupIncoming(INTEL_SUNRISE_POINT_SERIALIO_I2C0_DID, MetadataMode::kNotRegistered);

  ASSERT_OK(fdf::RunOnDispatcherSync(
      driver_dispatcher(), [&]() { ASSERT_OK(IntelI2cController::Create(nullptr, parent())); }));

  ASSERT_EQ(parent()->child_count(), 1u);
  MockDevice* child = parent()->GetLatestChild();
  ASSERT_NE(child, nullptr);

  ASSERT_OK(fdf::RunOnDispatcherSync(driver_dispatcher(), [&]() {
    child->InitOp();
    ASSERT_OK(child->WaitUntilInitReplyCalled());
    ASSERT_OK(child->InitReplyCallStatus());
  }));

  // Outgoing directory should not be served when metadata is absent.
  EXPECT_FALSE(child->outgoing().is_valid());

  UnbindAndReleaseAllChildren();
  EXPECT_TRUE(incoming_namespace().SyncCall(&IncomingNamespace::AllMappedInterruptsFreed));
}

TEST_F(IntelI2cControllerTest, CreateWithPeerClosedMetadata) {
  SetupIncoming(INTEL_SUNRISE_POINT_SERIALIO_I2C1_DID, MetadataMode::kPeerClosed);

  TestIntelI2cController* raw_controller = nullptr;
  ASSERT_OK(fdf::RunOnDispatcherSync(driver_dispatcher(), [&]() {
    auto controller = std::make_unique<TestIntelI2cController>(parent());
    ASSERT_OK(controller->Init());
    raw_controller = controller.release();
  }));

  ASSERT_NE(raw_controller, nullptr);
  EXPECT_EQ(raw_controller->device_flags(), DEVICE_ADD_NON_BINDABLE);
  EXPECT_TRUE(raw_controller->fidl_service_offers().empty());
  EXPECT_TRUE(raw_controller->runtime_service_offers().empty());

  ASSERT_EQ(parent()->child_count(), 1u);
  MockDevice* child = parent()->GetLatestChild();
  ASSERT_NE(child, nullptr);

  ASSERT_OK(fdf::RunOnDispatcherSync(driver_dispatcher(), [&]() {
    child->InitOp();
    ASSERT_OK(child->WaitUntilInitReplyCalled());
    ASSERT_OK(child->InitReplyCallStatus());
  }));

  EXPECT_FALSE(child->outgoing().is_valid());

  UnbindAndReleaseAllChildren();
  EXPECT_TRUE(incoming_namespace().SyncCall(&IncomingNamespace::AllMappedInterruptsFreed));
}

TEST_F(IntelI2cControllerTest, CreateWithUnsetMetadataServer) {
  SetupIncoming(INTEL_SUNRISE_POINT_SERIALIO_I2C1_DID, MetadataMode::kUnsetServer);

  TestIntelI2cController* raw_controller = nullptr;
  ASSERT_OK(fdf::RunOnDispatcherSync(driver_dispatcher(), [&]() {
    auto controller = std::make_unique<TestIntelI2cController>(parent());
    ASSERT_OK(controller->Init());
    raw_controller = controller.release();
  }));

  ASSERT_NE(raw_controller, nullptr);
  EXPECT_EQ(raw_controller->device_flags(), DEVICE_ADD_NON_BINDABLE);
  EXPECT_TRUE(raw_controller->fidl_service_offers().empty());
  EXPECT_TRUE(raw_controller->runtime_service_offers().empty());

  ASSERT_EQ(parent()->child_count(), 1u);
  MockDevice* child = parent()->GetLatestChild();
  ASSERT_NE(child, nullptr);

  ASSERT_OK(fdf::RunOnDispatcherSync(driver_dispatcher(), [&]() {
    child->InitOp();
    ASSERT_OK(child->WaitUntilInitReplyCalled());
    ASSERT_OK(child->InitReplyCallStatus());
  }));

  EXPECT_FALSE(child->outgoing().is_valid());

  UnbindAndReleaseAllChildren();
  EXPECT_TRUE(incoming_namespace().SyncCall(&IncomingNamespace::AllMappedInterruptsFreed));
}

TEST_F(IntelI2cControllerTest, CreateWithValidMetadataForwardsAndOffers) {
  fuchsia_hardware_i2c_businfo::I2CBusMetadata expected_metadata{{
      .channels = std::vector<fuchsia_hardware_i2c_businfo::I2CChannel>{
          fuchsia_hardware_i2c_businfo::I2CChannel{{
              .address = 0x10,
              .is_bus_controller = false,
              .is_ten_bit = false,
              .bus_speed = kI2cMaxFastSpeedHz,
          }},
      },
      .bus_id = 1,
  }};
  SetupIncoming(INTEL_SUNRISE_POINT_SERIALIO_I2C0_DID, MetadataMode::kPresent, expected_metadata);

  TestIntelI2cController* raw_controller = nullptr;
  ASSERT_OK(fdf::RunOnDispatcherSync(driver_dispatcher(), [&]() {
    auto controller = std::make_unique<TestIntelI2cController>(parent());
    ASSERT_OK(controller->Init());
    raw_controller = controller.release();
  }));

  ASSERT_NE(raw_controller, nullptr);
  EXPECT_EQ(raw_controller->device_flags(), 0u);
  ASSERT_EQ(raw_controller->fidl_service_offers().size(), 1u);
  EXPECT_EQ(raw_controller->fidl_service_offers()[0], kMetadataServiceName);
  ASSERT_EQ(raw_controller->runtime_service_offers().size(), 1u);
  EXPECT_EQ(raw_controller->runtime_service_offers()[0], fuchsia_hardware_i2cimpl::Service::Name);

  ASSERT_EQ(parent()->child_count(), 1u);
  MockDevice* child = parent()->GetLatestChild();
  ASSERT_NE(child, nullptr);
  ASSERT_TRUE(child->outgoing().is_valid());

  ASSERT_OK(fdf::RunOnDispatcherSync(driver_dispatcher(), [&]() {
    child->InitOp();
    ASSERT_OK(child->WaitUntilInitReplyCalled());
    ASSERT_OK(child->InitReplyCallStatus());
  }));

  zx::result forwarded = ReadOutgoingMetadata(child->outgoing());
  ASSERT_OK(forwarded.status_value());
  EXPECT_EQ(*forwarded, expected_metadata);

  UnbindAndReleaseAllChildren();
  EXPECT_TRUE(incoming_namespace().SyncCall(&IncomingNamespace::AllMappedInterruptsFreed));
}

TEST_F(IntelI2cControllerTest, CreateFailsOnMetadataServerError) {
  SetupIncoming(INTEL_SUNRISE_POINT_SERIALIO_I2C0_DID, MetadataMode::kServerError);

  ASSERT_OK(fdf::RunOnDispatcherSync(driver_dispatcher(), [&]() {
    EXPECT_STATUS(IntelI2cController::Create(nullptr, parent()), ZX_ERR_INTERNAL);
  }));

  EXPECT_EQ(parent()->child_count(), 0u);
  EXPECT_TRUE(incoming_namespace().SyncCall(&IncomingNamespace::AllMappedInterruptsFreed));
  // Interrupt was never destroyed because the IRQ thread was not started before the error.
  EXPECT_OK(incoming_namespace().SyncCall(&IncomingNamespace::TriggerIrq));
}

TEST_F(IntelI2cControllerTest, CreateFailsOnUnsupportedDeviceId) {
  SetupIncoming(/*device_id=*/0x1234, MetadataMode::kNotRegistered);

  ASSERT_OK(fdf::RunOnDispatcherSync(driver_dispatcher(), [&]() {
    EXPECT_STATUS(IntelI2cController::Create(nullptr, parent()), ZX_ERR_NOT_SUPPORTED);
  }));

  EXPECT_EQ(parent()->child_count(), 0u);
  EXPECT_TRUE(incoming_namespace().SyncCall(&IncomingNamespace::AllMappedInterruptsFreed));
  // Interrupt was never destroyed because the IRQ thread was not started before the error.
  EXPECT_OK(incoming_namespace().SyncCall(&IncomingNamespace::TriggerIrq));
}

TEST_F(IntelI2cControllerTest, InitFailureAfterIrqThreadCreationStopsIrqThread) {
  SetupIncoming(INTEL_SUNRISE_POINT_SERIALIO_I2C0_DID, MetadataMode::kNotRegistered);

  bool add_device_called = false;
  ASSERT_OK(fdf::RunOnDispatcherSync(driver_dispatcher(), [&]() {
    auto controller = std::make_unique<TestIntelI2cController>(
        parent(), [&](TestIntelI2cController& dev, const ddk::DeviceAddArgs& args) -> zx_status_t {
          add_device_called = true;
          // Prove that the i2c-irq thread is actively waiting on irq_handle_ before AddDevice()
          // fails and destroys the controller.
          incoming_namespace().SyncCall(&IncomingNamespace::TriggerStopDetectedIrq);
          EXPECT_OK(dev.WaitForStopDetect(zx::time::infinite()));
          EXPECT_EQ(args.get().outgoing_dir_channel, ZX_HANDLE_INVALID);
          return ZX_ERR_INTERNAL;
        });
    EXPECT_STATUS(controller->Init(), ZX_ERR_INTERNAL);
    // Destroying |controller| must cancel irq_handle_ and join i2c-irq before freeing |this|.
    controller.reset();
  }));

  EXPECT_TRUE(add_device_called);
  EXPECT_EQ(parent()->child_count(), 0u);
  EXPECT_TRUE(incoming_namespace().SyncCall(&IncomingNamespace::AllMappedInterruptsFreed));
  // Triggering returns ZX_ERR_CANCELED only if ~IntelI2cController() destroyed irq_handle_.
  EXPECT_STATUS(incoming_namespace().SyncCall(&IncomingNamespace::TriggerIrq), ZX_ERR_CANCELED);
}

TEST_F(IntelI2cControllerTest, ReleaseWithoutUnbindStopsIrqThread) {
  // Missing bus_speed causes DdkInit() / AddSubordinates() to fail, after which DDK invokes
  // DdkRelease() directly without calling DdkUnbind().
  fuchsia_hardware_i2c_businfo::I2CBusMetadata invalid_metadata{{
      .channels = std::vector<fuchsia_hardware_i2c_businfo::I2CChannel>{
          fuchsia_hardware_i2c_businfo::I2CChannel{{
              .address = 0x10,
          }},
      },
      .bus_id = 1,
  }};
  SetupIncoming(INTEL_SUNRISE_POINT_SERIALIO_I2C0_DID, MetadataMode::kPresent, invalid_metadata);

  ASSERT_OK(fdf::RunOnDispatcherSync(
      driver_dispatcher(), [&]() { ASSERT_OK(IntelI2cController::Create(nullptr, parent())); }));

  ASSERT_EQ(parent()->child_count(), 1u);
  MockDevice* child = parent()->GetLatestChild();
  ASSERT_NE(child, nullptr);

  // Confirm i2c-irq is running before DdkInit fails and ReleaseOp runs without UnbindOp.
  auto* controller = child->GetDeviceContext<IntelI2cController>();
  incoming_namespace().SyncCall(&IncomingNamespace::TriggerStopDetectedIrq);
  ASSERT_OK(controller->WaitForStopDetect(zx::time::infinite()));

  ASSERT_OK(fdf::RunOnDispatcherSync(driver_dispatcher(), [&]() {
    child->InitOp();
    ASSERT_OK(child->WaitUntilInitReplyCalled());
    EXPECT_STATUS(child->InitReplyCallStatus(), ZX_ERR_INTERNAL);
    child->ReleaseOp();
  }));

  EXPECT_EQ(parent()->child_count(), 0u);
  EXPECT_TRUE(incoming_namespace().SyncCall(&IncomingNamespace::AllMappedInterruptsFreed));
  // Triggering returns ZX_ERR_CANCELED only if ~IntelI2cController() destroyed irq_handle_.
  EXPECT_STATUS(incoming_namespace().SyncCall(&IncomingNamespace::TriggerIrq), ZX_ERR_CANCELED);
}

}  // namespace
}  // namespace intel_i2c
