// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <endian.h>
#include <fidl/fuchsia.camera/cpp/fidl.h>
#include <fidl/fuchsia.hardware.camera/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.peripheral/cpp/wire.h>
#include <lib/component/incoming/cpp/service_member_watcher.h>
#include <lib/usb-virtual-bus-launcher/usb-virtual-bus-launcher.h>
#include <lib/zx/eventpair.h>
#include <lib/zx/vmo.h>

#include <cstdint>
#include <optional>
#include <vector>

#include <gtest/gtest.h>

#include "src/camera/drivers/usb_video/tests/fake_uvc_constants.h"
#include "src/lib/testing/predicates/status.h"

namespace camera::usb_video::test {
namespace {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fperipheral = fuchsia_hardware_usb_peripheral;

class StreamEventHandler : public fidl::SyncEventHandler<fuchsia_camera::Stream> {
 public:
  void OnFrameAvailable(fidl::Event<fuchsia_camera::Stream::OnFrameAvailable>& event) override {
    last_frame_ = event.frame();
  }

  std::optional<fuchsia_camera::FrameAvailableEvent> TakeLastFrame() {
    std::optional<fuchsia_camera::FrameAvailableEvent> frame = std::move(last_frame_);
    last_frame_.reset();
    return frame;
  }

 private:
  std::optional<fuchsia_camera::FrameAvailableEvent> last_frame_;
};

void VerifyAndConsumeFrames(fidl::SyncClient<fuchsia_camera::Stream>& stream,
                            const std::vector<zx::vmo>& vmos, size_t count,
                            std::vector<std::vector<uint8_t>>* received_payloads = nullptr) {
  StreamEventHandler handler;
  for (size_t i = 0; i < count; ++i) {
    fidl::Status event_status = stream.HandleOneEvent(handler);
    ASSERT_TRUE(event_status.ok()) << event_status.FormatDescription();
    std::optional<fuchsia_camera::FrameAvailableEvent> event = handler.TakeLastFrame();
    ASSERT_TRUE(event.has_value());
    EXPECT_EQ(event->frame_status(), fuchsia_camera::FrameStatus::kOk);
    ASSERT_LT(event->buffer_id(), vmos.size());

    std::vector<uint8_t> buf(kPixelPayloadBytes);
    ASSERT_EQ(vmos[event->buffer_id()].read(buf.data(), 0, buf.size()), ZX_OK);
    // Verify deterministic ramp (+1 mod 256 per pixel byte) across frames.
    for (size_t j = 1; j < buf.size(); ++j) {
      SCOPED_TRACE(::testing::Message() << "frame=" << i << " byte=" << j);
      ASSERT_EQ(buf[j], static_cast<uint8_t>((static_cast<size_t>(buf[0]) + j) & 0xFFu));
    }
    if (received_payloads != nullptr) {
      received_payloads->push_back(std::move(buf));
    }
    auto release_status = stream->ReleaseFrame({event->buffer_id()});
    ASSERT_TRUE(release_status.is_ok()) << release_status.error_value().FormatDescription();
  }
}

class UsbVideoIntegrationTest : public ::testing::Test {
 protected:
  void SetUp() override {
    zx::result bus = usb_virtual::BusLauncher::Create({
        fuchsia_component_test::Capability::WithService(
            fuchsia_component_test::Service{{.name = fuchsia_hardware_camera::Service::Name}}),
    });
    ASSERT_OK(bus);
    bus_ = std::move(bus.value());

    fperipheral::wire::FunctionDescriptor uvc_desc{
        .interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kVideo),
        .interface_subclass = fidl::ToUnderlying(fdescriptor::VideoSubclass::kInterfaceCollection),
        .interface_protocol = 0,
    };
    std::vector<fperipheral::wire::FunctionDescriptor> descs = {uvc_desc};
    ASSERT_OK(bus_->SetupPeripheralDevice(
        {
            .bcd_usb = htole16(0x0200),
            .b_device_class = 0xEF,
            .b_device_sub_class = 0x02,
            .b_device_protocol = 0x01,
            .b_max_packet_size0 = 64,
            .id_vendor = htole16(0x18d1),
            .id_product = htole16(0x5042),
            .bcd_device = htole16(0x0100),
            .b_num_configurations = 1,
        },
        {fidl::VectorView<fperipheral::wire::FunctionDescriptor>::FromExternal(descs)}));

    component::SyncServiceMemberWatcher<fuchsia_hardware_camera::Service::Device> watcher(
        bus_->GetExposedDir());
    zx::result device = watcher.GetNextInstance(false);
    ASSERT_OK(device);

