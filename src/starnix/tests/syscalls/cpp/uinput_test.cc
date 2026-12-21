// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <dirent.h>
#include <fcntl.h>
#include <ftw.h>
#include <lib/fit/defer.h>
#include <lib/fit/result.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <unistd.h>

#include <algorithm>
#include <cerrno>
#include <charconv>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <iterator>
#include <limits>
#include <optional>
#include <set>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <linux/input.h>
#include <linux/netlink.h>
#include <linux/uinput.h>

#include "src/lib/files/file.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace {

class UinputTest : public ::testing::Test {
 public:
  static void SetUpTestSuite() {
    // Real input hardware may already be registered, so record the devices that exist before any
    // test runs instead of assuming /dev/input is empty.
    baseline_devices_ = test_helper::ListDirectory("/dev/input").value_or(std::set<std::string>{});
  }

  void SetUp() override {
    // TODO(https://fxbug.dev/317285180) don't skip on baseline
    if (getuid() != 0) {
      GTEST_SKIP() << "Can only be run as root.";
    }

    uinput_fd_ = fbl::unique_fd(open("/dev/uinput", O_RDWR));
    ASSERT_TRUE(uinput_fd_.is_valid())
        << "open(\"/dev/uinput\") failed: " << strerror(errno) << "(" << errno << ")";
  }

  void TearDown() override {
    if (!uinput_fd_.is_valid()) {
      return;
    }
    ioctl(uinput_fd_.get(), UI_DEV_DESTROY);
    uinput_fd_.reset();

    EXPECT_TRUE(test_helper::WaitForDevicesRemoved(baseline_devices_))
        << "devices created by the test were not removed from /dev/input";
  }

 protected:
  static inline std::set<std::string> baseline_devices_;
  fbl::unique_fd uinput_fd_;
};

const uint16_t GOOGLE_VENDOR_ID = 0x18d1;

TEST_F(UinputTest, UiGetVersion) {
  // Pass null to UI_GET_VERSION expect EFAULT.
  int res = ioctl(uinput_fd_.get(), UI_GET_VERSION, nullptr);
  EXPECT_EQ(res, -1);
  EXPECT_EQ(errno, EFAULT);

  int version;
  res = ioctl(uinput_fd_.get(), UI_GET_VERSION, &version);
  EXPECT_EQ(res, 0);
  EXPECT_EQ(version, 5);
}

TEST_F(UinputTest, UiSetEvbit) {
  int res = ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_SYN);
  EXPECT_EQ(res, 0);

  res = ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_KEY);
  EXPECT_EQ(res, 0);

  res = ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_ABS);
  EXPECT_EQ(res, 0);

  res = ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_REL);
  EXPECT_EQ(res, -1);
}

TEST_F(UinputTest, UiSetKeybit) {
  int res = ioctl(uinput_fd_.get(), UI_SET_KEYBIT, KEY_SPACE);
  EXPECT_EQ(res, 0);

  res = ioctl(uinput_fd_.get(), UI_SET_KEYBIT, KEY_A);
  EXPECT_EQ(res, 0);
}

TEST_F(UinputTest, UiSetPropbit) {
  int res = ioctl(uinput_fd_.get(), UI_SET_PROPBIT, INPUT_PROP_DIRECT);
  EXPECT_EQ(res, 0);
}

TEST_F(UinputTest, UiSetAbsbit) {
  int res = ioctl(uinput_fd_.get(), UI_SET_ABSBIT, ABS_MT_SLOT);
  EXPECT_EQ(res, 0);

  res = ioctl(uinput_fd_.get(), UI_SET_ABSBIT, ABS_MT_TOUCH_MAJOR);
  EXPECT_EQ(res, 0);
}

TEST_F(UinputTest, UiSetPhys) {
  char name[] = "mouse0";
  int res = ioctl(uinput_fd_.get(), UI_SET_PHYS, &name);
  EXPECT_EQ(res, 0);
}

TEST_F(UinputTest, UiDevSetup) {
  uinput_setup usetup{.id = {.bustype = BUS_USB, .vendor = GOOGLE_VENDOR_ID, .product = 1}};
  strcpy(usetup.name, "Example device");

  int res = ioctl(uinput_fd_.get(), UI_DEV_SETUP, &usetup);
  EXPECT_EQ(res, 0);
}

TEST_F(UinputTest, UiDevSetupNull) {
  int res = ioctl(uinput_fd_.get(), UI_DEV_SETUP, nullptr);
  EXPECT_EQ(res, -1);
  EXPECT_EQ(errno, EFAULT);
}

TEST_F(UinputTest, UiDevCreateFailedWithoutDevSetup) {
  int res = ioctl(uinput_fd_.get(), UI_DEV_CREATE);
  EXPECT_EQ(res, -1);
  EXPECT_EQ(errno, EINVAL);
}

TEST_F(UinputTest, UiDevCreateKeyboard) {
  uinput_setup usetup{.id = {.bustype = BUS_USB, .vendor = GOOGLE_VENDOR_ID, .product = 2}};
  strcpy(usetup.name, "Example device");
  int res = ioctl(uinput_fd_.get(), UI_DEV_SETUP, &usetup);
  ASSERT_EQ(res, 0);

  auto ls_before = test_helper::ListDirectory("/dev/input").value_or(std::set<std::string>{});

  res = ioctl(uinput_fd_.get(), UI_DEV_CREATE);
  ASSERT_EQ(res, 0);

  auto diff = test_helper::WaitForDevice(ls_before);
  EXPECT_EQ(diff.size(), 1u);

  res = ioctl(uinput_fd_.get(), UI_DEV_DESTROY);
  EXPECT_EQ(res, 0);
  uinput_fd_.reset();
  EXPECT_TRUE(test_helper::WaitForDevicesRemoved(ls_before));
}

TEST_F(UinputTest, UiDevCreateTouchscreen) {
  int res = ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_ABS);
  ASSERT_EQ(res, 0);

  uinput_setup usetup{.id = {.bustype = BUS_USB, .vendor = GOOGLE_VENDOR_ID, .product = 3}};
  strcpy(usetup.name, "Example device");
  res = ioctl(uinput_fd_.get(), UI_DEV_SETUP, &usetup);
  ASSERT_EQ(res, 0);

  auto ls_before = test_helper::ListDirectory("/dev/input").value_or(std::set<std::string>{});

  res = ioctl(uinput_fd_.get(), UI_DEV_CREATE);
  ASSERT_EQ(res, 0);

  auto diff = test_helper::WaitForDevice(ls_before);
  EXPECT_EQ(diff.size(), 1u);

  res = ioctl(uinput_fd_.get(), UI_DEV_DESTROY);
  EXPECT_EQ(res, 0);
  uinput_fd_.reset();
  EXPECT_TRUE(test_helper::WaitForDevicesRemoved(ls_before));
}

