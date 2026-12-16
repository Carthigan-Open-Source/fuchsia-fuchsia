// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/input/lib/hid-input-report/mouse.h"

#include <lib/fit/defer.h>
#include <lib/hid/boot.h>
#include <lib/hid/mouse.h>

#include <variant>

#include <zxtest/zxtest.h>

#include "src/ui/input/lib/hid-input-report/device.h"
#include "src/ui/input/lib/hid-input-report/test/test.h"

// Each test parses the report descriptor for the mouse and then sends one
// report to ensure that it has been parsed correctly.

const uint8_t vnc_mouse_descriptor[] = {
    0x05, 0x01,        // Usage Page (Generic Desktop Ctrls)
    0x09, 0x02,        // Usage (Mouse)
    0xA1, 0x01,        // Collection (Application)
    0x09, 0x01,        //   Usage (Pointer)
    0xA1, 0x00,        //   Collection (Physical)
    0x05, 0x01,        //     Usage Page (Generic Desktop Ctrls)
    0x09, 0x30,        //     Usage (X)
    0x16, 0x00, 0x00,  //     Logical Minimum (0)
    0x26, 0xFF, 0x3F,  //     Logical Maximum (16383)
    0x36, 0x00, 0x00,  //     Physical Minimum (0)
    0x46, 0xFF, 0x3F,  //     Physical Maximum (16383)
    0x75, 0x10,        //     Report Size (16)
    0x95, 0x01,        //     Report Count (1)
    0x81, 0x02,        //     Input (Data,Var,Abs,No Wrap,Linear,Preferred State,No Null Position)
    0x09, 0x31,        //     Usage (Y)
    0x16, 0x00, 0x00,  //     Logical Minimum (0)
    0x26, 0xFF, 0x3F,  //     Logical Maximum (16383)
    0x36, 0x00, 0x00,  //     Physical Minimum (0)
    0x46, 0xFF, 0x3F,  //     Physical Maximum (16383)
    0x75, 0x10,        //     Report Size (16)
    0x95, 0x01,        //     Report Count (1)
    0x81, 0x02,        //     Input (Data,Var,Abs,No Wrap,Linear,Preferred State,No Null Position)
    0x05, 0x09,        //     Usage Page (Button)
    0x19, 0x01,        //     Usage Minimum (0x01)
    0x29, 0x03,        //     Usage Maximum (0x03)
    0x15, 0x00,        //     Logical Minimum (0)
    0x25, 0x01,        //     Logical Maximum (1)
    0x95, 0x03,        //     Report Count (3)
    0x75, 0x01,        //     Report Size (1)
    0x81, 0x02,        //     Input (Data,Var,Abs,No Wrap,Linear,Preferred State,No Null Position)
    0x95, 0x01,        //     Report Count (1)
    0x75, 0x05,        //     Report Size (5)
    0x81, 0x01,  //     Input (Const,Array,Abs,No Wrap,Linear,Preferred State,No Null Position)
    0x05, 0x01,  //     Usage Page (Generic Desktop Ctrls)
    0x09, 0x38,  //     Usage (Wheel)
    0x15, 0x81,  //     Logical Minimum (-127)
    0x25, 0x7F,  //     Logical Maximum (127)
    0x35, 0x81,  //     Physical Minimum (-127)
    0x45, 0x7F,  //     Physical Maximum (127)
    0x75, 0x08,  //     Report Size (8)
    0x95, 0x01,  //     Report Count (1)
    0x81, 0x06,  //     Input (Data,Var,Rel,No Wrap,Linear,Preferred State,No Null Position)
    0xC0,        //   End Collection
    0xC0,        // End Collection
};

typedef struct {
  uint16_t position_x;
  uint16_t position_y;
  int8_t buttons;
  int8_t wheel;
} __attribute__((packed)) vnc_mouse_report_t;