    zx::result control_endpoints = fidl::CreateEndpoints<fuchsia_camera::Control>();
    ASSERT_OK(control_endpoints);
    fidl::OneWayStatus get_channel_status =
        fidl::WireCall(*device)->GetChannel(control_endpoints->server.TakeChannel());
    ASSERT_TRUE(get_channel_status.ok()) << get_channel_status.FormatDescription();
    control_.Bind(std::move(control_endpoints->client));
  }

  void TearDown() override {
    control_ = {};
    if (bus_.has_value()) {
      ASSERT_OK(bus_->ClearPeripheralDeviceFunctions());
      ASSERT_OK(bus_->Disable());
    }
  }

  fidl::SyncClient<fuchsia_camera::Control>& control() { return control_; }
  usb_virtual::BusLauncher& bus() {
    ZX_ASSERT(bus_.has_value());
    return *bus_;
  }

 private:
  std::optional<usb_virtual::BusLauncher> bus_;
  fidl::SyncClient<fuchsia_camera::Control> control_;
};

TEST_F(UsbVideoIntegrationTest, EndToEndFrameStreaming) {
  auto info_res = control()->GetDeviceInfo();
  ASSERT_TRUE(info_res.is_ok()) << info_res.error_value().FormatDescription();
  EXPECT_EQ(info_res->device_info().vendor_id(), 0x18d1u);
  EXPECT_EQ(info_res->device_info().product_id(), 0x5042u);
  EXPECT_EQ(info_res->device_info().max_stream_count(), 1u);

  auto fmt_res = control()->GetFormats({0});
  ASSERT_TRUE(fmt_res.is_ok()) << fmt_res.error_value().FormatDescription();
  ASSERT_EQ(fmt_res->status(), ZX_OK);
  ASSERT_EQ(fmt_res->total_format_count(), 1u);
  ASSERT_EQ(fmt_res->formats().size(), 1u);
  const auto& format = fmt_res->formats()[0].format();
  EXPECT_EQ(format.width(), kWidth);
  EXPECT_EQ(format.height(), kHeight);
  EXPECT_EQ(format.pixel_format().type(), fuchsia_sysmem::PixelFormatType::kNv12);

  auto create_and_bind_stream =
      [&](zx::eventpair& client_token,
          std::vector<zx::vmo>& vmos) -> std::optional<fidl::SyncClient<fuchsia_camera::Stream>> {
    fuchsia_sysmem::BufferCollectionInfo buffer_collection;
    constexpr uint32_t kBufferCount = 3;
    buffer_collection.buffer_count(kBufferCount);
    buffer_collection.vmo_size(kMaxVideoFrameSize);
    buffer_collection.format().image(format);

    vmos.clear();
    for (uint32_t i = 0; i < kBufferCount; ++i) {
      zx::vmo vmo;
      EXPECT_EQ(zx::vmo::create(kMaxVideoFrameSize, 0, &vmo), ZX_OK);
      zx::vmo dup;
      EXPECT_EQ(vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup), ZX_OK);
      vmos.push_back(std::move(dup));
      buffer_collection.vmos()[i] = std::move(vmo);
    }

    zx::eventpair server_token;
    EXPECT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);

