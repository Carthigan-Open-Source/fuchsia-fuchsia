// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/misc/drivers/virtio-rng/rng.h"

#include <lib/driver/fake-bti/cpp/fake-bti.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/virtio/backends/fake.h>
#include <lib/zx/event.h>
#include <lib/zx/vmo.h>

#include <array>
#include <atomic>
#include <cstdint>
#include <memory>
#include <mutex>
#include <thread>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/lib/testing/predicates/status.h"

namespace virtio {

namespace {

constexpr zx_signals_t kKickSignal = ZX_USER_SIGNAL_0;

class FakeRngBackend : public FakeBackend {
 public:
  FakeRngBackend(uint16_t ring_index, uint16_t ring_size, zx::unowned_bti fake_bti,
                 std::atomic<uint32_t>* reset_count)
      : FakeBackend({{ring_index, ring_size}}),
        ring_index_(ring_index),
        fake_bti_(fake_bti),
        reset_count_(reset_count) {
    ZX_ASSERT(zx::event::create(0, &kick_event_) == ZX_OK);
  }

  uint64_t ReadFeatures() override { return VIRTIO_F_VERSION_1; }

  void DeviceReset() override {
    FakeBackend::DeviceReset();
    reset_count_->fetch_add(1, std::memory_order_relaxed);
  }

  zx_status_t SetRing(uint16_t index, uint16_t count, zx_paddr_t pa_desc, zx_paddr_t pa_avail,
                      zx_paddr_t pa_used) override {
    FakeBackend::SetRing(index, count, pa_desc, pa_avail, pa_used);
    if (index == ring_index_) {
      zx::result vmos = fake_bti::GetPinnedVmo(fake_bti_->borrow());
      ZX_ASSERT(vmos.is_ok() && !vmos->empty());
      ring_vmo_ = std::move(vmos->back().vmo);
      ring_vmo_offset_ = vmos->back().offset;
      desc_offset_ = pa_desc - FAKE_BTI_PHYS_ADDR;
      used_offset_ = pa_used - FAKE_BTI_PHYS_ADDR;
    }
    return ZX_OK;
  }

  void RingKick(uint16_t ring_index) override {
    FakeBackend::RingKick(ring_index);
    if (const uint32_t len = auto_complete_len_.load(std::memory_order_acquire); len != 0) {
      ZX_ASSERT(PushUsed(0, len) == ZX_OK);
    }
    ZX_ASSERT(kick_event_.signal(0, kKickSignal) == ZX_OK);
  }

  zx_status_t WaitForKick() {
    if (zx_status_t status = kick_event_.wait_one(kKickSignal, zx::time::infinite(), nullptr);
        status != ZX_OK) {
      return status;
    }
    return kick_event_.signal(kKickSignal, 0);
  }

  void SetAutoCompleteLen(uint32_t len) {
    auto_complete_len_.store(len, std::memory_order_release);
  }

  zx_status_t MutateDesc(uint16_t desc_id, uint64_t addr, uint32_t len) {
    vring_desc desc{};
    const uint64_t offset = ring_vmo_offset_ + desc_offset_ + desc_id * sizeof(vring_desc);
    if (zx_status_t status = ring_vmo_.read(&desc, offset, sizeof(desc)); status != ZX_OK) {
      return status;
    }
    desc.addr = addr;
    desc.len = len;
    return ring_vmo_.write(&desc, offset, sizeof(desc));
  }

  zx_status_t PushUsed(uint32_t id, uint32_t len) {
    const vring_used_elem elem = {.id = id, .len = len};
    const uint64_t elem_offset = ring_vmo_offset_ + used_offset_ + sizeof(vring_used);
    if (zx_status_t status = ring_vmo_.write(&elem, elem_offset, sizeof(elem)); status != ZX_OK) {
      return status;
    }

    ++used_idx_;
    const uint64_t idx_offset = ring_vmo_offset_ + used_offset_ + offsetof(vring_used, idx);
    return ring_vmo_.write(&used_idx_, idx_offset, sizeof(used_idx_));
  }

