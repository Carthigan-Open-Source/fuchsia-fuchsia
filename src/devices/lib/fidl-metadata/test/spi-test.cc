// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/lib/fidl-metadata/spi.h"

#include <fidl/fuchsia.hardware.spi.businfo/cpp/wire.h>

#include <zxtest/zxtest.h>

static void check_encodes(uint32_t bus_id,
                          cpp20::span<const fidl_metadata::spi::Channel> spi_channels) {
  // Encode.
  auto result = fidl_metadata::spi::SpiChannelsToFidl(bus_id, spi_channels);
  ASSERT_OK(result.status_value());
  std::vector<uint8_t>& data = result.value();

  // Decode.
  auto decoded =
      fidl::InplaceUnpersist<fuchsia_hardware_spi_businfo::wire::SpiBusMetadata>(cpp20::span(data));
  ASSERT_TRUE(decoded.is_ok(), "%s", decoded.error_value().FormatDescription().c_str());

  auto& metadata = *decoded.value();

  // Check everything looks sensible.
  ASSERT_TRUE(metadata.has_bus_id());
  ASSERT_EQ(metadata.bus_id(), bus_id);

  ASSERT_TRUE(metadata.has_channels());
  auto channels = metadata.channels();
  ASSERT_EQ(channels.size(), spi_channels.size());

  for (size_t i = 0; i < spi_channels.size(); i++) {
    ASSERT_TRUE(channels[i].has_cs());
    ASSERT_EQ(channels[i].cs(), spi_channels[i].cs);
    if (spi_channels[i].global_id.has_value()) {
      ASSERT_TRUE(channels[i].has_global_id());
      ASSERT_EQ(channels[i].global_id(), *spi_channels[i].global_id);
    } else {
      ASSERT_FALSE(channels[i].has_global_id());
    }
  }
}

TEST(SpiMetadataTest, TestEncodeOneChannel) {
  static constexpr fidl_metadata::spi::Channel kSpiChannels[] = {{
      .cs = 0,
      .global_id = 7,
  }};

  ASSERT_NO_FATAL_FAILURE(check_encodes(4, kSpiChannels));
}

TEST(SpiMetadataTest, TestEncodeManyChannels) {
  static constexpr fidl_metadata::spi::Channel kSpiChannels[] = {
      {
          .cs = 4,
          .global_id = 10,
      },
      {
          .cs = 2,
          .global_id = 8,
      },
      {
          .cs = 1,
      },
  };

  ASSERT_NO_FATAL_FAILURE(check_encodes(92, kSpiChannels));
}

TEST(SpiMetadataTest, TestEncodeNoChannels) {
  ASSERT_NO_FATAL_FAILURE(check_encodes(0, cpp20::span<const fidl_metadata::spi::Channel>()));
}