    fuchsia_camera::FrameRate frame_rate(10000000, kFrameInterval);
    zx::result stream_endpoints = fidl::CreateEndpoints<fuchsia_camera::Stream>();
    EXPECT_TRUE(stream_endpoints.is_ok()) << stream_endpoints.status_string();
    auto create_status =
        control()->CreateStream({std::move(buffer_collection), frame_rate,
                                 std::move(stream_endpoints->server), std::move(server_token)});
    EXPECT_TRUE(create_status.is_ok()) << create_status.error_value().FormatDescription();
    if (!stream_endpoints.is_ok() || create_status.is_error()) {
      return std::nullopt;
    }
    return fidl::SyncClient<fuchsia_camera::Stream>(std::move(stream_endpoints->client));
  };

  // First stream: verify Start(), Stop(), Start() resume, and clean closure.
  {
    zx::eventpair client_token;
    std::vector<zx::vmo> vmos;
    auto stream = create_and_bind_stream(client_token, vmos);
    ASSERT_TRUE(stream.has_value());

    auto start_status = (*stream)->Start();
    ASSERT_TRUE(start_status.is_ok()) << start_status.error_value().FormatDescription();

    std::vector<std::vector<uint8_t>> received_payloads;
    ASSERT_NO_FATAL_FAILURE(VerifyAndConsumeFrames(*stream, vmos, 2, &received_payloads));
    ASSERT_EQ(received_payloads.size(), 2u);
    EXPECT_NE(received_payloads[0], received_payloads[1]);

    auto stop_status = (*stream)->Stop();
    ASSERT_TRUE(stop_status.is_ok()) << stop_status.error_value().FormatDescription();

    // Restart frame delivery on the same stream and verify new frames arrive.
    auto restart_status = (*stream)->Start();
    ASSERT_TRUE(restart_status.is_ok()) << restart_status.error_value().FormatDescription();

    std::vector<std::vector<uint8_t>> resumed_payloads;
    ASSERT_NO_FATAL_FAILURE(VerifyAndConsumeFrames(*stream, vmos, 2, &resumed_payloads));
    ASSERT_EQ(resumed_payloads.size(), 2u);
    EXPECT_NE(resumed_payloads[0], resumed_payloads[1]);

    auto final_stop = (*stream)->Stop();
    ASSERT_TRUE(final_stop.is_ok()) << final_stop.error_value().FormatDescription();
    stream.reset();

    zx_signals_t observed = 0;
    ASSERT_EQ(client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
              ZX_OK);
    EXPECT_TRUE(observed & ZX_EVENTPAIR_PEER_CLOSED);
  }

  // Second stream: verify CreateStream + alt-setting restart end-to-end.
  {
    zx::eventpair client_token;
    std::vector<zx::vmo> vmos;
    auto stream = create_and_bind_stream(client_token, vmos);
    ASSERT_TRUE(stream.has_value());

    auto start_status = (*stream)->Start();
    ASSERT_TRUE(start_status.is_ok()) << start_status.error_value().FormatDescription();

    ASSERT_NO_FATAL_FAILURE(VerifyAndConsumeFrames(*stream, vmos, 1));

    auto stop_status = (*stream)->Stop();
    ASSERT_TRUE(stop_status.is_ok()) << stop_status.error_value().FormatDescription();
    stream.reset();

    zx_signals_t observed = 0;
    ASSERT_EQ(client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
              ZX_OK);
    EXPECT_TRUE(observed & ZX_EVENTPAIR_PEER_CLOSED);
  }
}

TEST_F(UsbVideoIntegrationTest, MidStreamDisconnectDoesNotHang) {
  auto fmt_res = control()->GetFormats({0});
  ASSERT_TRUE(fmt_res.is_ok()) << fmt_res.error_value().FormatDescription();
  ASSERT_EQ(fmt_res->status(), ZX_OK);
  ASSERT_EQ(fmt_res->formats().size(), 1u);
  const auto& format = fmt_res->formats()[0].format();

  fuchsia_sysmem::BufferCollectionInfo buffer_collection;
  constexpr uint32_t kBufferCount = 3;
  buffer_collection.buffer_count(kBufferCount);
  buffer_collection.vmo_size(kMaxVideoFrameSize);
  buffer_collection.format().image(format);

  std::vector<zx::vmo> vmos;
  for (uint32_t i = 0; i < kBufferCount; ++i) {
    zx::vmo vmo;
    ASSERT_EQ(zx::vmo::create(kMaxVideoFrameSize, 0, &vmo), ZX_OK);
    zx::vmo dup;
    ASSERT_EQ(vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup), ZX_OK);
    vmos.push_back(std::move(dup));
    buffer_collection.vmos()[i] = std::move(vmo);
  }

  zx::eventpair client_token, server_token;
  ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);

  fuchsia_camera::FrameRate frame_rate(10000000, kFrameInterval);
  zx::result stream_endpoints = fidl::CreateEndpoints<fuchsia_camera::Stream>();
  ASSERT_OK(stream_endpoints);
  auto create_status =
      control()->CreateStream({std::move(buffer_collection), frame_rate,
                               std::move(stream_endpoints->server), std::move(server_token)});
  ASSERT_TRUE(create_status.is_ok()) << create_status.error_value().FormatDescription();

  fidl::SyncClient<fuchsia_camera::Stream> stream(std::move(stream_endpoints->client));
  auto start_status = stream->Start();
  ASSERT_TRUE(start_status.is_ok()) << start_status.error_value().FormatDescription();
  ASSERT_NO_FATAL_FAILURE(VerifyAndConsumeFrames(stream, vmos, 1));

  // Physically disconnect the virtual USB bus mid-stream and verify clean
  // driver teardown without hanging.
  ASSERT_OK(bus().Disconnect());

  zx_signals_t observed = 0;
  ASSERT_EQ(client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);
  EXPECT_TRUE(observed & ZX_EVENTPAIR_PEER_CLOSED);
  stream = {};
}

}  // namespace
}  // namespace camera::usb_video::test