  zx_status_t WriteEntropyBuffer(const void* data, size_t len) {
    zx::result vmos = fake_bti::GetPinnedVmo(fake_bti_->borrow());
    if (vmos.is_error()) {
      return vmos.error_value();
    }
    if (vmos->size() < 2) {
      return ZX_ERR_BAD_STATE;
    }
    return vmos->back().vmo.write(data, vmos->back().offset, len);
  }

 private:
  uint16_t ring_index_;
  zx::unowned_bti fake_bti_;
  std::atomic<uint32_t>* reset_count_;
  zx::event kick_event_;
  zx::vmo ring_vmo_;
  uint64_t ring_vmo_offset_ = 0;
  size_t desc_offset_ = 0;
  size_t used_offset_ = 0;
  uint16_t used_idx_ = 0;
  std::atomic<uint32_t> auto_complete_len_{0};
};

}  // namespace

class RngTest : public ::testing::Test {
 protected:
  static constexpr uint16_t kRingIndex = RngDevice::kRingIndex;
  static constexpr uint16_t kRingSize = RngDevice::kRingSize;
  static constexpr size_t kBufferSize = RngDevice::kBufferSize;

  void SetUp() override {
    logger_ = std::make_unique<fdf_testing::ScopedGlobalLogger>();
    zx::result bti = fake_bti::CreateFakeBti();
    ASSERT_OK(bti);
    auto backend =
        std::make_unique<FakeRngBackend>(kRingIndex, kRingSize, bti->borrow(), &reset_count_);
    backend_ = backend.get();
    device_ = std::make_unique<RngDevice>(std::move(*bti), std::move(backend),
                                          [this](const void* buf, size_t len) {
                                            std::scoped_lock lock(entropy_lock_);
                                            const auto* bytes = static_cast<const uint8_t*>(buf);
                                            delivered_entropy_.emplace_back(bytes, bytes + len);
                                            return ZX_OK;
                                          });
  }

  void TearDown() override {
    if (device_) {
      device_->Release();
    }
  }

  zx_status_t Request() { return device_->Request(); }

  std::vector<std::vector<uint8_t>> TakeDeliveredEntropy() {
    std::scoped_lock lock(entropy_lock_);
    return std::exchange(delivered_entropy_, {});
  }

  std::vector<size_t> TakeDeliveredLengths() {
    std::vector<std::vector<uint8_t>> chunks = TakeDeliveredEntropy();
    std::vector<size_t> lengths;
    lengths.reserve(chunks.size());
    for (const auto& chunk : chunks) {
      lengths.push_back(chunk.size());
    }
    return lengths;
  }

