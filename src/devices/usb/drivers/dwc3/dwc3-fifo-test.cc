// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/dwc3/dwc3-fifo.h"

#include <lib/driver/fake-bti/cpp/fake-bti.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>

#include <gtest/gtest.h>

namespace dwc3 {

template <typename T>
class FifoTest : public testing::TestWithParam<DmaCacheMode> {
 public:
  void SetUp() override {
    zx::result bti = fake_bti::CreateFakeBti();
    ASSERT_TRUE(bti.is_ok());
    bti_ = std::move(*bti);

    ASSERT_TRUE(fifo_.Init(bti_, GetParam()).is_ok());
  }

  void TearDown() override {
    fifo_.Release();
    bti_.reset();
  }

 protected:
  class TFifo : public Fifo<T> {
   public:
    using Fifo<T>::buffer_;
    using Fifo<T>::first_;
    using Fifo<T>::read_;
    using Fifo<T>::write_;
  };

  zx::bti bti_;
  TFifo fifo_;
};

using FifoTestU32 = FifoTest<uint32_t>;
INSTANTIATE_TEST_SUITE_P(FifoTestU32Cases, FifoTestU32,
                         testing::Values(DmaCacheMode::kUncached, DmaCacheMode::kCachedNonCoherent,
                                         DmaCacheMode::kCachedCoherent));

TEST_P(FifoTestU32, ReadZeroCount) {
  std::vector<uint32_t> values = fifo_.Read(fifo_.read_, 0);
  EXPECT_TRUE(values.empty());
}

TEST_P(FifoTestU32, ReadExceedingTotalSlotsReturnsEmpty) {
  fdf_testing::ScopedGlobalLogger logger{FUCHSIA_LOG_FATAL};
  std::vector<uint32_t> values = fifo_.Read(fifo_.read_, fifo_.TotalSlots() + 1);
  EXPECT_TRUE(values.empty());

  fifo_.Release();
  std::vector<uint32_t> released_values = fifo_.Read(fifo_.read_, 1);
  EXPECT_TRUE(released_values.empty());
}

TEST_P(FifoTestU32, WriteAndRead) {
  *fifo_.write_ = 0xdeadbeef;
  fifo_.Write(fifo_.write_);
  fifo_.Advance(fifo_.write_);

  std::vector<uint32_t> values = fifo_.Read(fifo_.read_, 1);
  ASSERT_EQ(values.size(), 1u);
  EXPECT_EQ(values[0], 0xdeadbeefu);
  fifo_.Advance(fifo_.read_);

  ASSERT_EQ(fifo_.write_, fifo_.read_);
}

TEST_P(FifoTestU32, Wrap) {
  const size_t size = kBufferSize / sizeof(uint32_t);
  for (size_t i = 0; i < size; i++) {
    fifo_.Advance(fifo_.write_);
  }
  ASSERT_EQ(fifo_.write_, fifo_.first_);
}

TEST_P(FifoTestU32, MultiElementWriteAndRead) {
  constexpr size_t kCount = 5;
  fifo_.Write(fifo_.write_, kCount);
  fifo_.Advance(fifo_.write_, kCount);

  std::vector<uint32_t> values = fifo_.Read(fifo_.read_, kCount);
  ASSERT_EQ(values.size(), kCount);
  fifo_.Advance(fifo_.read_, kCount);

  ASSERT_EQ(fifo_.write_, fifo_.read_);
}

TEST_P(FifoTestU32, WrappingWriteAndRead) {
  const size_t size = kBufferSize / sizeof(uint32_t);
  // Advance to near the end of the buffer.
  fifo_.Advance(fifo_.write_, size - 2);
  fifo_.read_ = fifo_.write_;

  constexpr size_t kCount = 4;
  for (size_t i = 0; i < kCount; ++i) {
    uint32_t* slot = fifo_.Advance(fifo_.write_);
    *slot = static_cast<uint32_t>(0x100 + i);
  }
  fifo_.Write(fifo_.read_, kCount);

  std::vector<uint32_t> values = fifo_.Read(fifo_.read_, kCount);
  ASSERT_EQ(values.size(), kCount);
  for (size_t i = 0; i < kCount; ++i) {
    EXPECT_EQ(values[i], static_cast<uint32_t>(0x100 + i));
  }
  fifo_.Advance(fifo_.read_, kCount);

  ASSERT_EQ(fifo_.write_, fifo_.read_);
}

TEST_P(FifoTestU32, ReInitTest) {
  fifo_.Write(fifo_.write_);
  fifo_.Advance(fifo_.write_);
  ASSERT_NE(fifo_.write_, fifo_.first_);

  fifo_.Release();
  ASSERT_TRUE(fifo_.Init(bti_, GetParam()).is_ok());

  ASSERT_EQ(fifo_.write_, fifo_.first_);
  ASSERT_EQ(fifo_.read_, fifo_.first_);
}

TEST_P(FifoTestU32, ReInitSameCacheOptionReusesBuffer) {
  const dma_buffer::ContiguousBuffer* prev_buffer = fifo_.buffer_.get();
  ASSERT_NE(prev_buffer, nullptr);

  fifo_.Write(fifo_.write_);
  fifo_.Advance(fifo_.write_);
  ASSERT_NE(fifo_.write_, fifo_.first_);

  ASSERT_TRUE(fifo_.Init(bti_, GetParam()).is_ok());

  EXPECT_EQ(fifo_.buffer_.get(), prev_buffer);
  ASSERT_EQ(fifo_.write_, fifo_.first_);
  ASSERT_EQ(fifo_.read_, fifo_.first_);
}

TEST_P(FifoTestU32, ReInitDifferentCacheOption) {
  fifo_.Write(fifo_.write_);
  fifo_.Advance(fifo_.write_);
  ASSERT_NE(fifo_.write_, fifo_.first_);

  const DmaCacheMode new_mode = (GetParam() == DmaCacheMode::kUncached)
                                    ? DmaCacheMode::kCachedCoherent
                                    : DmaCacheMode::kUncached;
  ASSERT_TRUE(fifo_.Init(bti_, new_mode).is_ok());

  const dma_buffer::CacheOptions expected_cache_options = (new_mode == DmaCacheMode::kUncached)
                                                              ? dma_buffer::CacheOptions::kDisabled
                                                              : dma_buffer::CacheOptions::kEnabled;
  ASSERT_NE(fifo_.buffer_, nullptr);
  ASSERT_EQ(fifo_.buffer_->cache_options(), expected_cache_options);
  EXPECT_EQ(fifo_.cache_mode(), new_mode);
  ASSERT_EQ(fifo_.write_, fifo_.first_);
  ASSERT_EQ(fifo_.read_, fifo_.first_);
}

TEST_P(FifoTestU32, ReInitCachedModeToggleReusesBuffer) {
  if (GetParam() == DmaCacheMode::kUncached) {
    GTEST_SKIP() << "Cached mode toggle only applies to cached FIFO modes.";
  }
  const dma_buffer::ContiguousBuffer* prev_buffer = fifo_.buffer_.get();
  ASSERT_NE(prev_buffer, nullptr);

  const DmaCacheMode toggled_mode = (GetParam() == DmaCacheMode::kCachedNonCoherent)
                                        ? DmaCacheMode::kCachedCoherent
                                        : DmaCacheMode::kCachedNonCoherent;
  ASSERT_TRUE(fifo_.Init(bti_, toggled_mode).is_ok());

  EXPECT_EQ(fifo_.buffer_.get(), prev_buffer);
  EXPECT_EQ(fifo_.buffer_->cache_options(), dma_buffer::CacheOptions::kEnabled);
  EXPECT_EQ(fifo_.cache_mode(), toggled_mode);
  EXPECT_EQ(fifo_.write_, fifo_.first_);
  EXPECT_EQ(fifo_.read_, fifo_.first_);
}

using FifoTestU8 = FifoTest<uint8_t>;
INSTANTIATE_TEST_SUITE_P(FifoTestU8Cases, FifoTestU8,
                         testing::Values(DmaCacheMode::kUncached, DmaCacheMode::kCachedNonCoherent,
                                         DmaCacheMode::kCachedCoherent));

TEST_P(FifoTestU8, WriteAndRead) {
  fifo_.Write(fifo_.write_);
  fifo_.Advance(fifo_.write_);

  std::vector<uint8_t> values = fifo_.Read(fifo_.read_, 1);
  ASSERT_EQ(values.size(), 1u);
  fifo_.Advance(fifo_.read_);

  ASSERT_EQ(fifo_.write_, fifo_.read_);
}

}  // namespace dwc3
