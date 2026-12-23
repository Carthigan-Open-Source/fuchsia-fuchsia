// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-composite/usb-interface.h"

#include <lib/async-loop/cpp/loop.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/sync/completion.h>
#include <lib/zx/time.h>

#include <cstring>
#include <queue>
#include <string_view>
#include <vector>

#include <fbl/alloc_checker.h>
#include <fbl/auto_lock.h>
#include <zxtest/zxtest.h>

#include "src/devices/usb/drivers/usb-composite/test-helper.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_composite {

// usb-composite.cc isn't compiled into this test, so stub out the driver lifecycle. The composite
// is never started here.
UsbComposite::UsbComposite() : fdf::DriverBase2(kDriverName) {}
UsbComposite::~UsbComposite() = default;
zx::result<> UsbComposite::Start(fdf::DriverContext context) { return zx::error(ZX_ERR_INTERNAL); }
void UsbComposite::Stop(fdf::StopCompleter completer) { completer(zx::ok()); }

std::queue<std::tuple<uint8_t, uint8_t*, size_t>> expect_get_additional_descriptor_list_;
void ExpectGetAdditionalDescriptorList(uint8_t last_interface_id, uint8_t* desc_list,
                                       size_t desc_size) {
  expect_get_additional_descriptor_list_.emplace(last_interface_id, desc_list, desc_size);
}
zx_status_t UsbComposite::GetAdditionalDescriptorList(uint8_t last_interface_id,
                                                      uint8_t* out_desc_list, size_t desc_count,
                                                      size_t* out_desc_actual) {
  EXPECT_GT(expect_get_additional_descriptor_list_.size(), 0);
  auto expected = expect_get_additional_descriptor_list_.front();
  EXPECT_EQ(std::get<0>(expected), last_interface_id);
  EXPECT_GE(desc_count, std::get<2>(expected));
  memcpy(out_desc_list, std::get<1>(expected), std::get<2>(expected));
  *out_desc_actual = std::get<2>(expected);
  expect_get_additional_descriptor_list_.pop();
  return ZX_OK;
}

std::queue<uint8_t> expect_claim_interface_;
void ExpectClaimInterface(uint8_t interface_id) { expect_claim_interface_.push(interface_id); }
zx_status_t UsbComposite::ClaimInterface(uint8_t interface_id, UsbInterface* claimant,
                                         const usb_interface_descriptor_t* desc,
                                         size_t copy_length) {
  EXPECT_NOT_NULL(claimant);
  EXPECT_NOT_NULL(desc);
  // Forwarded descriptor slice must point inside the immutable configuration descriptor buffer.
  const auto* desc_bytes = reinterpret_cast<const uint8_t*>(desc);
  EXPECT_GE(desc_bytes, config_desc_.data());
  EXPECT_LE(desc_bytes + copy_length, config_desc_.data() + config_desc_.size());
  EXPECT_GT(expect_claim_interface_.size(), 0);
  if (expect_claim_interface_.empty()) {
    return ZX_ERR_INTERNAL;
  }
  EXPECT_EQ(expect_claim_interface_.front(), interface_id);
  expect_claim_interface_.pop();
  zx::result<fbl::Array<uint8_t>> allocated =
      claimant->AllocateClaimedDescriptorsBuffer(copy_length);
  if (allocated.is_error()) {
    return allocated.error_value();
  }
  claimant->CommitClaimedDescriptors(std::move(*allocated), desc, copy_length, {});
  return ZX_OK;
}

std::queue<std::tuple<uint8_t, uint8_t, const UsbInterface*>> expect_set_interface_;
void ExpectSetInterface(uint8_t interface_id, uint8_t alt_setting, const UsbInterface* caller) {
  expect_set_interface_.emplace(interface_id, alt_setting, caller);
}
zx_status_t UsbComposite::SetInterface(uint8_t interface_id, uint8_t alt_setting,
                                       const UsbInterface* caller) {
  EXPECT_GT(expect_set_interface_.size(), 0);
  auto expected = expect_set_interface_.front();
  EXPECT_EQ(std::get<0>(expected), interface_id);
  EXPECT_EQ(std::get<1>(expected), alt_setting);
  EXPECT_EQ(std::get<2>(expected), caller);
  expect_set_interface_.pop();
  return ZX_OK;
}

// Only called once a published interface's child node is removed, which these tests never do.
void UsbComposite::RemoveInterface(UsbInterface* interface) { ADD_FAILURE(); }

template <auto* descriptors>
class UsbInterfaceTest : public zxtest::Test {
 public:
  void TearDown() override {
    fidl_client_ = {};
    composite_fidl_client_ = {};
    if (fidl_binding_.has_value() || composite_fidl_binding_.has_value()) {
      RunOnDispatcher(loop_.dispatcher(), [&] {
        fidl_binding_.reset();
        composite_fidl_binding_.reset();
      });
    }
    loop_.Shutdown();
    // Verify and clear global expectation queues after the FIDL loop is shut down so no
    // unconsumed expectations can leak across tests on early ASSERT_* exits.
    EXPECT_TRUE(expect_get_additional_descriptor_list_.empty());
    EXPECT_TRUE(expect_claim_interface_.empty());
    EXPECT_TRUE(expect_set_interface_.empty());
    expect_get_additional_descriptor_list_ = {};
    expect_claim_interface_ = {};
    expect_set_interface_ = {};
    // The interface holds a pointer to the composite, so it must go first.
    dut_.reset();
    if (parent_fidl_binding_.has_value()) {
      RunOnDispatcher(parent_loop_.dispatcher(), [&] { parent_fidl_binding_.reset(); });
    }
    parent_loop_.Shutdown();
    composite_.reset();
  }

  void InitTest();

  void SetDeviceDesc(const usb_device_descriptor_t& dev_desc) {
    composite_->device_desc_ = dev_desc;
  }

  void SetConfigDesc(uint8_t* config_desc, size_t config_length) {
    composite_->config_desc_.reset(config_desc, config_length);
  }

  template <typename T>
  void SetConfigDesc(const T& config_desc) {
    fbl::AllocChecker ac;
    auto* raw_config = new (&ac) uint8_t[sizeof(T)];
    ASSERT_TRUE(ac.check());
    memcpy(raw_config, &config_desc, sizeof(T));
    SetConfigDesc(raw_config, sizeof(T));
  }

  uint8_t last_interface_id() { return dut_->last_interface_id_.load(std::memory_order_acquire); }

  void SetInterfaceDescriptors(fbl::Array<uint8_t> new_descriptors) {
    fbl::AutoLock lock(composite_->lock());
    dut_->descriptors_ = std::move(new_descriptors);
  }

 protected:
  MockUsb usb_;
  FakeUsbFidlServer parent_fidl_server_;

  ddk::UsbProtocolClient usb_client_;
  fidl::SyncClient<fuchsia_hardware_usb::Usb> fidl_client_;
  fidl::SyncClient<fuchsia_hardware_usb_composite::Composite> composite_fidl_client_;
  // Never started; only used for its descriptors and the stubbed methods above.
  std::unique_ptr<UsbComposite> composite_ = std::make_unique<UsbComposite>();
  ddk::UsbCompositeProtocolClient composite_client_;
  std::unique_ptr<usb_composite::UsbInterface> dut_;

 private:
  template <typename Fn>
  static void RunOnDispatcher(async_dispatcher_t* dispatcher, Fn&& fn) {
    sync_completion_t done;
    ASSERT_OK(async::PostTask(dispatcher, [&] {
      fn();
      sync_completion_signal(&done);
    }));
    sync_completion_wait(&done, ZX_TIME_INFINITE);
  }

  template <typename T>
  void SetUpInterface(const T* descriptor, size_t desc_length) {
    ASSERT_OK(parent_loop_.StartThread("parent-usb-fidl"));
    ASSERT_OK(loop_.StartThread("usb-interface-fidl"));

    auto parent_endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb::Usb>();
    ASSERT_OK(parent_endpoints);
    RunOnDispatcher(parent_loop_.dispatcher(), [&] {
      parent_fidl_binding_.emplace(parent_loop_.dispatcher(), std::move(parent_endpoints->server),
                                   &parent_fidl_server_, fidl::kIgnoreBindingClosure);
    });

    zx::result ifc = UsbInterface::Create(composite_.get(), ddk::UsbProtocolClient(usb_.GetProto()),
                                          std::move(parent_endpoints->client), descriptor,
                                          desc_length, loop_.dispatcher());
    ASSERT_OK(ifc);
    dut_ = std::move(ifc.value());

    auto client_endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb::Usb>();
    ASSERT_OK(client_endpoints);
    auto composite_endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_composite::Composite>();
    ASSERT_OK(composite_endpoints);
    RunOnDispatcher(loop_.dispatcher(), [&] {
      fidl_binding_.emplace(loop_.dispatcher(), std::move(client_endpoints->server), dut_.get(),
                            fidl::kIgnoreBindingClosure);
      composite_fidl_binding_.emplace(loop_.dispatcher(), std::move(composite_endpoints->server),
                                      dut_.get(), fidl::kIgnoreBindingClosure);
    });
    fidl_client_.Bind(std::move(client_endpoints->client));
    composite_fidl_client_.Bind(std::move(composite_endpoints->client));

    // Fetch the Banjo protocols the same way a child driver would, through the compat callbacks.
    compat::DeviceServer::GenericProtocol generic_usb = dut_->usb_banjo_server_.callback()();
    usb_protocol_t usb_proto;
    usb_proto.ops = static_cast<const usb_protocol_ops_t*>(generic_usb.ops);
    usb_proto.ctx = generic_usb.ctx;
    usb_client_ = ddk::UsbProtocolClient(&usb_proto);
    ASSERT_TRUE(usb_client_.is_valid());

    compat::DeviceServer::GenericProtocol generic_composite =
        dut_->usb_composite_banjo_server_.callback()();
    usb_composite_protocol_t composite_proto;
    composite_proto.ops = static_cast<const usb_composite_protocol_ops_t*>(generic_composite.ops);
    composite_proto.ctx = generic_composite.ctx;
    composite_client_ = ddk::UsbCompositeProtocolClient(&composite_proto);
    ASSERT_TRUE(composite_client_.is_valid());
  }