TEST(MouseTest, BootMouse) {
  hid::DeviceDescriptor* dev_desc = nullptr;
  size_t boot_mouse_desc_size;
  const uint8_t* boot_mouse_desc = get_boot_mouse_report_desc(&boot_mouse_desc_size);
  auto parse_res = hid::ParseReportDescriptor(boot_mouse_desc, boot_mouse_desc_size, &dev_desc);
  ASSERT_EQ(hid::ParseResult::kParseOk, parse_res);
  auto free_descriptor = fit::defer([dev_desc]() { hid::FreeDeviceDescriptor(dev_desc); });

  hid_input_report::Mouse mouse;

  EXPECT_EQ(hid_input_report::ParseResult::kOk, mouse.ParseReportDescriptor(dev_desc->report[0]));

  hid_input_report::TestDescriptorAllocator descriptor_allocator;
  fuchsia_input_report::wire::DeviceDescriptor descriptor(descriptor_allocator);
  EXPECT_EQ(hid_input_report::ParseResult::kOk,
            mouse.CreateDescriptor(descriptor_allocator, descriptor));
  EXPECT_TRUE(descriptor.has_mouse());
  EXPECT_TRUE(descriptor.mouse().has_input());

  EXPECT_TRUE(descriptor.mouse().input().has_movement_x());
  EXPECT_TRUE(descriptor.mouse().input().has_movement_y());

  EXPECT_TRUE(descriptor.mouse().input().has_buttons());
  constexpr uint8_t kNumButtons = 3;
  EXPECT_EQ(kNumButtons, descriptor.mouse().input().buttons().size());

  EXPECT_EQ(0, mouse.InputReportId());

  hid_boot_mouse_report_t report_data = {};
  const int kXTestVal = 10;
  const int kYTestVal = -5;
  report_data.rel_x = kXTestVal;
  report_data.rel_y = kYTestVal;
  report_data.buttons = 0xFF;

  hid_input_report::TestReportAllocator report_allocator;
  fuchsia_input_report::wire::InputReport input_report(report_allocator);

  EXPECT_EQ(hid_input_report::ParseResult::kOk,
            mouse.ParseInputReport(reinterpret_cast<uint8_t*>(&report_data), sizeof(report_data),
                                   report_allocator, input_report));

  ASSERT_TRUE(input_report.has_mouse());

  EXPECT_TRUE(input_report.mouse().has_movement_x());
  EXPECT_EQ(kXTestVal, input_report.mouse().movement_x());

  EXPECT_TRUE(input_report.mouse().has_movement_y());
  EXPECT_EQ(kYTestVal, input_report.mouse().movement_y());

  EXPECT_TRUE(input_report.mouse().has_pressed_buttons());
  EXPECT_EQ(kNumButtons, input_report.mouse().pressed_buttons().size());
  EXPECT_EQ(1, input_report.mouse().pressed_buttons()[0]);
  EXPECT_EQ(2, input_report.mouse().pressed_buttons()[1]);
  EXPECT_EQ(3, input_report.mouse().pressed_buttons()[2]);
}

TEST(MouseTest, ScrollMouse) {
  hid::DeviceDescriptor* dev_desc = nullptr;
  {
    size_t descriptor_size;
    const uint8_t* descriptor = get_scroll_mouse_report_desc(&descriptor_size);
    auto parse_res = hid::ParseReportDescriptor(descriptor, descriptor_size, &dev_desc);
    ASSERT_EQ(hid::ParseResult::kParseOk, parse_res);
  }
  auto free_descriptor = fit::defer([dev_desc]() { hid::FreeDeviceDescriptor(dev_desc); });

  hid_input_report::Mouse mouse;

  EXPECT_EQ(hid_input_report::ParseResult::kOk, mouse.ParseReportDescriptor(dev_desc->report[0]));

  hid_input_report::TestDescriptorAllocator descriptor_allocator;
  fuchsia_input_report::wire::DeviceDescriptor descriptor(descriptor_allocator);
  EXPECT_EQ(hid_input_report::ParseResult::kOk,
            mouse.CreateDescriptor(descriptor_allocator, descriptor));

  EXPECT_TRUE(descriptor.has_mouse());
  EXPECT_TRUE(descriptor.mouse().has_input());

  EXPECT_TRUE(descriptor.mouse().input().has_scroll_v());
  EXPECT_EQ(-127, descriptor.mouse().input().scroll_v().range.min);
  EXPECT_EQ(127, descriptor.mouse().input().scroll_v().range.max);

  hid_scroll_mouse_report_t report_data = {};
  report_data.scroll = 100;

  hid_input_report::TestReportAllocator report_allocator;
  fuchsia_input_report::wire::InputReport input_report(report_allocator);
  EXPECT_EQ(hid_input_report::ParseResult::kOk,
            mouse.ParseInputReport(reinterpret_cast<uint8_t*>(&report_data), sizeof(report_data),
                                   report_allocator, input_report));

  ASSERT_TRUE(input_report.has_mouse());
  EXPECT_TRUE(input_report.mouse().has_scroll_v());
  EXPECT_EQ(100, input_report.mouse().scroll_v());
}

