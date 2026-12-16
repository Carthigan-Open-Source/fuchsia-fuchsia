// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <dirent.h>
#include <fcntl.h>
#include <ftw.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

#include <algorithm>
#include <cerrno>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <iterator>
#include <set>
#include <string>
#include <vector>

#include <gtest/gtest.h>
#include <linux/input.h>
#include <linux/uinput.h>

#include "src/lib/files/file.h"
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

}  // namespace