  fdf_testing::ScopedGlobalLogger logger_;
  async::Loop parent_loop_{&kAsyncLoopConfigNeverAttachToThread};
  async::Loop loop_{&kAsyncLoopConfigNeverAttachToThread};
  std::optional<fidl::ServerBinding<fuchsia_hardware_usb::Usb>> fidl_binding_;
  std::optional<fidl::ServerBinding<fuchsia_hardware_usb_composite::Composite>>
      composite_fidl_binding_;
  std::optional<fidl::ServerBinding<fuchsia_hardware_usb::Usb>> parent_fidl_binding_;
};

// The interface configuration corresponding to a Interface with two endpoints and one alternate
// interface.
constexpr struct intf_config {
  usb_interface_descriptor_t interface;
  usb_endpoint_descriptor_t ep1;
  usb_endpoint_descriptor_t ep2;
  usb_interface_descriptor_t alt_interface1;
  usb_endpoint_descriptor_t ep1_alt1;
} kTestInterface = {
    .interface = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 0,
        .b_num_endpoints = 2,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .ep1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x81,
        .bm_attributes = 2,
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .ep2 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 2,
        .bm_attributes = 2,
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .alt_interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 1,
        .b_num_endpoints = 1,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .ep1_alt1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x7,
        .bm_attributes = 2,
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
};

// NoAssociationInterfaceTest tests an UsbInterface's ability to process interface descriptors
// with no association descriptors.
using NoAssociationInterfaceTest = UsbInterfaceTest<&kTestInterface>;

template <>
void NoAssociationInterfaceTest::InitTest() {
  usb_.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep2, {}, true);
  usb_.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep1, {}, true);
  SetUpInterface(&kTestInterface.interface, sizeof(kTestInterface));
  EXPECT_EQ(dut_->usb_class(), kTestInterface.interface.b_interface_class);
  EXPECT_EQ(dut_->usb_subclass(), kTestInterface.interface.b_interface_sub_class);
  EXPECT_EQ(dut_->usb_protocol(), kTestInterface.interface.b_interface_protocol);
}

TEST_F(NoAssociationInterfaceTest, SetUpTest) { InitTest(); }

TEST_F(NoAssociationInterfaceTest, SetAltSettingTest) {
  InitTest();

  usb_.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep2, {}, false);
  usb_.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep1_alt1, {}, true);
  usb_.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep1, {}, false);
  usb_.ExpectControlOut(ZX_OK, kStandardInterfaceOut,
                        fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface), 1, 0,
                        ZX_TIME_INFINITE, std::vector<uint8_t>{});
  EXPECT_OK(dut_->SetAltSetting(0, 1));
}

TEST_F(NoAssociationInterfaceTest, UsbProtocolTest) {
  // This set tests pass-through functions for owned interfaces and endpoints.
  InitTest();

  usb_.ExpectControlOut(ZX_OK, kClassInterfaceOut, 2, 3, 0, ZX_TIME_INFINITE,
                        std::vector<uint8_t>{5, 6});
  uint8_t write_buffer[] = {5, 6};
  EXPECT_OK(usb_client_.ControlOut(kClassInterfaceOut, 2, 3, 0, ZX_TIME_INFINITE, write_buffer,
                                   sizeof(write_buffer)));

  std::vector<uint8_t> expected_read_buffer = {6, 5, 4};
  usb_.ExpectControlIn(ZX_OK, kVendorDeviceIn, 9, 8, 7, ZX_TIME_INFINITE, expected_read_buffer);
  size_t actual;
  std::vector<uint8_t> read_buffer(expected_read_buffer.size());
  EXPECT_OK(usb_client_.ControlIn(kVendorDeviceIn, 9, 8, 7, ZX_TIME_INFINITE, read_buffer.data(),
                                  read_buffer.size(), &actual));
  EXPECT_EQ(actual, read_buffer.size());
  EXPECT_BYTES_EQ(read_buffer.data(), expected_read_buffer.data(), actual);

  usb_request_t expected_req = {
      .header = {
          .ep_address = kTestInterface.ep1.b_endpoint_address,
      },
      .size = 1243,
      .offset = 235,
  };
  usb_request_complete_callback_t expected_callback = {
      .ctx = &expected_req,
  };
  usb_.ExpectRequestQueue(expected_req, expected_callback);
  usb_client_.RequestQueue(&expected_req, &expected_callback);

  usb_.ExpectGetSpeed(USB_SPEED_SUPER);
  EXPECT_EQ(usb_client_.GetSpeed(), USB_SPEED_SUPER);

  usb_.ExpectGetConfiguration(8);
  EXPECT_EQ(usb_client_.GetConfiguration(), 8);

  EXPECT_EQ(usb_client_.SetConfiguration(6), ZX_ERR_NOT_SUPPORTED);

  EXPECT_EQ(usb_client_.EnableEndpoint(nullptr, nullptr, false), ZX_ERR_NOT_SUPPORTED);

  usb_.ExpectResetEndpoint(ZX_OK, kTestInterface.ep1.b_endpoint_address);
  EXPECT_OK(usb_client_.ResetEndpoint(kTestInterface.ep1.b_endpoint_address));

  EXPECT_EQ(usb_client_.ResetDevice(), ZX_ERR_NOT_SUPPORTED);

  usb_.ExpectGetMaxTransferSize(914, kTestInterface.ep2.b_endpoint_address);
  EXPECT_EQ(usb_client_.GetMaxTransferSize(kTestInterface.ep2.b_endpoint_address), 914);

  usb_.ExpectGetDeviceId(9);
  EXPECT_EQ(usb_client_.GetDeviceId(), 9);

  usb_device_descriptor_t expected_device_desc = {
      .b_length = 3,
      .b_descriptor_type = 3,
      .bcd_usb = 3,
      .b_device_class = 3,
      .b_device_sub_class = 3,
      .b_device_protocol = 3,
      .b_max_packet_size0 = 3,
      .id_vendor = 3,
      .id_product = 3,
      .bcd_device = 3,
      .i_manufacturer = 3,
      .i_product = 3,
      .i_serial_number = 3,
      .b_num_configurations = 3,
  };
  usb_.ExpectGetDeviceDescriptor(expected_device_desc);
  usb_device_descriptor_t device_desc;
  usb_client_.GetDeviceDescriptor(&device_desc);
  EXPECT_BYTES_EQ(&expected_device_desc, &device_desc, sizeof(usb_device_descriptor_t));

  usb_.ExpectGetConfigurationDescriptorLength(ZX_OK, 2, 1024);
  uint64_t length;
  EXPECT_OK(usb_client_.GetConfigurationDescriptorLength(2, &length));
  EXPECT_EQ(length, 1024);

  std::vector<uint8_t> expected_config{0xA, 0xB, 0xC, 0xD, 0xE, 0xF};
  usb_.ExpectGetConfigurationDescriptor(ZX_OK, 4, expected_config);
  std::vector<uint8_t> config(expected_config.size());
  EXPECT_OK(usb_client_.GetConfigurationDescriptor(4, config.data(), config.size(), &actual));
  EXPECT_EQ(actual, expected_config.size());
  EXPECT_BYTES_EQ(expected_config.data(), config.data(), expected_config.size());

  usb_.ExpectCancelAll(ZX_OK, kTestInterface.ep1.b_endpoint_address);
  EXPECT_OK(usb_client_.CancelAll(kTestInterface.ep1.b_endpoint_address));

  usb_.ExpectGetCurrentFrame(52);
  EXPECT_EQ(usb_client_.GetCurrentFrame(), 52);

  usb_.ExpectGetRequestSize(983);
  EXPECT_EQ(usb_client_.GetRequestSize(), 983);

  ExpectSetInterface(0, 1, dut_.get());
  EXPECT_OK(usb_client_.SetInterface(0, 1));
}

