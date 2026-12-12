// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.amlogiccanvas/cpp/wire_test_base.h>
#include <fidl/fuchsia.hardware.clock/cpp/wire_test_base.h>
#include <fidl/fuchsia.hardware.tee/cpp/wire.h>
#include <fidl/fuchsia.media/cpp/fidl.h>
#include <fidl/fuchsia.mediacodec/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/wire_test_base.h>
#include <fidl/fuchsia.tee/cpp/fidl.h>
#include <lib/async-loop/default.h>
#include <lib/async_patterns/testing/cpp/dispatcher_bound.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/driver/fake-clock/cpp/fake-clock.h>
#include <lib/driver/fake-platform-device/cpp/fake-pdev.h>
#include <lib/fake-registers/fake-registers.h>
#include <lib/media/codec_impl/codec_buffer.h>
#include <lib/media/codec_impl/codec_packet.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/eventpair.h>
#include <zircon/types.h>

#include <atomic>
#include <cstring>
#include <memory>
#include <thread>
#include <utility>
#include <vector>

#include <gtest/gtest.h>
#include <soc/aml-common/aml-registers.h>
#include <tee-client-api/tee-client-types.h>

#include "src/devices/testing/mock-ddk/mock-device.h"
#include "src/media/drivers/amlogic_decoder/codec_adapter_h264_multi.h"
#include "src/media/drivers/amlogic_decoder/codec_adapter_vp9.h"
#include "src/media/drivers/amlogic_decoder/device_ctx.h"
#include "src/media/drivers/amlogic_decoder/registers.h"

namespace amlogic_decoder {
namespace test {

class FakeBufferCollection : public fidl::testing::WireTestBase<fuchsia_sysmem2::BufferCollection> {
 public:
  void SetName(SetNameRequestView request, SetNameCompleter::Sync& completer) override {}
  void SetDebugClientInfo(SetDebugClientInfoRequestView request,
                          SetDebugClientInfoCompleter::Sync& completer) override {}
  void SetConstraints(SetConstraintsRequestView request,
                      SetConstraintsCompleter::Sync& completer) override {
    if (request->has_constraints() && request->constraints().has_buffer_memory_constraints()) {
      const auto& bmc = request->constraints().buffer_memory_constraints();
      if (bmc.has_min_size_bytes()) {
        min_size_bytes_ = bmc.min_size_bytes();
      }
      if (bmc.has_secure_required()) {
        is_secure_ = bmc.secure_required();
      }
    }
  }
  void WaitForAllBuffersAllocated(WaitForAllBuffersAllocatedCompleter::Sync& completer) override {
    fidl::Arena<> arena;
    zx::vmo vmo;
    zx_status_t status = zx::vmo::create(min_size_bytes_, 0, &vmo);
    ZX_ASSERT(status == ZX_OK);
    auto buffer_settings = fuchsia_sysmem2::wire::BufferMemorySettings::Builder(arena)
                               .size_bytes(min_size_bytes_)
                               .is_physically_contiguous(true)
                               .is_secure(is_secure_)
                               .Build();
    auto single_settings = fuchsia_sysmem2::wire::SingleBufferSettings::Builder(arena)
                               .buffer_settings(buffer_settings)
                               .Build();
    fidl::VectorView<fuchsia_sysmem2::wire::VmoBuffer> buffers(arena, 1);
    buffers[0] = fuchsia_sysmem2::wire::VmoBuffer::Builder(arena)
                     .vmo(std::move(vmo))
                     .vmo_usable_start(0)
                     .Build();
    auto info = fuchsia_sysmem2::wire::BufferCollectionInfo::Builder(arena)
                    .settings(single_settings)
                    .buffers(std::move(buffers))
                    .Build();
    auto response =
        fuchsia_sysmem2::wire::BufferCollectionWaitForAllBuffersAllocatedResponse::Builder(arena)
            .buffer_collection_info(info)
            .Build();
    completer.ReplySuccess(response);
  }

  void NotImplemented_(const std::string& name, ::fidl::CompleterBase& completer) final {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

 private:
  uint64_t min_size_bytes_ = zx_system_get_page_size();
  bool is_secure_ = false;
};

class FakeSysmem : public fidl::testing::WireTestBase<fuchsia_sysmem2::Allocator> {
 public:
  FakeSysmem() {}

  void SetDebugClientInfo(SetDebugClientInfoRequestView request,
                          SetDebugClientInfoCompleter::Sync& completer) override {}

  void AllocateNonSharedCollection(AllocateNonSharedCollectionRequestView request,
                                   AllocateNonSharedCollectionCompleter::Sync& completer) override {
    if (request->has_collection_request()) {
      auto collection = std::make_unique<FakeBufferCollection>();
      collection_bindings_.AddBinding(async_get_default_dispatcher(),
                                      std::move(request->collection_request()), collection.get(),
                                      fidl::kIgnoreBindingClosure);
      collections_.push_back(std::move(collection));
    }
  }

  void NotImplemented_(const std::string& name, ::fidl::CompleterBase& completer) final {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

 private:
  std::vector<std::unique_ptr<FakeBufferCollection>> collections_;
  fidl::ServerBindingGroup<fuchsia_sysmem2::BufferCollection> collection_bindings_;
};

class FakeCanvas : public fidl::testing::WireTestBase<fuchsia_hardware_amlogiccanvas::Device> {
 public:
  FakeCanvas() {}

  void Config(ConfigRequestView request, ConfigCompleter::Sync& completer) override {
    completer.ReplySuccess(next_canvas_idx_++);
  }

  void Free(FreeRequestView request, FreeCompleter::Sync& completer) override {
    completer.ReplySuccess();
  }

  void NotImplemented_(const std::string& name, ::fidl::CompleterBase& completer) final {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

 private:
  uint8_t next_canvas_idx_ = 1;
};

class FakeTeeApplication : public fidl::WireServer<fuchsia_tee::Application> {
 public:
  void OpenSession2(OpenSession2RequestView request,
                    OpenSession2Completer::Sync& completer) override {
    ++open_session_count_;
    fidl::Arena arena;
    auto res = fuchsia_tee::wire::OpResult::Builder(arena)
                   .return_code(TEEC_SUCCESS)
                   .return_origin(fuchsia_tee::wire::ReturnOrigin::kTrustedApplication)
                   .Build();
    completer.Reply(next_session_id_++, res);
  }

  void InvokeCommand(InvokeCommandRequestView request,
                     InvokeCommandCompleter::Sync& completer) override {
    invoke_command_ids_.push_back(request->command_id);
    fidl::Arena arena;
    auto res = fuchsia_tee::wire::OpResult::Builder(arena)
                   .return_code(TEEC_SUCCESS)
                   .return_origin(fuchsia_tee::wire::ReturnOrigin::kTrustedApplication)
                   .Build();
    completer.Reply(res);
  }

  void CloseSession(CloseSessionRequestView request,
                    CloseSessionCompleter::Sync& completer) override {
    ++close_session_count_;
    completer.Reply();
  }

  uint32_t open_session_count() const { return open_session_count_; }
  uint32_t close_session_count() const { return close_session_count_; }
  const std::vector<uint32_t>& invoke_command_ids() const { return invoke_command_ids_; }

 private:
  uint32_t next_session_id_ = 1;
  uint32_t open_session_count_ = 0;
  uint32_t close_session_count_ = 0;
  std::vector<uint32_t> invoke_command_ids_;
};

class FakeTeeDriverConnector : public fidl::WireServer<fuchsia_hardware_tee::DriverConnector> {
 public:
  void ConnectToApplication(ConnectToApplicationRequestView request,
                            ConnectToApplicationCompleter::Sync& completer) override {
    requested_uuids_.push_back(fidl::ToNatural(request->application_uuid));
    app_bindings_.AddBinding(async_get_default_dispatcher(),
                             std::move(request->application_request), &application_,
                             fidl::kIgnoreBindingClosure);
  }

  fidl::ProtocolHandler<fuchsia_hardware_tee::DriverConnector> CreateHandler(
      async_dispatcher_t* dispatcher) {
    return connector_bindings_.CreateHandler(this, dispatcher, fidl::kIgnoreBindingClosure);
  }

  const std::vector<fuchsia_tee::Uuid>& requested_uuids() const { return requested_uuids_; }
  const FakeTeeApplication& application() const { return application_; }

 private:
  // Declared before bindings so reverse-order destruction tears down active bindings first.
  FakeTeeApplication application_;
  std::vector<fuchsia_tee::Uuid> requested_uuids_;
  fidl::ServerBindingGroup<fuchsia_tee::Application> app_bindings_;
  fidl::ServerBindingGroup<fuchsia_hardware_tee::DriverConnector> connector_bindings_;
};

struct IncomingNamespace {
  fdf_fake::FakePDev pdev_server;
  component::OutgoingDirectory outgoing{async_get_default_dispatcher()};
  FakeSysmem fake_sysmem;
  component::OutgoingDirectory outgoing_sysmem{async_get_default_dispatcher()};
  FakeCanvas fake_canvas;
  component::OutgoingDirectory outgoing_canvas{async_get_default_dispatcher()};
  fdf_fake::FakeClock fake_gclk_vdec{async_get_default_dispatcher()};
  component::OutgoingDirectory outgoing_gclk_vdec{async_get_default_dispatcher()};
  fdf_fake::FakeClock fake_clk_dos{async_get_default_dispatcher()};
  component::OutgoingDirectory outgoing_clk_dos{async_get_default_dispatcher()};
  fake_registers::FakeRegisters fake_hiu_regs{async_get_default_dispatcher()};
  component::OutgoingDirectory outgoing_hiu_regs{async_get_default_dispatcher()};
  fake_registers::FakeRegisters fake_ao_rti_regs{async_get_default_dispatcher()};
  component::OutgoingDirectory outgoing_ao_rti_regs{async_get_default_dispatcher()};
  FakeTeeDriverConnector fake_tee;
  component::OutgoingDirectory outgoing_tee{async_get_default_dispatcher()};
};

constexpr uint32_t kBufferLifetimeOrdinal = 1;

static CodecVmoRange VmoRangeOfSize(size_t size) {
  zx::vmo vmo_handle;
  zx_status_t status = zx::vmo::create(size, 0, &vmo_handle);
  ZX_ASSERT(status == ZX_OK);
  return CodecVmoRange(std::move(vmo_handle), 0, size);
}

class CodecBufferForTest : public CodecBuffer {
 public:
  CodecBufferForTest(size_t size, uint32_t index, bool is_secure)
      : CodecBuffer(/*parent=*/nullptr,
                    Info{.port = kOutputPort,
                         .lifetime_ordinal = kBufferLifetimeOrdinal,
                         .index = index,
                         .is_secure = is_secure},
                    VmoRangeOfSize(size)) {
    if (!Map()) {
      ZX_PANIC("CodecBufferForTest() failed to Map()");
    }
  }
};

class CodecPacketForTest : public CodecPacket {
 public:
  CodecPacketForTest(uint32_t index) : CodecPacket(kBufferLifetimeOrdinal, index) {}
};

class DummyEvents : public CodecAdapterEvents {
 public:
  void onCoreCodecFailCodec(const char* format, ...) override {}
  void onCoreCodecFailStream(fuchsia_media::StreamError error) override {}
  void onCoreCodecResetStreamAfterCurrentFrame() override {}
  void onCoreCodecMidStreamOutputConstraintsChange(
      bool buffer_constraints_action_required) override {}
  void onCoreCodecOutputFormatChange() override {}
  void onCoreCodecOutputPacket(CodecPacket* packet, bool error_detected_before,
                               bool error_detected_during) override {}
  void onCoreCodecOutputEndOfStream(bool error_detected_before) override {}
  void onCoreCodecInputPacketDone(const CodecPacket* packet) override {}
  void onCoreCodecOutputTimestampHasNoOutput(uint64_t timestamp_ish) override {}
  void onCoreCodecLogEvent(
      media_metrics::StreamProcessorEvents2MigratedMetricDimensionEvent event_code) override {}
};
class BindingTest : public testing::Test {
 protected:
  void SetUp() override { ASSERT_EQ(ZX_OK, incoming_loop_.StartThread("incoming-ns-thread")); }