TEST_F(UinputTest, UiDevCreateTouchscreenWithSize) {
  int res = ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_ABS);
  ASSERT_EQ(res, 0);

  uinput_abs_setup uabs_x{};
  uabs_x.code = ABS_MT_POSITION_X;
  uabs_x.absinfo.maximum = 1001;
  res = ioctl(uinput_fd_.get(), UI_ABS_SETUP, &uabs_x);
  ASSERT_EQ(res, 0);

  uinput_abs_setup uabs_y{};
  uabs_y.code = ABS_MT_POSITION_Y;
  uabs_y.absinfo.maximum = 1002;
  res = ioctl(uinput_fd_.get(), UI_ABS_SETUP, &uabs_y);
  ASSERT_EQ(res, 0);

  uinput_setup usetup{.id = {.bustype = BUS_USB, .vendor = GOOGLE_VENDOR_ID, .product = 3}};
  strcpy(usetup.name, "Example device");
  res = ioctl(uinput_fd_.get(), UI_DEV_SETUP, &usetup);
  ASSERT_EQ(res, 0);

  // /dev/input may not exist before the first device is created.
  auto ls_before = test_helper::ListDirectory("/dev/input").value_or(std::set<std::string>{});

  res = ioctl(uinput_fd_.get(), UI_DEV_CREATE);
  ASSERT_EQ(res, 0);

  auto diff = test_helper::WaitForDevice(ls_before);
  ASSERT_EQ(diff.size(), 1u);

  auto new_device_name = diff[0];
  EXPECT_EQ(new_device_name.substr(0, std::string("event").length()), "event");

  auto new_device_fd = fbl::unique_fd(open(("/dev/input/" + new_device_name).c_str(), O_RDWR));
  ASSERT_TRUE(new_device_fd.is_valid());

  // On Starnix, the event node is created by the input relay when the device is registered with
  // the Fuchsia input pipeline. The UI_ABS_SETUP range is only used to map uinput coordinates
  // into display coordinates; events delivered through the node are in view coordinates, so the
  // node reports the display size instead of the configured range.
  {
    input_absinfo buf{};
    ASSERT_EQ(0, ioctl(new_device_fd.get(), EVIOCGABS(ABS_MT_POSITION_X), &buf))
        << "get x-axis info failed: " << strerror(errno);
    ASSERT_EQ(0.0, buf.minimum);
    if (test_helper::IsStarnix()) {
      EXPECT_GT(buf.maximum, 0);
    } else {
      EXPECT_NEAR(buf.maximum, 1001.0, 0.1);
    }
  }

  {
    input_absinfo buf{};
    ASSERT_EQ(0, ioctl(new_device_fd.get(), EVIOCGABS(ABS_MT_POSITION_Y), &buf))
        << "get y-axis info failed: " << strerror(errno);
    ASSERT_EQ(0.0, buf.minimum);
    if (test_helper::IsStarnix()) {
      EXPECT_GT(buf.maximum, 0);
    } else {
      EXPECT_NEAR(buf.maximum, 1002.0, 0.1);
    }
  }

  new_device_fd.reset();
  res = ioctl(uinput_fd_.get(), UI_DEV_DESTROY);
  EXPECT_EQ(res, 0);
  uinput_fd_.reset();
  EXPECT_TRUE(test_helper::WaitForDevicesRemoved(ls_before));
}

TEST_F(UinputTest, UiDevCreateDestroyTouchscreenEvIoGid) {
  // /dev/input may not exist before the first device is created.
  auto ls_before = test_helper::ListDirectory("/dev/input").value_or(std::set<std::string>{});

  int res = ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_ABS);
  ASSERT_EQ(res, 0);

  uinput_setup usetup{.id = {.bustype = BUS_USB, .vendor = GOOGLE_VENDOR_ID, .product = 4}};
  strcpy(usetup.name, "Example device");
  res = ioctl(uinput_fd_.get(), UI_DEV_SETUP, &usetup);
  ASSERT_EQ(res, 0);

  res = ioctl(uinput_fd_.get(), UI_DEV_CREATE);
  ASSERT_EQ(res, 0);

  auto diff = test_helper::WaitForDevice(ls_before);
  ASSERT_EQ(diff.size(), 1u);

  auto new_device_name = diff[0];
  EXPECT_EQ(new_device_name.substr(0, std::string("event").length()), "event");

  {
    auto new_device_fd = fbl::unique_fd(open(("/dev/input/" + new_device_name).c_str(), O_RDWR));
    ASSERT_TRUE(new_device_fd.is_valid());
    input_id got_input_id;
    res = ioctl(new_device_fd.get(), EVIOCGID, &got_input_id);
    EXPECT_EQ(res, 0);
    EXPECT_EQ(got_input_id.bustype, BUS_USB);
    EXPECT_EQ(got_input_id.vendor, GOOGLE_VENDOR_ID);
    EXPECT_EQ(got_input_id.product, usetup.id.product);
  }

  res = ioctl(uinput_fd_.get(), UI_DEV_DESTROY);
  ASSERT_EQ(res, 0);
  uinput_fd_.reset();
  EXPECT_TRUE(test_helper::WaitForDevicesRemoved(ls_before));
}

TEST_F(UinputTest, UiDevCreateDestroyKeyboardEvIoGid) {
  // /dev/input may not exist before the first device is created.
  auto ls_before = test_helper::ListDirectory("/dev/input").value_or(std::set<std::string>{});
  uinput_setup usetup{.id = {.bustype = BUS_USB, .vendor = GOOGLE_VENDOR_ID, .product = 5}};
  strcpy(usetup.name, "Example device");
  int res = ioctl(uinput_fd_.get(), UI_DEV_SETUP, &usetup);
  ASSERT_EQ(res, 0);

  res = ioctl(uinput_fd_.get(), UI_DEV_CREATE);
  ASSERT_EQ(res, 0);

  auto diff = test_helper::WaitForDevice(ls_before);
  ASSERT_EQ(diff.size(), 1u);

  auto new_device_name = diff[0];
  EXPECT_EQ(new_device_name.substr(0, std::string("event").length()), "event");

  {
    auto new_device_fd = fbl::unique_fd(open(("/dev/input/" + new_device_name).c_str(), O_RDWR));
    ASSERT_TRUE(new_device_fd.is_valid());
    input_id got_input_id;
    res = ioctl(new_device_fd.get(), EVIOCGID, &got_input_id);
    EXPECT_EQ(res, 0);
    EXPECT_EQ(got_input_id.bustype, BUS_USB);
    EXPECT_EQ(got_input_id.vendor, GOOGLE_VENDOR_ID);
    EXPECT_EQ(got_input_id.product, usetup.id.product);
  }

  res = ioctl(uinput_fd_.get(), UI_DEV_DESTROY);
  ASSERT_EQ(res, 0);
  uinput_fd_.reset();
  EXPECT_TRUE(test_helper::WaitForDevicesRemoved(ls_before));
}