TEST_F(NoAssociationInterfaceTest, AccessControlTest) {
  InitTest();

  constexpr uint8_t kOwnedEp0 = kTestInterface.ep1.b_endpoint_address;         // 0x81 (alt 0)
  constexpr uint8_t kOwnedAltEp = kTestInterface.ep1_alt1.b_endpoint_address;  // 0x07 (alt 1)
  constexpr uint8_t kForeignEp = 0x82;
  constexpr uint8_t kReservedAliasEp = 0x91;   // reserved bit 4 set on 0x81
  constexpr uint8_t kReservedAliasEp2 = 0x12;  // reserved bit 4 set on 0x02

  EXPECT_TRUE(dut_->ContainsEndpoint(kOwnedEp0));
  EXPECT_TRUE(dut_->ContainsEndpoint(kTestInterface.ep2.b_endpoint_address));
  EXPECT_TRUE(dut_->ContainsEndpoint(kOwnedAltEp));
  EXPECT_FALSE(dut_->ContainsEndpoint(0x00));
  EXPECT_FALSE(dut_->ContainsEndpoint(0x80));
  EXPECT_FALSE(dut_->ContainsEndpoint(kForeignEp));
  EXPECT_FALSE(dut_->ContainsEndpoint(kReservedAliasEp));
  EXPECT_FALSE(dut_->ContainsEndpoint(kReservedAliasEp2));

  // Banjo RequestQueue: owned endpoints (including alternate settings) succeed.
  {
    usb_request_t req = {.header = {.ep_address = kOwnedAltEp}};
    usb_request_complete_callback_t cb = {};
    usb_.ExpectRequestQueue(req, cb);
    usb_client_.RequestQueue(&req, &cb);
  }

  auto expect_rejected = [&](usb_request_t req, zx_status_t expected_status = ZX_ERR_INVALID_ARGS) {
    struct CallbackCtx {
      bool completed = false;
      zx_status_t expected_status;
    } ctx{.expected_status = expected_status};
    usb_request_complete_callback_t cb = {
        .callback = [](void* raw_ctx, usb_request_t* request) {
          auto* cb_ctx = static_cast<CallbackCtx*>(raw_ctx);
          EXPECT_STATUS(request->response.status, cb_ctx->expected_status);
          cb_ctx->completed = true;
        },
        .ctx = &ctx,
    };
    usb_client_.RequestQueue(&req, &cb);
    EXPECT_TRUE(ctx.completed);
  };

  // Banjo RequestQueue: foreign, invalid, and reserved-bit aliased endpoints are rejected.
  for (uint8_t bad_ep : {kForeignEp, uint8_t{0x80}, kReservedAliasEp, kReservedAliasEp2}) {
    expect_rejected({.header = {.ep_address = bad_ep}});
  }

  // Banjo RequestQueue: reset request validates reset_address even when header.ep_address is owned.
  {
    usb_request_t req = {
        .header = {.ep_address = kOwnedEp0},
        .reset = true,
        .reset_address = kForeignEp,
    };
    expect_rejected(req);

    // Owned reset_address and EP0 reset_address are forwarded.
    usb_request_complete_callback_t cb = {};
    req.reset_address = kOwnedEp0;
    usb_.ExpectRequestQueue(req, cb);
    usb_client_.RequestQueue(&req, &cb);

    req.reset_address = 0;
    usb_.ExpectRequestQueue(req, cb);
    usb_client_.RequestQueue(&req, &cb);
  }

  // Banjo RequestQueue: EP0 raw control transfers enforce control recipient checks.
  {
    usb_request_t req = {
        .header = {.ep_address = 0},
        .setup = {
            .bm_request_type = kStandardInterfaceOut,
            .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface),
            .w_value = 0,
            .w_index = 1,
        },
    };
    expect_rejected(req);

    // Raw standard SET_INTERFACE on an owned interface is rejected so callers use UsbSetInterface.
    req.setup.w_index = 0;
    expect_rejected(req, ZX_ERR_NOT_SUPPORTED);

    // Direction bit D7 is ignored for zero-length control transfers; IN SET_INTERFACE is also
    // rejected.
    req.setup.bm_request_type = kStandardInterfaceIn;
    expect_rejected(req, ZX_ERR_INVALID_ARGS);

    // Foreign endpoint recipient via raw EP0 request is rejected.
    req.setup = {
        .bm_request_type = kStandardEndpointOut,
        .b_request = 1,
        .w_value = 0,
        .w_index = kForeignEp,
    };
    expect_rejected(req);

    // Standard SET_CONFIGURATION via raw EP0 request is blocked.
    req.setup = {
        .bm_request_type = kStandardDeviceOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
        .w_value = 1,
        .w_index = 0,
    };
    expect_rejected(req, ZX_ERR_NOT_SUPPORTED);

    // Mismatched header.length vs setup.w_length on EP0 is rejected.
    req.setup = {
        .bm_request_type = kClassInterfaceOut,
        .b_request = 1,
        .w_value = 0,
        .w_index = 0,
        .w_length = 4,
    };
    req.header.length = 0;
    expect_rejected(req, ZX_ERR_INVALID_ARGS);

    // Valid EP0 control request for owned interface is forwarded.
    req.setup.w_length = 0;
    usb_request_complete_callback_t cb = {};
    usb_.ExpectRequestQueue(req, cb);
    usb_client_.RequestQueue(&req, &cb);
  }

  // ControlOut / ControlIn: interface recipient checks low byte of wIndex (allowing entity ID in
  // high byte for class requests such as USB Audio/Video).
  {
    constexpr uint16_t kOwnedAudioUnitIndex = static_cast<uint16_t>((0x05u << 8u) | 0u);
    constexpr uint16_t kForeignAudioUnitIndex = static_cast<uint16_t>((0x05u << 8u) | 1u);
    constexpr uint8_t kUsb3SetSel = 0x30;
    constexpr uint8_t kUsb3SetIsochDelay = 0x31;
    constexpr uint16_t kUsb3U1EnableFeature = 48;

    auto expect_control_out = [&](uint8_t request_type, uint8_t request, uint16_t value,
                                  uint16_t index, zx_status_t expected) {
      if (expected == ZX_OK) {
        usb_.ExpectControlOut(ZX_OK, request_type, request, value, index, ZX_TIME_INFINITE,
                              std::vector<uint8_t>{});
      }
      EXPECT_STATUS(
          usb_client_.ControlOut(request_type, request, value, index, ZX_TIME_INFINITE, nullptr, 0),
          expected, "ControlOut(type=0x%02x, req=0x%02x, val=0x%04x, idx=0x%04x)", request_type,
          request, value, index);
    };
    auto expect_control_in = [&](uint8_t request_type, uint8_t request, uint16_t value,
                                 uint16_t index, zx_status_t expected) {
      if (expected == ZX_OK) {
        usb_.ExpectControlIn(ZX_OK, request_type, request, value, index, ZX_TIME_INFINITE,
                             std::vector<uint8_t>{});
      }
      size_t actual = 0;
      EXPECT_STATUS(usb_client_.ControlIn(request_type, request, value, index, ZX_TIME_INFINITE,
                                          nullptr, 0, &actual),
                    expected, "ControlIn(type=0x%02x, req=0x%02x, val=0x%04x, idx=0x%04x)",
                    request_type, request, value, index);
    };

    // Reserved bmRequestType type (0x60), kOther recipient (0x03), and reserved recipients (> 0x03)
    // are rejected.
    expect_control_out(fdescriptor::kRequestTypeMask, 0, 0, 0, ZX_ERR_INVALID_ARGS);
    expect_control_out(0x03, 0, 0, 0, ZX_ERR_INVALID_ARGS);
    expect_control_out(0x23, 0, 0, 0, ZX_ERR_INVALID_ARGS);
    expect_control_out(0x04, 0, 0, 0, ZX_ERR_INVALID_ARGS);
    expect_control_in(static_cast<uint8_t>(0x80u | fdescriptor::kRequestTypeMask), 0, 0, 0,
                      ZX_ERR_INVALID_ARGS);
    expect_control_in(0x83, 0, 0, 0, ZX_ERR_INVALID_ARGS);
    expect_control_in(0xa3, 0, 0, 0, ZX_ERR_INVALID_ARGS);
    expect_control_in(0x84, 0, 0, 0, ZX_ERR_INVALID_ARGS);

    // Direction mismatches between bmRequestType and ControlOut/ControlIn return
    // ZX_ERR_INVALID_ARGS.
    expect_control_out(kStandardDeviceIn,
                       fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus), 0, 0,
                       ZX_ERR_INVALID_ARGS);
    expect_control_in(kStandardDeviceOut,
                      fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration), 1, 0,
                      ZX_ERR_INVALID_ARGS);

    expect_control_out(kClassInterfaceOut, 1, 0, kOwnedAudioUnitIndex, ZX_OK);
    expect_control_out(kClassInterfaceOut, 1, 0, kForeignAudioUnitIndex, ZX_ERR_INVALID_ARGS);
    expect_control_in(kStandardInterfaceIn,
                      fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus), 0,
                      kOwnedAudioUnitIndex, ZX_ERR_INVALID_ARGS);
    expect_control_out(kStandardInterfaceOut,
                       fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface), 1, 0,
                       ZX_ERR_NOT_SUPPORTED);
    expect_control_out(kStandardInterfaceOut,
                       fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface), 1, 1,
                       ZX_ERR_INVALID_ARGS);
    expect_control_in(kStandardInterfaceIn,
                      fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface), 1, 0,
                      ZX_ERR_INVALID_ARGS);
    expect_control_in(kStandardInterfaceIn, 0, 0, 1, ZX_ERR_INVALID_ARGS);

    // Endpoint recipient: standard requests allowlist GetStatus (EP0 or owned) and
    // SynchFrame/ClearFeature/SetFeature ENDPOINT_HALT (owned non-zero only); non-standard
    // requests allow non-zero high byte for owned endpoints but reject 0xXX00 EP0 aliasing.
    expect_control_in(kStandardEndpointIn,
                      fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus), 0, 0, ZX_OK);
    expect_control_in(kStandardEndpointIn,
                      fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus), 0, kOwnedEp0,
                      ZX_OK);
    expect_control_in(kStandardEndpointIn,
                      fidl::ToUnderlying(fdescriptor::StandardRequest::kSynchFrame), 0, kOwnedEp0,
                      ZX_OK);
    expect_control_in(kStandardEndpointIn,
                      fidl::ToUnderlying(fdescriptor::StandardRequest::kSynchFrame), 0, 0,
                      ZX_ERR_INVALID_ARGS);
    expect_control_out(
        kStandardEndpointOut, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
        fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt), kOwnedEp0, ZX_OK);
    expect_control_out(
        kStandardEndpointOut, fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
        fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt), kOwnedEp0, ZX_OK);
    expect_control_out(
        kStandardEndpointOut, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
        fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt), 0, ZX_ERR_INVALID_ARGS);
    expect_control_out(kStandardEndpointOut,
                       fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
                       fidl::ToUnderlying(fdescriptor::FeatureSelector::kDeviceRemoteWakeup),
                       kOwnedEp0, ZX_ERR_INVALID_ARGS);
    expect_control_out(kStandardEndpointOut,
                       fidl::ToUnderlying(fdescriptor::StandardRequest::kSetDescriptor), 0,
                       kOwnedEp0, ZX_ERR_INVALID_ARGS);
    expect_control_out(kClassEndpointOut, 1, 0, kOwnedEp0, ZX_OK);
    expect_control_out(kClassEndpointOut, 1, 0, static_cast<uint16_t>(0x0100u | kOwnedEp0), ZX_OK);
    expect_control_out(kClassEndpointOut, 1, 0, 0x0100, ZX_ERR_INVALID_ARGS);
    expect_control_out(kStandardEndpointOut, 1, 0, kForeignEp, ZX_ERR_INVALID_ARGS);
    expect_control_out(kStandardEndpointOut, 1, 0, 0x8200, ZX_ERR_INVALID_ARGS);
    expect_control_out(kStandardEndpointOut, 1, 0, static_cast<uint16_t>(0x0100u | kOwnedEp0),
                       ZX_ERR_INVALID_ARGS);
    expect_control_in(kStandardEndpointIn, 0, 0, 0x80, ZX_ERR_INVALID_ARGS);
    expect_control_in(kStandardEndpointIn, 0, 0, kReservedAliasEp, ZX_ERR_INVALID_ARGS);
    expect_control_in(kStandardEndpointIn, 0, 0, 0x8200, ZX_ERR_INVALID_ARGS);

    // All standard device OUT requests are rejected; read-only standard device IN requests and
    // vendor device requests remain allowed.
    expect_control_out(kStandardDeviceOut,
                       fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration), 1, 0,
                       ZX_ERR_NOT_SUPPORTED);
    expect_control_out(kStandardDeviceOut,
                       fidl::ToUnderlying(fdescriptor::StandardRequest::kSetAddress), 2, 0,
                       ZX_ERR_NOT_SUPPORTED);
    expect_control_out(kStandardDeviceOut,
                       fidl::ToUnderlying(fdescriptor::StandardRequest::kSetDescriptor), 0, 0,
                       ZX_ERR_NOT_SUPPORTED);
    expect_control_out(
        kStandardDeviceOut, fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
        fidl::ToUnderlying(fdescriptor::FeatureSelector::kDeviceTestMode), 0, ZX_ERR_NOT_SUPPORTED);
    expect_control_out(kStandardDeviceOut, kUsb3SetSel, 0, 0, ZX_ERR_NOT_SUPPORTED);
    expect_control_out(kStandardDeviceOut, kUsb3SetIsochDelay, 0, 0, ZX_ERR_NOT_SUPPORTED);
    expect_control_out(kStandardDeviceOut,
                       fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
                       kUsb3U1EnableFeature, 0, ZX_ERR_NOT_SUPPORTED);
    expect_control_out(kStandardDeviceOut,
                       fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
                       fidl::ToUnderlying(fdescriptor::FeatureSelector::kDeviceRemoteWakeup), 0,
                       ZX_ERR_NOT_SUPPORTED);
    expect_control_out(kStandardDeviceOut,
                       fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
                       fidl::ToUnderlying(fdescriptor::FeatureSelector::kDeviceRemoteWakeup), 0,
                       ZX_ERR_NOT_SUPPORTED);
    expect_control_out(kVendorDeviceOut, 0x01, 0x02, 0x03, ZX_OK);

    expect_control_in(kStandardDeviceIn,
                      fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus), 0, 0, ZX_OK);
    expect_control_in(kStandardDeviceIn,
                      fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor), 0x0100, 0,
                      ZX_OK);
    expect_control_in(kStandardDeviceIn,
                      fidl::ToUnderlying(fdescriptor::StandardRequest::kGetConfiguration), 0, 0,
                      ZX_OK);
    for (uint8_t bad_in_req :
         {fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
          fidl::ToUnderlying(fdescriptor::StandardRequest::kSetAddress),
          fidl::ToUnderlying(fdescriptor::StandardRequest::kSetDescriptor),
          fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
          fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature), kUsb3SetSel}) {
      expect_control_in(kStandardDeviceIn, bad_in_req, 0, 0, ZX_ERR_INVALID_ARGS);
    }
  }

  // Banjo SetInterface, ResetEndpoint, CancelAll, GetMaxTransferSize.
  EXPECT_EQ(usb_client_.SetInterface(1, 0), ZX_ERR_INVALID_ARGS);

  usb_.ExpectResetEndpoint(ZX_OK, 0);
  EXPECT_OK(usb_client_.ResetEndpoint(0));
  EXPECT_EQ(usb_client_.ResetEndpoint(0x80), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(usb_client_.ResetEndpoint(kForeignEp), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(usb_client_.ResetEndpoint(kReservedAliasEp), ZX_ERR_INVALID_ARGS);

  EXPECT_EQ(usb_client_.CancelAll(0), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(usb_client_.CancelAll(0x80), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(usb_client_.CancelAll(kForeignEp), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(usb_client_.CancelAll(kReservedAliasEp), ZX_ERR_INVALID_ARGS);
  usb_.ExpectCancelAll(ZX_OK, kOwnedAltEp);
  EXPECT_OK(usb_client_.CancelAll(kOwnedAltEp));

  usb_.ExpectGetMaxTransferSize(64, 0);
  EXPECT_EQ(usb_client_.GetMaxTransferSize(0), 64u);
  usb_.ExpectGetMaxTransferSize(1024, kOwnedAltEp);
  EXPECT_EQ(usb_client_.GetMaxTransferSize(kOwnedAltEp), 1024u);
  EXPECT_EQ(usb_client_.GetMaxTransferSize(0x80), 0u);
  EXPECT_EQ(usb_client_.GetMaxTransferSize(kForeignEp), 0u);
  EXPECT_EQ(usb_client_.GetMaxTransferSize(kReservedAliasEp), 0u);

  // FIDL ConnectToEndpoint: owned endpoints (including alternate settings) succeed; EP0, invalid,
  // reserved-bit aliased, and foreign endpoints fail with ZX_ERR_INVALID_ARGS.
  {
    for (uint8_t ok_ep : {kOwnedEp0, kTestInterface.ep2.b_endpoint_address, kOwnedAltEp}) {
      auto ep = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
      ASSERT_OK(ep);
      auto res = fidl_client_->ConnectToEndpoint({ok_ep, std::move(ep->server)});
      ASSERT_TRUE(res.is_ok(), "ConnectToEndpoint(0x%02x) failed", ok_ep);
    }
    EXPECT_EQ(
        parent_fidl_server_.TakeConnectedEndpoints(),
        (std::vector<uint8_t>{kOwnedEp0, kTestInterface.ep2.b_endpoint_address, kOwnedAltEp}));

    for (uint8_t bad_ep :
         {uint8_t{0x00}, uint8_t{0x80}, kForeignEp, kReservedAliasEp, kReservedAliasEp2}) {
      auto ep = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
      ASSERT_OK(ep);
      auto res = fidl_client_->ConnectToEndpoint({bad_ep, std::move(ep->server)});
      ASSERT_TRUE(res.is_error());
      ASSERT_TRUE(res.error_value().is_domain_error());
      EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
    }
    EXPECT_TRUE(parent_fidl_server_.TakeConnectedEndpoints().empty());
  }

  // FIDL SetInterface, ResetEndpoint, SetConfiguration, EnableEndpoint, and ControlTransfer.
  {
    ExpectSetInterface(0, 1, dut_.get());
    EXPECT_TRUE(fidl_client_->SetInterface({0, 1}).is_ok());

    auto set_intf_err = fidl_client_->SetInterface({1, 0});
    ASSERT_TRUE(set_intf_err.is_error());
    ASSERT_TRUE(set_intf_err.error_value().is_domain_error());
    EXPECT_EQ(set_intf_err.error_value().domain_error(), ZX_ERR_INVALID_ARGS);

    auto make_set_interface_transfer = [](uint16_t w_index, uint16_t w_value,
                                          std::vector<uint8_t> write_data = {}) {
      const uint16_t w_length = static_cast<uint16_t>(write_data.size());
      return fuchsia_hardware_usb::UsbControlTransferRequest{{
          .setup = {{
              .bm_request_type = kStandardInterfaceOut,
              .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface),
              .w_value = w_value,
              .w_index = w_index,
              .w_length = w_length,
          }},
          .write_data = std::move(write_data),
      }};
    };

    ExpectSetInterface(0, 1, dut_.get());
    EXPECT_TRUE(fidl_client_->ControlTransfer(make_set_interface_transfer(0, 1)).is_ok());

    auto expect_set_interface_transfer_error = [&](uint16_t w_index, uint16_t w_value,
                                                   std::vector<uint8_t> write_data,
                                                   zx_status_t expected_status) {
      auto res = fidl_client_->ControlTransfer(
          make_set_interface_transfer(w_index, w_value, std::move(write_data)));
      ASSERT_TRUE(res.is_error());
      ASSERT_TRUE(res.error_value().is_domain_error());
      EXPECT_EQ(res.error_value().domain_error(), expected_status);
    };
    expect_set_interface_transfer_error(/*w_index=*/1, /*w_value=*/0, {}, ZX_ERR_INVALID_ARGS);
    expect_set_interface_transfer_error(/*w_index=*/0x0100, /*w_value=*/0, {}, ZX_ERR_INVALID_ARGS);
    expect_set_interface_transfer_error(/*w_index=*/0, /*w_value=*/0x0100, {}, ZX_ERR_INVALID_ARGS);
    expect_set_interface_transfer_error(/*w_index=*/0, /*w_value=*/1, {0x42}, ZX_ERR_INVALID_ARGS);

    // ControlTransfer IN SET_INTERFACE on an owned interface is rejected (D7 is ignored for
    // zero-length control transfers).
    auto ctrl_set_intf_in_err = fidl_client_->ControlTransfer({{
        .setup = {{
            .bm_request_type = kStandardInterfaceIn,
            .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface),
            .w_value = 1,
            .w_index = 0,
            .w_length = 0,
        }},
        .timeout_ns = ZX_TIME_INFINITE,
        .write_data = {},
    }});
    ASSERT_TRUE(ctrl_set_intf_in_err.is_error());
    ASSERT_TRUE(ctrl_set_intf_in_err.error_value().is_domain_error());
    EXPECT_EQ(ctrl_set_intf_in_err.error_value().domain_error(), ZX_ERR_INVALID_ARGS);

    usb_.ExpectResetEndpoint(ZX_OK, 0);
    EXPECT_TRUE(fidl_client_->ResetEndpoint({0}).is_ok());
    usb_.ExpectResetEndpoint(ZX_OK, kOwnedEp0);
    EXPECT_TRUE(fidl_client_->ResetEndpoint({kOwnedEp0}).is_ok());
    for (uint8_t bad_ep : {uint8_t{0x80}, kForeignEp, kReservedAliasEp}) {
      auto res = fidl_client_->ResetEndpoint({bad_ep});
      ASSERT_TRUE(res.is_error());
      ASSERT_TRUE(res.error_value().is_domain_error());
      EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
    }

    auto set_cfg_err = fidl_client_->SetConfiguration({1});
    ASSERT_TRUE(set_cfg_err.is_error());
    ASSERT_TRUE(set_cfg_err.error_value().is_domain_error());
    EXPECT_EQ(set_cfg_err.error_value().domain_error(), ZX_ERR_NOT_SUPPORTED);

    auto enable_ep_err = fidl_client_->EnableEndpoint({{}, {}, true});
    ASSERT_TRUE(enable_ep_err.is_error());
    ASSERT_TRUE(enable_ep_err.error_value().is_domain_error());
    EXPECT_EQ(enable_ep_err.error_value().domain_error(), ZX_ERR_NOT_SUPPORTED);

    // ControlTransfer SET_ADDRESS is rejected with ZX_ERR_NOT_SUPPORTED.
    auto ctrl_set_addr_err = fidl_client_->ControlTransfer({{
        .setup = {{
            .bm_request_type = kStandardDeviceOut,
            .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetAddress),
            .w_value = 2,
            .w_index = 0,
            .w_length = 0,
        }},
        .timeout_ns = ZX_TIME_INFINITE,
        .write_data = {},
    }});
    ASSERT_TRUE(ctrl_set_addr_err.is_error());
    ASSERT_TRUE(ctrl_set_addr_err.error_value().is_domain_error());
    EXPECT_EQ(ctrl_set_addr_err.error_value().domain_error(), ZX_ERR_NOT_SUPPORTED);

    // ControlTransfer IN for foreign endpoint is rejected.
    auto ctrl_in_err = fidl_client_->ControlTransfer({{
        .setup = {{
            .bm_request_type = kStandardEndpointIn,
            .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
            .w_value = 0,
            .w_index = kForeignEp,
            .w_length = 2,
        }},
        .timeout_ns = ZX_TIME_INFINITE,
        .write_data = {},
    }});
    ASSERT_TRUE(ctrl_in_err.is_error());
    ASSERT_TRUE(ctrl_in_err.error_value().is_domain_error());
    EXPECT_EQ(ctrl_in_err.error_value().domain_error(), ZX_ERR_INVALID_ARGS);

    // ControlTransfer non-SET_INTERFACE request for foreign interface reaches
    // ValidateControlRequest.
    auto ctrl_cls_intf_err = fidl_client_->ControlTransfer({{
        .setup = {{
            .bm_request_type = kClassInterfaceOut,
            .b_request = 1,
            .w_value = 0,
            .w_index = 1,
            .w_length = 0,
        }},
        .timeout_ns = ZX_TIME_INFINITE,
        .write_data = {},
    }});
    ASSERT_TRUE(ctrl_cls_intf_err.is_error());
    ASSERT_TRUE(ctrl_cls_intf_err.error_value().is_domain_error());
    EXPECT_EQ(ctrl_cls_intf_err.error_value().domain_error(), ZX_ERR_INVALID_ARGS);

    // ControlTransfer SET_CONFIGURATION delegates to ValidateControlRequest and returns
    // ZX_ERR_NOT_SUPPORTED while active.
    auto ctrl_set_cfg_err = fidl_client_->ControlTransfer({{
        .setup = {{
            .bm_request_type = kStandardDeviceOut,
            .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
            .w_value = 1,
            .w_index = 0,
            .w_length = 0,
        }},
        .timeout_ns = ZX_TIME_INFINITE,
        .write_data = {},
    }});
    ASSERT_TRUE(ctrl_set_cfg_err.is_error());
    ASSERT_TRUE(ctrl_set_cfg_err.error_value().is_domain_error());
    EXPECT_EQ(ctrl_set_cfg_err.error_value().domain_error(), ZX_ERR_NOT_SUPPORTED);

    // Passing FIDL ControlTransfer IN and non-SetInterface OUT requests are forwarded.
    usb_.ExpectControlIn(ZX_OK, kStandardEndpointIn,
                         fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus), 0, kOwnedEp0,
                         ZX_TIME_INFINITE, std::vector<uint8_t>{0x01, 0x00});
    auto ctrl_in_ok = fidl_client_->ControlTransfer({{
        .setup = {{
            .bm_request_type = kStandardEndpointIn,
            .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
            .w_value = 0,
            .w_index = kOwnedEp0,
            .w_length = 2,
        }},
        .timeout_ns = ZX_TIME_INFINITE,
        .write_data = {},
    }});
    ASSERT_TRUE(ctrl_in_ok.is_ok());
    EXPECT_EQ(ctrl_in_ok->read_data(), (std::vector<uint8_t>{0x01, 0x00}));

    usb_.ExpectControlOut(ZX_OK, kClassInterfaceOut, 1, 0, 0, ZX_TIME_INFINITE,
                          std::vector<uint8_t>{0xab});
    auto ctrl_out_ok = fidl_client_->ControlTransfer({{
        .setup = {{
            .bm_request_type = kClassInterfaceOut,
            .b_request = 1,
            .w_value = 0,
            .w_index = 0,
            .w_length = 1,
        }},
        .timeout_ns = ZX_TIME_INFINITE,
        .write_data = {0xab},
    }});
    ASSERT_TRUE(ctrl_out_ok.is_ok());
  }

  // Post-removal revocation: once AsyncRemove() is called, Banjo and FIDL operations on previously
  // owned interfaces, endpoints, and EP0 fail with ZX_ERR_IO_NOT_PRESENT.
  dut_->AsyncRemove();
  EXPECT_FALSE(dut_->ContainsInterface(0));
  EXPECT_FALSE(dut_->ContainsEndpoint(kOwnedEp0));
  expect_rejected({.header = {.ep_address = kOwnedEp0}}, ZX_ERR_IO_NOT_PRESENT);
  expect_rejected({.header = {.ep_address = 0}}, ZX_ERR_IO_NOT_PRESENT);
  expect_rejected({.header = {.ep_address = kOwnedEp0}, .reset = true, .reset_address = kOwnedEp0},
                  ZX_ERR_IO_NOT_PRESENT);
  expect_rejected({.header = {.ep_address = kOwnedEp0}, .reset = true, .reset_address = 0},
                  ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(usb_client_.ControlOut(kClassInterfaceOut, 1, 0, 0, ZX_TIME_INFINITE, nullptr, 0),
            ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(usb_client_.ControlOut(kVendorDeviceOut, 1, 0, 0, ZX_TIME_INFINITE, nullptr, 0),
            ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(
      usb_client_.ControlOut(kStandardDeviceOut,
                             fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration), 1,
                             0, ZX_TIME_INFINITE, nullptr, 0),
      ZX_ERR_IO_NOT_PRESENT);
  {
    size_t actual = 0;
    EXPECT_EQ(
        usb_client_.ControlIn(kStandardInterfaceIn, 0, 0, 0, ZX_TIME_INFINITE, nullptr, 0, &actual),
        ZX_ERR_IO_NOT_PRESENT);
    EXPECT_EQ(
        usb_client_.ControlIn(kStandardDeviceIn,
                              fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
                              0x0100, 0, ZX_TIME_INFINITE, nullptr, 0, &actual),
        ZX_ERR_IO_NOT_PRESENT);
  }
  EXPECT_EQ(usb_client_.SetInterface(0, 1), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(usb_client_.ResetEndpoint(0), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(usb_client_.ResetEndpoint(kOwnedEp0), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(usb_client_.CancelAll(kOwnedEp0), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(usb_client_.GetMaxTransferSize(0), 0u);
  EXPECT_EQ(usb_client_.GetMaxTransferSize(kOwnedEp0), 0u);

  {
    auto ep = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
    ASSERT_OK(ep);
    auto connect_err = fidl_client_->ConnectToEndpoint({kOwnedEp0, std::move(ep->server)});
    ASSERT_TRUE(connect_err.is_error());
    ASSERT_TRUE(connect_err.error_value().is_domain_error());
    EXPECT_EQ(connect_err.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);
    EXPECT_TRUE(parent_fidl_server_.TakeConnectedEndpoints().empty());

    auto set_intf_err = fidl_client_->SetInterface({0, 1});
    ASSERT_TRUE(set_intf_err.is_error());
    ASSERT_TRUE(set_intf_err.error_value().is_domain_error());
    EXPECT_EQ(set_intf_err.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);

    auto ctrl_set_intf_err = fidl_client_->ControlTransfer({{
        .setup = {{
            .bm_request_type = kStandardInterfaceOut,
            .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface),
            .w_value = 1,
            .w_index = 0,
            .w_length = 0,
        }},
    }});
    ASSERT_TRUE(ctrl_set_intf_err.is_error());
    ASSERT_TRUE(ctrl_set_intf_err.error_value().is_domain_error());
    EXPECT_EQ(ctrl_set_intf_err.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);

    for (uint8_t ep_addr : {uint8_t{0}, kOwnedEp0}) {
      auto reset_err = fidl_client_->ResetEndpoint({ep_addr});
      ASSERT_TRUE(reset_err.is_error());
      ASSERT_TRUE(reset_err.error_value().is_domain_error());
      EXPECT_EQ(reset_err.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);
    }

    const fdescriptor::UsbSetup kPostRemovalSetups[] = {
        {{.bm_request_type = kClassInterfaceOut,
          .b_request = 1,
          .w_value = 0,
          .w_index = 0,
          .w_length = 0}},
        {{.bm_request_type = kStandardDeviceOut,
          .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
          .w_value = 1,
          .w_index = 0,
          .w_length = 0}},
        {{.bm_request_type = kStandardDeviceIn,
          .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
          .w_value = 0x0100,
          .w_index = 0,
          .w_length = 8}},
    };
    for (const auto& setup : kPostRemovalSetups) {
      auto ctrl_err = fidl_client_->ControlTransfer(
          {{.setup = setup, .timeout_ns = ZX_TIME_INFINITE, .write_data = {}}});
      ASSERT_TRUE(ctrl_err.is_error());
      ASSERT_TRUE(ctrl_err.error_value().is_domain_error());
      EXPECT_EQ(ctrl_err.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);
    }
  }
}

TEST_F(NoAssociationInterfaceTest, ClaimInterfaceTest) {
  InitTest();

  // Null or truncated descriptors are rejected.
  EXPECT_EQ(composite_client_.ClaimInterface(nullptr, 0), ZX_ERR_INVALID_ARGS);
  usb_interface_descriptor_t short_desc = {
      .b_length = sizeof(usb_interface_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 1,
      .b_alternate_setting = 0,
  };
  EXPECT_EQ(composite_client_.ClaimInterface(&short_desc, sizeof(short_desc) - 1),
            ZX_ERR_INVALID_ARGS);
  {
    usb_interface_descriptor_t bad = short_desc;
    bad.b_length = sizeof(usb_interface_descriptor_t) - 1;
    EXPECT_EQ(composite_client_.ClaimInterface(&bad, sizeof(bad)), ZX_ERR_INVALID_ARGS);

    bad = short_desc;
    bad.b_length = sizeof(usb_interface_descriptor_t) + 1;
    EXPECT_EQ(composite_client_.ClaimInterface(&bad, sizeof(bad)), ZX_ERR_INVALID_ARGS);

    bad = short_desc;
    bad.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
    EXPECT_EQ(composite_client_.ClaimInterface(&bad, sizeof(bad)), ZX_ERR_INVALID_ARGS);

    bad = short_desc;
    bad.b_alternate_setting = 1;
    EXPECT_EQ(composite_client_.ClaimInterface(&bad, sizeof(bad)), ZX_ERR_INVALID_ARGS);
  }

  // Claiming fails closed if the composite has no configuration descriptor loaded.
  EXPECT_EQ(composite_client_.ClaimInterface(&short_desc, sizeof(short_desc)), ZX_ERR_INTERNAL);

  // Populate the composite's configuration descriptor with interface 0 (kTestInterface),
  // interface 1 (with endpoint 0x84), and interface 2.
  struct __PACKED claim_config_t {
    usb_configuration_descriptor_t config;
    decltype(kTestInterface) intf0;
    usb_interface_descriptor_t intf1;
    usb_endpoint_descriptor_t intf1_ep;
    usb_interface_descriptor_t intf2;
  };
  claim_config_t config_storage = {
      .config = {
          .b_length = sizeof(usb_configuration_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
          .w_total_length = sizeof(claim_config_t),
          .b_num_interfaces = 3,
          .b_configuration_value = 0,
          .i_configuration = 0,
          .bm_attributes = 2,
          .b_max_power = 4,
      },
      .intf0 = kTestInterface,
      .intf1 = {
          .b_length = sizeof(usb_interface_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = 1,
          .b_alternate_setting = 0,
          .b_num_endpoints = 1,
          .b_interface_class = 1,
          .b_interface_sub_class = 2,
          .b_interface_protocol = 3,
          .i_interface = 4,
      },
      .intf1_ep = {
          .b_length = sizeof(usb_endpoint_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = 0x84,
          .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
          .w_max_packet_size = 512,
      },
      .intf2 = {
          .b_length = sizeof(usb_interface_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = 2,
          .b_alternate_setting = 0,
          .b_num_endpoints = 0,
      },
  };
  SetConfigDesc(config_storage);

  // Claiming an interface already owned by this UsbInterface is rejected.
  usb_interface_descriptor_t self_desc = kTestInterface.interface;
  EXPECT_EQ(composite_client_.ClaimInterface(&self_desc, sizeof(self_desc)), ZX_ERR_ALREADY_BOUND);

  // Claiming an interface number absent from config_desc_ is rejected.
  usb_interface_descriptor_t absent_desc = config_storage.intf2;
  absent_desc.b_interface_number = 9;
  EXPECT_EQ(composite_client_.ClaimInterface(&absent_desc, sizeof(absent_desc)),
            ZX_ERR_INVALID_ARGS);

  // Truncating an interface slice before its endpoint descriptors is rejected.
  EXPECT_EQ(
      composite_client_.ClaimInterface(&config_storage.intf1, sizeof(usb_interface_descriptor_t)),
      ZX_ERR_INVALID_ARGS);

  // Smuggling a second interface number inside a claimed descriptor block is rejected.
  constexpr uint32_t kIntf1AndIntf2Len =
      static_cast<uint32_t>(sizeof(claim_config_t) - offsetof(claim_config_t, intf1));
  EXPECT_EQ(composite_client_.ClaimInterface(&config_storage.intf1, kIntf1AndIntf2Len),
            ZX_ERR_INVALID_ARGS);

  // Forging a different endpoint address for interface 1 is rejected.
  struct __PACKED {
    usb_interface_descriptor_t intf1;
    usb_endpoint_descriptor_t ep;
  } forged = {
      .intf1 = config_storage.intf1,
      .ep = config_storage.intf1_ep,
  };
  forged.ep.b_endpoint_address = 0x85;
  EXPECT_EQ(composite_client_.ClaimInterface(&forged.intf1, sizeof(forged)), ZX_ERR_INVALID_ARGS);

  // Legitimate claim with endpoints appends descriptors, updates last_interface_id, grants access
  // to those endpoints, and keeps existing active_endpoints_ valid across reallocation.
  constexpr uint32_t kIntf1Len =
      static_cast<uint32_t>(offsetof(claim_config_t, intf2) - offsetof(claim_config_t, intf1));
  ExpectClaimInterface(1);
  EXPECT_OK(composite_client_.ClaimInterface(&config_storage.intf1, kIntf1Len));
  EXPECT_EQ(last_interface_id(), 1);
  EXPECT_TRUE(dut_->ContainsInterface(1));
  EXPECT_TRUE(dut_->ContainsEndpoint(0x84));
  EXPECT_EQ(usb_client_.GetDescriptorsLength(), sizeof(kTestInterface) + kIntf1Len);
  uint8_t desc[sizeof(kTestInterface) + kIntf1Len];
  size_t actual;
  usb_client_.GetDescriptors(desc, sizeof(desc), &actual);
  EXPECT_EQ(actual, sizeof(desc));
  EXPECT_BYTES_EQ(desc, &kTestInterface, sizeof(kTestInterface));
  EXPECT_BYTES_EQ(desc + sizeof(kTestInterface), &config_storage.intf1, kIntf1Len);

  auto fidl_desc = fidl_client_->GetDescriptors();
  ASSERT_TRUE(fidl_desc.is_ok());
  ASSERT_EQ(fidl_desc->descriptors().size(), sizeof(kTestInterface) + kIntf1Len);
  EXPECT_BYTES_EQ(fidl_desc->descriptors().data(), &kTestInterface, sizeof(kTestInterface));
  EXPECT_BYTES_EQ(fidl_desc->descriptors().data() + sizeof(kTestInterface), &config_storage.intf1,
                  kIntf1Len);

  // Switching alt setting on interface 0 still disables ep1/ep2 cleanly across reallocation.
  usb_.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep2, {}, false);
  usb_.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep1_alt1, {}, true);
  usb_.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep1, {}, false);
  usb_.ExpectControlOut(ZX_OK, kStandardInterfaceOut,
                        fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface), 1, 0,
                        ZX_TIME_INFINITE, std::vector<uint8_t>{});
  EXPECT_OK(dut_->SetAltSetting(0, 1));

  // Once marked for removal, ClaimInterface() fails immediately with ZX_ERR_IO_NOT_PRESENT.
  dut_->AsyncRemove();
  EXPECT_EQ(composite_client_.ClaimInterface(&config_storage.intf2, sizeof(config_storage.intf2)),
            ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(NoAssociationInterfaceTest, GetDescriptorsTest) {
  InitTest();

  EXPECT_EQ(usb_client_.GetDescriptorsLength(), sizeof(kTestInterface));

  uint8_t buffer[sizeof(kTestInterface)];
  size_t actual;
  usb_client_.GetDescriptors(buffer, sizeof(kTestInterface), &actual);
  EXPECT_EQ(actual, sizeof(kTestInterface));
  EXPECT_BYTES_EQ(buffer, &kTestInterface, sizeof(kTestInterface));
}

TEST_F(NoAssociationInterfaceTest, FidlGetDescriptorsTest) {
  InitTest();

  auto res = fidl_client_->GetDescriptors();
  ASSERT_TRUE(res.is_ok());
  ASSERT_EQ(res->descriptors().size(), sizeof(kTestInterface));
  EXPECT_BYTES_EQ(res->descriptors().data(), &kTestInterface, sizeof(kTestInterface));

  // Exact kMaxDescriptorLen boundary succeeds.
  {
    constexpr size_t kMaxLen = fuchsia_hardware_usb::kMaxDescriptorLen;
    std::vector<uint8_t> expected(kMaxLen);
    fbl::AllocChecker ac;
    auto* raw = new (&ac) uint8_t[kMaxLen];
    ASSERT_TRUE(ac.check());
    for (size_t i = 0; i < kMaxLen; ++i) {
      expected[i] = static_cast<uint8_t>((i * 31u) & 0xffu);
    }
    memcpy(raw, expected.data(), kMaxLen);
    SetInterfaceDescriptors(fbl::Array<uint8_t>(raw, kMaxLen));

    auto max_res = fidl_client_->GetDescriptors();
    ASSERT_TRUE(max_res.is_ok());
    ASSERT_EQ(max_res->descriptors().size(), expected.size());
    EXPECT_BYTES_EQ(max_res->descriptors().data(), expected.data(), expected.size());
  }

  // Exceeding kMaxDescriptorLen returns ZX_ERR_OUT_OF_RANGE.
  {
    constexpr size_t kOversizeLen = fuchsia_hardware_usb::kMaxDescriptorLen + 1;
    fbl::AllocChecker ac;
    auto* raw = new (&ac) uint8_t[kOversizeLen];
    ASSERT_TRUE(ac.check());
    memset(raw, 0, kOversizeLen);
    SetInterfaceDescriptors(fbl::Array<uint8_t>(raw, kOversizeLen));

    auto oversize_res = fidl_client_->GetDescriptors();
    ASSERT_TRUE(oversize_res.is_error());
    ASSERT_TRUE(oversize_res.error_value().is_domain_error());
    EXPECT_EQ(oversize_res.error_value().domain_error(), ZX_ERR_OUT_OF_RANGE);
  }

  ASSERT_NO_FATAL_FAILURE(usb_.VerifyAndClear());
}

TEST_F(NoAssociationInterfaceTest, FidlGetStringDescriptorTest) {
  InitTest();

  constexpr uint16_t kLangEn = 0x0409;
  constexpr uint16_t kLangFr = 0x040c;
  auto to_bytes = [](std::string_view s) {
    return std::vector<uint8_t>(reinterpret_cast<const uint8_t*>(s.data()),
                                reinterpret_cast<const uint8_t*>(s.data()) + s.size());
  };

  // Fallback language ID (actual_lang_id != requested lang_id) with multi-byte UTF-8.
  usb_.ExpectGetStringDescriptor(ZX_OK, 2, kLangFr, kLangEn, to_bytes("Caf\xC3\xA9"));
  {
    auto res = fidl_client_->GetStringDescriptor({2, kLangFr});
    ASSERT_TRUE(res.is_ok());
    EXPECT_EQ(std::string_view(res->descriptor()), "Caf\xC3\xA9");
    EXPECT_EQ(res->actual_lang_id(), kLangEn);
  }

  // desc_id == 0 is rejected without calling parent usb_.
  {
    auto res = fidl_client_->GetStringDescriptor({0, kLangEn});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
  }

  // Parent errors propagate unchanged.
  usb_.ExpectGetStringDescriptor(ZX_ERR_IO_REFUSED, 1, kLangEn, 0, {});
  {
    auto res = fidl_client_->GetStringDescriptor({1, kLangEn});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_IO_REFUSED);
  }

  // Post-removal calls fail with ZX_ERR_IO_NOT_PRESENT without calling parent usb_.
  dut_->AsyncRemove();
  {
    auto res = fidl_client_->GetStringDescriptor({1, kLangEn});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);
  }

  ASSERT_NO_FATAL_FAILURE(usb_.VerifyAndClear());
}

TEST_F(NoAssociationInterfaceTest, FidlGetCurrentFrameTest) {
  InitTest();

  constexpr uint64_t kFrame = 0x123456789abcULL;
  usb_.ExpectGetCurrentFrame(kFrame);
  auto res = fidl_client_->GetCurrentFrame();
  ASSERT_TRUE(res.is_ok());
  EXPECT_EQ(res->frame(), kFrame);

  ASSERT_NO_FATAL_FAILURE(usb_.VerifyAndClear());
}

TEST_F(NoAssociationInterfaceTest, FidlGetMaxTransferSizeTest) {
  InitTest();

  constexpr uint8_t kOwnedAlt0In = kTestInterface.ep1.b_endpoint_address;   // 0x81
  constexpr uint8_t kOwnedAlt0Out = kTestInterface.ep2.b_endpoint_address;  // 0x02

  for (auto [ep_address, expected_size] :
       {std::pair<uint8_t, uint64_t>{0x00, 64}, {kOwnedAlt0In, 4096}}) {
    usb_.ExpectGetMaxTransferSize(expected_size, ep_address);
    auto res = fidl_client_->GetMaxTransferSize({ep_address});
    ASSERT_TRUE(res.is_ok(), "GetMaxTransferSize(0x%02x) failed", ep_address);
    EXPECT_EQ(res->size(), expected_size);
  }

  // Parent returning 0 transfer capacity maps to ZX_ERR_IO_NOT_PRESENT.
  usb_.ExpectGetMaxTransferSize(0, kOwnedAlt0Out);
  {
    auto res = fidl_client_->GetMaxTransferSize({kOwnedAlt0Out});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);
  }

  // Foreign endpoint (0x82) is rejected without calling parent usb_.
  {
    auto res = fidl_client_->GetMaxTransferSize({0x82});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
  }

  // Post-removal call rejects owned endpoints without calling parent usb_.
  dut_->AsyncRemove();
  {
    auto res = fidl_client_->GetMaxTransferSize({kOwnedAlt0In});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);
  }

  ASSERT_NO_FATAL_FAILURE(usb_.VerifyAndClear());
}

TEST_F(NoAssociationInterfaceTest, GetAdditionalDescriptorsTest) {
  InitTest();

  usb_configuration_descriptor_t expected_desc_list = {
      .b_length = sizeof(usb_configuration_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
      .w_total_length = 49,
      .b_num_interfaces = 0,
      .b_configuration_value = 1,
      .i_configuration = 4,
      .bm_attributes = 2,
      .b_max_power = 8,
  };
  ExpectGetAdditionalDescriptorList(0, reinterpret_cast<uint8_t*>(&expected_desc_list),
                                    sizeof(expected_desc_list));
  uint8_t desc_list[sizeof(expected_desc_list)];
  size_t actual;
  EXPECT_OK(composite_client_.GetAdditionalDescriptorList(desc_list, sizeof(desc_list), &actual));
  EXPECT_EQ(actual, sizeof(desc_list));
  EXPECT_BYTES_EQ(desc_list, &expected_desc_list, sizeof(desc_list));
}

TEST_F(NoAssociationInterfaceTest, GetAdditionalDescriptorsLengthTest) {
  InitTest();

  struct __PACKED {
    usb_configuration_descriptor_t config;
    decltype(kTestInterface) intf0;
    usb_interface_info_descriptor_t additional_intf;
  } config_storage = {
      .config = {
          .b_length = sizeof(usb_configuration_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
          .w_total_length = sizeof(config_storage),
          .b_num_interfaces = 2,
          .b_configuration_value = 0,
          .i_configuration = 0,
          .bm_attributes = 2,
          .b_max_power = 4,
      },
      .intf0 = kTestInterface,
      .additional_intf = {
          .b_length = sizeof(usb_interface_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = 1,
          .b_alternate_setting = 0,
          .b_num_endpoints = 0,
          .b_interface_class = 3,
          .b_interface_sub_class = 2,
          .b_interface_protocol = 1,
          .i_interface = 1,
      },
  };
  SetConfigDesc(config_storage);

  EXPECT_EQ(composite_client_.GetAdditionalDescriptorLength(),
            sizeof(usb_interface_info_descriptor_t));
}

TEST_F(NoAssociationInterfaceTest, FidlClaimInterfaceTest) {
  InitTest();

  // Claiming fails closed if the composite has no configuration descriptor loaded.
  {
    auto res = composite_fidl_client_->ClaimInterface({1});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INTERNAL);
  }

  struct __PACKED claim_config_t {
    usb_configuration_descriptor_t config;
    decltype(kTestInterface) intf0;
    usb_interface_descriptor_t intf1;
    usb_endpoint_descriptor_t intf1_ep;
    usb_interface_descriptor_t intf2;
  };
  claim_config_t config_storage = {
      .config = {
          .b_length = sizeof(usb_configuration_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
          .w_total_length = sizeof(claim_config_t),
          .b_num_interfaces = 3,
          .b_configuration_value = 0,
          .i_configuration = 0,
          .bm_attributes = 2,
          .b_max_power = 4,
      },
      .intf0 = kTestInterface,
      .intf1 = {
          .b_length = sizeof(usb_interface_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = 1,
          .b_alternate_setting = 0,
          .b_num_endpoints = 1,
          .b_interface_class = 1,
          .b_interface_sub_class = 2,
          .b_interface_protocol = 3,
          .i_interface = 4,
      },
      .intf1_ep = {
          .b_length = sizeof(usb_endpoint_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = 0x84,
          .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
          .w_max_packet_size = 512,
      },
      .intf2 = {
          .b_length = sizeof(usb_interface_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = 2,
          .b_alternate_setting = 0,
          .b_num_endpoints = 0,
      },
  };
  SetConfigDesc(config_storage);

  // Claiming an already-owned interface fails with ZX_ERR_ALREADY_BOUND.
  {
    auto res = composite_fidl_client_->ClaimInterface({0});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_ALREADY_BOUND);
  }

  // Claiming an absent interface fails with ZX_ERR_INVALID_ARGS.
  {
    auto res = composite_fidl_client_->ClaimInterface({9});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
  }

  // Legitimate FIDL claim appends authoritative descriptors, updates last_interface_id, and grants
  // access to the claimed interface's endpoints.
  constexpr size_t kIntf1Len = offsetof(claim_config_t, intf2) - offsetof(claim_config_t, intf1);
  ExpectClaimInterface(1);
  EXPECT_TRUE(composite_fidl_client_->ClaimInterface({1}).is_ok());
  EXPECT_EQ(last_interface_id(), 1);
  EXPECT_TRUE(dut_->ContainsInterface(1));
  EXPECT_TRUE(dut_->ContainsEndpoint(0x84));

  auto fidl_desc = fidl_client_->GetDescriptors();
  ASSERT_TRUE(fidl_desc.is_ok());
  ASSERT_EQ(fidl_desc->descriptors().size(), sizeof(kTestInterface) + kIntf1Len);
  EXPECT_BYTES_EQ(fidl_desc->descriptors().data(), &kTestInterface, sizeof(kTestInterface));
  EXPECT_BYTES_EQ(fidl_desc->descriptors().data() + sizeof(kTestInterface), &config_storage.intf1,
                  kIntf1Len);

  // Once marked for removal, ClaimInterface fails immediately with ZX_ERR_IO_NOT_PRESENT.
  dut_->AsyncRemove();
  {
    auto res = composite_fidl_client_->ClaimInterface({2});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);
  }
}

TEST_F(NoAssociationInterfaceTest, ContainsInterfaceTest) {
  InitTest();

  EXPECT_TRUE(dut_->ContainsInterface(0));
  EXPECT_FALSE(dut_->ContainsInterface(9));
}

// Alternative Interface creation using Device Descriptor class/subclass/protocol.
constexpr usb_interface_descriptor_t kDevDescInterface = {
    .b_length = sizeof(usb_interface_descriptor_t),
    .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
    .b_interface_number = 0,
    .b_alternate_setting = 0,
    .b_num_endpoints = 0,
    .b_interface_class = 0,
    .b_interface_sub_class = 0,
    .b_interface_protocol = 0,
    .i_interface = 0,
};

// Alternative Interface creation using Device Descriptor class/subclass/protocol.
using DevDescInterfaceCreationTest = UsbInterfaceTest<&kDevDescInterface>;

template <>
void DevDescInterfaceCreationTest::InitTest() {
  SetUpInterface(&kDevDescInterface, sizeof(kDevDescInterface));
}

TEST_F(DevDescInterfaceCreationTest, SetUpTest) {
  constexpr usb_device_descriptor_t kDeviceDescriptor = {
      .b_length = sizeof(usb_device_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice),
      .b_device_class = 0x1,
      .b_device_sub_class = 0x2,
      .b_device_protocol = 0x3,
  };
  SetDeviceDesc(kDeviceDescriptor);

  InitTest();
  EXPECT_EQ(dut_->usb_class(), kDeviceDescriptor.b_device_class);
  EXPECT_EQ(dut_->usb_subclass(), kDeviceDescriptor.b_device_sub_class);
  EXPECT_EQ(dut_->usb_protocol(), kDeviceDescriptor.b_device_protocol);
}

// The interface configuration corresponding to a device with one interface association made up of
// two interfaces (each with one alt-interface) and an interface not in the interface association.
constexpr struct assoc_config {
  usb_interface_assoc_descriptor_t association;
  usb_interface_descriptor_t interface1;
  usb_endpoint_descriptor_t ep1_1;
  usb_endpoint_descriptor_t ep1_2;
  usb_interface_descriptor_t alt_interface1;
  usb_endpoint_descriptor_t ep1_alt1;
  usb_interface_descriptor_t interface2;
  usb_endpoint_descriptor_t ep2_1;
  usb_interface_descriptor_t alt_interface2;
  usb_endpoint_descriptor_t ep2_alt_orphan;
} kTestInterfaceAssociation = {
    .association = {
        .b_length = sizeof(usb_interface_assoc_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
        .b_first_interface = 0,
        .b_interface_count = 2,
        .b_function_class = 1,
        .b_function_sub_class = 1,
        .b_function_protocol = 1,
        .i_function = 1,
    },
    .interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 0,
        .b_num_endpoints = 2,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .ep1_1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x81,
        .bm_attributes = 2,
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .ep1_2 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 2,
        .bm_attributes = 2,
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .alt_interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 1,
        .b_num_endpoints = 1,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .ep1_alt1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 7,
        .bm_attributes = 2,
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .interface2 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 1,
        .b_alternate_setting = 0,
        .b_num_endpoints = 1,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .ep2_1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x89,
        .bm_attributes = 2,
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .alt_interface2 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 2,
        .b_alternate_setting = 1,
        .b_num_endpoints = 1,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .ep2_alt_orphan = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x8a,
        .bm_attributes = 2,
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
};

// AssociationInterfaceTest tests an UsbInterface's ability to process interface descriptors
// with an association descriptor.
using AssociationInterfaceTest = UsbInterfaceTest<&kTestInterfaceAssociation>;

template <>
void AssociationInterfaceTest::InitTest() {
  usb_.ExpectEnableEndpoint(ZX_OK, kTestInterfaceAssociation.ep1_2, {}, true);
  usb_.ExpectEnableEndpoint(ZX_OK, kTestInterfaceAssociation.ep1_1, {}, true);
  usb_.ExpectEnableEndpoint(ZX_OK, kTestInterfaceAssociation.ep2_1, {}, true);
  SetUpInterface(&kTestInterfaceAssociation.association, sizeof(kTestInterfaceAssociation));
  EXPECT_EQ(dut_->usb_class(), kTestInterfaceAssociation.association.b_function_class);
  EXPECT_EQ(dut_->usb_subclass(), kTestInterfaceAssociation.association.b_function_sub_class);
  EXPECT_EQ(dut_->usb_protocol(), kTestInterfaceAssociation.association.b_function_protocol);
}

TEST_F(AssociationInterfaceTest, SetUpTest) { InitTest(); }

TEST_F(AssociationInterfaceTest, SetAltSettingTest) {
  InitTest();

  usb_.ExpectEnableEndpoint(ZX_OK, kTestInterfaceAssociation.ep2_1, {}, false);
  usb_.ExpectControlOut(ZX_OK, kStandardInterfaceOut,
                        fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface), 1, 1,
                        ZX_TIME_INFINITE, std::vector<uint8_t>{});
  EXPECT_OK(dut_->SetAltSetting(1, 1));

  usb_.ExpectEnableEndpoint(ZX_OK, kTestInterfaceAssociation.ep1_2, {}, false);
  usb_.ExpectEnableEndpoint(ZX_OK, kTestInterfaceAssociation.ep1_alt1, {}, true);
  usb_.ExpectEnableEndpoint(ZX_OK, kTestInterfaceAssociation.ep1_1, {}, false);
  usb_.ExpectControlOut(ZX_OK, kStandardInterfaceOut,
                        fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface), 1, 0,
                        ZX_TIME_INFINITE, std::vector<uint8_t>{});
  EXPECT_OK(dut_->SetAltSetting(0, 1));
}

TEST_F(AssociationInterfaceTest, AccessControlTest) {
  InitTest();

  // Both interfaces 0 and 1 belong to the IAD; interface 2 does not.
  EXPECT_TRUE(dut_->ContainsInterface(0));
  EXPECT_TRUE(dut_->ContainsInterface(1));
  EXPECT_FALSE(dut_->ContainsInterface(2));

  // Endpoints from both associated interfaces (and their alt settings) are allowed.
  EXPECT_TRUE(dut_->ContainsEndpoint(kTestInterfaceAssociation.ep1_1.b_endpoint_address));
  EXPECT_TRUE(dut_->ContainsEndpoint(kTestInterfaceAssociation.ep1_2.b_endpoint_address));
  EXPECT_TRUE(dut_->ContainsEndpoint(kTestInterfaceAssociation.ep1_alt1.b_endpoint_address));
  EXPECT_TRUE(dut_->ContainsEndpoint(kTestInterfaceAssociation.ep2_1.b_endpoint_address));
  EXPECT_FALSE(dut_->ContainsEndpoint(kTestInterfaceAssociation.ep2_alt_orphan.b_endpoint_address));
  EXPECT_FALSE(dut_->ContainsEndpoint(0x82));

  ExpectSetInterface(0, 1, dut_.get());
  EXPECT_OK(usb_client_.SetInterface(0, 1));
  ExpectSetInterface(1, 0, dut_.get());
  EXPECT_OK(usb_client_.SetInterface(1, 0));
  EXPECT_EQ(usb_client_.SetInterface(2, 0), ZX_ERR_INVALID_ARGS);

  for (uint16_t owned_intf : {uint16_t{0}, uint16_t{1}}) {
    usb_.ExpectControlOut(ZX_OK, kClassInterfaceOut, 1, 0, owned_intf, ZX_TIME_INFINITE,
                          std::vector<uint8_t>{});
    EXPECT_OK(
        usb_client_.ControlOut(kClassInterfaceOut, 1, 0, owned_intf, ZX_TIME_INFINITE, nullptr, 0));
  }
  EXPECT_EQ(usb_client_.ControlOut(kClassInterfaceOut, 1, 0, 2, ZX_TIME_INFINITE, nullptr, 0),
            ZX_ERR_INVALID_ARGS);

  auto ep_ok = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  ASSERT_OK(ep_ok);
  EXPECT_TRUE(fidl_client_
                  ->ConnectToEndpoint({kTestInterfaceAssociation.ep2_1.b_endpoint_address,
                                       std::move(ep_ok->server)})
                  .is_ok());

  auto ep_bad = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  ASSERT_OK(ep_bad);
  auto res = fidl_client_->ConnectToEndpoint({0x82, std::move(ep_bad->server)});
  ASSERT_TRUE(res.is_error());
  ASSERT_TRUE(res.error_value().is_domain_error());
  EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
}

TEST_F(AssociationInterfaceTest, FidlGetDescriptorsTest) {
  InitTest();

  auto res = fidl_client_->GetDescriptors();
  ASSERT_TRUE(res.is_ok());
  ASSERT_EQ(res->descriptors().size(), sizeof(kTestInterfaceAssociation));
  EXPECT_BYTES_EQ(res->descriptors().data(), &kTestInterfaceAssociation,
                  sizeof(kTestInterfaceAssociation));
}

// Alternative Interface Association creation using Device Descriptor class/subclass/protocol.
constexpr usb_interface_assoc_descriptor_t kDevDescAssoc = {
    .b_length = sizeof(usb_interface_assoc_descriptor_t),
    .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
    .b_first_interface = 0,
    .b_interface_count = 0,
    .b_function_class = 0,
    .b_function_sub_class = 0,
    .b_function_protocol = 0,
    .i_function = 0,
};

// AssociationInterfaceTest tests an UsbInterface's ability to process interface descriptors
// with an association descriptor.
using DevDescInterfaceAssociationCreationTest = UsbInterfaceTest<&kDevDescAssoc>;

template <>
void DevDescInterfaceAssociationCreationTest::InitTest() {
  SetUpInterface(&kDevDescAssoc, sizeof(kDevDescAssoc));
}

TEST_F(DevDescInterfaceAssociationCreationTest, SetUpTest) {
  constexpr usb_device_descriptor_t kDeviceDescriptor = {
      .b_length = sizeof(usb_device_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice),
      .b_device_class = 0x1,
      .b_device_sub_class = 0x2,
      .b_device_protocol = 0x3,
  };
  SetDeviceDesc(kDeviceDescriptor);

  InitTest();
  EXPECT_EQ(dut_->usb_class(), kDeviceDescriptor.b_device_class);
  EXPECT_EQ(dut_->usb_subclass(), kDeviceDescriptor.b_device_sub_class);
  EXPECT_EQ(dut_->usb_protocol(), kDeviceDescriptor.b_device_protocol);
}

}  // namespace usb_composite
