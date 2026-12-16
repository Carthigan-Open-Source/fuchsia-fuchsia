// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fake-bti/bti.h>
#include <lib/virtio/backends/fake.h>

#include <algorithm>
#include <iterator>

#include <zxtest/zxtest.h>

#include "src/devices/misc/drivers/virtio-socket/socket.h"

class ConnectionTest : public zxtest::Test {
  void SetUp() override {
    zx::socket rx;
    ASSERT_OK(zx::socket::create(ZX_SOCKET_DATAGRAM, &rx, &tx_));

    connection_.emplace(
        key_, std::move(rx),
        [](zx_status_t, const zx_packet_signal_t*, fbl::RefPtr<virtio::SocketDevice::Connection>) {
        },
        0, lock_);
  }

 public:
  fuchsia_hardware_vsock::wire::Addr addr_;
  virtio::SocketDevice::ConnectionKey key_{addr_};
  std::mutex lock_;
  zx::socket tx_;
  std::optional<virtio::SocketDevice::Connection> connection_;
};

TEST_F(ConnectionTest, EmptyCredits) {
  virtio::SocketDevice::CreditInfo info = connection_->GetCreditInfo();
  ASSERT_EQ(info.fwd_count, 0);
}

TEST_F(ConnectionTest, WaitingCredits) {
  uint8_t data[] = {1, 2, 3};
  ASSERT_TRUE(connection_->Rx(data, sizeof(data)));

  virtio::SocketDevice::CreditInfo info = connection_->GetCreditInfo();
  ASSERT_EQ(info.fwd_count, 0);
}

TEST_F(ConnectionTest, ReadCredits) {
  uint8_t data[] = {1, 2, 3};
  ASSERT_TRUE(connection_->Rx(data, sizeof(data)));
  ASSERT_OK(tx_.read(0, data, sizeof(data), nullptr));

  virtio::SocketDevice::CreditInfo info = connection_->GetCreditInfo();
  ASSERT_EQ(info.fwd_count, sizeof(data));
}

namespace {

constexpr uint16_t kTestRingSize = 4;
constexpr uint32_t kTestBufSize = 256;

class FakeSocketRingBackend : public virtio::FakeBackend {
 public:
  explicit FakeSocketRingBackend(zx::unowned_bti fake_bti)
      : virtio::FakeBackend({{0, kTestRingSize}}), fake_bti_(fake_bti) {}

  uint64_t ReadFeatures() override { return VIRTIO_F_VERSION_1; }

  zx_status_t SetRing(uint16_t index, uint16_t count, zx_paddr_t pa_desc, zx_paddr_t pa_avail,
                      zx_paddr_t pa_used) override {
    FakeBackend::SetRing(index, count, pa_desc, pa_avail, pa_used);
    used_offset_ = pa_used - FAKE_BTI_PHYS_ADDR;
    desc_offset_ = pa_desc - FAKE_BTI_PHYS_ADDR;
    return ZX_OK;
  }

  void PushUsed(uint32_t id, uint32_t len) {
    fake_bti_pinned_vmo_info_t vmos[1] = {};
    size_t count = 0;
    ASSERT_OK(fake_bti_get_pinned_vmos(fake_bti_->get(), vmos, std::size(vmos), &count));
    const size_t returned = std::min(count, std::size(vmos));
    zx::vmo ring_vmo(returned > 0 ? vmos[0].vmo : ZX_HANDLE_INVALID);
    ASSERT_GT(returned, 0u);

    union __PACKED Used {
      vring_used head;
      struct __PACKED {
        uint8_t header[sizeof(vring_used)];
        vring_used_elem elements[kTestRingSize];
      };
    } used{};
    ASSERT_OK(ring_vmo.read(&used, vmos[0].offset + used_offset_, sizeof(used)));
    used.elements[used.head.idx++ & (kTestRingSize - 1)] = {.id = id, .len = len};
    ASSERT_OK(ring_vmo.write(&used, vmos[0].offset + used_offset_, sizeof(used)));
  }

  void MutateDesc(uint16_t id, uint16_t flags, uint16_t next) {
    fake_bti_pinned_vmo_info_t vmos[1] = {};
    size_t count = 0;
    ASSERT_OK(fake_bti_get_pinned_vmos(fake_bti_->get(), vmos, std::size(vmos), &count));
    const size_t returned = std::min(count, std::size(vmos));
    zx::vmo ring_vmo(returned > 0 ? vmos[0].vmo : ZX_HANDLE_INVALID);
    ASSERT_GT(returned, 0u);

    vring_desc desc{};
    const uint64_t addr = vmos[0].offset + desc_offset_ + id * sizeof(vring_desc);
    ASSERT_OK(ring_vmo.read(&desc, addr, sizeof(desc)));
    desc.flags = flags;
    desc.next = next;
    ASSERT_OK(ring_vmo.write(&desc, addr, sizeof(desc)));
  }

