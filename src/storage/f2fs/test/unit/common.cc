// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/storage/f2fs/common.h"

#include <cstring>
#include <limits>

#include <gtest/gtest.h>

namespace f2fs {
namespace {

TEST(BlockBufferTest, Bytes) {
  BlockBuffer block;
  ASSERT_EQ(block.bytes().data(), block.get());
  ASSERT_EQ(block.bytes().size(), kBlockSize);

  // It gives the bytes that the block has.
  zx::result bytes = block.bytes(kBlockSize - sizeof(uint32_t), sizeof(uint32_t));
  ASSERT_TRUE(bytes.is_ok());
  ASSERT_EQ(bytes->data(), block.get() + kBlockSize - sizeof(uint32_t));
  ASSERT_EQ(bytes->size(), sizeof(uint32_t));
  ASSERT_TRUE(block.bytes(kBlockSize, 0).is_ok());

  // It gives no bytes over the end of the block.
  ASSERT_EQ(block.bytes(kBlockSize - sizeof(uint32_t) + 1, sizeof(uint32_t)).status_value(),
            ZX_ERR_OUT_OF_RANGE);
  ASSERT_EQ(block.bytes(kBlockSize + 1, 0).status_value(), ZX_ERR_OUT_OF_RANGE);
  ASSERT_EQ(block.bytes(1, std::numeric_limits<size_t>::max()).status_value(), ZX_ERR_OUT_OF_RANGE);
}

TEST(BlockBufferTest, SetCheckpointCrc) {
  BlockBuffer<Checkpoint> checkpoint;
  checkpoint->checkpoint_ver = 1;
  checkpoint->checksum_offset = kChecksumOffset;
  ASSERT_EQ(SetCheckpointCrc(checkpoint), ZX_OK);

  Le32 crc;
  std::memcpy(&crc, checkpoint.bytes().subspan<kChecksumOffset, sizeof(crc)>().data(), sizeof(crc));
  ASSERT_EQ(crc, F2fsCrc32(checkpoint.get(), kChecksumOffset));

  // The block does not have the bytes for the CRC at the offset.
  checkpoint->checksum_offset = kChecksumOffset + 1;
  ASSERT_EQ(SetCheckpointCrc(checkpoint), ZX_ERR_OUT_OF_RANGE);
}

}  // namespace
}  // namespace f2fs