  void TearDown() override {
    root_.reset();
    stop_fake_dma_thread_ = true;
    if (fake_dma_thread_.joinable()) {
      fake_dma_thread_.join();
    }
    incoming_.reset();
    incoming_loop_.Shutdown();
  }

  void InitPdev() {
    fdf_fake::FakePDev::Config config;
    config.use_fake_bti = true;
    config.use_fake_irq = true;

    config.device_info = {
        .mmio_count = 5,
        .irq_count = 4,
    };
    for (uint32_t i = 0; i < config.device_info->mmio_count; i++) {
      // Large enough for any memory range, including CBUS and DOS.
      constexpr uint64_t kMmioSize = 0x100000;
      constexpr uint32_t kDosbusMmioIndex = 3;
      zx::vmo vmo;
      ASSERT_EQ(ZX_OK, zx::vmo::create(kMmioSize, 0, &vmo));
      if (i == kDosbusMmioIndex) {
        ASSERT_EQ(ZX_OK, vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dosbus_vmo_));
      }
      auto mmio_buffer =
          fdf::MmioBuffer::Create(0, kMmioSize, std::move(vmo), ZX_CACHE_POLICY_CACHED);
      ASSERT_EQ(ZX_OK, mmio_buffer.status_value());

      config.mmios[i] = std::move(*mmio_buffer);
    }

    auto outgoing_endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
    incoming_.SyncCall([config = std::move(config), server = std::move(outgoing_endpoints.server)](
                           IncomingNamespace* infra) mutable {
      infra->pdev_server.SetConfig(std::move(config));
      ASSERT_EQ(ZX_OK, infra->outgoing
                           .AddService<fuchsia_hardware_platform_device::Service>(
                               infra->pdev_server.GetInstanceHandler())
                           .status_value());

      ASSERT_EQ(ZX_OK, infra->outgoing.Serve(std::move(server)).status_value());
    });
    ASSERT_NO_FATAL_FAILURE();
    root_->AddFidlService(fuchsia_hardware_platform_device::Service::Name,
                          std::move(outgoing_endpoints.client), "pdev");
  }
  void InitSysmem() {
    root_->AddNsProtocol<fuchsia_sysmem2::Allocator>(
        incoming_.SyncCall([](IncomingNamespace* infra) mutable {
          return infra->fake_sysmem.bind_handler(async_get_default_dispatcher());
        }));
  }

  void InitCanvas() {
    auto outgoing_endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
    incoming_.SyncCall([server = std::move(outgoing_endpoints.server)](
                           IncomingNamespace* infra) mutable {
      ASSERT_EQ(
          ZX_OK,
          infra->outgoing_canvas
              .AddService<fuchsia_hardware_amlogiccanvas::Service>(
                  fuchsia_hardware_amlogiccanvas::Service::InstanceHandler(
                      {.device = infra->fake_canvas.bind_handler(async_get_default_dispatcher())}))
              .status_value());

      ASSERT_EQ(ZX_OK, infra->outgoing_canvas.Serve(std::move(server)).status_value());
    });
    root_->AddFidlService(fuchsia_hardware_amlogiccanvas::Service::Name,
                          std::move(outgoing_endpoints.client), "canvas");
  }

  void InitGclkVdec() {
    auto outgoing_endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
    incoming_.SyncCall(
        [server = std::move(outgoing_endpoints.server)](IncomingNamespace* infra) mutable {
          ASSERT_EQ(ZX_OK, infra->outgoing_gclk_vdec
                               .AddService<fuchsia_hardware_clock::Service>(
                                   infra->fake_gclk_vdec.CreateInstanceHandler())
                               .status_value());

          ASSERT_EQ(ZX_OK, infra->outgoing_gclk_vdec.Serve(std::move(server)).status_value());
        });
    root_->AddFidlService(fuchsia_hardware_clock::Service::Name,
                          std::move(outgoing_endpoints.client), "clock-dos-vdec");
  }

  void InitClkDos() {
    auto outgoing_endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
    incoming_.SyncCall(
        [server = std::move(outgoing_endpoints.server)](IncomingNamespace* infra) mutable {
          ASSERT_EQ(ZX_OK, infra->outgoing_clk_dos
                               .AddService<fuchsia_hardware_clock::Service>(
                                   infra->fake_clk_dos.CreateInstanceHandler())
                               .status_value());

          ASSERT_EQ(ZX_OK, infra->outgoing_clk_dos.Serve(std::move(server)).status_value());
        });
    root_->AddFidlService(fuchsia_hardware_clock::Service::Name,
                          std::move(outgoing_endpoints.client), "clock-dos");
  }

  void InitHiuRegs() {
    auto outgoing_endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
    incoming_.SyncCall(
        [server = std::move(outgoing_endpoints.server)](IncomingNamespace* infra) mutable {
          infra->fake_hiu_regs.SetMask<uint32_t>(aml_registers::HHI_GCLK_MPEG1_OFFSET,
                                                 aml_registers::VDEC_GCLK_MPEG1_MASK);
          infra->fake_hiu_regs.SetMask<uint32_t>(aml_registers::HHI_GCLK_MPEG2_OFFSET,
                                                 aml_registers::VDEC_GCLK_MPEG2_MASK);
          infra->fake_hiu_regs.SetMask<uint32_t>(aml_registers::HHI_HEVC_CLK_CNTL_OFFSET,
                                                 aml_registers::VDEC_HEVC_CLK_CNTL_MASK);
          ASSERT_EQ(ZX_OK, infra->outgoing_hiu_regs
                               .AddService<fuchsia_hardware_registers::Service>(
                                   infra->fake_hiu_regs.GetInstanceHandler())
                               .status_value());
          ASSERT_EQ(ZX_OK, infra->outgoing_hiu_regs.Serve(std::move(server)).status_value());
        });
    root_->AddFidlService(fuchsia_hardware_registers::Service::Name,
                          std::move(outgoing_endpoints.client), "vdec-hiu");
  }

  void InitAoRtiRegs() {
    auto outgoing_endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
    incoming_.SyncCall(
        [server = std::move(outgoing_endpoints.server)](IncomingNamespace* infra) mutable {
          infra->fake_ao_rti_regs.SetMask<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                                    aml_registers::VDEC_AO_RTI_SM1_MASK);
          infra->fake_ao_rti_regs.SetMask<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
                                                    aml_registers::VDEC_AO_RTI_SM1_MASK);
          ASSERT_EQ(ZX_OK, infra->outgoing_ao_rti_regs
                               .AddService<fuchsia_hardware_registers::Service>(
                                   infra->fake_ao_rti_regs.GetInstanceHandler())
                               .status_value());
          ASSERT_EQ(ZX_OK, infra->outgoing_ao_rti_regs.Serve(std::move(server)).status_value());
        });
    root_->AddFidlService(fuchsia_hardware_registers::Service::Name,
                          std::move(outgoing_endpoints.client), "vdec-ao-rti");
  }

  void InitTee() {
    auto outgoing_endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
    incoming_.SyncCall(
        [server = std::move(outgoing_endpoints.server)](IncomingNamespace* infra) mutable {
          ASSERT_EQ(ZX_OK, infra->outgoing_tee
                               .AddService<fuchsia_hardware_tee::DriverService>(
                                   fuchsia_hardware_tee::DriverService::InstanceHandler(
                                       {.driver_connector = infra->fake_tee.CreateHandler(
                                            async_get_default_dispatcher())}))
                               .status_value());
          ASSERT_EQ(ZX_OK, infra->outgoing_tee.Serve(std::move(server)).status_value());
        });
    ASSERT_NO_FATAL_FAILURE();
    root_->AddFidlService(fuchsia_hardware_tee::DriverService::Name,
                          std::move(outgoing_endpoints.client), "tee");
  }

  void InitFirmware() {
    struct PackageEntryHeader {
      char name[32];
      char format[32];
      char cpu[32];
      uint32_t length;
      uint8_t padding[256 - 96 - sizeof(uint32_t)];
    };
    static_assert(sizeof(PackageEntryHeader) == 256);

    struct FirmwareHeader {
      uint32_t magic;
      uint32_t checksum;
      uint8_t name[32];
      uint8_t cpu[16];
      uint8_t format[32];
      uint8_t version[32];
      uint8_t author[32];
      uint8_t date[32];
      uint8_t commit[16];
      uint32_t data_size;
      uint8_t time;
      uint8_t padding[512 - 200 - sizeof(uint32_t) - 1];
    };
    static_assert(sizeof(FirmwareHeader) == 512);

    // 256-byte signature + 256-byte package header.
    std::vector<uint8_t> blob(512, 0);
    auto append_entry = [&blob](const char* cpu, const char* format, uint32_t payload_size) {
      PackageEntryHeader pkg = {};
      std::strncpy(pkg.cpu, cpu, sizeof(pkg.cpu) - 1);
      std::strncpy(pkg.format, format, sizeof(pkg.format) - 1);
      pkg.length = sizeof(FirmwareHeader) + payload_size;

      FirmwareHeader fw = {};
      fw.data_size = payload_size;

      const size_t old_size = blob.size();
      blob.resize(old_size + sizeof(pkg) + sizeof(fw) + payload_size, 0);
      std::memcpy(blob.data() + old_size, &pkg, sizeof(pkg));
      std::memcpy(blob.data() + old_size + sizeof(pkg), &fw, sizeof(fw));
    };

    // DeviceType::kSM1 looks up cpu = "sm1".
    append_entry("sm1", "vp9_mmu", 16 * 1024);
    // H264MultiDecoder::LoadSecondaryFirmware() reads up to offset 0x7000.
    append_entry("sm1", "h264_multi", 32 * 1024);
    root_->SetFirmware(std::move(blob), "amlogic_video_ucode.bin");
  }

  void StartFakeImemDmaCompleter() {
    if (!dosbus_vmo_.is_valid() || fake_dma_thread_.joinable()) {
      return;
    }
    fake_dma_thread_ = std::thread([this] {
      const uint64_t offsets[] = {ImemDmaCtrl::Get().addr(), HevcImemDmaCtrl::Get().addr()};
      while (!stop_fake_dma_thread_.load(std::memory_order_relaxed)) {
        for (uint64_t offset : offsets) {
          uint32_t val = 0;
          if (dosbus_vmo_.read(&val, offset, sizeof(val)) == ZX_OK && (val & 0x8000) != 0) {
            uint32_t cleared = val & ~0x8000u;
            dosbus_vmo_.write(&cleared, offset, sizeof(cleared));
          }
        }
        zx::nanosleep(zx::deadline_after(zx::usec(100)));
      }
    });
  }