TEST_F(UinputTest, UiDevDestroy) {
  uinput_setup usetup{.id = {.bustype = BUS_USB, .vendor = GOOGLE_VENDOR_ID, .product = 5}};
  strcpy(usetup.name, "Example device");
  int res = ioctl(uinput_fd_.get(), UI_DEV_SETUP, &usetup);
  ASSERT_EQ(res, 0);

  auto ls_before = test_helper::ListDirectory("/dev/input").value_or(std::set<std::string>{});

  res = ioctl(uinput_fd_.get(), UI_DEV_CREATE);
  ASSERT_EQ(res, 0);

  auto diff = test_helper::WaitForDevice(ls_before);
  EXPECT_EQ(diff.size(), 1u);

  res = ioctl(uinput_fd_.get(), UI_DEV_DESTROY);
  EXPECT_EQ(res, 0);
  uinput_fd_.reset();
  EXPECT_TRUE(test_helper::WaitForDevicesRemoved(ls_before));
}

TEST_F(UinputTest, WriteEVKEY) {
  // Need to create Keyboard device first
  uinput_setup usetup{.id = {.bustype = BUS_USB, .vendor = GOOGLE_VENDOR_ID, .product = 2}};
  strcpy(usetup.name, "Example device");
  int r = ioctl(uinput_fd_.get(), UI_DEV_SETUP, &usetup);
  ASSERT_EQ(r, 0);

  auto ls_before = test_helper::ListDirectory("/dev/input").value_or(std::set<std::string>{});

  r = ioctl(uinput_fd_.get(), UI_DEV_CREATE);
  ASSERT_EQ(r, 0);

  auto diff = test_helper::WaitForDevice(ls_before);
  ASSERT_EQ(diff.size(), 1u);

  /* timestamp values are ignored */
  struct timeval t = {.tv_sec = 0, .tv_usec = 0};

  // Key press
  struct input_event press_e = {.time = t, .type = EV_KEY, .code = KEY_SPACE, .value = 1};
  auto res = write(uinput_fd_.get(), &press_e, sizeof(press_e));
  EXPECT_EQ(res, static_cast<ssize_t>(sizeof(press_e)));

  // Report the event
  struct input_event sync_e = {.time = t, .type = EV_SYN, .code = SYN_REPORT, .value = 0};
  res = write(uinput_fd_.get(), &sync_e, sizeof(sync_e));
  EXPECT_EQ(res, static_cast<ssize_t>(sizeof(sync_e)));

  // Key release
  struct input_event release_e = {.time = t, .type = EV_KEY, .code = KEY_SPACE, .value = 0};
  res = write(uinput_fd_.get(), &release_e, sizeof(release_e));
  EXPECT_EQ(res, static_cast<ssize_t>(sizeof(release_e)));

  // Report the event
  res = write(uinput_fd_.get(), &sync_e, sizeof(sync_e));
  EXPECT_EQ(res, static_cast<ssize_t>(sizeof(sync_e)));

  r = ioctl(uinput_fd_.get(), UI_DEV_DESTROY);
  EXPECT_EQ(r, 0);
  uinput_fd_.reset();
  EXPECT_TRUE(test_helper::WaitForDevicesRemoved(ls_before));
}

TEST_F(UinputTest, WriteEVABS) {
  // Need to create Touchscreen device first
  int r = ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_ABS);
  ASSERT_EQ(r, 0);

  uinput_setup usetup{.id = {.bustype = BUS_USB, .vendor = GOOGLE_VENDOR_ID, .product = 2}};
  strcpy(usetup.name, "Example device");
  r = ioctl(uinput_fd_.get(), UI_DEV_SETUP, &usetup);
  ASSERT_EQ(r, 0);

  auto ls_before = test_helper::ListDirectory("/dev/input").value_or(std::set<std::string>{});

  r = ioctl(uinput_fd_.get(), UI_DEV_CREATE);
  ASSERT_EQ(r, 0);

  auto diff = test_helper::WaitForDevice(ls_before);
  ASSERT_EQ(diff.size(), 1u);

  /* timestamp values are ignored */
  struct timeval t = {.tv_sec = 0, .tv_usec = 0};

  // Touch contact
  struct input_event ev_slot = {.time = t, .type = EV_ABS, .code = ABS_MT_SLOT, .value = 0};
  struct input_event ev_tracking_id = {
      .time = t, .type = EV_ABS, .code = ABS_MT_TRACKING_ID, .value = 0};
  struct input_event ev_pos_x = {.time = t, .type = EV_ABS, .code = ABS_MT_POSITION_X, .value = 10};
  struct input_event ev_pos_y = {.time = t, .type = EV_ABS, .code = ABS_MT_POSITION_Y, .value = 10};
  auto res = write(uinput_fd_.get(), &ev_slot, sizeof(ev_slot));
  EXPECT_EQ(res, static_cast<ssize_t>(sizeof(ev_slot)));
  res = write(uinput_fd_.get(), &ev_tracking_id, sizeof(ev_tracking_id));
  EXPECT_EQ(res, static_cast<ssize_t>(sizeof(ev_tracking_id)));
  res = write(uinput_fd_.get(), &ev_pos_x, sizeof(ev_pos_x));
  EXPECT_EQ(res, static_cast<ssize_t>(sizeof(ev_pos_x)));
  res = write(uinput_fd_.get(), &ev_pos_y, sizeof(ev_pos_y));
  EXPECT_EQ(res, static_cast<ssize_t>(sizeof(ev_pos_y)));

  // Report the event
  struct input_event sync_e = {.time = t, .type = EV_SYN, .code = SYN_REPORT, .value = 0};
  res = write(uinput_fd_.get(), &sync_e, sizeof(sync_e));
  EXPECT_EQ(res, static_cast<ssize_t>(sizeof(sync_e)));

  // Touch contact released
  struct input_event ev_tracking_id_lifted = {
      .time = t, .type = EV_ABS, .code = ABS_MT_TRACKING_ID, .value = -1};
  res = write(uinput_fd_.get(), &ev_slot, sizeof(ev_slot));
  EXPECT_EQ(res, static_cast<ssize_t>(sizeof(ev_slot)));
  res = write(uinput_fd_.get(), &ev_tracking_id_lifted, sizeof(ev_tracking_id_lifted));
  EXPECT_EQ(res, static_cast<ssize_t>(sizeof(ev_tracking_id_lifted)));

  // Report the event
  res = write(uinput_fd_.get(), &sync_e, sizeof(sync_e));
  EXPECT_EQ(res, static_cast<ssize_t>(sizeof(sync_e)));

  r = ioctl(uinput_fd_.get(), UI_DEV_DESTROY);
  EXPECT_EQ(r, 0);
  uinput_fd_.reset();
  EXPECT_TRUE(test_helper::WaitForDevicesRemoved(ls_before));
}

