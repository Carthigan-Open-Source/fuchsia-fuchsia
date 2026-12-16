// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/serial/drivers/virtio-console/console.h"

#include <fidl/fuchsia.hardware.pty/cpp/wire.h>
#include <lib/fake-bti/bti.h>
#include <lib/virtio/backends/fake.h>
#include <lib/zx/result.h>

#include <algorithm>
#include <cstddef>
#include <memory>
#include <vector>

#include <zxtest/zxtest.h>

#include "src/devices/testing/mock-ddk/mock-device.h"

namespace {

constexpr uint16_t kQueueCount = 2;
constexpr uint16_t kReceiveQueueIndex = 0;
constexpr uint16_t kTransmitQueueIndex = 1;
constexpr uint16_t kRingSize = 32;
constexpr uint32_t kChunkSize = 512;

class FakeConsoleBackend : public virtio::FakeBackend {
 public:
  explicit FakeConsoleBackend(zx::unowned_bti fake_bti)
      : virtio::FakeBackend({{0, kRingSize}, {1, kRingSize}}), fake_bti_(fake_bti) {}

  uint64_t ReadFeatures() override { return VIRTIO_F_VERSION_1; }

  zx_status_t SetRing(uint16_t index, uint16_t count, zx_paddr_t pa_desc, zx_paddr_t pa_avail,
                      zx_paddr_t pa_used) override {
    FakeBackend::SetRing(index, count, pa_desc, pa_avail, pa_used);
    if (index < kQueueCount) {
      size_t vmo_count = 0;
      ZX_ASSERT(fake_bti_get_pinned_vmos(fake_bti_->get(), nullptr, 0, &vmo_count) == ZX_OK);
      ZX_ASSERT(vmo_count > 0u);
      std::vector<fake_bti_pinned_vmo_info_t> vmos(vmo_count);
      ZX_ASSERT(fake_bti_get_pinned_vmos(fake_bti_->get(), vmos.data(), vmos.size(), &vmo_count) ==
                ZX_OK);
      const size_t returned = std::min(vmo_count, vmos.size());
      std::vector<zx::vmo> owned_vmos(returned);
      for (size_t i = 0; i < returned; ++i) {
        owned_vmos[i].reset(vmos[i].vmo);
      }
      ZX_ASSERT(returned > 0u);
      queues_[index].ring_vmo = std::move(owned_vmos[returned - 1]);
      queues_[index].ring_vmo_offset = vmos[returned - 1].offset;
      queues_[index].desc_offset = pa_desc - FAKE_BTI_PHYS_ADDR;
      queues_[index].avail_offset = pa_avail - FAKE_BTI_PHYS_ADDR;
      queues_[index].used_offset = pa_used - FAKE_BTI_PHYS_ADDR;
    }
    return ZX_OK;
  }

  void RingKick(uint16_t ring_index) override {
    FakeBackend::RingKick(ring_index);
    if (ring_index < kQueueCount) {
      queues_[ring_index].kick_count++;
    }
  }

  size_t kick_count(uint16_t queue_index) const { return queues_[queue_index].kick_count; }

  vring_desc ReadDesc(uint16_t queue_index, uint16_t desc_id) const {
    vring_desc desc{};
    const uint64_t addr = queues_[queue_index].ring_vmo_offset + queues_[queue_index].desc_offset +
                          desc_id * sizeof(vring_desc);
    ZX_ASSERT(queues_[queue_index].ring_vmo.read(&desc, addr, sizeof(desc)) == ZX_OK);
    return desc;
  }

  void SetDescAddr(uint16_t queue_index, uint16_t desc_id, uint64_t new_addr) {
    vring_desc desc = ReadDesc(queue_index, desc_id);
    desc.addr = new_addr;
    const uint64_t addr = queues_[queue_index].ring_vmo_offset + queues_[queue_index].desc_offset +
                          desc_id * sizeof(vring_desc);
    ASSERT_OK(queues_[queue_index].ring_vmo.write(&desc, addr, sizeof(desc)));
  }

  uint16_t ReadAvailIdx(uint16_t queue_index) const {
    uint16_t idx = 0;
    const uint64_t addr = queues_[queue_index].ring_vmo_offset + queues_[queue_index].avail_offset +
                          offsetof(vring_avail, idx);
    ZX_ASSERT(queues_[queue_index].ring_vmo.read(&idx, addr, sizeof(idx)) == ZX_OK);
    return idx;
  }