  DeviceCtx* Init() {
    InitPdev();
    StartFakeImemDmaCompleter();
    InitSysmem();
    InitCanvas();
    InitGclkVdec();
    InitClkDos();
    InitHiuRegs();
    InitAoRtiRegs();
    InitFirmware();
    auto device = std::make_unique<DeviceCtx>(&driver_ctx_, root_.get());
    amlogic_decoder::AmlogicVideo* video = device->video();
    video->SetDeviceType(DeviceType::kSM1);
    EXPECT_EQ(ZX_OK, video->InitRegisters(root_.get()));
    EXPECT_EQ(ZX_OK, video->InitDecoder());

    EXPECT_EQ(ZX_OK, device->Bind());

    // The root device has taken ownership of the device.
    return device.release();
  }

  void RemoveDevice(DeviceCtx* device) {
    device->DdkAsyncRemove();
    mock_ddk::ReleaseFlaggedDevices(root_.get());
    root_.reset();
  }

  zx::vmo dosbus_vmo_;
  std::atomic<bool> stop_fake_dma_thread_{false};
  std::thread fake_dma_thread_;
  async::Loop incoming_loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
  async_patterns::TestDispatcherBound<IncomingNamespace> incoming_{incoming_loop_.dispatcher(),
                                                                   std::in_place};
  DriverCtx driver_ctx_;
  std::shared_ptr<MockDevice> root_ = MockDevice::FakeRootParent();
};

TEST_F(BindingTest, DestroyBeforeBind) {
  auto device = std::make_unique<DeviceCtx>(&driver_ctx_, root_.get());
  device.reset();
}

TEST_F(BindingTest, Destruction) {
  auto device = Init();
  EXPECT_FALSE(device->video()->is_tee_available());
  device->DdkAsyncRemove();
  mock_ddk::ReleaseFlaggedDevices(root_.get());
  root_.reset();
}

TEST_F(BindingTest, ConnectsToTeeDriverService) {
  InitTee();
  auto* device = Init();
  EXPECT_TRUE(device->video()->is_tee_available());

  const fuchsia_tee::Uuid kSecmemUuid(0x2c1a33c0, 0x44cc, 0x11e5,
                                      {0xbc, 0x3b, 0x00, 0x02, 0xa5, 0xd5, 0xc5, 0x1b});
  const fuchsia_tee::Uuid kVideoFirmwareUuid(0x526fc4fc, 0x7ee6, 0x4a12,
                                             {0x96, 0xe3, 0x83, 0xda, 0x95, 0x65, 0xbc, 0xe8});

  incoming_.SyncCall([&](IncomingNamespace* infra) {
    const std::vector<fuchsia_tee::Uuid>& uuids = infra->fake_tee.requested_uuids();
    ASSERT_EQ(2u, uuids.size());
    EXPECT_EQ(kSecmemUuid, uuids[0]);
    EXPECT_EQ(kVideoFirmwareUuid, uuids[1]);
    EXPECT_EQ(2u, infra->fake_tee.application().open_session_count());
    EXPECT_EQ(std::vector<uint32_t>({0u}), infra->fake_tee.application().invoke_command_ids());
    // VideoFirmwareSession closes its session after preloading firmware; SecmemSession stays open
    // until teardown.
    EXPECT_EQ(1u, infra->fake_tee.application().close_session_count());
  });

  device->DdkAsyncRemove();
  mock_ddk::ReleaseFlaggedDevices(root_.get());
  root_.reset();

  incoming_.SyncCall([](IncomingNamespace* infra) {
    EXPECT_EQ(2u, infra->fake_tee.application().close_session_count());
  });
}

TEST_F(BindingTest, IgnoresUnrestrictedTeeService) {
  auto outgoing_endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
  root_->AddFidlService(fuchsia_hardware_tee::Service::Name, std::move(outgoing_endpoints.client),
                        "tee");

  auto* device = Init();
  EXPECT_FALSE(device->video()->is_tee_available());

  device->DdkAsyncRemove();
  mock_ddk::ReleaseFlaggedDevices(root_.get());
  root_.reset();
}

TEST_F(BindingTest, Suspend) {
  auto device = Init();
  ASSERT_EQ(1u, root_->child_count());
  auto* child = root_->GetLatestChild();

  EXPECT_FALSE(std::as_const(driver_ctx_).IsSharedFidlSynchronized());
  {
    libsync::Completion checked_on_shared_fidl;
    ASSERT_EQ(ZX_OK, async::PostTask(driver_ctx_.shared_fidl_loop()->dispatcher(), [&] {
                EXPECT_TRUE(std::as_const(driver_ctx_).IsSharedFidlSynchronized());
                checked_on_shared_fidl.Signal();
              }));
    checked_on_shared_fidl.Wait();
  }

  ddk::SuspendTxn txn(device->zxdev(), 0, false, DEVICE_SUSPEND_REASON_REBOOT);
  device->DdkSuspend(std::move(txn));
  child->WaitUntilSuspendReplyCalled();
  EXPECT_EQ(nullptr, driver_ctx_.shared_fidl_loop());

  root_.reset();
}

TEST_F(BindingTest, CodecFactoryAndDecoderLifecycle) {
  auto* device = Init();

  auto drain_shared_fidl = [this](size_t hops) {
    for (size_t i = 0; i < hops; ++i) {
      libsync::Completion done;
      driver_ctx_.PostToSharedFidl([&done] { done.Signal(); });
      done.Wait();
    }
  };

  auto [factory1_client, factory1_server] =
      fidl::Endpoints<fuchsia_mediacodec::CodecFactory>::Create();
  device->device_fidl()->ConnectChannelBoundCodecFactory(factory1_server.TakeChannel());
  fidl::SyncClient<fuchsia_mediacodec::CodecFactory> factory1(std::move(factory1_client));

  auto [factory2_client, factory2_server] =
      fidl::Endpoints<fuchsia_mediacodec::CodecFactory>::Create();
  device->device_fidl()->ConnectChannelBoundCodecFactory(factory2_server.TakeChannel());
  fidl::SyncClient<fuchsia_mediacodec::CodecFactory> factory2(std::move(factory2_client));

  // Confirm factory2 is bound on the shared FIDL sequence while keeping it open across teardown.
  auto descriptions = factory2->GetDetailedCodecDescriptions();
  ASSERT_TRUE(descriptions.is_ok()) << descriptions.error_value();
  ASSERT_TRUE(descriptions->codecs().has_value());
  EXPECT_FALSE(descriptions->codecs()->empty());

  zx::eventpair lifetime_client;
  zx::eventpair lifetime_codec;
  ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &lifetime_client, &lifetime_codec));
  ASSERT_TRUE(factory1->AttachLifetimeTracking(std::move(lifetime_codec)).is_ok());

  fuchsia_mediacodec::CreateDecoderParams params;
  params.input_details().emplace().mime_type("video/h264");
  auto [stream_processor_client, stream_processor_server] =
      fidl::Endpoints<fuchsia_media::StreamProcessor>::Create();
  ASSERT_TRUE(
      factory1->CreateDecoder({std::move(params), std::move(stream_processor_server)}).is_ok());
  fidl::SyncClient<fuchsia_media::StreamProcessor> stream_processor(
      std::move(stream_processor_client));

  // Wait until CodecImpl is constructed, bound via BindCodecImpl(), and serving StreamProcessor.
  ASSERT_TRUE(stream_processor->Sync().is_ok());

  // Close StreamProcessor and wait for ~CodecImpl (via BindCodecImpl()'s error handler) to drop
  // lifetime_codec.
  stream_processor = {};
  zx_signals_t observed = 0;
  ASSERT_EQ(ZX_OK,
            lifetime_client.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed));

  // Drain ~CodecImpl's posted ~CodecAdmission task, then close factory1 and drain the
  // ServerBinding close handler (installed in Bind()) -> PostAfterPreviouslyStartedClosesDone() ->
  // ClosureQueue -> SetErrorHandler()'s handler -> DeleteFactory() chain before tearing down the
  // device with factory2 still bound.
  drain_shared_fidl(1);
  factory1 = {};
  drain_shared_fidl(3);

  device->DdkAsyncRemove();
  mock_ddk::ReleaseFlaggedDevices(root_.get());
  root_.reset();
}

TEST_F(BindingTest, HiuClocksAndHevcPowerViaRegistersIo) {
  auto device = Init();
  amlogic_decoder::AmlogicVideo* video = device->video();

  constexpr uint32_t kMpeg1NonOwnedBits = ~aml_registers::VDEC_GCLK_MPEG1_MASK;
  constexpr uint32_t kMpeg2NonOwnedBits = ~aml_registers::VDEC_GCLK_MPEG2_MASK;
  constexpr uint32_t kHevcNonOwnedBits = ~aml_registers::VDEC_HEVC_CLK_CNTL_MASK;
  incoming_.SyncCall([=](IncomingNamespace* infra) {
    infra->fake_hiu_regs.SetRegister<uint32_t>(HhiGclkMpeg1::Get().addr(), kMpeg1NonOwnedBits);
    infra->fake_hiu_regs.SetRegister<uint32_t>(HhiGclkMpeg2::Get().addr(), kMpeg2NonOwnedBits);
    infra->fake_hiu_regs.SetRegister<uint32_t>(HhiHevcClkCntl::Get().addr(), kHevcNonOwnedBits);
  });

  EXPECT_EQ(ZX_OK, video->hevc_core()->IncrementPowerRef());
  incoming_.SyncCall([=](IncomingNamespace* infra) {
    EXPECT_EQ(kMpeg1NonOwnedBits | aml_registers::VDEC_GCLK_MPEG1_MASK,
              infra->fake_hiu_regs.GetRegister<uint32_t>(HhiGclkMpeg1::Get().addr()));
    EXPECT_EQ(kMpeg2NonOwnedBits | aml_registers::VDEC_GCLK_MPEG2_MASK,
              infra->fake_hiu_regs.GetRegister<uint32_t>(HhiGclkMpeg2::Get().addr()));
    EXPECT_EQ(kHevcNonOwnedBits | HhiHevcClkCntl::Get()
                                      .FromValue(0)
                                      .set_vdec_en(true)
                                      .set_vdec_sel(HhiHevcClkCntl::kG12xFclkDiv7)
                                      .set_front_enable(true)
                                      .set_front_sel(HhiHevcClkCntl::kG12xFclkDiv7)
                                      .reg_value(),
              infra->fake_hiu_regs.GetRegister<uint32_t>(HhiHevcClkCntl::Get().addr()));
  });

  EXPECT_EQ(ZX_OK, video->hevc_core()->DecrementPowerRef());
  incoming_.SyncCall([=](IncomingNamespace* infra) {
    EXPECT_EQ(kMpeg1NonOwnedBits,
              infra->fake_hiu_regs.GetRegister<uint32_t>(HhiGclkMpeg1::Get().addr()));
    EXPECT_EQ(kMpeg2NonOwnedBits | aml_registers::VDEC_GCLK_MPEG2_MASK,
              infra->fake_hiu_regs.GetRegister<uint32_t>(HhiGclkMpeg2::Get().addr()));
    EXPECT_EQ(kHevcNonOwnedBits | HhiHevcClkCntl::Get()
                                      .FromValue(0)
                                      .set_vdec_en(false)
                                      .set_vdec_sel(HhiHevcClkCntl::kG12xFclkDiv5)
                                      .set_front_enable(false)
                                      .set_front_sel(HhiHevcClkCntl::kG12xFclkDiv5)
                                      .reg_value(),
              infra->fake_hiu_regs.GetRegister<uint32_t>(HhiHevcClkCntl::Get().addr()));
  });

  device->DdkAsyncRemove();
  mock_ddk::ReleaseFlaggedDevices(root_.get());
  root_.reset();
}