TEST(MouseTest, VncMouse) {
  hid::DeviceDescriptor* dev_desc = nullptr;
  {
    auto parse_res =
        hid::ParseReportDescriptor(vnc_mouse_descriptor, sizeof(vnc_mouse_descriptor), &dev_desc);
    ASSERT_EQ(hid::ParseResult::kParseOk, parse_res);
  }
  auto free_descriptor = fit::defer([dev_desc]() { hid::FreeDeviceDescriptor(dev_desc); });

  hid_input_report::Mouse mouse;

  EXPECT_EQ(hid_input_report::ParseResult::kOk, mouse.ParseReportDescriptor(dev_desc->report[0]));

  hid_input_report::TestDescriptorAllocator descriptor_allocator;
  fuchsia_input_report::wire::DeviceDescriptor descriptor(descriptor_allocator);
  EXPECT_EQ(hid_input_report::ParseResult::kOk,
            mouse.CreateDescriptor(descriptor_allocator, descriptor));

  EXPECT_TRUE(descriptor.has_mouse());
  EXPECT_TRUE(descriptor.mouse().has_input());

  EXPECT_TRUE(descriptor.mouse().input().has_position_x());
  EXPECT_EQ(0, descriptor.mouse().input().position_x().range.min);
  EXPECT_EQ(16383, descriptor.mouse().input().position_x().range.max);

  EXPECT_TRUE(descriptor.mouse().input().has_position_y());
  EXPECT_EQ(0, descriptor.mouse().input().position_y().range.min);
  EXPECT_EQ(16383, descriptor.mouse().input().position_y().range.max);

  vnc_mouse_report_t report_data = {};
  report_data.position_y = 500;
  report_data.position_y = 1000;

  hid_input_report::TestReportAllocator report_allocator;
  fuchsia_input_report::wire::InputReport input_report(report_allocator);

  EXPECT_EQ(hid_input_report::ParseResult::kOk,
            mouse.ParseInputReport(reinterpret_cast<uint8_t*>(&report_data), sizeof(report_data),
                                   report_allocator, input_report));

  EXPECT_TRUE(input_report.mouse().has_position_x());
  EXPECT_EQ(report_data.position_x, input_report.mouse().position_x());

  EXPECT_TRUE(input_report.mouse().has_position_y());
  EXPECT_EQ(report_data.position_y, input_report.mouse().position_y());
}

TEST(MouseTest, DeviceType) {
  hid_input_report::Mouse device;
  ASSERT_EQ(hid_input_report::DeviceType::kMouse, device.GetDeviceType());
}