TEST_F(UinputTest, WriteTypeBMultitouchWithSingleTouchMirrorEvents) {
  // Setting EV_KEY (for BTN_TOUCH) alongside EV_ABS keeps Starnix device
  // classification as a Touchscreen because EV_ABS is enabled.
  ASSERT_EQ(ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_KEY), 0) << strerror(errno);
  ASSERT_EQ(ioctl(uinput_fd_.get(), UI_SET_KEYBIT, BTN_TOUCH), 0) << strerror(errno);
  ASSERT_EQ(ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_ABS), 0) << strerror(errno);

  struct AbsAxis {
    uint16_t code;
    int32_t maximum;
  };
  constexpr AbsAxis kAbsAxes[] = {
      {ABS_MT_SLOT, 9},
      {ABS_MT_TRACKING_ID, 65535},
      {ABS_MT_POSITION_X, 1000},
      {ABS_MT_POSITION_Y, 1000},
      {ABS_MT_PRESSURE, 255},
      {ABS_MT_TOUCH_MAJOR, 255},
      {ABS_MT_TOUCH_MINOR, 255},
      {ABS_X, 1000},
      {ABS_Y, 1000},
      {ABS_PRESSURE, 255},
  };
  for (const AbsAxis& axis : kAbsAxes) {
    uinput_abs_setup uabs{};
    uabs.code = axis.code;
    uabs.absinfo.minimum = 0;
    uabs.absinfo.maximum = axis.maximum;
    ASSERT_EQ(ioctl(uinput_fd_.get(), UI_ABS_SETUP, &uabs), 0)
        << "UI_ABS_SETUP failed for code " << axis.code << ": " << strerror(errno);
  }

  uinput_setup usetup{.id = {.bustype = BUS_USB, .vendor = GOOGLE_VENDOR_ID, .product = 10}};
  strcpy(usetup.name, "TouchscreenWithMirrorEvents");
  ASSERT_EQ(ioctl(uinput_fd_.get(), UI_DEV_SETUP, &usetup), 0) << strerror(errno);

  auto ls_before = test_helper::ListDirectory("/dev/input").value_or(std::set<std::string>{});
  ASSERT_EQ(ioctl(uinput_fd_.get(), UI_DEV_CREATE), 0) << strerror(errno);
  auto diff = test_helper::WaitForDevice(ls_before);
  // Linux `mousedev` may also create a `mouse*` node alongside `event*` for ABS_X/ABS_Y/BTN_TOUCH.
  ASSERT_FALSE(diff.empty());

  const timeval t = {.tv_sec = 0, .tv_usec = 0};
  const input_event events[] = {
      // Touch down: Type B multitouch events, BTN_TOUCH, and legacy single-touch mirrors.
      {.time = t, .type = EV_ABS, .code = ABS_MT_SLOT, .value = 0},
      {.time = t, .type = EV_ABS, .code = ABS_MT_TRACKING_ID, .value = 1},
      {.time = t, .type = EV_ABS, .code = ABS_MT_POSITION_X, .value = 100},
      {.time = t, .type = EV_ABS, .code = ABS_MT_POSITION_Y, .value = 200},
      {.time = t, .type = EV_ABS, .code = ABS_MT_PRESSURE, .value = 50},
      {.time = t, .type = EV_ABS, .code = ABS_MT_TOUCH_MAJOR, .value = 10},
      {.time = t, .type = EV_ABS, .code = ABS_MT_TOUCH_MINOR, .value = 8},
      {.time = t, .type = EV_KEY, .code = BTN_TOUCH, .value = 1},
      {.time = t, .type = EV_ABS, .code = ABS_X, .value = 100},
      {.time = t, .type = EV_ABS, .code = ABS_Y, .value = 200},
      {.time = t, .type = EV_ABS, .code = ABS_PRESSURE, .value = 50},
      {.time = t, .type = EV_SYN, .code = SYN_REPORT, .value = 0},
      // Touch up: lift contact with button release and mirror pressure zero.
      {.time = t, .type = EV_ABS, .code = ABS_MT_SLOT, .value = 0},
      {.time = t, .type = EV_ABS, .code = ABS_MT_TRACKING_ID, .value = -1},
      {.time = t, .type = EV_KEY, .code = BTN_TOUCH, .value = 0},
      {.time = t, .type = EV_ABS, .code = ABS_PRESSURE, .value = 0},
      {.time = t, .type = EV_SYN, .code = SYN_REPORT, .value = 0},
  };
  for (const input_event& ev : events) {
    EXPECT_EQ(write(uinput_fd_.get(), &ev, sizeof(ev)), static_cast<ssize_t>(sizeof(ev)))
        << "write failed for type=" << ev.type << " code=" << ev.code << ": " << strerror(errno);
  }

  EXPECT_EQ(ioctl(uinput_fd_.get(), UI_DEV_DESTROY), 0) << strerror(errno);
  uinput_fd_.reset();
  EXPECT_TRUE(test_helper::WaitForDevicesRemoved(ls_before));
}

TEST_F(UinputTest, VirtualKeyboardNavigationKeys) {
  constexpr uint16_t kKeys[] = {KEY_BACK, KEY_APPSELECT, KEY_FULL_SCREEN, KEY_ASSISTANT};
  ASSERT_EQ(ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_KEY), 0) << strerror(errno);
  for (uint16_t key : kKeys) {
    ASSERT_EQ(ioctl(uinput_fd_.get(), UI_SET_KEYBIT, key), 0) << strerror(errno);
  }

  uinput_setup usetup{
      .id = {.bustype = BUS_VIRTUAL, .vendor = 0, .product = 0, .version = 0},
      .name = "NavigationKeyboard-test",
  };
  ASSERT_EQ(ioctl(uinput_fd_.get(), UI_DEV_SETUP, &usetup), 0) << strerror(errno);

  auto ls_before = test_helper::ListDirectory("/dev/input").value_or(std::set<std::string>{});
  ASSERT_EQ(ioctl(uinput_fd_.get(), UI_DEV_CREATE), 0) << strerror(errno);

  auto diff = test_helper::WaitForDevice(ls_before);
  ASSERT_EQ(diff.size(), 1u);

  {
    auto event_fd = fbl::unique_fd(open(("/dev/input/" + diff[0]).c_str(), O_RDONLY));
    ASSERT_TRUE(event_fd.is_valid()) << strerror(errno);

    input_id got_input_id{0xffff, 0xffff, 0xffff, 0xffff};
    ASSERT_EQ(ioctl(event_fd.get(), EVIOCGID, &got_input_id), 0) << strerror(errno);
    EXPECT_EQ(got_input_id.bustype, BUS_VIRTUAL);
    EXPECT_EQ(got_input_id.vendor, 0);
    EXPECT_EQ(got_input_id.product, 0);
    EXPECT_EQ(got_input_id.version, 0);

    uint8_t key_bits[(KEY_MAX / 8) + 1] = {};
    ASSERT_GE(ioctl(event_fd.get(), EVIOCGBIT(EV_KEY, sizeof(key_bits)), key_bits), 0)
        << strerror(errno);
    for (uint16_t key : kKeys) {
      EXPECT_NE(static_cast<unsigned int>(key_bits[key / 8]) & (1u << (key % 8u)), 0u)
          << "missing key bit " << key;
    }
  }

  const timeval t = {.tv_sec = 0, .tv_usec = 0};
  const input_event syn = {.time = t, .type = EV_SYN, .code = SYN_REPORT, .value = 0};
  for (uint16_t key : kKeys) {
    input_event press = {.time = t, .type = EV_KEY, .code = key, .value = 1};
    input_event release = {.time = t, .type = EV_KEY, .code = key, .value = 0};

    EXPECT_EQ(write(uinput_fd_.get(), &press, sizeof(press)), static_cast<ssize_t>(sizeof(press)))
        << strerror(errno);
    EXPECT_EQ(write(uinput_fd_.get(), &syn, sizeof(syn)), static_cast<ssize_t>(sizeof(syn)))
        << strerror(errno);
    EXPECT_EQ(write(uinput_fd_.get(), &release, sizeof(release)),
              static_cast<ssize_t>(sizeof(release)))
        << strerror(errno);
    EXPECT_EQ(write(uinput_fd_.get(), &syn, sizeof(syn)), static_cast<ssize_t>(sizeof(syn)))
        << strerror(errno);
  }

  EXPECT_EQ(ioctl(uinput_fd_.get(), UI_DEV_DESTROY), 0) << strerror(errno);
  uinput_fd_.reset();
  EXPECT_TRUE(test_helper::WaitForDevicesRemoved(ls_before));
}