TEST_F(BindingTest, UngateClocksMpeg1WriteErrorDisablesClkDos) {
  auto* device = Init();
  amlogic_decoder::AmlogicVideo* video = device->video();

  incoming_.SyncCall(
      [](IncomingNamespace* infra) { infra->fake_hiu_regs.InjectNextWriteError(ZX_ERR_IO); });

  {
    PowerReference failed_ref(video->hevc_core());
    EXPECT_FALSE(failed_ref.is_valid());
    EXPECT_EQ(ZX_ERR_IO, failed_ref.status().status_value());
  }

  incoming_.SyncCall([](IncomingNamespace* infra) { EXPECT_FALSE(infra->fake_clk_dos.enabled()); });

  // A subsequent IncrementPowerRef succeeds because clock_ungate_ref_ was decremented on error.
  EXPECT_EQ(ZX_OK, video->hevc_core()->IncrementPowerRef());
  incoming_.SyncCall([](IncomingNamespace* infra) { EXPECT_TRUE(infra->fake_clk_dos.enabled()); });
  EXPECT_EQ(ZX_OK, video->hevc_core()->DecrementPowerRef());

  RemoveDevice(device);
}

TEST_F(BindingTest, UngateClocksMpeg2WriteErrorRegatesMpeg1AndDisablesClkDos) {
  auto* device = Init();
  amlogic_decoder::AmlogicVideo* video = device->video();

  constexpr uint32_t kMpeg1NonOwnedBits = ~aml_registers::VDEC_GCLK_MPEG1_MASK;
  incoming_.SyncCall([=](IncomingNamespace* infra) {
    infra->fake_hiu_regs.SetRegister<uint32_t>(HhiGclkMpeg1::Get().addr(), kMpeg1NonOwnedBits);
    infra->fake_hiu_regs.SetMask<uint32_t>(aml_registers::HHI_GCLK_MPEG2_OFFSET, 0);
  });

  EXPECT_EQ(ZX_ERR_INVALID_ARGS, video->hevc_core()->IncrementPowerRef());
  incoming_.SyncCall([=](IncomingNamespace* infra) {
    EXPECT_FALSE(infra->fake_clk_dos.enabled());
    EXPECT_EQ(kMpeg1NonOwnedBits,
              infra->fake_hiu_regs.GetRegister<uint32_t>(HhiGclkMpeg1::Get().addr()));
  });

  RemoveDevice(device);
}

TEST_F(BindingTest, HevcPowerOnWriteErrorRollsBackClocksAndRef) {
  auto* device = Init();
  amlogic_decoder::AmlogicVideo* video = device->video();

  constexpr uint32_t kMpeg1NonOwnedBits = ~aml_registers::VDEC_GCLK_MPEG1_MASK;
  incoming_.SyncCall([=](IncomingNamespace* infra) {
    infra->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                                  0xffffffffu);
    infra->fake_hiu_regs.SetRegister<uint32_t>(HhiGclkMpeg1::Get().addr(), kMpeg1NonOwnedBits);
    infra->fake_hiu_regs.SetMask<uint32_t>(aml_registers::HHI_HEVC_CLK_CNTL_OFFSET, 0);
  });

  EXPECT_EQ(ZX_ERR_INVALID_ARGS, video->hevc_core()->IncrementPowerRef());
  incoming_.SyncCall([=](IncomingNamespace* infra) {
    EXPECT_EQ(0xffffffffu, infra->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
    EXPECT_FALSE(infra->fake_clk_dos.enabled());
    EXPECT_EQ(kMpeg1NonOwnedBits,
              infra->fake_hiu_regs.GetRegister<uint32_t>(HhiGclkMpeg1::Get().addr()));
    infra->fake_hiu_regs.SetMask<uint32_t>(aml_registers::HHI_HEVC_CLK_CNTL_OFFSET,
                                           aml_registers::VDEC_HEVC_CLK_CNTL_MASK);
  });

  EXPECT_EQ(ZX_OK, video->hevc_core()->IncrementPowerRef());
  incoming_.SyncCall([](IncomingNamespace* infra) { EXPECT_TRUE(infra->fake_clk_dos.enabled()); });
  EXPECT_EQ(ZX_OK, video->hevc_core()->DecrementPowerRef());

  RemoveDevice(device);
}

