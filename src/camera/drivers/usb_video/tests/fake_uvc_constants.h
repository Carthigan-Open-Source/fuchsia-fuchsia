// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_CAMERA_DRIVERS_USB_VIDEO_TESTS_FAKE_UVC_CONSTANTS_H_
#define SRC_CAMERA_DRIVERS_USB_VIDEO_TESTS_FAKE_UVC_CONSTANTS_H_

#include <cstddef>
#include <cstdint>

namespace camera::usb_video::test {

inline constexpr uint16_t kWidth = 640;
inline constexpr uint16_t kHeight = 480;
inline constexpr uint32_t kFrameInterval = 333333;
inline constexpr uint32_t kMaxVideoFrameSize = static_cast<uint32_t>(kWidth) * kHeight;

// Payload bytes per simulated UVC frame packet (128-byte packet minus the
// 12-byte uncompressed UVC payload header).
inline constexpr size_t kPixelPayloadBytes = 116;

}  // namespace camera::usb_video::test

#endif  // SRC_CAMERA_DRIVERS_USB_VIDEO_TESTS_FAKE_UVC_CONSTANTS_H_
