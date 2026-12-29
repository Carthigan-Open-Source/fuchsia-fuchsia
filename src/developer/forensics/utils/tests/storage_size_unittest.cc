// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/utils/storage_size.h"

#include <cstdint>
#include <limits>

#include <gtest/gtest.h>

namespace forensics {
namespace {

TEST(StorageSizeTest, DivideByStorageSize) {
  constexpr uint64_t kMax = std::numeric_limits<uint64_t>::max();

  EXPECT_EQ(StorageSize::Bytes(10) / StorageSize::Bytes(2), 5u);
  EXPECT_EQ(StorageSize::Bytes(10) / StorageSize::Bytes(3), 3u);
  EXPECT_EQ(StorageSize::Bytes(2) / StorageSize::Bytes(5), 0u);
  EXPECT_EQ(StorageSize::Bytes(0) / StorageSize::Bytes(5), 0u);
  EXPECT_EQ(StorageSize::Kilobytes(2) / StorageSize::Bytes(512), 4u);
  EXPECT_EQ(StorageSize::Bytes(kMax) / StorageSize::Bytes(1), kMax);
  EXPECT_EQ(StorageSize::Bytes(kMax) / StorageSize::Bytes(kMax), 1u);
}

TEST(StorageSizeTest, DivideByScalar) {
  constexpr uint64_t kMax = std::numeric_limits<uint64_t>::max();

  EXPECT_EQ(StorageSize::Bytes(10) / 2, StorageSize::Bytes(5));
  EXPECT_EQ(StorageSize::Bytes(10) / 3, StorageSize::Bytes(3));
  EXPECT_EQ(StorageSize::Bytes(2) / 5, StorageSize::Bytes(0));
  EXPECT_EQ(StorageSize::Bytes(0) / 5, StorageSize::Bytes(0));
  EXPECT_EQ(StorageSize::Kilobytes(2) / 4, StorageSize::Bytes(512));
  EXPECT_EQ(StorageSize::Bytes(kMax) / 1, StorageSize::Bytes(kMax));
  EXPECT_EQ(StorageSize::Bytes(kMax) / kMax, StorageSize::Bytes(1));
}

TEST(StorageSizeTest, DivideAssignByScalar) {
  constexpr uint64_t kMax = std::numeric_limits<uint64_t>::max();

  StorageSize size = StorageSize::Bytes(10);
  EXPECT_EQ(&(size /= 2), &size);
  EXPECT_EQ(size, StorageSize::Bytes(5));

  size /= 2;
  EXPECT_EQ(size, StorageSize::Bytes(2));

  size /= 5;
  EXPECT_EQ(size, StorageSize::Bytes(0));

  StorageSize max_size = StorageSize::Bytes(kMax);
  max_size /= 1;
  EXPECT_EQ(max_size, StorageSize::Bytes(kMax));

  max_size /= kMax;
  EXPECT_EQ(max_size, StorageSize::Bytes(1));
}

// Verify that the FX_CHECK division-by-zero guards do not break constexpr evaluation.
TEST(StorageSizeTest, DivideIsConstexpr) {
  static_assert(StorageSize::Bytes(10) / StorageSize::Bytes(2) == 5u);
  static_assert(StorageSize::Bytes(10) / 2 == StorageSize::Bytes(5));

  constexpr StorageSize kDivideAssignResult = [] {
    StorageSize size = StorageSize::Bytes(10);
    size /= 2;
    return size;
  }();
  static_assert(kDivideAssignResult == StorageSize::Bytes(5));
}

TEST(StorageSizeDeathTest, DivideByZeroStorageSize) {
  EXPECT_DEATH(
      { static_cast<void>(StorageSize::Bytes(10) / StorageSize::Bytes(0)); },
      "other\\.bytes_ != 0");
  EXPECT_DEATH(
      { static_cast<void>(StorageSize::Bytes(0) / StorageSize::Bytes(0)); }, "other\\.bytes_ != 0");
}

TEST(StorageSizeDeathTest, DivideByZeroScalar) {
  EXPECT_DEATH({ static_cast<void>(StorageSize::Bytes(10) / 0); }, "scalar != 0");
  EXPECT_DEATH({ static_cast<void>(StorageSize::Bytes(0) / 0); }, "scalar != 0");
}

TEST(StorageSizeDeathTest, DivideAssignByZeroScalar) {
  StorageSize size = StorageSize::Bytes(10);
  EXPECT_DEATH({ size /= 0; }, "scalar != 0");

  StorageSize zero = StorageSize::Bytes(0);
  EXPECT_DEATH({ zero /= 0; }, "scalar != 0");
}

}  // namespace
}  // namespace forensics