  uint16_t ReadAvailEntry(uint16_t queue_index, uint16_t avail_slot) const {
    uint16_t desc_id = 0;
    const uint64_t addr = queues_[queue_index].ring_vmo_offset + queues_[queue_index].avail_offset +
                          offsetof(vring_avail, ring) +
                          (avail_slot & (kRingSize - 1)) * sizeof(uint16_t);
    ZX_ASSERT(queues_[queue_index].ring_vmo.read(&desc_id, addr, sizeof(desc_id)) == ZX_OK);
    return desc_id;
  }

  void MutateDesc(uint16_t queue_index, uint16_t desc_id, uint16_t flags, uint16_t next) {
    vring_desc desc{};
    const uint64_t addr = queues_[queue_index].ring_vmo_offset + queues_[queue_index].desc_offset +
                          desc_id * sizeof(vring_desc);
    ASSERT_OK(queues_[queue_index].ring_vmo.read(&desc, addr, sizeof(desc)));
    desc.flags = flags;
    desc.next = next;
    ASSERT_OK(queues_[queue_index].ring_vmo.write(&desc, addr, sizeof(desc)));
  }

  void PushUsed(uint16_t queue_index, uint32_t id, uint32_t len) {
    union __PACKED Used {
      vring_used head;
      struct __PACKED {
        uint8_t header[sizeof(vring_used)];
        vring_used_elem elements[kRingSize];
      };
    } used{};
    const uint64_t addr = queues_[queue_index].ring_vmo_offset + queues_[queue_index].used_offset;
    ASSERT_OK(queues_[queue_index].ring_vmo.read(&used, addr, sizeof(used)));
    used.elements[used.head.idx++ & (kRingSize - 1)] = {.id = id, .len = len};
    ASSERT_OK(queues_[queue_index].ring_vmo.write(&used, addr, sizeof(used)));
  }

 private:
  struct QueueInfo {
    zx::vmo ring_vmo;
    uint64_t ring_vmo_offset = 0;
    size_t desc_offset = 0;
    size_t avail_offset = 0;
    size_t used_offset = 0;
    size_t kick_count = 0;
  };

  zx::unowned_bti fake_bti_;
  QueueInfo queues_[kQueueCount];
};

class ConsoleDeviceTest : public zxtest::Test {
 protected:
  void SetUp() override {
    parent_ = MockDevice::FakeRootParent();

    zx::bti bti;
    ASSERT_OK(fake_bti_create(bti.reset_and_get_address()));
    auto backend = std::make_unique<FakeConsoleBackend>(bti.borrow());
    backend_ = backend.get();

    auto device =
        std::make_unique<virtio::ConsoleDevice>(parent_.get(), std::move(bti), std::move(backend));
    ASSERT_OK(device->Init());
    device_ = device.release();

    auto [client_end, server_end] = fidl::Endpoints<fuchsia_hardware_pty::Device>::Create();
    device_->AddConnection(std::move(server_end));
    client_.Bind(std::move(client_end), fdf::Dispatcher::GetCurrent()->async_dispatcher());
  }

  void TearDown() override {
    client_ = {};
    mock_ddk::GetDriverRuntime()->RunUntilIdle();
    if (device_) {
      device_->DdkAsyncRemove();
      mock_ddk::ReleaseFlaggedDevices(parent_.get());
      device_ = nullptr;
    }
  }

  void RunUntil(bool& done) {
    mock_ddk::GetDriverRuntime()->Run();
    EXPECT_OK(mock_ddk::GetDriverRuntime()->ResetQuit());
    EXPECT_TRUE(done);
  }

  zx::result<std::vector<uint8_t>> SyncRead(uint64_t count) {
    zx::result<std::vector<uint8_t>> out = zx::error(ZX_ERR_INTERNAL);
    bool done = false;
    client_->Read(count).Then(
        [&](fidl::WireUnownedResult<fuchsia_hardware_pty::Device::Read>& result) {
          if (!result.ok()) {
            out = zx::error(result.status());
          } else if (result->is_error()) {
            out = zx::error(result->error_value());
          } else {
            const auto& data = result->value()->data;
            out = zx::ok(std::vector<uint8_t>(data.begin(), data.end()));
          }
          done = true;
          mock_ddk::GetDriverRuntime()->Quit();
        });
    RunUntil(done);
    return out;
  }