 private:
  zx::unowned_bti fake_bti_;
  size_t desc_offset_ = 0;
  size_t used_offset_ = 0;
};

class DummyVirtioDevice : public virtio::Device {
 public:
  DummyVirtioDevice(zx::bti bti, std::unique_ptr<virtio::Backend> backend)
      : virtio::Device(std::move(bti), std::move(backend)) {}
  zx_status_t Init() override {
    DeviceReset();
    DriverStatusAck();
    DriverFeaturesAck(VIRTIO_F_VERSION_1);
    return DeviceStatusFeaturesOk();
  }
  void MarkDriverOk() { DriverStatusOk(); }
  void IrqRingUpdate() override {}
  void IrqConfigChange() override {}
  const char* tag() const override { return "dummy-socket"; }
};

TEST(SocketRingTest, RxProcessDescriptorsRejectsMalformedEntries) {
  fdf_testing::ScopedGlobalLogger logger;
  zx::bti bti;
  ASSERT_OK(fake_bti_create(bti.reset_and_get_address()));
  auto backend = std::make_unique<FakeSocketRingBackend>(bti.borrow());
  FakeSocketRingBackend* backend_ptr = backend.get();
  DummyVirtioDevice dev(std::move(bti), std::move(backend));
  ASSERT_OK(dev.Init());

  virtio::SocketDevice::RxIoBufferRing rx(&dev, kTestRingSize, kTestBufSize);
  ASSERT_OK(rx.Init(0, dev.bti()));
  dev.MarkDriverOk();
  rx.RefillRing();

  // Out-of-bounds used_elem->len and chained RX descriptor must be dropped without invoking func.
  backend_ptr->PushUsed(0, sizeof(virtio_vsock_hdr_t) - 1);
  backend_ptr->PushUsed(1, kTestBufSize + 1);
  backend_ptr->MutateDesc(2, VRING_DESC_F_WRITE | VRING_DESC_F_NEXT, 3);
  backend_ptr->PushUsed(2, sizeof(virtio_vsock_hdr_t));
  backend_ptr->PushUsed(3, sizeof(virtio_vsock_hdr_t));

  uint32_t delivered = 0;
  rx.ProcessDescriptors<virtio_vsock_hdr_t>(
      [&](virtio_vsock_hdr_t*, void*, uint32_t) { ++delivered; });
  EXPECT_EQ(delivered, 1u);
}

TEST(SocketRingTest, TxProcessDescriptorsIgnoresSpuriousNonHeadIds) {
  fdf_testing::ScopedGlobalLogger logger;
  zx::bti bti;
  ASSERT_OK(fake_bti_create(bti.reset_and_get_address()));
  auto backend = std::make_unique<FakeSocketRingBackend>(bti.borrow());
  FakeSocketRingBackend* backend_ptr = backend.get();
  DummyVirtioDevice dev(std::move(bti), std::move(backend));
  ASSERT_OK(dev.Init());

  virtio::SocketDevice::TxIoBufferRing tx(&dev, kTestRingSize, kTestBufSize);
  ASSERT_OK(tx.Init(0, dev.bti()));
  dev.MarkDriverOk();

  virtio::SocketDevice::ConnectionKey key(1, 2, 3);
  uint16_t head = 0;
  ASSERT_TRUE(tx.AllocIndirect(key, &head));
  constexpr uint64_t kPayloadPhys = 0xdeadbeef0000ULL;
  tx.SetIndirectPayload(head, kPayloadPhys);
  tx.SubmitChain(head, 64);

  // Spurious entry naming the payload descriptor (head - 1) must be ignored so the real head
  // completion still frees both descriptors and delivers the callback.
  const uint16_t payload_id = static_cast<uint16_t>(head - 1);
  backend_ptr->PushUsed(payload_id, 0);
  backend_ptr->PushUsed(head, 0);

  uint32_t completed = 0;
  uint64_t observed_addr = 0;
  tx.ProcessDescriptors([&](const virtio::SocketDevice::ConnectionKey& cb_key, uint64_t addr) {
    EXPECT_TRUE(cb_key == key);
    observed_addr = addr;
    ++completed;
  });
  EXPECT_EQ(completed, 1u);
  EXPECT_EQ(observed_addr, kPayloadPhys);
}

}  // namespace