TEST_F(BindingTest, AoRtiVdec1AndHevcPowerViaRegistersIo) {
  auto* device = Init();
  amlogic_decoder::AmlogicVideo* video = device->video();

  incoming_.SyncCall([](IncomingNamespace* infra) {
    infra->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                                  0xffffffffu);
    infra->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
                                                  0xffffffffu);
  });

  EXPECT_EQ(ZX_OK, video->hevc_core()->IncrementPowerRef());
  incoming_.SyncCall([](IncomingNamespace* infra) {
    EXPECT_EQ(
        ~aml_registers::VDEC_AO_RTI_HEVC_SM1_MASK,
        infra->fake_ao_rti_regs.GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
    EXPECT_EQ(
        ~aml_registers::VDEC_AO_RTI_HEVC_SM1_MASK,
        infra->fake_ao_rti_regs.GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
  });

  EXPECT_EQ(ZX_OK, video->vdec1_core()->IncrementPowerRef());
  incoming_.SyncCall([](IncomingNamespace* infra) {
    EXPECT_EQ(
        ~aml_registers::VDEC_AO_RTI_SM1_MASK,
        infra->fake_ao_rti_regs.GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
    EXPECT_EQ(~aml_registers::VDEC_AO_RTI_SM1_MASK, infra->fake_ao_rti_regs.GetRegister<uint32_t>(
                                                        aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
  });

  EXPECT_EQ(ZX_OK, video->hevc_core()->DecrementPowerRef());
  incoming_.SyncCall([](IncomingNamespace* infra) {
    EXPECT_EQ(
        ~aml_registers::VDEC_AO_RTI_VDEC1_SM1_MASK,
        infra->fake_ao_rti_regs.GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
    EXPECT_EQ(
        ~aml_registers::VDEC_AO_RTI_VDEC1_SM1_MASK,
        infra->fake_ao_rti_regs.GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
  });

  EXPECT_EQ(ZX_OK, video->vdec1_core()->DecrementPowerRef());
  incoming_.SyncCall([](IncomingNamespace* infra) {
    EXPECT_EQ(0xffffffffu, infra->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
    EXPECT_EQ(0xffffffffu, infra->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
  });

  RemoveDevice(device);
}

TEST_F(BindingTest, HevcPowerOnSleepWriteErrorRollsBack) {
  auto* device = Init();
  amlogic_decoder::AmlogicVideo* video = device->video();

  // Failure clearing sleep bit rolls back UngateClocks.
  incoming_.SyncCall(
      [](IncomingNamespace* infra) { infra->fake_ao_rti_regs.InjectNextWriteError(ZX_ERR_IO); });
  EXPECT_EQ(ZX_ERR_IO, video->hevc_core()->IncrementPowerRef());
  incoming_.SyncCall([](IncomingNamespace* infra) { EXPECT_FALSE(infra->fake_clk_dos.enabled()); });

  EXPECT_EQ(ZX_OK, video->hevc_core()->IncrementPowerRef());
  EXPECT_EQ(ZX_OK, video->hevc_core()->DecrementPowerRef());

  RemoveDevice(device);
}

TEST_F(BindingTest, HevcPowerOnIsoWriteErrorRollsBack) {
  auto* device = Init();
  amlogic_decoder::AmlogicVideo* video = device->video();

  // Failure clearing iso bit rolls back DosMemPdHevc, HEVC clock, sleep bit, and UngateClocks.
  incoming_.SyncCall([](IncomingNamespace* infra) {
    infra->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                                  0xffffffffu);
    infra->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
                                                  0xffffffffu);
    infra->fake_ao_rti_regs.SetMask<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET, 0);
  });
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, video->hevc_core()->IncrementPowerRef());
  EXPECT_EQ(0xffffffffu, DosMemPdHevc::Get().ReadFrom(video->mmio()->dosbus).reg_value());
  incoming_.SyncCall([](IncomingNamespace* infra) {
    EXPECT_EQ(0xffffffffu, infra->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
    EXPECT_EQ(0xffffffffu, infra->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
    EXPECT_EQ(HhiHevcClkCntl::Get()
                  .FromValue(0)
                  .set_vdec_en(false)
                  .set_vdec_sel(HhiHevcClkCntl::kG12xFclkDiv5)
                  .set_front_enable(false)
                  .set_front_sel(HhiHevcClkCntl::kG12xFclkDiv5)
                  .reg_value(),
              infra->fake_hiu_regs.GetRegister<uint32_t>(HhiHevcClkCntl::Get().addr()) &
                  aml_registers::VDEC_HEVC_CLK_CNTL_MASK);
    EXPECT_FALSE(infra->fake_clk_dos.enabled());
    infra->fake_ao_rti_regs.SetMask<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
                                              aml_registers::VDEC_AO_RTI_SM1_MASK);
  });

  EXPECT_EQ(ZX_OK, video->hevc_core()->IncrementPowerRef());
  EXPECT_EQ(ZX_OK, video->hevc_core()->DecrementPowerRef());

  RemoveDevice(device);
}

TEST_F(BindingTest, HevcPowerOffWriteErrorStillGatesClocks) {
  auto* device = Init();
  amlogic_decoder::AmlogicVideo* video = device->video();

  EXPECT_EQ(ZX_OK, video->hevc_core()->IncrementPowerRef());
  incoming_.SyncCall([](IncomingNamespace* infra) {
    EXPECT_TRUE(infra->fake_clk_dos.enabled());
    infra->fake_hiu_regs.InjectNextWriteError(ZX_ERR_IO);
  });

  EXPECT_EQ(ZX_ERR_IO, video->hevc_core()->DecrementPowerRef());
  incoming_.SyncCall([](IncomingNamespace* infra) { EXPECT_FALSE(infra->fake_clk_dos.enabled()); });

  RemoveDevice(device);
}

TEST_F(BindingTest, HevcPowerOffIsoWriteErrorStillGatesClocks) {
  auto* device = Init();
  amlogic_decoder::AmlogicVideo* video = device->video();

  incoming_.SyncCall([](IncomingNamespace* infra) {
    infra->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                                  0xffffffffu);
    infra->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
                                                  0xffffffffu);
  });
  ASSERT_EQ(ZX_OK, video->hevc_core()->IncrementPowerRef());
  incoming_.SyncCall([](IncomingNamespace* infra) {
    EXPECT_TRUE(infra->fake_clk_dos.enabled());
    infra->fake_ao_rti_regs.InjectNextWriteError(ZX_ERR_IO);
  });

  EXPECT_EQ(ZX_ERR_IO, video->hevc_core()->DecrementPowerRef());
  incoming_.SyncCall([](IncomingNamespace* infra) {
    EXPECT_FALSE(infra->fake_clk_dos.enabled());
    EXPECT_EQ(0xffffffffu, infra->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
    EXPECT_EQ(
        ~aml_registers::VDEC_AO_RTI_HEVC_SM1_MASK,
        infra->fake_ao_rti_regs.GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
  });

  RemoveDevice(device);
}

TEST_F(BindingTest, HevcPowerOffSleepWriteErrorStillGatesClocks) {
  auto* device = Init();
  amlogic_decoder::AmlogicVideo* video = device->video();

  incoming_.SyncCall([](IncomingNamespace* infra) {
    infra->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                                  0xffffffffu);
    infra->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
                                                  0xffffffffu);
  });
  ASSERT_EQ(ZX_OK, video->hevc_core()->IncrementPowerRef());
  incoming_.SyncCall([](IncomingNamespace* infra) {
    EXPECT_TRUE(infra->fake_clk_dos.enabled());
    infra->fake_ao_rti_regs.SetMask<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET, 0);
  });

  EXPECT_EQ(ZX_ERR_INVALID_ARGS, video->hevc_core()->DecrementPowerRef());
  incoming_.SyncCall([](IncomingNamespace* infra) {
    EXPECT_FALSE(infra->fake_clk_dos.enabled());
    EXPECT_EQ(0xffffffffu, infra->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
    EXPECT_EQ(
        ~aml_registers::VDEC_AO_RTI_HEVC_SM1_MASK,
        infra->fake_ao_rti_regs.GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
  });

  RemoveDevice(device);
}

TEST_F(BindingTest, GateClocksWriteErrorKeepsClocksUngatedAndRefBalanced) {
  auto* device = Init();
  amlogic_decoder::AmlogicVideo* video = device->video();

  EXPECT_EQ(ZX_OK, video->vdec1_core()->IncrementPowerRef());
  incoming_.SyncCall([](IncomingNamespace* infra) {
    EXPECT_EQ(std::optional<bool>(true), infra->fake_clk_dos.take_enabled());
    infra->fake_hiu_regs.InjectNextWriteError(ZX_ERR_IO);
  });

  // Vdec1::PowerOff does not touch HIU before calling GateClocks, so the injected error fails the
  // HhiGclkMpeg1 write inside GateClocks and restores clock_ungate_ref_.
  EXPECT_EQ(ZX_ERR_IO, video->vdec1_core()->DecrementPowerRef());
  incoming_.SyncCall([](IncomingNamespace* infra) {
    EXPECT_TRUE(infra->fake_clk_dos.enabled());
    EXPECT_EQ(std::nullopt, infra->fake_clk_dos.take_enabled());
    EXPECT_EQ(aml_registers::VDEC_GCLK_MPEG1_MASK,
              infra->fake_hiu_regs.GetRegister<uint32_t>(HhiGclkMpeg1::Get().addr()) &
                  aml_registers::VDEC_GCLK_MPEG1_MASK);
  });

  // Because clock_ungate_ref_ remained 1, another power-on does not send a duplicate kClkDos vote.
  EXPECT_EQ(ZX_OK, video->vdec1_core()->IncrementPowerRef());
  incoming_.SyncCall([](IncomingNamespace* infra) {
    EXPECT_EQ(std::nullopt, infra->fake_clk_dos.take_enabled());
  });
  EXPECT_EQ(ZX_OK, video->vdec1_core()->DecrementPowerRef());

  {
    std::lock_guard lock(*video->video_decoder_lock());
    EXPECT_EQ(ZX_OK, video->GateClocks());
  }
  incoming_.SyncCall([](IncomingNamespace* infra) { EXPECT_FALSE(infra->fake_clk_dos.enabled()); });

  RemoveDevice(device);
}

TEST_F(BindingTest, H264AdapterAvccParsing) {
  auto device = Init();

  DummyEvents events;
  std::mutex lock;

  std::unique_ptr<CodecAdapterH264Multi> adapter;
  {
    libsync::Completion adapter_created;
    async::PostTask(device->driver()->shared_fidl_loop()->dispatcher(), [&] {
      adapter = std::make_unique<CodecAdapterH264Multi>(lock, &events, device);
      adapter_created.Signal();
    });
    adapter_created.Wait();
  }

  // Prepare OOB bytes in AVCC format.
  std::vector<uint8_t> oob_bytes = {
      1,                     // version
      66,   0,  31,          // profile/compatibility/level
      0xFF,                  // pseudo_nal_length_field_bytes - 1 = 3 (so 4 bytes)
      0xE1,                  // SPS count = 1 (upper bits reserved)
      0,    5,               // SPS length
      10,   11, 12, 13, 14,  // SPS
      1,                     // PPS count
      0,    4,               // PPS length
      20,   21, 22, 23       // PPS
  };

  auto format_details = std::make_shared<fuchsia_media::FormatDetails>();
  format_details->mime_type("video/h264");
  format_details->oob_bytes(oob_bytes);

  adapter->CoreCodecInit(format_details);
  adapter->CoreCodecQueueInputFormatDetails(format_details);

  // Prepare the AVCC input stream data:
  // Length prefix = 5 (4 bytes: {0, 0, 0, 5})
  // NAL payload = {100, 101, 102, 103, 104}
  std::vector<uint8_t> avcc_payload = {0, 0, 0, 5, 100, 101, 102, 103, 104};

  auto input_buffer = std::make_unique<CodecBufferForTest>(avcc_payload.size(), 0, false);
  memcpy(input_buffer->base(), avcc_payload.data(), avcc_payload.size());

  auto input_packet = std::make_unique<CodecPacketForTest>(0);
  input_packet->SetBuffer(input_buffer.get());
  input_packet->SetStartOffset(0);
  input_packet->SetValidLengthBytes(static_cast<uint32_t>(avcc_payload.size()));

  adapter->CoreCodecQueueInputPacket(input_packet.get());

  // First ReadMoreInputData call processes the OOB bytes
  auto oob_result = adapter->ReadMoreInputData();
  ASSERT_TRUE(oob_result.has_value());

  // Second ReadMoreInputData call processes the packet using ParseVideoAvcc
  auto result = adapter->ReadMoreInputData();
  ASSERT_TRUE(result.has_value());
  EXPECT_EQ(9u, result->length);  // 4 bytes AnnexB start code + 5 bytes payload = 9

  // Verify that the converted Annex B output matches: {0, 0, 0, 1, 100, 101, 102, 103, 104}
  std::vector<uint8_t> expected_annex_b = {0, 0, 0, 1, 100, 101, 102, 103, 104};
  EXPECT_EQ(expected_annex_b, result->data);

  // Done, clean up.
  {
    libsync::Completion adapter_deleted;
    async::PostTask(device->driver()->shared_fidl_loop()->dispatcher(), [&] {
      adapter.reset();
      adapter_deleted.Signal();
    });
    adapter_deleted.Wait();
  }
  device->DdkAsyncRemove();
  mock_ddk::ReleaseFlaggedDevices(root_.get());
  root_.reset();
}

TEST_F(BindingTest, H264AdapterAvccToctouRace) {
  auto device = Init();

  DummyEvents events;
  std::mutex lock;

  std::unique_ptr<CodecAdapterH264Multi> adapter;
  {
    libsync::Completion adapter_created;
    async::PostTask(device->driver()->shared_fidl_loop()->dispatcher(), [&] {
      adapter = std::make_unique<CodecAdapterH264Multi>(lock, &events, device);
      adapter_created.Signal();
    });
    adapter_created.Wait();
  }

  // Configure oob_bytes for pseudo_nal_length_field_bytes_ = 1
  std::vector<uint8_t> oob_bytes = {
      1,                     // version
      66,   0,  31,          // profile/compatibility/level
      0xFC,                  // pseudo_nal_length_field_bytes - 1 = 0 (1 byte)
      0xE1,                  // SPS count = 1 (upper bits reserved)
      0,    5,               // SPS length
      10,   11, 12, 13, 14,  // SPS
      1,                     // PPS count
      0,    4,               // PPS length
      20,   21, 22, 23       // PPS
  };

  auto format_details = std::make_shared<fuchsia_media::FormatDetails>();
  format_details->mime_type("video/h264");
  format_details->oob_bytes(oob_bytes);

  adapter->CoreCodecInit(format_details);
  adapter->CoreCodecQueueInputFormatDetails(format_details);

  // Prepare the input buffer of size 10040
  auto input_buffer = std::make_unique<CodecBufferForTest>(10040, 0, false);

  auto input_packet = std::make_unique<CodecPacketForTest>(0);
  input_packet->SetBuffer(input_buffer.get());
  input_packet->SetStartOffset(0);
  input_packet->SetValidLengthBytes(10040);

  // First ReadMoreInputData call processes the OOB bytes
  adapter->CoreCodecQueueInputPacket(input_packet.get());
  auto oob_result = adapter->ReadMoreInputData();
  ASSERT_TRUE(oob_result.has_value());

  // Background thread to constantly mutate the buffer content
  std::atomic<bool> running = true;
  std::atomic<bool> signal_mutate = false;
  std::thread race_thread([&running, &signal_mutate, base = input_buffer->base()]() {
    std::vector<uint8_t> state_a(10040);
    for (int i = 0; i < 40; ++i) {
      state_a[i * 251] = 250;
    }
    while (running) {
      if (signal_mutate) {
        // Wait for Pass 1 to finish reading State A, then switch to State B (0s)
        zx::nanosleep(zx::deadline_after(zx::usec(5)));
        memset(base, 0, 10040);
        signal_mutate = false;
      } else {
        memcpy(base, state_a.data(), 10040);
        zx::nanosleep(zx::deadline_after(zx::usec(1)));
      }
    }
  });

  // Perform the race attempts
  for (int i = 0; i < 500; ++i) {
    // Reset to State A
    std::vector<uint8_t> state_a(10040);
    for (int j = 0; j < 40; ++j) {
      state_a[j * 251] = 250;
    }
    memcpy(input_buffer->base(), state_a.data(), 10040);

    adapter->CoreCodecQueueInputPacket(input_packet.get());

    // Signal background thread to mutate to State B in 5 microseconds
    signal_mutate = true;

    auto result = adapter->ReadMoreInputData();

    signal_mutate = false;
  }

  running = false;
  race_thread.join();

  // Done, clean up.
  {
    libsync::Completion adapter_deleted;
    async::PostTask(device->driver()->shared_fidl_loop()->dispatcher(), [&] {
      adapter.reset();
      adapter_deleted.Signal();
    });
    adapter_deleted.Wait();
  }
  device->DdkAsyncRemove();
  mock_ddk::ReleaseFlaggedDevices(root_.get());
  root_.reset();
}

namespace {

fuchsia_sysmem2::BufferCollectionInfo MakeOutputBufferCollectionInfo(uint32_t buffer_count) {
  fuchsia_sysmem2::BufferCollectionInfo info;
  auto& settings = info.settings().emplace();
  auto& bs = settings.buffer_settings().emplace();
  bs.is_physically_contiguous(true);
  bs.is_secure(false);
  bs.size_bytes(4096);

  auto& ifc = settings.image_format_constraints().emplace();
  ifc.pixel_format(fuchsia_images2::PixelFormat::kNv12);
  ifc.pixel_format_modifier(fuchsia_images2::PixelFormatModifier::kLinear);
  ifc.color_spaces(std::vector<fuchsia_images2::ColorSpace>{fuchsia_images2::ColorSpace::kRec709});
  ifc.min_size(fuchsia_math::SizeU(16, 16));
  ifc.max_size(fuchsia_math::SizeU(4096, 4096));
  ifc.min_bytes_per_row(32);
  ifc.max_bytes_per_row(0xFFFFFFFF);
  ifc.max_width_times_height(4096 * 2176);
  ifc.size_alignment(fuchsia_math::SizeU(16, 16));
  ifc.bytes_per_row_divisor(32);
  ifc.start_offset_divisor(2);
  ifc.display_rect_alignment(fuchsia_math::SizeU(1, 1));

  auto& buffers = info.buffers().emplace();
  buffers.resize(buffer_count);
  for (uint32_t i = 0; i < buffer_count; ++i) {
    zx::vmo vmo;
    ZX_ASSERT(zx::vmo::create(4096, 0, &vmo) == ZX_OK);
    buffers[i].vmo(std::move(vmo));
    buffers[i].vmo_usable_start(0);
  }
  return info;
}

template <typename AdapterT>
void ConfigureAdapterOutputBuffers(AdapterT* adapter, uint32_t buffer_count,
                                   std::vector<std::unique_ptr<CodecBufferForTest>>* out_buffers,
                                   std::vector<std::unique_ptr<CodecPacket>>* out_packets) {
  auto output_info = MakeOutputBufferCollectionInfo(buffer_count);
  adapter->CoreCodecSetBufferCollectionInfo(kOutputPort, output_info);
  out_buffers->clear();
  out_packets->clear();
  for (uint32_t i = 0; i < buffer_count; ++i) {
    auto buf = std::make_unique<CodecBufferForTest>(4096, i, false);
    adapter->CoreCodecAddBuffer(kOutputPort, buf.get());
    out_buffers->push_back(std::move(buf));
    out_packets->push_back(std::make_unique<CodecPacketForTest>(i));
  }
  adapter->CoreCodecConfigureBuffers(kOutputPort, *out_packets);
}

template <typename Fn>
void RunWithSharedFidlBlocked(DeviceCtx* device, Fn&& fn) {
  struct BlockerState {
    libsync::Completion entered;
    libsync::Completion release;
    libsync::Completion exited;
  };
  auto state = std::make_shared<BlockerState>();
  ASSERT_EQ(ZX_OK, async::PostTask(device->driver()->shared_fidl_loop()->dispatcher(), [state] {
              state->entered.Signal();
              state->release.Wait();
              state->exited.Signal();
            }));
  state->entered.Wait();
  auto release_on_exit = fit::defer([state] {
    state->release.Signal();
    state->exited.Wait();
  });
  fn();
}

void DrainSharedFidl(DeviceCtx* device) {
  libsync::Completion drained;
  ZX_ASSERT(async::PostTask(device->driver()->shared_fidl_loop()->dispatcher(),
                            [&drained] { drained.Signal(); }) == ZX_OK);
  drained.Wait();
}

}  // namespace

class CodecAdapterVp9Test : public BindingTest {
 protected:
  static constexpr uint32_t kVp9OutputBufferCount = 9;

  std::unique_ptr<CodecAdapterVp9> CreateVp9Adapter(DeviceCtx* device, std::mutex& lock,
                                                    CodecAdapterEvents* events) {
    std::unique_ptr<CodecAdapterVp9> adapter;
    libsync::Completion created;
    ZX_ASSERT(async::PostTask(device->driver()->shared_fidl_loop()->dispatcher(), [&] {
                adapter = std::make_unique<CodecAdapterVp9>(lock, events, device);
                created.Signal();
              }) == ZX_OK);
    created.Wait();

    auto format_details = std::make_shared<fuchsia_media::FormatDetails>();
    format_details->mime_type("video/vp9");
    adapter->CoreCodecInit(format_details);
    adapter->CoreCodecSetSecureMemoryMode(kInputPort, fuchsia_mediacodec::SecureMemoryMode::kOff);
    adapter->CoreCodecSetSecureMemoryMode(kOutputPort, fuchsia_mediacodec::SecureMemoryMode::kOff);

    fuchsia_sysmem2::BufferCollectionInfo input_info;
    auto& bs = input_info.settings().emplace().buffer_settings().emplace();
    bs.is_physically_contiguous(false);
    bs.is_secure(false);
    bs.size_bytes(4096);
    adapter->CoreCodecSetBufferCollectionInfo(kInputPort, input_info);
    return adapter;
  }

  void DestroyVp9Adapter(DeviceCtx* device, std::unique_ptr<CodecAdapterVp9>& adapter) {
    libsync::Completion deleted;
    ZX_ASSERT(async::PostTask(device->driver()->shared_fidl_loop()->dispatcher(), [&] {
                adapter.reset();
                deleted.Signal();
              }) == ZX_OK);
    deleted.Wait();
  }

  void PrepareVp9DecoderToSwapIn(CodecAdapterVp9* adapter) {
    {
      std::lock_guard<std::mutex> lock(adapter->lock_);
      adapter->is_process_input_queued_ = true;
    }
    std::lock_guard<std::mutex> lock(*adapter->video_->video_decoder_lock());
    adapter->queued_frame_sizes_.push_back(1);
  }

  void SwapInAndPrepareForInitializeFrames(CodecAdapterVp9* adapter) {
    PrepareVp9DecoderToSwapIn(adapter);
    {
      std::lock_guard<std::mutex> lock(*adapter->video_->video_decoder_lock());
      adapter->video_->TryToReschedule();
      ZX_ASSERT(adapter->video_->video_decoder() == adapter->decoder_);
      adapter->decoder_->state_ = Vp9Decoder::DecoderState::kPausedAtHeader;
      adapter->queued_frame_sizes_.clear();
    }
    {
      std::lock_guard<std::mutex> lock(adapter->lock_);
      adapter->is_process_input_queued_ = false;
    }
  }

  zx_status_t CallInitializeFrames(CodecAdapterVp9* adapter) {
    std::lock_guard<std::mutex> lock(*adapter->video_->video_decoder_lock());
    return adapter->InitializeFrames(kVp9OutputBufferCount, kVp9OutputBufferCount, 64, 32, 64, 64,
                                     32, false, 1, 1);
  }

  Vp9Decoder* GetDecoder(CodecAdapterVp9* adapter) {
    std::lock_guard<std::mutex> lock(*adapter->video_->video_decoder_lock());
    return adapter->decoder_;
  }

  VideoDecoder* GetCurrentVideoDecoder(DeviceCtx* device) {
    std::lock_guard<std::mutex> lock(*device->video()->video_decoder_lock());
    return device->video()->video_decoder();
  }

  uint32_t GetValidFramesCount(Vp9Decoder* decoder, AmlogicVideo* video) {
    std::lock_guard<std::mutex> lock(*video->video_decoder_lock());
    return decoder->valid_frames_count_;
  }

  bool GetWaitingForNewFrames(Vp9Decoder* decoder, AmlogicVideo* video) {
    std::lock_guard<std::mutex> lock(*video->video_decoder_lock());
    return decoder->waiting_for_new_frames_;
  }

  void MarkWaitingForNewFrames(Vp9Decoder* decoder, AmlogicVideo* video) {
    std::lock_guard<std::mutex> lock(*video->video_decoder_lock());
    decoder->waiting_for_new_frames_ = true;
  }

  void CleanupDevice(DeviceCtx* device) {
    device->DdkAsyncRemove();
    mock_ddk::ReleaseFlaggedDevices(root_.get());
    root_.reset();
  }
};

TEST_F(CodecAdapterVp9Test, InitializeFramesPositiveControl) {
  auto* device = Init();
  DummyEvents events;
  std::mutex lock;
  auto adapter = CreateVp9Adapter(device, lock, &events);

  std::vector<std::unique_ptr<CodecBufferForTest>> buffers;
  std::vector<std::unique_ptr<CodecPacket>> packets;
  ConfigureAdapterOutputBuffers(adapter.get(), kVp9OutputBufferCount, &buffers, &packets);

  adapter->CoreCodecStartStream();
  SwapInAndPrepareForInitializeFrames(adapter.get());
  Vp9Decoder* decoder = GetDecoder(adapter.get());
  ASSERT_NE(nullptr, decoder);
  EXPECT_EQ(decoder, GetCurrentVideoDecoder(device));

  MarkWaitingForNewFrames(decoder, device->video());
  ASSERT_EQ(ZX_OK, CallInitializeFrames(adapter.get()));
  DrainSharedFidl(device);

  EXPECT_EQ(kVp9OutputBufferCount, GetValidFramesCount(decoder, device->video()));
  EXPECT_FALSE(GetWaitingForNewFrames(decoder, device->video()));

  adapter->CoreCodecStopStream();
  DestroyVp9Adapter(device, adapter);
  CleanupDevice(device);
}

TEST_F(CodecAdapterVp9Test, StaleInitializeFramesDroppedAfterStopStream) {
  auto* device = Init();
  DummyEvents events;
  std::mutex lock;
  auto adapter = CreateVp9Adapter(device, lock, &events);

  std::vector<std::unique_ptr<CodecBufferForTest>> buffers;
  std::vector<std::unique_ptr<CodecPacket>> packets;
  ConfigureAdapterOutputBuffers(adapter.get(), kVp9OutputBufferCount, &buffers, &packets);

  adapter->CoreCodecStartStream();
  SwapInAndPrepareForInitializeFrames(adapter.get());

  ASSERT_NO_FATAL_FAILURE(RunWithSharedFidlBlocked(device, [&] {
    ASSERT_EQ(ZX_OK, CallInitializeFrames(adapter.get()));
    adapter->CoreCodecStopStream();
  }));
  DrainSharedFidl(device);

  EXPECT_EQ(nullptr, GetDecoder(adapter.get()));
  EXPECT_EQ(nullptr, GetCurrentVideoDecoder(device));

  DestroyVp9Adapter(device, adapter);
  CleanupDevice(device);
}

TEST_F(CodecAdapterVp9Test, StaleInitializeFramesDroppedWithForeignDecoder) {
  auto* device = Init();
  DummyEvents events_a;
  DummyEvents events_b;
  std::mutex lock_a;
  std::mutex lock_b;
  std::vector<std::unique_ptr<CodecBufferForTest>> buffers_a;
  std::vector<std::unique_ptr<CodecPacket>> packets_a;
  auto adapter_a = CreateVp9Adapter(device, lock_a, &events_a);
  auto adapter_b = CreateVp9Adapter(device, lock_b, &events_b);

  ConfigureAdapterOutputBuffers(adapter_a.get(), kVp9OutputBufferCount, &buffers_a, &packets_a);

  adapter_a->CoreCodecStartStream();
  SwapInAndPrepareForInitializeFrames(adapter_a.get());

  // Start adapter_b and ensure it is ready to be swapped in by TryToReschedule() when adapter_a
  // stops.
  adapter_b->CoreCodecStartStream();
  Vp9Decoder* decoder_b = GetDecoder(adapter_b.get());
  ASSERT_NE(nullptr, decoder_b);
  PrepareVp9DecoderToSwapIn(adapter_b.get());

  // Enqueue stale closure from adapter_a, then stop adapter_a (which swaps in adapter_b) while
  // keeping adapter_a's output buffers configured so the stale closure passes the lock_ buffer
  // checks and reaches the video_decoder_lock() guard while decoder_b is active.
  ASSERT_NO_FATAL_FAILURE(RunWithSharedFidlBlocked(device, [&] {
    ASSERT_EQ(ZX_OK, CallInitializeFrames(adapter_a.get()));
    adapter_a->CoreCodecStopStream();
    ASSERT_EQ(decoder_b, GetCurrentVideoDecoder(device));
  }));
  DrainSharedFidl(device);

  EXPECT_EQ(decoder_b, GetCurrentVideoDecoder(device));
  EXPECT_EQ(0u, GetValidFramesCount(decoder_b, device->video()));

  adapter_b->CoreCodecStopStream();
  DestroyVp9Adapter(device, adapter_a);
  DestroyVp9Adapter(device, adapter_b);
  CleanupDevice(device);
}

TEST_F(CodecAdapterVp9Test, StaleInitializeFramesDroppedWithForeignDecoderAndFreedBuffers) {
  auto* device = Init();
  DummyEvents events_a;
  DummyEvents events_b;
  std::mutex lock_a;
  std::mutex lock_b;
  auto adapter_a = CreateVp9Adapter(device, lock_a, &events_a);
  auto adapter_b = CreateVp9Adapter(device, lock_b, &events_b);

  std::vector<std::unique_ptr<CodecBufferForTest>> buffers_a;
  std::vector<std::unique_ptr<CodecPacket>> packets_a;
  ConfigureAdapterOutputBuffers(adapter_a.get(), kVp9OutputBufferCount, &buffers_a, &packets_a);

  adapter_a->CoreCodecStartStream();
  SwapInAndPrepareForInitializeFrames(adapter_a.get());

  // Start adapter_b and ensure it is ready to be swapped in by TryToReschedule() when adapter_a
  // stops.
  adapter_b->CoreCodecStartStream();
  Vp9Decoder* decoder_b = GetDecoder(adapter_b.get());
  ASSERT_NE(nullptr, decoder_b);
  PrepareVp9DecoderToSwapIn(adapter_b.get());

  // Enqueue stale closure from adapter_a, then stop adapter_a (which swaps in adapter_b),
  // unconfigure and free adapter_a's buffers before releasing shared_fidl.
  ASSERT_NO_FATAL_FAILURE(RunWithSharedFidlBlocked(device, [&] {
    ASSERT_EQ(ZX_OK, CallInitializeFrames(adapter_a.get()));
    adapter_a->CoreCodecStopStream();
    ASSERT_EQ(decoder_b, GetCurrentVideoDecoder(device));

    adapter_a->CoreCodecEnsureBuffersNotConfigured(kOutputPort);
    packets_a.clear();
    buffers_a.clear();
  }));
  DrainSharedFidl(device);

  EXPECT_EQ(0u, GetValidFramesCount(decoder_b, device->video()));

  adapter_b->CoreCodecStopStream();
  DestroyVp9Adapter(device, adapter_a);
  DestroyVp9Adapter(device, adapter_b);
  CleanupDevice(device);
}

TEST_F(CodecAdapterVp9Test, StaleInitializeFramesDroppedAfterSameAdapterStreamRestart) {
  auto* device = Init();
  DummyEvents events;
  std::mutex lock;
  auto adapter = CreateVp9Adapter(device, lock, &events);

  std::vector<std::unique_ptr<CodecBufferForTest>> buffers;
  std::vector<std::unique_ptr<CodecPacket>> packets;
  ConfigureAdapterOutputBuffers(adapter.get(), kVp9OutputBufferCount, &buffers, &packets);

  adapter->CoreCodecStartStream();
  SwapInAndPrepareForInitializeFrames(adapter.get());

  Vp9Decoder* decoder_stream2 = nullptr;
  ASSERT_NO_FATAL_FAILURE(RunWithSharedFidlBlocked(device, [&] {
    ASSERT_EQ(ZX_OK, CallInitializeFrames(adapter.get()));
    adapter->CoreCodecStopStream();
    adapter->CoreCodecStartStream();
    SwapInAndPrepareForInitializeFrames(adapter.get());
    decoder_stream2 = GetDecoder(adapter.get());
    ASSERT_NE(nullptr, decoder_stream2);
    ASSERT_EQ(decoder_stream2, GetCurrentVideoDecoder(device));
  }));
  DrainSharedFidl(device);

  EXPECT_EQ(0u, GetValidFramesCount(decoder_stream2, device->video()));

  adapter->CoreCodecStopStream();
  DestroyVp9Adapter(device, adapter);
  CleanupDevice(device);
}

TEST_F(CodecAdapterVp9Test, StaleInitializeFramesDroppedAfterBuffersUnconfigured) {
  auto* device = Init();
  DummyEvents events;
  std::mutex lock;
  auto adapter = CreateVp9Adapter(device, lock, &events);

  std::vector<std::unique_ptr<CodecBufferForTest>> buffers;
  std::vector<std::unique_ptr<CodecPacket>> packets;
  ConfigureAdapterOutputBuffers(adapter.get(), kVp9OutputBufferCount, &buffers, &packets);

  adapter->CoreCodecStartStream();
  SwapInAndPrepareForInitializeFrames(adapter.get());
  Vp9Decoder* decoder = GetDecoder(adapter.get());
  ASSERT_NE(nullptr, decoder);

  ASSERT_NO_FATAL_FAILURE(RunWithSharedFidlBlocked(device, [&] {
    ASSERT_EQ(ZX_OK, CallInitializeFrames(adapter.get()));
    adapter->CoreCodecEnsureBuffersNotConfigured(kOutputPort);
    packets.clear();
    buffers.clear();
  }));
  DrainSharedFidl(device);

  EXPECT_EQ(0u, GetValidFramesCount(decoder, device->video()));

  adapter->CoreCodecStopStream();
  DestroyVp9Adapter(device, adapter);
  CleanupDevice(device);
}

TEST_F(CodecAdapterVp9Test, StaleInitializeFramesDroppedAfterBuffersReconfigured) {
  auto* device = Init();
  DummyEvents events;
  std::mutex lock;
  auto adapter = CreateVp9Adapter(device, lock, &events);

  std::vector<std::unique_ptr<CodecBufferForTest>> buffers;
  std::vector<std::unique_ptr<CodecPacket>> packets;
  ConfigureAdapterOutputBuffers(adapter.get(), kVp9OutputBufferCount, &buffers, &packets);

  adapter->CoreCodecStartStream();
  SwapInAndPrepareForInitializeFrames(adapter.get());
  Vp9Decoder* decoder = GetDecoder(adapter.get());
  ASSERT_NE(nullptr, decoder);

  ASSERT_NO_FATAL_FAILURE(RunWithSharedFidlBlocked(device, [&] {
    ASSERT_EQ(ZX_OK, CallInitializeFrames(adapter.get()));
    adapter->CoreCodecEnsureBuffersNotConfigured(kOutputPort);
    packets.clear();
    buffers.clear();
    // Reconfigure output buffers before the stale closure runs so all_output_buffers_ is
    // non-empty and output_buffers_generation_ must reject the stale closure.
    ConfigureAdapterOutputBuffers(adapter.get(), kVp9OutputBufferCount, &buffers, &packets);
  }));
  DrainSharedFidl(device);

  EXPECT_EQ(0u, GetValidFramesCount(decoder, device->video()));

  adapter->CoreCodecStopStream();
  DestroyVp9Adapter(device, adapter);
  CleanupDevice(device);
}

class CodecAdapterH264MultiTest : public BindingTest {
 protected:
  static constexpr uint32_t kH264OutputBufferCount = 4;

  std::unique_ptr<CodecAdapterH264Multi> CreateH264Adapter(DeviceCtx* device, std::mutex& lock,
                                                           CodecAdapterEvents* events) {
    std::unique_ptr<CodecAdapterH264Multi> adapter;
    libsync::Completion created;
    ZX_ASSERT(async::PostTask(device->driver()->shared_fidl_loop()->dispatcher(), [&] {
                adapter = std::make_unique<CodecAdapterH264Multi>(lock, events, device);
                created.Signal();
              }) == ZX_OK);
    created.Wait();

    auto format_details = std::make_shared<fuchsia_media::FormatDetails>();
    format_details->mime_type("video/h264");
    adapter->CoreCodecInit(format_details);
    adapter->CoreCodecSetSecureMemoryMode(kInputPort, fuchsia_mediacodec::SecureMemoryMode::kOff);
    adapter->CoreCodecSetSecureMemoryMode(kOutputPort, fuchsia_mediacodec::SecureMemoryMode::kOff);
    return adapter;
  }

  void DestroyH264Adapter(DeviceCtx* device, std::unique_ptr<CodecAdapterH264Multi>& adapter) {
    libsync::Completion deleted;
    ZX_ASSERT(async::PostTask(device->driver()->shared_fidl_loop()->dispatcher(), [&] {
                adapter.reset();
                deleted.Signal();
              }) == ZX_OK);
    deleted.Wait();
  }

  void FenceCoreLoop(CodecAdapterH264Multi* adapter) {
    libsync::Completion done;
    ZX_ASSERT(async::PostTask(adapter->core_loop_.dispatcher(), [&done] { done.Signal(); }) ==
              ZX_OK);
    done.Wait();
  }

  void SwapInAndPrepareForInitializeFrames(CodecAdapterH264Multi* adapter) {
    {
      std::lock_guard<std::mutex> lock(*adapter->video_->video_decoder_lock());
      adapter->video_->TryToReschedule();
    }
    // Wait for AsyncPumpDecoder() queued by SwappedIn() to finish before forcing state.
    FenceCoreLoop(adapter);
    {
      std::lock_guard<std::mutex> lock(*adapter->video_->video_decoder_lock());
      ZX_ASSERT(adapter->video_->video_decoder() == adapter->decoder_);
      adapter->decoder_->state_ = H264MultiDecoder::DecoderState::kWaitingForConfigChange;
      adapter->decoder_->is_decoder_started_ = true;
      adapter->decoder_->waiting_for_surfaces_ = true;
    }
  }

  zx_status_t CallInitializeFrames(CodecAdapterH264Multi* adapter) {
    std::lock_guard<std::mutex> lock(*adapter->video_->video_decoder_lock());
    return adapter->InitializeFrames(kH264OutputBufferCount, 24, 64, 32, 64, 64, 32, false, 1, 1);
  }

  H264MultiDecoder* GetDecoder(CodecAdapterH264Multi* adapter) {
    std::lock_guard<std::mutex> lock(*adapter->video_->video_decoder_lock());
    return adapter->decoder_;
  }

  VideoDecoder* GetCurrentVideoDecoder(DeviceCtx* device) {
    std::lock_guard<std::mutex> lock(*device->video()->video_decoder_lock());
    return device->video()->video_decoder();
  }

  size_t GetVideoFramesCount(H264MultiDecoder* decoder, AmlogicVideo* video) {
    std::lock_guard<std::mutex> lock(*video->video_decoder_lock());
    return decoder->video_frames_.size();
  }

  bool GetWaitingForSurfaces(H264MultiDecoder* decoder, AmlogicVideo* video) {
    std::lock_guard<std::mutex> lock(*video->video_decoder_lock());
    return decoder->waiting_for_surfaces_;
  }

  void CleanupDevice(DeviceCtx* device) {
    device->DdkAsyncRemove();
    mock_ddk::ReleaseFlaggedDevices(root_.get());
    root_.reset();
  }
};

TEST_F(CodecAdapterH264MultiTest, InitializeFramesPositiveControl) {
  auto* device = Init();
  DummyEvents events;
  std::mutex lock;
  auto adapter = CreateH264Adapter(device, lock, &events);

  std::vector<std::unique_ptr<CodecBufferForTest>> buffers;
  std::vector<std::unique_ptr<CodecPacket>> packets;
  ConfigureAdapterOutputBuffers(adapter.get(), kH264OutputBufferCount, &buffers, &packets);

  adapter->CoreCodecStartStream();
  SwapInAndPrepareForInitializeFrames(adapter.get());
  H264MultiDecoder* decoder = GetDecoder(adapter.get());
  ASSERT_NE(nullptr, decoder);
  EXPECT_EQ(decoder, GetCurrentVideoDecoder(device));

  ASSERT_EQ(ZX_OK, CallInitializeFrames(adapter.get()));
  DrainSharedFidl(device);
  FenceCoreLoop(adapter.get());

  EXPECT_EQ(kH264OutputBufferCount, GetVideoFramesCount(decoder, device->video()));
  EXPECT_FALSE(GetWaitingForSurfaces(decoder, device->video()));

  adapter->CoreCodecStopStream();
  DestroyH264Adapter(device, adapter);
  CleanupDevice(device);
}

TEST_F(CodecAdapterH264MultiTest, StaleInitializeFramesDroppedAfterStopStream) {
  auto* device = Init();
  DummyEvents events;
  std::mutex lock;
  auto adapter = CreateH264Adapter(device, lock, &events);

  std::vector<std::unique_ptr<CodecBufferForTest>> buffers;
  std::vector<std::unique_ptr<CodecPacket>> packets;
  ConfigureAdapterOutputBuffers(adapter.get(), kH264OutputBufferCount, &buffers, &packets);

  adapter->CoreCodecStartStream();
  SwapInAndPrepareForInitializeFrames(adapter.get());

  ASSERT_NO_FATAL_FAILURE(RunWithSharedFidlBlocked(device, [&] {
    ASSERT_EQ(ZX_OK, CallInitializeFrames(adapter.get()));
    adapter->CoreCodecStopStream();
  }));
  DrainSharedFidl(device);
  FenceCoreLoop(adapter.get());

  EXPECT_EQ(nullptr, GetDecoder(adapter.get()));
  EXPECT_EQ(nullptr, GetCurrentVideoDecoder(device));

  DestroyH264Adapter(device, adapter);
  CleanupDevice(device);
}

TEST_F(CodecAdapterH264MultiTest, StaleInitializeFramesDroppedWithForeignDecoder) {
  auto* device = Init();
  DummyEvents events_a;
  DummyEvents events_b;
  std::mutex lock_a;
  std::mutex lock_b;
  std::vector<std::unique_ptr<CodecBufferForTest>> buffers_a;
  std::vector<std::unique_ptr<CodecPacket>> packets_a;
  auto adapter_a = CreateH264Adapter(device, lock_a, &events_a);
  auto adapter_b = CreateH264Adapter(device, lock_b, &events_b);

  ConfigureAdapterOutputBuffers(adapter_a.get(), kH264OutputBufferCount, &buffers_a, &packets_a);

  adapter_a->CoreCodecStartStream();
  SwapInAndPrepareForInitializeFrames(adapter_a.get());

  adapter_b->CoreCodecStartStream();
  H264MultiDecoder* decoder_b = GetDecoder(adapter_b.get());
  ASSERT_NE(nullptr, decoder_b);

  // Enqueue stale closure from adapter_a, then stop adapter_a (which swaps in adapter_b) while
  // keeping adapter_a's output buffers configured so the stale closure passes the lock_ buffer
  // checks and reaches the video_decoder_lock() guard while decoder_b is active.
  ASSERT_NO_FATAL_FAILURE(RunWithSharedFidlBlocked(device, [&] {
    ASSERT_EQ(ZX_OK, CallInitializeFrames(adapter_a.get()));
    adapter_a->CoreCodecStopStream();
    // TryToReschedule() during CoreCodecStopStream() swapped in adapter_b's decoder.
    ASSERT_EQ(decoder_b, GetCurrentVideoDecoder(device));
  }));
  DrainSharedFidl(device);
  FenceCoreLoop(adapter_a.get());
  FenceCoreLoop(adapter_b.get());

  EXPECT_EQ(decoder_b, GetCurrentVideoDecoder(device));
  EXPECT_EQ(0u, GetVideoFramesCount(decoder_b, device->video()));

  adapter_b->CoreCodecStopStream();
  DestroyH264Adapter(device, adapter_a);
  DestroyH264Adapter(device, adapter_b);
  CleanupDevice(device);
}

TEST_F(CodecAdapterH264MultiTest, StaleInitializeFramesDroppedWithForeignDecoderAndFreedBuffers) {
  auto* device = Init();
  DummyEvents events_a;
  DummyEvents events_b;
  std::mutex lock_a;
  std::mutex lock_b;
  auto adapter_a = CreateH264Adapter(device, lock_a, &events_a);
  auto adapter_b = CreateH264Adapter(device, lock_b, &events_b);

  std::vector<std::unique_ptr<CodecBufferForTest>> buffers_a;
  std::vector<std::unique_ptr<CodecPacket>> packets_a;
  ConfigureAdapterOutputBuffers(adapter_a.get(), kH264OutputBufferCount, &buffers_a, &packets_a);

  adapter_a->CoreCodecStartStream();
  SwapInAndPrepareForInitializeFrames(adapter_a.get());

  adapter_b->CoreCodecStartStream();
  H264MultiDecoder* decoder_b = GetDecoder(adapter_b.get());
  ASSERT_NE(nullptr, decoder_b);

  ASSERT_NO_FATAL_FAILURE(RunWithSharedFidlBlocked(device, [&] {
    ASSERT_EQ(ZX_OK, CallInitializeFrames(adapter_a.get()));
    adapter_a->CoreCodecStopStream();
    // TryToReschedule() during CoreCodecStopStream() swapped in adapter_b's decoder.
    ASSERT_EQ(decoder_b, GetCurrentVideoDecoder(device));
    adapter_a->CoreCodecEnsureBuffersNotConfigured(kOutputPort);
    packets_a.clear();
    buffers_a.clear();
  }));
  DrainSharedFidl(device);
  FenceCoreLoop(adapter_a.get());
  FenceCoreLoop(adapter_b.get());

  EXPECT_EQ(0u, GetVideoFramesCount(decoder_b, device->video()));

  adapter_b->CoreCodecStopStream();
  DestroyH264Adapter(device, adapter_a);
  DestroyH264Adapter(device, adapter_b);
  CleanupDevice(device);
}

TEST_F(CodecAdapterH264MultiTest, StaleInitializeFramesDroppedAfterSameAdapterStreamRestart) {
  auto* device = Init();
  DummyEvents events;
  std::mutex lock;
  auto adapter = CreateH264Adapter(device, lock, &events);

  std::vector<std::unique_ptr<CodecBufferForTest>> buffers;
  std::vector<std::unique_ptr<CodecPacket>> packets;
  ConfigureAdapterOutputBuffers(adapter.get(), kH264OutputBufferCount, &buffers, &packets);

  adapter->CoreCodecStartStream();
  SwapInAndPrepareForInitializeFrames(adapter.get());

  H264MultiDecoder* decoder_stream2 = nullptr;
  ASSERT_NO_FATAL_FAILURE(RunWithSharedFidlBlocked(device, [&] {
    ASSERT_EQ(ZX_OK, CallInitializeFrames(adapter.get()));
    adapter->CoreCodecStopStream();
    adapter->CoreCodecStartStream();
    SwapInAndPrepareForInitializeFrames(adapter.get());
    decoder_stream2 = GetDecoder(adapter.get());
    ASSERT_NE(nullptr, decoder_stream2);
    ASSERT_EQ(decoder_stream2, GetCurrentVideoDecoder(device));
  }));
  DrainSharedFidl(device);
  FenceCoreLoop(adapter.get());

  EXPECT_EQ(0u, GetVideoFramesCount(decoder_stream2, device->video()));

  adapter->CoreCodecStopStream();
  DestroyH264Adapter(device, adapter);
  CleanupDevice(device);
}

TEST_F(CodecAdapterH264MultiTest, StaleInitializeFramesDroppedAfterBuffersUnconfigured) {
  auto* device = Init();
  DummyEvents events;
  std::mutex lock;
  auto adapter = CreateH264Adapter(device, lock, &events);

  std::vector<std::unique_ptr<CodecBufferForTest>> buffers;
  std::vector<std::unique_ptr<CodecPacket>> packets;
  ConfigureAdapterOutputBuffers(adapter.get(), kH264OutputBufferCount, &buffers, &packets);

  adapter->CoreCodecStartStream();
  SwapInAndPrepareForInitializeFrames(adapter.get());
  H264MultiDecoder* decoder = GetDecoder(adapter.get());
  ASSERT_NE(nullptr, decoder);

  ASSERT_NO_FATAL_FAILURE(RunWithSharedFidlBlocked(device, [&] {
    ASSERT_EQ(ZX_OK, CallInitializeFrames(adapter.get()));
    adapter->CoreCodecEnsureBuffersNotConfigured(kOutputPort);
    packets.clear();
    buffers.clear();
  }));
  DrainSharedFidl(device);
  FenceCoreLoop(adapter.get());

  EXPECT_EQ(0u, GetVideoFramesCount(decoder, device->video()));

  adapter->CoreCodecStopStream();
  DestroyH264Adapter(device, adapter);
  CleanupDevice(device);
}

TEST_F(CodecAdapterH264MultiTest, StaleInitializeFramesDroppedAfterBuffersReconfigured) {
  auto* device = Init();
  DummyEvents events;
  std::mutex lock;
  auto adapter = CreateH264Adapter(device, lock, &events);

  std::vector<std::unique_ptr<CodecBufferForTest>> buffers;
  std::vector<std::unique_ptr<CodecPacket>> packets;
  ConfigureAdapterOutputBuffers(adapter.get(), kH264OutputBufferCount, &buffers, &packets);

  adapter->CoreCodecStartStream();
  SwapInAndPrepareForInitializeFrames(adapter.get());
  H264MultiDecoder* decoder = GetDecoder(adapter.get());
  ASSERT_NE(nullptr, decoder);

  ASSERT_NO_FATAL_FAILURE(RunWithSharedFidlBlocked(device, [&] {
    ASSERT_EQ(ZX_OK, CallInitializeFrames(adapter.get()));
    adapter->CoreCodecEnsureBuffersNotConfigured(kOutputPort);
    packets.clear();
    buffers.clear();
    // Reconfigure output buffers before the stale closure runs so all_output_buffers_ is
    // non-empty and output_buffers_generation_ must reject the stale closure.
    ConfigureAdapterOutputBuffers(adapter.get(), kH264OutputBufferCount, &buffers, &packets);
  }));
  DrainSharedFidl(device);
  FenceCoreLoop(adapter.get());

  EXPECT_EQ(0u, GetVideoFramesCount(decoder, device->video()));

  adapter->CoreCodecStopStream();
  DestroyH264Adapter(device, adapter);
  CleanupDevice(device);
}

}  // namespace test
}  // namespace amlogic_decoder