  std::unique_ptr<fdf_testing::ScopedGlobalLogger> logger_;
  std::atomic<uint32_t> reset_count_{0};
  std::mutex entropy_lock_;
  std::vector<std::vector<uint8_t>> delivered_entropy_;
  FakeRngBackend* backend_ = nullptr;
  // Declared after entropy_lock_ and delivered_entropy_ so ~RngDevice() joins threads before
  // callback-captured state is destroyed.
  std::unique_ptr<RngDevice> device_;
};

TEST_F(RngTest, ConcurrentRequestAndIrq) {
  ASSERT_OK(device_->Init());

  // Wait for the seed thread's initial request so descriptor 0 is deterministically in flight.
  ASSERT_OK(backend_->WaitForKick());
  backend_->SetAutoCompleteLen(static_cast<uint32_t>(kBufferSize));
  ASSERT_OK(backend_->PushUsed(0, static_cast<uint32_t>(kBufferSize)));

  constexpr uint32_t kRequestIterations = 200;
  std::atomic<bool> done{false};
  std::thread irq_thread([&] {
    while (!done.load(std::memory_order_acquire)) {
      device_->IrqRingUpdate();
    }
  });

  uint32_t completed_requests = 0;
  while (completed_requests < kRequestIterations) {
    zx_status_t status = Request();
    if (status == ZX_OK) {
      ++completed_requests;
    } else {
      EXPECT_STATUS(status, ZX_ERR_NO_RESOURCES);
      std::this_thread::yield();
    }
  }

  done.store(true, std::memory_order_release);
  irq_thread.join();

  // Drain the final auto-completed request and verify descriptor 0 can be allocated again.
  backend_->SetAutoCompleteLen(0);
  device_->IrqRingUpdate();
  EXPECT_EQ(TakeDeliveredLengths().size(), kRequestIterations + 1u);
  EXPECT_OK(Request());
}

TEST_F(RngTest, DuplicateCompletion) {
  ASSERT_OK(device_->Init());
  ASSERT_OK(backend_->WaitForKick());

  ASSERT_OK(backend_->PushUsed(0, static_cast<uint32_t>(kBufferSize)));
  device_->IrqRingUpdate();
  EXPECT_EQ(TakeDeliveredLengths(), std::vector<size_t>{kBufferSize});

  // Duplicate/spurious completion on already-free descriptor 0 delivers nothing.
  ASSERT_OK(backend_->PushUsed(0, static_cast<uint32_t>(kBufferSize)));
  device_->IrqRingUpdate();
  EXPECT_TRUE(TakeDeliveredLengths().empty());
}

TEST_F(RngTest, ZeroLengthCompletion) {
  ASSERT_OK(device_->Init());
  ASSERT_OK(backend_->WaitForKick());

  // Zero-length completion frees descriptor 0 without delivering entropy.
  ASSERT_OK(backend_->PushUsed(0, 0));
  device_->IrqRingUpdate();
  EXPECT_TRUE(TakeDeliveredLengths().empty());
  EXPECT_OK(Request());
}

TEST_F(RngTest, OversizedLengthClamped) {
  ASSERT_OK(device_->Init());
  ASSERT_OK(backend_->WaitForKick());

  // Oversized used_elem->len is clamped to kBufferSize and frees descriptor 0.
  ASSERT_OK(backend_->PushUsed(0, static_cast<uint32_t>(kBufferSize) + 128u));
  device_->IrqRingUpdate();
  EXPECT_EQ(TakeDeliveredLengths(), std::vector<size_t>{kBufferSize});
  EXPECT_OK(Request());
}

TEST_F(RngTest, TamperedDescriptor) {
  ASSERT_OK(device_->Init());
  ASSERT_OK(backend_->WaitForKick());

  constexpr std::array<uint8_t, 16> kExpectedEntropy = {
      0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87,
      0x98, 0xa9, 0xba, 0xcb, 0xdc, 0xed, 0xfe, 0x0f,
  };
  ASSERT_OK(backend_->WriteEntropyBuffer(kExpectedEntropy.data(), kExpectedEntropy.size()));

  // Tampering with DMA descriptor addr/len does not prevent delivering bytes from the host-owned
  // entropy buffer or reclaiming descriptor 0.
  ASSERT_OK(backend_->MutateDesc(0, /*addr=*/0, /*len=*/0));
  ASSERT_OK(backend_->PushUsed(0, static_cast<uint32_t>(kExpectedEntropy.size())));
  device_->IrqRingUpdate();

  const std::vector<std::vector<uint8_t>> delivered = TakeDeliveredEntropy();
  ASSERT_EQ(delivered.size(), 1u);
  EXPECT_EQ(delivered[0], std::vector<uint8_t>(kExpectedEntropy.begin(), kExpectedEntropy.end()));
  EXPECT_OK(Request());
}

TEST_F(RngTest, ReleaseResetsOnce) {
  ASSERT_OK(device_->Init());
  ASSERT_OK(backend_->WaitForKick());
  const uint32_t resets_before = reset_count_.load(std::memory_order_relaxed);
  device_->Release();
  EXPECT_EQ(reset_count_.load(std::memory_order_relaxed), resets_before + 1);

  // Subsequent Release() must be a no-op once backend_ is released.
  device_->Release();
  EXPECT_EQ(reset_count_.load(std::memory_order_relaxed), resets_before + 1);
}

TEST_F(RngTest, ReleaseBeforeInit) {
  device_->Release();
  EXPECT_EQ(reset_count_.load(std::memory_order_relaxed), 1u);

  // Subsequent Release() (and destructor) must be a no-op once backend_ is released.
  device_->Release();
  EXPECT_EQ(reset_count_.load(std::memory_order_relaxed), 1u);
}

}  // namespace virtio