void VerifyCreatedUinputPhysAndSingleNode(fbl::unique_fd* uinput_fd, const uinput_setup& usetup,
                                          const char* expected_phys) {
  auto ls_before = test_helper::ListDirectory("/dev/input").value_or(std::set<std::string>{});

  int res = ioctl(uinput_fd->get(), UI_DEV_CREATE);
  ASSERT_EQ(res, 0) << strerror(errno);

  auto diff = test_helper::WaitForDevice(ls_before);
  ASSERT_EQ(diff.size(), 1u);

  const std::string new_device_name = diff[0];
  EXPECT_EQ(new_device_name.substr(0, std::string("event").length()), "event");

  {
    auto new_device_fd = fbl::unique_fd(open(("/dev/input/" + new_device_name).c_str(), O_RDWR));
    ASSERT_TRUE(new_device_fd.is_valid()) << strerror(errno);

    char phys_buf[256]{};
    res = ioctl(new_device_fd.get(), EVIOCGPHYS(sizeof(phys_buf)), phys_buf);
    ASSERT_GT(res, 0) << strerror(errno);
    EXPECT_EQ(std::string(phys_buf), expected_phys);

    input_id got_input_id{0xffff, 0xffff, 0xffff, 0xffff};
    res = ioctl(new_device_fd.get(), EVIOCGID, &got_input_id);
    ASSERT_EQ(res, 0) << strerror(errno);
    EXPECT_EQ(got_input_id.bustype, usetup.id.bustype);
    EXPECT_EQ(got_input_id.vendor, usetup.id.vendor);
    EXPECT_EQ(got_input_id.product, usetup.id.product);
    EXPECT_EQ(got_input_id.version, usetup.id.version);
  }

  std::string sysfs_phys;
  // Linux exposes phys under device/phys, while Starnix nests eventN directly under inputN
  // (../phys).
  const std::string device_phys_path = "/sys/class/input/" + new_device_name + "/device/phys";
  const std::string parent_phys_path = "/sys/class/input/" + new_device_name + "/../phys";
  ASSERT_TRUE(files::ReadFileToString(device_phys_path, &sysfs_phys) ||
              files::ReadFileToString(parent_phys_path, &sysfs_phys))
      << "Failed to read sysfs phys from " << device_phys_path << " or " << parent_phys_path;
  EXPECT_EQ(sysfs_phys, std::string(expected_phys) + "\n");

  // Verify no duplicate /dev/input/eventX node was created.
  auto ls_after = test_helper::ListDirectory("/dev/input");
  ASSERT_TRUE(ls_after.is_ok());
  std::vector<std::string> after_diff;
  std::set_difference(ls_after->begin(), ls_after->end(), ls_before.begin(), ls_before.end(),
                      std::back_inserter(after_diff));
  EXPECT_EQ(after_diff.size(), 1u);

  res = ioctl(uinput_fd->get(), UI_DEV_DESTROY);
  ASSERT_EQ(res, 0);
  uinput_fd->reset();
  EXPECT_TRUE(test_helper::WaitForDevicesRemoved(ls_before));
}

TEST_F(UinputTest, UiSetPhysEviocgphysAndSingleNode) {
  const char kPhys[] = "virt-input/uinput0";
  int res = ioctl(uinput_fd_.get(), UI_SET_PHYS, kPhys);
  ASSERT_EQ(res, 0) << strerror(errno);

  res = ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_SYN);
  ASSERT_EQ(res, 0) << strerror(errno);
  res = ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_KEY);
  ASSERT_EQ(res, 0) << strerror(errno);

  uinput_setup usetup{.id = {.bustype = BUS_USB, .vendor = GOOGLE_VENDOR_ID, .product = 6}};
  strcpy(usetup.name, "PhysExampleDevice");
  res = ioctl(uinput_fd_.get(), UI_DEV_SETUP, &usetup);
  ASSERT_EQ(res, 0) << strerror(errno);

  ASSERT_NO_FATAL_FAILURE(VerifyCreatedUinputPhysAndSingleNode(&uinput_fd_, usetup, kPhys));
}

TEST_F(UinputTest, UiSetPhysTouchscreenEviocgphysAndSingleNode) {
  const char kPhys[] = "virt-touch/uinput0";
  int res = ioctl(uinput_fd_.get(), UI_SET_PHYS, kPhys);
  ASSERT_EQ(res, 0) << strerror(errno);

  res = ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_SYN);
  ASSERT_EQ(res, 0) << strerror(errno);
  res = ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_ABS);
  ASSERT_EQ(res, 0) << strerror(errno);

  uinput_abs_setup uabs_x{};
  uabs_x.code = ABS_MT_POSITION_X;
  uabs_x.absinfo.maximum = 1001;
  res = ioctl(uinput_fd_.get(), UI_ABS_SETUP, &uabs_x);
  ASSERT_EQ(res, 0) << strerror(errno);

  uinput_abs_setup uabs_y{};
  uabs_y.code = ABS_MT_POSITION_Y;
  uabs_y.absinfo.maximum = 1002;
  res = ioctl(uinput_fd_.get(), UI_ABS_SETUP, &uabs_y);
  ASSERT_EQ(res, 0) << strerror(errno);

  uinput_setup usetup{.id = {.bustype = BUS_VIRTUAL, .vendor = GOOGLE_VENDOR_ID, .product = 9}};
  strcpy(usetup.name, "PhysTouchscreenDevice");
  res = ioctl(uinput_fd_.get(), UI_DEV_SETUP, &usetup);
  ASSERT_EQ(res, 0) << strerror(errno);

  ASSERT_NO_FATAL_FAILURE(VerifyCreatedUinputPhysAndSingleNode(&uinput_fd_, usetup, kPhys));
}