TEST(MouseTest, CreateDescriptorDoesNotWriteOutOfBounds) {
  size_t descriptor_size;
  const uint8_t* raw_desc = get_scroll_mouse_report_desc(&descriptor_size);
  hid::DeviceDescriptor* dev_desc = nullptr;
  ASSERT_EQ(hid::ParseResult::kParseOk,
            hid::ParseReportDescriptor(raw_desc, descriptor_size, &dev_desc));
  auto free_descriptor = fit::defer([dev_desc]() { hid::FreeDeviceDescriptor(dev_desc); });

  hid_input_report::Mouse mouse;
  ASSERT_EQ(hid_input_report::ParseResult::kOk, mouse.ParseReportDescriptor(dev_desc->report[0]));

  hid_input_report::CanaryArena arena;
  fuchsia_input_report::wire::DeviceDescriptor descriptor(arena);
  ASSERT_EQ(hid_input_report::ParseResult::kOk, mouse.CreateDescriptor(arena, descriptor));
  EXPECT_EQ(8U, descriptor.mouse().input().buttons().size());
  arena.VerifyNoOutOfBoundsWrites();
}

TEST(MouseTest, ZeroButtonsTest) {
  hid::ReportField field = {};
  field.attr.usage = hid::USAGE(hid::usage::Page::kGenericDesktop, hid::usage::GenericDesktop::kX);
  std::vector<hid::ReportField> fields(1, field);

  hid::ReportDescriptor descriptor = {};
  descriptor.input_count = 1;
  descriptor.input_byte_sz = 1;
  descriptor.input_fields = fields.data();

  hid_input_report::Mouse mouse;
  ASSERT_EQ(hid_input_report::ParseResult::kOk, mouse.ParseReportDescriptor(descriptor));

  hid_input_report::TestDescriptorAllocator allocator;
  fuchsia_input_report::wire::DeviceDescriptor desc(allocator);
  ASSERT_EQ(hid_input_report::ParseResult::kOk, mouse.CreateDescriptor(allocator, desc));
  EXPECT_TRUE(desc.has_mouse());
  EXPECT_TRUE(desc.mouse().has_input());
  EXPECT_TRUE(desc.mouse().input().has_buttons());
  EXPECT_EQ(0U, desc.mouse().input().buttons().size());
}

TEST(MouseTest, MaxButtonsTest) {
  constexpr uint32_t kMaxButtons = fuchsia_input_report::wire::kMouseMaxNumButtons;

  hid::ReportField field = {};
  field.attr.usage = hid::USAGE(hid::usage::Page::kButton, 1);
  std::vector<hid::ReportField> fields(kMaxButtons, field);

  hid::ReportDescriptor descriptor = {};
  descriptor.input_count = kMaxButtons;
  descriptor.input_byte_sz = kMaxButtons;
  descriptor.input_fields = fields.data();

  hid_input_report::Mouse mouse;
  ASSERT_EQ(hid_input_report::ParseResult::kOk, mouse.ParseReportDescriptor(descriptor));

  hid_input_report::TestDescriptorAllocator allocator;
  fuchsia_input_report::wire::DeviceDescriptor desc(allocator);
  ASSERT_EQ(hid_input_report::ParseResult::kOk, mouse.CreateDescriptor(allocator, desc));
  EXPECT_TRUE(desc.has_mouse());
  EXPECT_TRUE(desc.mouse().has_input());
  EXPECT_TRUE(desc.mouse().input().has_buttons());
  EXPECT_EQ(kMaxButtons, desc.mouse().input().buttons().size());
}

TEST(MouseTest, OverMaxButtonsTest) {
  constexpr uint32_t kOverMaxButtons = 1 + fuchsia_input_report::wire::kMouseMaxNumButtons;

  hid::ReportField field = {};
  field.attr.usage = hid::USAGE(hid::usage::Page::kButton, 1);
  std::vector<hid::ReportField> fields(kOverMaxButtons, field);

  hid::ReportDescriptor descriptor = {};
  descriptor.input_count = kOverMaxButtons;
  descriptor.input_byte_sz = kOverMaxButtons;
  descriptor.input_fields = fields.data();

  hid_input_report::Mouse mouse;
  ASSERT_EQ(hid_input_report::ParseResult::kTooManyItems, mouse.ParseReportDescriptor(descriptor));
}