  zx::result<uint64_t> SyncWrite(std::vector<uint8_t>& data) {
    zx::result<uint64_t> out = zx::error(ZX_ERR_INTERNAL);
    bool done = false;
    client_->Write(fidl::VectorView<uint8_t>::FromExternal(data.data(), data.size()))
        .Then([&](fidl::WireUnownedResult<fuchsia_hardware_pty::Device::Write>& result) {
          if (!result.ok()) {
            out = zx::error(result.status());
          } else if (result->is_error()) {
            out = zx::error(result->error_value());
          } else {
            out = zx::ok(result->value()->actual_count);
          }
          done = true;
          mock_ddk::GetDriverRuntime()->Quit();
        });
    RunUntil(done);
    return out;
  }

  FakeConsoleBackend* backend() { return backend_; }
  virtio::ConsoleDevice* device() { return device_; }

 private:
  std::shared_ptr<MockDevice> parent_;
  FakeConsoleBackend* backend_ = nullptr;
  virtio::ConsoleDevice* device_ = nullptr;
  fidl::WireClient<fuchsia_hardware_pty::Device> client_;
};

TEST_F(ConsoleDeviceTest, MalformedRxChains) {
  // Receive queue (index 0):
  // - Descriptor 0 has an out-of-bounds next index (kRingSize).
  // - Descriptor 1 self-loops (next == 1).
  // - Descriptor 2 is completed twice; the second entry must not re-add it via InContainer().
  constexpr uint32_t kRxBytes = 8;
  backend()->MutateDesc(kReceiveQueueIndex, 0, VRING_DESC_F_WRITE | VRING_DESC_F_NEXT, kRingSize);
  backend()->MutateDesc(kReceiveQueueIndex, 1, VRING_DESC_F_WRITE | VRING_DESC_F_NEXT, 1);
  backend()->PushUsed(kReceiveQueueIndex, 0, kRxBytes);
  backend()->PushUsed(kReceiveQueueIndex, 1, kRxBytes);
  backend()->PushUsed(kReceiveQueueIndex, 2, kRxBytes);
  backend()->PushUsed(kReceiveQueueIndex, 2, kRxBytes);

  // Transmit queue (index 1): spurious entry on unallocated descriptor 0 must be skipped cleanly.
  backend()->PushUsed(kTransmitQueueIndex, 0, 0);

  device()->IrqRingUpdate();

  // Descriptors 0, 1, and 2 each deliver kRxBytes once (descriptor 2 is not duplicated).
  for (size_t i = 0; i < 3; ++i) {
    zx::result data = SyncRead(kRxBytes);
    ASSERT_OK(data);
    EXPECT_EQ(data->size(), kRxBytes);
  }
  zx::result empty = SyncRead(kRxBytes);
  EXPECT_EQ(empty.status_value(), ZX_ERR_SHOULD_WAIT);
}

TEST_F(ConsoleDeviceTest, TamperedRxDescriptors) {
  // Tamper DMA descriptor fields to try leaking slot 0, hijacking in-flight slot 2 via NEXT,
  // and aliasing slot 1 onto in-flight slot 2's physical address.
  const vring_desc desc2 = backend()->ReadDesc(kReceiveQueueIndex, 2);
  backend()->SetDescAddr(kReceiveQueueIndex, 0, 0);
  backend()->MutateDesc(kReceiveQueueIndex, 0, VRING_DESC_F_WRITE | VRING_DESC_F_NEXT, 2);
  backend()->SetDescAddr(kReceiveQueueIndex, 1, desc2.addr);

  constexpr uint32_t kOversizedRxLen = kChunkSize + 128;
  constexpr uint32_t kSmallRxLen = 8;
  constexpr uint32_t kThirdRxLen = 16;
  backend()->PushUsed(kReceiveQueueIndex, 0, kOversizedRxLen);
  backend()->PushUsed(kReceiveQueueIndex, 1, kSmallRxLen);

  device()->IrqRingUpdate();

  zx::result first = SyncRead(kChunkSize * 2);
  ASSERT_OK(first);
  EXPECT_EQ(first->size(), kChunkSize);

  zx::result second = SyncRead(kChunkSize * 2);
  ASSERT_OK(second);
  EXPECT_EQ(second->size(), kSmallRxLen);

  // Slot 2 must not have been hijacked by slot 0's tampered NEXT chain.
  zx::result empty = SyncRead(kChunkSize * 2);
  EXPECT_EQ(empty.status_value(), ZX_ERR_SHOULD_WAIT);

  // Slot 2 must remain in-flight and complete normally when returned by the device.
  backend()->PushUsed(kReceiveQueueIndex, 2, kThirdRxLen);
  device()->IrqRingUpdate();
  zx::result third = SyncRead(kChunkSize * 2);
  ASSERT_OK(third);
  EXPECT_EQ(third->size(), kThirdRxLen);
}

TEST_F(ConsoleDeviceTest, ZeroLengthRxRecycle) {
  const uint16_t avail_idx_before = backend()->ReadAvailIdx(kReceiveQueueIndex);
  const size_t kicks_before = backend()->kick_count(kReceiveQueueIndex);

  // Push two duplicate zero-length completions for the same slot in one batch; deferred recycling
  // must reject the duplicate and re-queue the slot exactly once.
  backend()->PushUsed(kReceiveQueueIndex, 0, 0);
  backend()->PushUsed(kReceiveQueueIndex, 0, 0);
  device()->IrqRingUpdate();

  // Zero-length completions must not surface as a 0-byte PTY read (EOF).
  zx::result empty = SyncRead(kChunkSize);
  EXPECT_EQ(empty.status_value(), ZX_ERR_SHOULD_WAIT);

  EXPECT_EQ(backend()->ReadAvailIdx(kReceiveQueueIndex),
            static_cast<uint16_t>(avail_idx_before + 1));
  EXPECT_EQ(backend()->kick_count(kReceiveQueueIndex), kicks_before + 1);

  // Confirm the recycled slot can subsequently deliver non-zero data.
  constexpr uint32_t kFollowupRxLen = 4;
  const uint16_t recycled_desc = backend()->ReadAvailEntry(kReceiveQueueIndex, avail_idx_before);
  backend()->PushUsed(kReceiveQueueIndex, recycled_desc, kFollowupRxLen);
  device()->IrqRingUpdate();

  zx::result followup = SyncRead(kChunkSize);
  ASSERT_OK(followup);
  EXPECT_EQ(followup->size(), kFollowupRxLen);
}

TEST_F(ConsoleDeviceTest, TamperedTxDescriptors) {
  std::vector<uint8_t> payload = {'h', 'i'};
  zx::result first = SyncWrite(payload);
  ASSERT_OK(first);
  EXPECT_EQ(*first, payload.size());

  zx::result second = SyncWrite(payload);
  ASSERT_OK(second);
  EXPECT_EQ(*second, payload.size());

  ASSERT_EQ(backend()->ReadAvailIdx(kTransmitQueueIndex), 2u);
  const uint16_t desc_a = backend()->ReadAvailEntry(kTransmitQueueIndex, 0);
  const uint16_t desc_b = backend()->ReadAvailEntry(kTransmitQueueIndex, 1);
  ASSERT_NE(desc_a, desc_b);

  // Tamper both TX descriptor DMA addresses (invalid 0 and aliased to the other in-flight buffer).
  const vring_desc orig_a = backend()->ReadDesc(kTransmitQueueIndex, desc_a);
  backend()->SetDescAddr(kTransmitQueueIndex, desc_a, 0);
  backend()->SetDescAddr(kTransmitQueueIndex, desc_b, orig_a.addr);

  backend()->PushUsed(kTransmitQueueIndex, desc_a, 0);
  backend()->PushUsed(kTransmitQueueIndex, desc_b, 0);
  device()->IrqRingUpdate();

  // Every transmit descriptor must remain usable (none leaked or aliased).
  for (size_t i = 0; i < kRingSize; ++i) {
    zx::result write_res = SyncWrite(payload);
    ASSERT_OK(write_res);
    EXPECT_EQ(*write_res, payload.size());
  }
  zx::result full = SyncWrite(payload);
  EXPECT_EQ(full.status_value(), ZX_ERR_SHOULD_WAIT);
}

TEST(ConsoleTest, TransferBufferBounds) {
  virtio::TransferBuffer empty_buf;
  EXPECT_NULL(empty_buf.GetDescriptor(0));

  zx::bti bti;
  ASSERT_OK(fake_bti_create(bti.reset_and_get_address()));

  constexpr size_t kDescriptorCount = 4;
  virtio::TransferBuffer buf;
  ASSERT_OK(buf.Init(bti, kDescriptorCount, kChunkSize));

  EXPECT_NOT_NULL(buf.GetDescriptor(0));
  EXPECT_NOT_NULL(buf.GetDescriptor(kDescriptorCount - 1));
  EXPECT_NULL(buf.GetDescriptor(kDescriptorCount));
}

}  // namespace
