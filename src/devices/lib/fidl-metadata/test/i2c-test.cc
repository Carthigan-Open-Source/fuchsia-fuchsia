// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/lib/fidl-metadata/i2c.h"

#include <fidl/fuchsia.hardware.i2c.businfo/cpp/wire.h>

#include <zxtest/zxtest.h>

static void check_encodes(const uint32_t bus_id,
                          const cpp20::span<const fidl_metadata::i2c::Channel> i2c_channels) {
  // Encode.
  auto result = fidl_metadata::i2c::I2CChannelsToFidl(bus_id, i2c_channels);
  ASSERT_OK(result.status_value());
  std::vector<uint8_t>& data = result.value();

  // Decode.
  fit::result decoded =
      fidl::InplaceUnpersist<fuchsia_hardware_i2c_businfo::wire::I2CBusMetadata>(cpp20::span(data));
  ASSERT_TRUE(decoded.is_ok(), "%s", decoded.error_value().FormatDescription().c_str());

  auto metadata = *decoded.value();

  // Check everything looks sensible.
  ASSERT_TRUE(metadata.has_bus_id());
  EXPECT_EQ(metadata.bus_id(), bus_id);
  ASSERT_TRUE(metadata.has_channels());
  auto channels = metadata.channels();
  ASSERT_EQ(channels.size(), i2c_channels.size());

  for (size_t i = 0; i < i2c_channels.size(); i++) {
    ASSERT_TRUE(channels[i].has_address());
    ASSERT_EQ(channels[i].address(), i2c_channels[i].address);
    ASSERT_TRUE(channels[i].has_name());
    ASSERT_EQ(channels[i].name().get(), i2c_channels[i].name);
  }
}

TEST(I2cMetadataTest, TestEncodeOneChannel) {
  static constexpr fidl_metadata::i2c::Channel kI2cChannels[] = {{
      .address = 0x01,
      .name = "test",
  }};

  ASSERT_NO_FATAL_FAILURE(check_encodes(4, kI2cChannels));
}

TEST(I2cMetadataTest, TestEncodeManyChannels) {
  static constexpr fidl_metadata::i2c::Channel kI2cChannels[] = {
      {
          .address = 0x49,
          .name = "chan0",
      },
      {
          .address = 0x47,
          .name = "chan1",
      },
      {
          .address = 0xaa,
          .name = "chan2",
      },
  };

  ASSERT_NO_FATAL_FAILURE(check_encodes(92, kI2cChannels));
}

TEST(I2cMetadataTest, TestEncodeNoChannels) {
  ASSERT_NO_FATAL_FAILURE(check_encodes(1, cpp20::span<const fidl_metadata::i2c::Channel>()));
}