namespace {

TEST(MouseTest, RelativeMouseIgnoresPhysicalUnitsAndPhysicalRange) {
  // 12-bit relative X/Y plus 8-bit relative Wheel with English Linear (inch,
  // exponent -3 => 25.4 um/unit) and distinct Physical Min/Max that persist
  // across Wheel per USB HID 1.11 Section 6.2.2.7.
  constexpr uint8_t kPhysicalUnitsMouseDescriptor[] = {
      0x05, 0x01,        // Usage Page (Generic Desktop)
      0x09, 0x02,        // Usage (Mouse)
      0xA1, 0x01,        // Collection (Application)
      0x09, 0x01,        //   Usage (Pointer)
      0xA1, 0x00,        //   Collection (Physical)
      0x05, 0x09,        //     Usage Page (Button)
      0x19, 0x01,        //     Usage Minimum (1)
      0x29, 0x03,        //     Usage Maximum (3)
      0x15, 0x00,        //     Logical Minimum (0)
      0x25, 0x01,        //     Logical Maximum (1)
      0x95, 0x03,        //     Report Count (3)
      0x75, 0x01,        //     Report Size (1)
      0x81, 0x02,        //     Input (Data,Var,Abs)
      0x95, 0x01,        //     Report Count (1)
      0x75, 0x05,        //     Report Size (5)
      0x81, 0x03,        //     Input (Const,Var,Abs)
      0x05, 0x01,        //     Usage Page (Generic Desktop)
      0x09, 0x30,        //     Usage (X)
      0x09, 0x31,        //     Usage (Y)
      0x16, 0x01, 0xF8,  //     Logical Minimum (-2047)
      0x26, 0xFF, 0x07,  //     Logical Maximum (2047)
      0x36, 0x18, 0xFC,  //     Physical Minimum (-1000)
      0x46, 0xE8, 0x03,  //     Physical Maximum (1000)
      0x55, 0x0D,        //     Unit Exponent (-3)
      0x65, 0x13,        //     Unit (English Linear: inches)
      0x75, 0x0C,        //     Report Size (12)
      0x95, 0x02,        //     Report Count (2)
      0x81, 0x06,        //     Input (Data,Var,Rel)
      0x09, 0x38,        //     Usage (Wheel)
      0x15, 0x81,        //     Logical Minimum (-127)
      0x25, 0x7F,        //     Logical Maximum (127)
      0x75, 0x08,        //     Report Size (8)
      0x95, 0x01,        //     Report Count (1)
      0x81, 0x06,        //     Input (Data,Var,Rel)
      0xC0,              //   End Collection
      0xC0,              // End Collection
  };

  hid::DeviceDescriptor* dev_desc = nullptr;
  ASSERT_EQ(hid::ParseResult::kParseOk,
            hid::ParseReportDescriptor(kPhysicalUnitsMouseDescriptor,
                                       sizeof(kPhysicalUnitsMouseDescriptor), &dev_desc));
  auto free_descriptor = fit::defer([dev_desc] { hid::FreeDeviceDescriptor(dev_desc); });

  hid_input_report::Mouse mouse;
  ASSERT_EQ(hid_input_report::ParseResult::kOk, mouse.ParseReportDescriptor(dev_desc->report[0]));

  hid_input_report::TestDescriptorAllocator descriptor_allocator;
  fuchsia_input_report::wire::DeviceDescriptor descriptor(descriptor_allocator);
  ASSERT_EQ(hid_input_report::ParseResult::kOk,
            mouse.CreateDescriptor(descriptor_allocator, descriptor));
  ASSERT_TRUE(descriptor.has_mouse());
  ASSERT_TRUE(descriptor.mouse().has_input());
  const auto& mouse_desc = descriptor.mouse().input();

  ASSERT_TRUE(mouse_desc.has_movement_x());
  EXPECT_EQ(-2047, mouse_desc.movement_x().range.min);
  EXPECT_EQ(2047, mouse_desc.movement_x().range.max);
  EXPECT_EQ(fuchsia_input::wire::UnitType::kNone, mouse_desc.movement_x().unit.type);
  EXPECT_EQ(0, mouse_desc.movement_x().unit.exponent);

  ASSERT_TRUE(mouse_desc.has_movement_y());
  EXPECT_EQ(-2047, mouse_desc.movement_y().range.min);
  EXPECT_EQ(2047, mouse_desc.movement_y().range.max);
  EXPECT_EQ(fuchsia_input::wire::UnitType::kNone, mouse_desc.movement_y().unit.type);
  EXPECT_EQ(0, mouse_desc.movement_y().unit.exponent);

  ASSERT_TRUE(mouse_desc.has_scroll_v());
  EXPECT_EQ(-127, mouse_desc.scroll_v().range.min);
  EXPECT_EQ(127, mouse_desc.scroll_v().range.max);
  EXPECT_EQ(fuchsia_input::wire::UnitType::kNone, mouse_desc.scroll_v().unit.type);
  EXPECT_EQ(0, mouse_desc.scroll_v().unit.exponent);

  constexpr int16_t kRelX = 11;
  constexpr int16_t kRelY = -14;
  constexpr int8_t kWheel = -3;
  const uint32_t packed_xy =
      (static_cast<uint32_t>(kRelX) & 0xFFFu) | ((static_cast<uint32_t>(kRelY) & 0xFFFu) << 12u);
  const uint8_t report_data[] = {
      0x01,  // Button 1 pressed
      static_cast<uint8_t>(packed_xy & 0xFFu),
      static_cast<uint8_t>((packed_xy >> 8u) & 0xFFu),
      static_cast<uint8_t>((packed_xy >> 16u) & 0xFFu),
      static_cast<uint8_t>(kWheel),
  };

  hid_input_report::TestReportAllocator report_allocator;
  fuchsia_input_report::wire::InputReport input_report(report_allocator);
  ASSERT_EQ(
      hid_input_report::ParseResult::kOk,
      mouse.ParseInputReport(report_data, sizeof(report_data), report_allocator, input_report));

  ASSERT_TRUE(input_report.has_mouse());
  ASSERT_TRUE(input_report.mouse().has_movement_x());
  EXPECT_EQ(kRelX, input_report.mouse().movement_x());
  ASSERT_TRUE(input_report.mouse().has_movement_y());
  EXPECT_EQ(kRelY, input_report.mouse().movement_y());
  ASSERT_TRUE(input_report.mouse().has_scroll_v());
  EXPECT_EQ(kWheel, input_report.mouse().scroll_v());
  ASSERT_TRUE(input_report.mouse().has_pressed_buttons());
  ASSERT_EQ(1U, input_report.mouse().pressed_buttons().size());
  EXPECT_EQ(1, input_report.mouse().pressed_buttons()[0]);
}

TEST(MouseTest, AbsoluteMousePreservesPhysicalUnitsWhileWheelUsesLogical) {
  constexpr uint8_t kAbsolutePhysicalMouseDescriptor[] = {
      0x05, 0x01,        // Usage Page (Generic Desktop)
      0x09, 0x02,        // Usage (Mouse)
      0xA1, 0x01,        // Collection (Application)
      0x09, 0x01,        //   Usage (Pointer)
      0xA1, 0x00,        //   Collection (Physical)
      0x09, 0x30,        //     Usage (X)
      0x09, 0x31,        //     Usage (Y)
      0x16, 0x00, 0x00,  //     Logical Minimum (0)
      0x26, 0xE8, 0x03,  //     Logical Maximum (1000)
      0x36, 0x00, 0x00,  //     Physical Minimum (0)
      0x46, 0xF4, 0x01,  //     Physical Maximum (500)
      0x55, 0x0D,        //     Unit Exponent (-3)
      0x65, 0x13,        //     Unit (English Linear: inches)
      0x75, 0x10,        //     Report Size (16)
      0x95, 0x02,        //     Report Count (2)
      0x81, 0x02,        //     Input (Data,Var,Abs)
      0x09, 0x38,        //     Usage (Wheel)
      0x15, 0x81,        //     Logical Minimum (-127)
      0x25, 0x7F,        //     Logical Maximum (127)
      0x75, 0x08,        //     Report Size (8)
      0x95, 0x01,        //     Report Count (1)
      0x81, 0x06,        //     Input (Data,Var,Rel)
      0xC0,              //   End Collection
      0xC0,              // End Collection
  };

  struct __attribute__((packed)) AbsolutePhysicalMouseReport {
    uint16_t position_x;
    uint16_t position_y;
    int8_t wheel;
  };

  hid::DeviceDescriptor* dev_desc = nullptr;
  ASSERT_EQ(hid::ParseResult::kParseOk,
            hid::ParseReportDescriptor(kAbsolutePhysicalMouseDescriptor,
                                       sizeof(kAbsolutePhysicalMouseDescriptor), &dev_desc));
  auto free_descriptor = fit::defer([dev_desc] { hid::FreeDeviceDescriptor(dev_desc); });

  hid_input_report::Mouse mouse;
  ASSERT_EQ(hid_input_report::ParseResult::kOk, mouse.ParseReportDescriptor(dev_desc->report[0]));

  hid_input_report::TestDescriptorAllocator descriptor_allocator;
  fuchsia_input_report::wire::DeviceDescriptor descriptor(descriptor_allocator);
  ASSERT_EQ(hid_input_report::ParseResult::kOk,
            mouse.CreateDescriptor(descriptor_allocator, descriptor));
  ASSERT_TRUE(descriptor.has_mouse());
  ASSERT_TRUE(descriptor.mouse().has_input());
  const auto& mouse_desc = descriptor.mouse().input();

  ASSERT_TRUE(mouse_desc.has_position_x());
  EXPECT_EQ(0, mouse_desc.position_x().range.min);
  EXPECT_EQ(12700, mouse_desc.position_x().range.max);
  EXPECT_EQ(fuchsia_input::wire::UnitType::kMeters, mouse_desc.position_x().unit.type);
  EXPECT_EQ(-6, mouse_desc.position_x().unit.exponent);

  ASSERT_TRUE(mouse_desc.has_position_y());
  EXPECT_EQ(0, mouse_desc.position_y().range.min);
  EXPECT_EQ(12700, mouse_desc.position_y().range.max);
  EXPECT_EQ(fuchsia_input::wire::UnitType::kMeters, mouse_desc.position_y().unit.type);
  EXPECT_EQ(-6, mouse_desc.position_y().unit.exponent);

  ASSERT_TRUE(mouse_desc.has_scroll_v());
  EXPECT_EQ(-127, mouse_desc.scroll_v().range.min);
  EXPECT_EQ(127, mouse_desc.scroll_v().range.max);
  EXPECT_EQ(fuchsia_input::wire::UnitType::kNone, mouse_desc.scroll_v().unit.type);
  EXPECT_EQ(0, mouse_desc.scroll_v().unit.exponent);

  const AbsolutePhysicalMouseReport report_data = {
      .position_x = 100,
      .position_y = 200,
      .wheel = -2,
  };

  hid_input_report::TestReportAllocator report_allocator;
  fuchsia_input_report::wire::InputReport input_report(report_allocator);
  ASSERT_EQ(hid_input_report::ParseResult::kOk,
            mouse.ParseInputReport(reinterpret_cast<const uint8_t*>(&report_data),
                                   sizeof(report_data), report_allocator, input_report));

  ASSERT_TRUE(input_report.has_mouse());
  ASSERT_TRUE(input_report.mouse().has_position_x());
  EXPECT_EQ(1270, input_report.mouse().position_x());
  ASSERT_TRUE(input_report.mouse().has_position_y());
  EXPECT_EQ(2540, input_report.mouse().position_y());
  ASSERT_TRUE(input_report.mouse().has_scroll_v());
  EXPECT_EQ(-2, input_report.mouse().scroll_v());
}

}  // namespace