// Verifies the end-to-end uinput `UI_DEV_SETUP`/`UI_DEV_CREATE`/`EVIOCGID` contract when
// `vendor = 0` and `product = 0` are explicitly specified.
TEST_F(UinputTest, VirtualKeyboardZeroVendorProductId) {
  const char kPhys[] = "virtualKeyboard:0";
  int res = ioctl(uinput_fd_.get(), UI_SET_PHYS, kPhys);
  ASSERT_EQ(res, 0) << strerror(errno);

  res = ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_SYN);
  ASSERT_EQ(res, 0) << strerror(errno);
  res = ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_KEY);
  ASSERT_EQ(res, 0) << strerror(errno);
  res = ioctl(uinput_fd_.get(), UI_SET_KEYBIT, KEY_BACK);
  ASSERT_EQ(res, 0) << strerror(errno);

  uinput_setup usetup{
      .id = {.bustype = BUS_VIRTUAL, .vendor = 0, .product = 0, .version = 1},
      .name = "VirtualZeroIdKeyboard",
  };
  res = ioctl(uinput_fd_.get(), UI_DEV_SETUP, &usetup);
  ASSERT_EQ(res, 0) << strerror(errno);

  ASSERT_NO_FATAL_FAILURE(VerifyCreatedUinputPhysAndSingleNode(&uinput_fd_, usetup, kPhys));
}

TEST_F(UinputTest, UiSetPhysNullReturnsEfault) {
  const char kPhys[] = "virt-input/initial";
  int res = ioctl(uinput_fd_.get(), UI_SET_PHYS, kPhys);
  ASSERT_EQ(res, 0) << strerror(errno);

  res = ioctl(uinput_fd_.get(), UI_SET_PHYS, nullptr);
  EXPECT_EQ(res, -1);
  EXPECT_EQ(errno, EFAULT);

  res = ioctl(uinput_fd_.get(), UI_SET_PHYS, reinterpret_cast<const char*>(0xdeadbeef));
  EXPECT_EQ(res, -1);
  EXPECT_EQ(errno, EFAULT);

  // Verify the failed ioctl calls preserved the previously set phys string.
  res = ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_SYN);
  ASSERT_EQ(res, 0) << strerror(errno);
  res = ioctl(uinput_fd_.get(), UI_SET_EVBIT, EV_KEY);
  ASSERT_EQ(res, 0) << strerror(errno);

  uinput_setup usetup{.id = {.bustype = BUS_VIRTUAL, .vendor = GOOGLE_VENDOR_ID, .product = 7}};
  strcpy(usetup.name, "PreservedPhysDevice");
  res = ioctl(uinput_fd_.get(), UI_DEV_SETUP, &usetup);
  ASSERT_EQ(res, 0) << strerror(errno);

  ASSERT_NO_FATAL_FAILURE(VerifyCreatedUinputPhysAndSingleNode(&uinput_fd_, usetup, kPhys));
}

TEST_F(UinputTest, UiSetPhysAfterCreateReturnsEinval) {
  uinput_setup usetup{.id = {.bustype = BUS_USB, .vendor = GOOGLE_VENDOR_ID, .product = 8}};
  strcpy(usetup.name, "AfterCreatePhysDevice");
  int res = ioctl(uinput_fd_.get(), UI_DEV_SETUP, &usetup);
  ASSERT_EQ(res, 0);

  auto ls_before = test_helper::ListDirectory("/dev/input").value_or(std::set<std::string>{});
  res = ioctl(uinput_fd_.get(), UI_DEV_CREATE);
  ASSERT_EQ(res, 0);

  auto diff = test_helper::WaitForDevice(ls_before);
  ASSERT_EQ(diff.size(), 1u);

  res = ioctl(uinput_fd_.get(), UI_SET_PHYS, "late-phys");
  EXPECT_EQ(res, -1);
  EXPECT_EQ(errno, EINVAL);

  res = ioctl(uinput_fd_.get(), UI_SET_PHYS, nullptr);
  EXPECT_EQ(res, -1);
  EXPECT_EQ(errno, EINVAL);

  res = ioctl(uinput_fd_.get(), UI_DEV_DESTROY);
  ASSERT_EQ(res, 0);
  uinput_fd_.reset();
  EXPECT_TRUE(test_helper::WaitForDevicesRemoved(ls_before));
}

// Monitors kernel `NETLINK_KOBJECT_UEVENT` messages for `SUBSYSTEM=input` `DEVNAME=input/event*`
// add/remove events using `poll()` without polling sleeps.
class UeventMonitor {
 public:
  static constexpr std::chrono::seconds kDefaultTimeout{30};

  static fit::result<int, UeventMonitor> Create() {
    fbl::unique_fd fd(socket(AF_NETLINK, SOCK_DGRAM | SOCK_CLOEXEC, NETLINK_KOBJECT_UEVENT));
    if (!fd.is_valid()) {
      return fit::error(errno);
    }

    constexpr int kBufferSize = 16 * 1024 * 1024;
    if (setsockopt(fd.get(), SOL_SOCKET, SO_RCVBUFFORCE, &kBufferSize, sizeof(kBufferSize)) != 0) {
      setsockopt(fd.get(), SOL_SOCKET, SO_RCVBUF, &kBufferSize, sizeof(kBufferSize));
    }

    sockaddr_nl address = {};
    address.nl_family = AF_NETLINK;
    address.nl_pid = 0;
    // Multicast group 1 delivers kernel uevents (excluding userspace udevd group 2).
    address.nl_groups = 1;
    if (bind(fd.get(), reinterpret_cast<sockaddr*>(&address), sizeof(address)) != 0) {
      return fit::error(errno);
    }

    return fit::ok(UeventMonitor(std::move(fd)));
  }

  UeventMonitor(UeventMonitor&&) noexcept = default;
  UeventMonitor& operator=(UeventMonitor&&) noexcept = default;
  UeventMonitor(const UeventMonitor&) = delete;
  UeventMonitor& operator=(const UeventMonitor&) = delete;

  size_t active_event_count() const { return active_event_devnames_.size(); }

  // Drains all currently queued uevents without blocking so the receive buffer does not overflow.
  fit::result<int> DrainNonBlocking() {
    while (true) {
      auto read_res = TryReadNext();
      if (read_res.is_error()) {
        return read_res.take_error();
      }
      if (read_res.value().status == ReadStatus::kEmpty) {
        return fit::ok();
      }
    }
  }

  // Waits via `poll()` for an `ACTION=add` uevent for `SUBSYSTEM=input` with
  // `DEVNAME=input/event*` whose `/dev/<devname>` reports `GOOGLE_VENDOR_ID` and
  // `expected_product` via `EVIOCGID`.
  std::optional<std::string> WaitForEventAdd(uint16_t expected_product,
                                             std::chrono::milliseconds timeout = kDefaultTimeout) {
    std::optional<std::string> matched_devname;
    WaitUntil(timeout, [&](const std::optional<InputEventUevent>& event) {
      if (!event.has_value() || event->action != "add") {
        return false;
      }
      fbl::unique_fd event_fd(open(("/dev/" + event->devname).c_str(), O_RDONLY | O_CLOEXEC));
      if (!event_fd.is_valid()) {
        return false;
      }
      input_id got_id = {};
      if (ioctl(event_fd.get(), EVIOCGID, &got_id) == 0 && got_id.vendor == GOOGLE_VENDOR_ID &&
          got_id.product == expected_product) {
        matched_devname = event->devname;
        return true;
      }
      return false;
    });
    return matched_devname;
  }

