// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>

#include <usb/descriptors.h>
#include <zxtest/zxtest.h>

#include "src/devices/usb/drivers/usb-composite/test-helper.h"
#include "src/devices/usb/drivers/usb-composite/usb-composite.h"
#include "src/devices/usb/drivers/usb-composite/usb-interface.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_composite {

// Tests in this binary intentionally trigger ERROR logs from usb-composite / usb-interface.
TEST(UsbCompositeErrorTest, RejectInvalidEndpointDescriptorsTest) {
  fdf_testing::ScopedGlobalLogger logger;
  UsbComposite composite;
  MockUsb usb;

  for (uint8_t bad_ep : {uint8_t{0x00}, uint8_t{0x80}, uint8_t{0x11}}) {
    struct __PACKED {
      usb_interface_descriptor_t intf;
      usb_endpoint_descriptor_t ep;
    } bad_desc = {
        .intf =
            {
                .b_length = sizeof(usb_interface_descriptor_t),
                .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
                .b_interface_number = 0,
                .b_alternate_setting = 0,
                .b_num_endpoints = 1,
                .b_interface_class = 1,
            },
        .ep =
            {
                .b_length = sizeof(usb_endpoint_descriptor_t),
                .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
                .b_endpoint_address = bad_ep,
                .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
                .w_max_packet_size = 512,
            },
    };
    auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb::Usb>();
    ASSERT_OK(endpoints);
    zx::result ifc = UsbInterface::Create(&composite, ddk::UsbProtocolClient(usb.GetProto()),
                                          std::move(endpoints->client), &bad_desc.intf,
                                          sizeof(bad_desc), /*dispatcher=*/nullptr);
    EXPECT_STATUS(ifc.status_value(), ZX_ERR_INTERNAL, "Expected failure for ep 0x%02x", bad_ep);
  }
}

}  // namespace usb_composite