  // Waits via `poll()` until an `ACTION=remove` uevent arrives for `target_devname`.
  bool WaitForEventRemove(std::string_view target_devname,
                          std::chrono::milliseconds timeout = kDefaultTimeout) {
    return WaitUntil(timeout, [&](const std::optional<InputEventUevent>& event) {
      return event.has_value() && event->action == "remove" && event->devname == target_devname;
    });
  }

  // Waits via `poll()` until every `input/event*` device whose `add` uevent was observed by this
  // monitor has emitted its corresponding `remove` uevent.
  bool WaitForAllRemoved(std::chrono::milliseconds timeout = kDefaultTimeout) {
    return WaitUntil(timeout, [&](const std::optional<InputEventUevent>&) {
      return active_event_devnames_.empty();
    });
  }

 private:
  struct InputEventUevent {
    std::string action;
    std::string devname;
  };

  enum class ReadStatus : uint8_t {
    kDatagram,
    kEmpty,
  };

  struct ReadOutcome {
    ReadStatus status;
    std::optional<InputEventUevent> event;
  };

  explicit UeventMonitor(fbl::unique_fd fd) : fd_(std::move(fd)) {}

  template <typename Predicate>
  bool WaitUntil(std::chrono::milliseconds timeout, Predicate&& predicate) {
    if (predicate(std::nullopt)) {
      return true;
    }
    const auto deadline = std::chrono::steady_clock::now() + timeout;
    while (true) {
      while (true) {
        auto read_res = TryReadNext();
        if (read_res.is_error()) {
          ADD_FAILURE() << "recv() on uevent socket failed: " << strerror(read_res.error_value())
                        << " (" << read_res.error_value() << ")";
          return false;
        }
        if (read_res.value().status == ReadStatus::kEmpty) {
          break;
        }
        if (predicate(read_res.value().event)) {
          return true;
        }
      }
      if (!WaitReadableUntil(deadline)) {
        return false;
      }
    }
  }

  bool WaitReadableUntil(std::chrono::steady_clock::time_point deadline) const {
    while (true) {
      const auto now = std::chrono::steady_clock::now();
      if (now >= deadline) {
        return false;
      }
      const auto remaining_ms =
          std::chrono::duration_cast<std::chrono::milliseconds>(deadline - now).count();
      const int timeout_ms =
          static_cast<int>(std::clamp<int64_t>(remaining_ms, 1, std::numeric_limits<int>::max()));
      pollfd pfd = {.fd = fd_.get(), .events = POLLIN, .revents = 0};
      const int res = poll(&pfd, 1, timeout_ms);
      if (res < 0) {
        if (errno == EINTR) {
          continue;
        }
        ADD_FAILURE() << "poll() on uevent socket failed: " << strerror(errno);
        return false;
      }
      if (res == 0) {
        continue;
      }
      const auto revents = static_cast<uint16_t>(pfd.revents);
      if ((revents & static_cast<uint16_t>(POLLIN)) != 0) {
        return true;
      }
      if ((revents & static_cast<uint16_t>(POLLERR | POLLHUP | POLLNVAL)) != 0) {
        ADD_FAILURE() << "Unexpected poll revents on uevent socket: " << pfd.revents;
        return false;
      }
    }
  }

  // Reads one uevent datagram without blocking. Returns `ReadStatus::kEmpty` on
  // `EAGAIN`/`EWOULDBLOCK`, `fit::error(errno)` on any other `recv()` error, or
  // `ReadStatus::kDatagram` (with `event` populated when it matches `SUBSYSTEM=input` and
  // `DEVNAME=input/event*`).
  fit::result<int, ReadOutcome> TryReadNext() {
    char buffer[4096];
    const ssize_t bytes = HANDLE_EINTR(recv(fd_.get(), buffer, sizeof(buffer), MSG_DONTWAIT));
    if (bytes < 0) {
      if (errno == EAGAIN || errno == EWOULDBLOCK) {
        return fit::ok(ReadOutcome{.status = ReadStatus::kEmpty, .event = std::nullopt});
      }
      return fit::error(errno);
    }

    std::string_view payload(buffer, static_cast<size_t>(bytes));
    std::string_view action;
    std::string_view subsystem;
    std::string_view devname;
    size_t pos = 0;
    while (pos < payload.size()) {
      const size_t end = payload.find('\0', pos);
      const std::string_view field =
          payload.substr(pos, end == std::string_view::npos ? payload.size() - pos : end - pos);
      if (field.starts_with("ACTION=")) {
        action = field.substr(sizeof("ACTION=") - 1);
      } else if (field.starts_with("SUBSYSTEM=")) {
        subsystem = field.substr(sizeof("SUBSYSTEM=") - 1);
      } else if (field.starts_with("DEVNAME=")) {
        devname = field.substr(sizeof("DEVNAME=") - 1);
      }
      if (end == std::string_view::npos) {
        break;
      }
      pos = end + 1;
    }

    std::optional<InputEventUevent> event;
    if (subsystem == "input" && devname.starts_with("input/event") &&
        (action == "add" || action == "remove")) {
      if (action == "add") {
        active_event_devnames_.insert(std::string(devname));
      } else {
        active_event_devnames_.erase(std::string(devname));
      }
      event = InputEventUevent{
          .action = std::string(action),
          .devname = std::string(devname),
      };
    }
    return fit::ok(ReadOutcome{.status = ReadStatus::kDatagram, .event = std::move(event)});
  }

  fbl::unique_fd fd_;
  std::set<std::string> active_event_devnames_;
};

// RAII owner for a `/dev/uinput` virtual keyboard device. Calls `UI_DEV_DESTROY` and closes the FD
// on destruction so early assertion failures never leak input devices across tests.
class ScopedUinputKeyboard {
 public:
  ScopedUinputKeyboard() = default;
  ScopedUinputKeyboard(ScopedUinputKeyboard&&) noexcept = default;
  ScopedUinputKeyboard& operator=(ScopedUinputKeyboard&& other) noexcept {
    if (this != &other) {
      Destroy();
      fd_ = std::move(other.fd_);
    }
    return *this;
  }
  ScopedUinputKeyboard(const ScopedUinputKeyboard&) = delete;
  ScopedUinputKeyboard& operator=(const ScopedUinputKeyboard&) = delete;

  ~ScopedUinputKeyboard() { Destroy(); }

  static fit::result<int, ScopedUinputKeyboard> Create(std::string_view name, uint16_t product) {
    fbl::unique_fd fd(open("/dev/uinput", O_RDWR | O_CLOEXEC));
    if (!fd.is_valid()) {
      return fit::error(errno);
    }
    if (ioctl(fd.get(), UI_SET_EVBIT, EV_SYN) != 0) {
      return fit::error(errno);
    }
    if (ioctl(fd.get(), UI_SET_EVBIT, EV_KEY) != 0) {
      return fit::error(errno);
    }
    if (ioctl(fd.get(), UI_SET_KEYBIT, KEY_A) != 0) {
      return fit::error(errno);
    }

    uinput_setup usetup = {
        .id = {.bustype = BUS_VIRTUAL, .vendor = GOOGLE_VENDOR_ID, .product = product},
    };
    const size_t copy_len = std::min(name.size(), sizeof(usetup.name) - 1);
    if (copy_len > 0) {
      memcpy(usetup.name, name.data(), copy_len);
    }
    usetup.name[copy_len] = '\0';

    if (ioctl(fd.get(), UI_DEV_SETUP, &usetup) != 0) {
      return fit::error(errno);
    }
    if (ioctl(fd.get(), UI_DEV_CREATE) != 0) {
      return fit::error(errno);
    }

    return fit::ok(ScopedUinputKeyboard(std::move(fd)));
  }

  void Destroy() {
    if (fd_.is_valid()) {
      EXPECT_THAT(ioctl(fd_.get(), UI_DEV_DESTROY), SyscallSucceeds());
      fd_.reset();
    }
  }

 private:
  explicit ScopedUinputKeyboard(fbl::unique_fd fd) : fd_(std::move(fd)) {}

  fbl::unique_fd fd_;
};

// Counts pre-existing `/dev/input/event<N>` nodes in `baseline_devices` whose event index falls
// within `[0, relay_capacity)`.
size_t CountBaselineRelayEventDevices(const std::set<std::string>& baseline_devices,
                                      size_t relay_capacity) {
  constexpr std::string_view kEventPrefix = "event";
  size_t count = 0;
  for (const std::string& entry : baseline_devices) {
    const std::string_view name(entry);
    if (!name.starts_with(kEventPrefix)) {
      continue;
    }
    const std::string_view suffix = name.substr(kEventPrefix.size());
    size_t event_index = 0;
    const char* const begin = suffix.data();
    const char* const end = begin + suffix.size();
    const auto [ptr, ec] = std::from_chars(begin, end, event_index);
    if (ec == std::errc() && ptr == end && event_index < relay_capacity) {
      ++count;
    }
  }
  return count;
}

// Verifies that creating more than 64 concurrent `/dev/uinput` devices does not crash the kernel or
// input relay, and that destroying an existing device allows subsequent uinput device creation to
// recycle a minor number and expose a working `/dev/input/event*` node.
TEST_F(UinputTest, CreateMoreThan64ConcurrentDevices) {
  constexpr size_t kMinRelayCapacity = 64;
  constexpr int kAdditionalDevices = 65;
  constexpr uint16_t kAnchorProductId = 100;
  constexpr uint16_t kAdditionalProductIdBase = 101;
  constexpr uint16_t kProbeProductId = 200;

  const size_t baseline_relay_count =
      CountBaselineRelayEventDevices(baseline_devices_, kMinRelayCapacity);

  auto monitor_res = UeventMonitor::Create();
  ASSERT_THAT(monitor_res, SyscallResultIsOk());
  UeventMonitor monitor = std::move(monitor_res.value());

  ScopedUinputKeyboard anchor;
  std::vector<ScopedUinputKeyboard> additional_devices;
  additional_devices.reserve(kAdditionalDevices);
  ScopedUinputKeyboard probe;

  auto cleanup = fit::defer([&] {
    probe.Destroy();
    additional_devices.clear();
    anchor.Destroy();
    EXPECT_TRUE(monitor.WaitForAllRemoved())
        << "Timed out waiting for uinput device remove uevents during cleanup";
  });

  // 1. Create an anchor keyboard and observe its `add` uevent and sysfs class entry.
  auto anchor_res = ScopedUinputKeyboard::Create("uinput_exhaustion_anchor", kAnchorProductId);
  ASSERT_THAT(anchor_res, SyscallResultIsOk());
  anchor = std::move(anchor_res.value());

  auto anchor_devname = monitor.WaitForEventAdd(kAnchorProductId);
  ASSERT_TRUE(anchor_devname.has_value()) << "Timed out waiting for anchor add uevent";
  EXPECT_THAT(access(("/sys/class/" + *anchor_devname).c_str(), F_OK), SyscallSucceeds());

  // 2. Create 65 additional concurrent keyboards (total >64) while draining uevents so the netlink
  // socket receive buffer does not overflow. Kernels with a fixed minor pool may return ENOSPC
  // synchronously from `UI_DEV_CREATE` or reject excess devices asynchronously in the input relay.
  for (int i = 0; i < kAdditionalDevices; ++i) {
    char name[UINPUT_MAX_NAME_SIZE];
    std::snprintf(name, sizeof(name), "uinput_exhaustion_kbd_%d", i);
    auto dev_res =
        ScopedUinputKeyboard::Create(name, static_cast<uint16_t>(kAdditionalProductIdBase + i));
    if (dev_res.is_error()) {
      ASSERT_THAT(dev_res, SyscallResultIsErrno(ENOSPC)) << "device " << i;
      break;
    }
    additional_devices.push_back(std::move(dev_res.value()));
    ASSERT_THAT(monitor.DrainNonBlocking(), SyscallResultIsOk());
  }

  // 3. Destroy the anchor keyboard and wait for its `remove` uevent. This acts as a FIFO fence
  // proving the kernel and input relay survived all prior additions, kept at least 63 devices
  // active (including any pre-existing baseline relay-range devices), and freed the anchor's minor.
  anchor.Destroy();
  ASSERT_TRUE(monitor.WaitForEventRemove(*anchor_devname))
      << "Timed out waiting for remove uevent for " << *anchor_devname;
  EXPECT_GE(baseline_relay_count + monitor.active_event_count(), kMinRelayCapacity - 1);
  EXPECT_THAT(access(("/sys/class/" + *anchor_devname).c_str(), F_OK),
              SyscallFailsWithErrno(ENOENT));

  // 4. Create a post-saturation probe keyboard and verify it recycles a freed minor and exposes a
  // working `/dev/input/event*` and `/sys/class/input/event*` node.
  auto probe_res = ScopedUinputKeyboard::Create("uinput_exhaustion_probe", kProbeProductId);
  ASSERT_THAT(probe_res, SyscallResultIsOk());
  probe = std::move(probe_res.value());

  auto probe_devname = monitor.WaitForEventAdd(kProbeProductId);
  ASSERT_TRUE(probe_devname.has_value()) << "Timed out waiting for probe add uevent";
  EXPECT_GE(baseline_relay_count + monitor.active_event_count(), kMinRelayCapacity);
  EXPECT_THAT(access(("/sys/class/" + *probe_devname).c_str(), F_OK), SyscallSucceeds());
}

}  // namespace
