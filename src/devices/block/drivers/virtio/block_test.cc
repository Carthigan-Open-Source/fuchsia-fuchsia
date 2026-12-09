// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "block.h"

#include <fidl/fuchsia.storage.block/cpp/fidl.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/driver/testing/cpp/minimal_compat_environment.h>
#include <lib/fake-bti/bti.h>
#include <lib/fit/function.h>
#include <lib/fpromise/single_threaded_executor.h>
#include <lib/inspect/cpp/reader.h>
#include <lib/sync/completion.h>
#include <lib/virtio/backends/fake.h>

#include <condition_variable>
#include <cstdint>
#include <memory>
#include <optional>
#include <span>
#include <thread>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/lib/testing/predicates/status.h"
#include "src/storage/lib/block_client/cpp/remote_block_device.h"

namespace {

constexpr uint64_t kCapacity = 200;
constexpr uint64_t kSizeMax = 4000;
constexpr uint64_t kSegMax = 1024;
constexpr uint64_t kBlkSize = 1024;
constexpr uint64_t kVmoOffsetBlocks = 1;
constexpr uint64_t kDefaultFeatures = VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_FLUSH;
const uint16_t kRingSize = 128;      // Should match block.h
constexpr size_t kBlkReqCount = 32;  // Should match block.h

struct SubmittedRequest {
  uint32_t type;
  uint64_t sector;
};

// Fake virtio 'backend' for a virtio-block device.
class FakeBackendForBlock : public virtio::FakeBackend {
 public:
  FakeBackendForBlock(zx_handle_t fake_bti)
      : virtio::FakeBackend({{0, 1024}}), fake_bti_(fake_bti) {
    // Fill out a block config:
    virtio_blk_config config;
    memset(&config, 0, sizeof(config));
    config.capacity = kCapacity;
    config.size_max = kSizeMax;
    config.seg_max = kSegMax;
    config.blk_size = kBlkSize;

    for (uint16_t i = 0; i < sizeof(config); ++i) {
      AddClassRegister(i, reinterpret_cast<uint8_t*>(&config)[i]);
    }
  }

  void set_status(uint8_t status) { status_ = status; }
  void set_features(uint64_t features) { features_ = features; }

  void PrependSpuriousUsedId(uint32_t id) {
    std::scoped_lock lock(mutex_);
    spurious_used_id_ = id;
  }

  void MutateNextChain(fit::callback<void(uint16_t head, std::span<vring_desc> descs)> mutator) {
    std::scoped_lock lock(mutex_);
    mutate_next_chain_ = std::move(mutator);
  }

  // Holds the completions of the next `count` requests. Signals `kicked` when the last of them
  // has been submitted.
  void HoldNextCompletions(size_t count, sync_completion_t* kicked) {
    std::scoped_lock lock(mutex_);
    hold_completions_ = count;
    kicked_completion_ = kicked;
  }

  uint64_t acked_features() const { return acked_features_.load(); }

  std::vector<SubmittedRequest> submitted_requests() {
    std::scoped_lock lock(mutex_);
    return submitted_requests_;
  }

  void DeviceReset() override {
    FakeBackend::DeviceReset();
    acked_features_.store(0);
  }

  uint64_t ReadFeatures() override { return FakeBackend::ReadFeatures() | features_; }

  void SetFeatures(uint64_t bitmap) override {
    FakeBackend::SetFeatures(bitmap);
    acked_features_.store(bitmap);
  }

  void RingKick(uint16_t ring_index) override {
    FakeBackend::RingKick(ring_index);

    fake_bti_pinned_vmo_info_t vmos[16];
    size_t count;
    ASSERT_OK(fake_bti_get_pinned_vmos(fake_bti_, vmos, 16, &count));
    ASSERT_LE(size_t{2}, count);

    union __PACKED Used {
      vring_used head;
      struct __PACKED {
        uint8_t header[sizeof(vring_used)];
        vring_used_elem elements[kRingSize];
      };
    } used;
    union __PACKED Avail {
      vring_avail head;
      struct __PACKED {
        uint8_t header[sizeof(vring_avail)];
        uint16_t ring[kRingSize];
      };
    } avail;

    // This assumes that the ring is in the first VMO.
    ASSERT_OK(zx_vmo_read(vmos[0].vmo, &used, vmos[0].offset + used_offset_, sizeof(used)));
    ASSERT_OK(zx_vmo_read(vmos[0].vmo, &avail, vmos[0].offset + avail_offset_, sizeof(avail)));

    if (avail.head.idx != last_avail_idx_) {
      ASSERT_EQ(avail.head.idx, static_cast<uint16_t>(last_avail_idx_ + 1));

      size_t avail_index = last_avail_idx_ & (kRingSize - 1);
      ++last_avail_idx_;

      // Read the descriptors.
      vring_desc descriptors[kRingSize];
      ASSERT_OK(zx_vmo_read(vmos[0].vmo, descriptors, vmos[0].offset + desc_offset_,
                            sizeof(descriptors)));

      // Read the request header. This assumes requests and results are in the second VMO.
      const uint16_t head_desc_idx = avail.ring[avail_index];
      vring_desc* desc = &descriptors[head_desc_idx];
      virtio_blk_req_t req;
      ASSERT_EQ(sizeof(req), desc->len);
      size_t req_offset = vmos[1].offset + desc->addr - FAKE_BTI_PHYS_ADDR;
      ASSERT_OK(zx_vmo_read(vmos[1].vmo, &req, req_offset, sizeof(req)));
      {
        std::scoped_lock lock(mutex_);
        submitted_requests_.push_back({.type = req.type, .sector = req.sector});
      }

      // Find the last descriptor.
      uint16_t count = 1;
      uint16_t data_descriptor_idx = UINT16_MAX;
      while (desc->flags & VRING_DESC_F_NEXT) {
        if (desc->addr % zx_system_get_page_size() == kBlkSize * kVmoOffsetBlocks) {
          last_data_offset_ = desc->addr - FAKE_BTI_PHYS_ADDR;
          data_descriptor_idx = count;
        }
        desc = &descriptors[desc->next];
        ++count;
      }
      // The second-last descriptor describes the first page of data transfer (the first descriptor
      // is the head descriptor).
      if (data_descriptor_idx != UINT16_MAX) {
        ZX_ASSERT_MSG(data_descriptor_idx == count - 1,
                      "The second-last descriptor should point to data");
      }

      // It should be the status descriptor.
      ASSERT_EQ(uint32_t{1}, desc->len);

      bool hold_completion = false;
      sync_completion_t* kicked_completion = nullptr;
      {
        std::scoped_lock lock(mutex_);
        if (hold_completions_ > 0) {
          hold_completion = true;
          if (--hold_completions_ == 0) {
            kicked_completion = std::exchange(kicked_completion_, nullptr);
          }
        }
      }
      if (hold_completion) {
        if (kicked_completion != nullptr) {
          sync_completion_signal(kicked_completion);
        }
        return;
      }

      // This assumes the results are in the second VMO.
      size_t offset = vmos[1].offset + desc->addr - FAKE_BTI_PHYS_ADDR;
      ASSERT_OK(zx_vmo_write(vmos[1].vmo, &status_, offset, sizeof(status_)));

      fit::callback<void(uint16_t, std::span<vring_desc>)> mutate_chain;
      {
        std::scoped_lock lock(mutex_);
        mutate_chain = std::move(mutate_next_chain_);
      }

      if (mutate_chain) {
        mutate_chain(head_desc_idx, descriptors);
        ASSERT_OK(zx_vmo_write(vmos[0].vmo, descriptors, vmos[0].offset + desc_offset_,
                               sizeof(descriptors)));
      }

      std::optional<uint32_t> spurious_used_id;
      {
        std::scoped_lock lock(mutex_);
        spurious_used_id = std::exchange(spurious_used_id_, std::nullopt);
      }
      if (spurious_used_id) {
        used.elements[used.head.idx++ & (kRingSize - 1)] = {.id = *spurious_used_id, .len = 1};
      }
      used.elements[used.head.idx++ & (kRingSize - 1)] = {.id = head_desc_idx, .len = count};

      ASSERT_OK(zx_vmo_write(vmos[0].vmo, &used, vmos[0].offset + used_offset_, sizeof(used)));

      // Trigger an interrupt.
      uint8_t isr_status;
      ReadRegister(kISRStatus, &isr_status);
      isr_status |= VIRTIO_ISR_QUEUE_INT;
      SetRegister(kISRStatus, isr_status);

      std::scoped_lock lock(mutex_);
      interrupt_ = true;
      cond_.notify_all();
    }
  }

  zx_status_t SetRing(uint16_t index, uint16_t count, zx_paddr_t pa_desc, zx_paddr_t pa_avail,
                      zx_paddr_t pa_used) override {
    FakeBackend::SetRing(index, count, pa_desc, pa_avail, pa_used);
    used_offset_ = pa_used - FAKE_BTI_PHYS_ADDR;
    avail_offset_ = pa_avail - FAKE_BTI_PHYS_ADDR;
    desc_offset_ = pa_desc - FAKE_BTI_PHYS_ADDR;
    ZX_ASSERT(count == kRingSize);
    return ZX_OK;
  }

  zx_status_t InterruptValid() override {
    std::scoped_lock lock(mutex_);
    return terminate_ ? ZX_ERR_CANCELED : ZX_OK;
  }

  zx::result<uint32_t> WaitForInterrupt() override {
    std::unique_lock<std::mutex> lock(mutex_);
    for (;;) {
      if (terminate_)
        return zx::error(ZX_ERR_CANCELED);
      if (interrupt_)
        return zx::ok(0);
      cond_.wait(lock);
    }
  }

  void InterruptAck(uint32_t key) override {
    std::scoped_lock lock(mutex_);
    interrupt_ = false;
  }

  void Terminate() override {
    std::scoped_lock lock(mutex_);
    terminate_ = true;
    cond_.notify_all();
  }

  // Used to peek at the data offset of the last submitted request.
  static std::atomic<uint64_t> last_data_offset_;

 private:
  // The vring offsets.
  size_t used_offset_ = 0;
  size_t avail_offset_ = 0;
  size_t desc_offset_ = 0;
  uint16_t last_avail_idx_ = 0;

  zx_handle_t fake_bti_;

  std::mutex mutex_;
  std::condition_variable cond_;
  bool terminate_ = false;
  bool interrupt_ = false;
  size_t hold_completions_ = 0;
  sync_completion_t* kicked_completion_ = nullptr;
  std::optional<uint32_t> spurious_used_id_;
  fit::callback<void(uint16_t, std::span<vring_desc>)> mutate_next_chain_;

  // The status returned for any operations.
  uint8_t status_ = VIRTIO_BLK_S_OK;
  uint64_t features_ = kDefaultFeatures;
  std::atomic<uint64_t> acked_features_ = 0;
  std::vector<SubmittedRequest> submitted_requests_;
};

class TestBlockDriver : public virtio::BlockDriver {
 public:
  // Modify to configure the behaviour of this test driver.
  static uint8_t backend_status_;
  static uint64_t backend_features_;

  explicit TestBlockDriver() : BlockDriver() {}

  virtio::BlockDevice& block_device() const { return virtio::BlockDriver::block_device(); }
  const inspect::Inspector& inspector() const { return virtio::BlockDriver::inspector(); }
  FakeBackendForBlock& backend() const { return *backend_; }

 protected:
  zx::result<std::unique_ptr<virtio::BlockDevice>> CreateBlockDevice(
      const fdf::Namespace& incoming) override {
    zx::bti bti(ZX_HANDLE_INVALID);
    zx_status_t status = fake_bti_create(bti.reset_and_get_address());
    if (status != ZX_OK) {
      return zx::error(status);
    }
    auto backend = std::make_unique<FakeBackendForBlock>(bti.get());
    backend->set_status(backend_status_);
    backend->set_features(backend_features_);
    backend_ = backend.get();

    return zx::ok(
        std::make_unique<virtio::BlockDevice>(std::move(bti), std::move(backend), logger()));
  }

 private:
  FakeBackendForBlock* backend_ = nullptr;
};

uint8_t TestBlockDriver::backend_status_;
uint64_t TestBlockDriver::backend_features_ = kDefaultFeatures;
std::atomic<uint64_t> FakeBackendForBlock::last_data_offset_ = 0;

class TestConfig final {
 public:
  using DriverType = TestBlockDriver;
  using EnvironmentType = fdf_testing::MinimalCompatEnvironment;
};

// Provides control primitives for tests that issue IO requests to the device.
class BlockDriverTest : public ::testing::Test {
 public:
  void StartDriver(uint8_t status = VIRTIO_BLK_S_OK, uint64_t features = kDefaultFeatures) {
    zx::event token;
    ASSERT_OK(zx::event::create(0, &token));
    StartDriverWithNodeToken(std::move(token), status, features);
  }
  void StartDriverWithNodeToken(zx::event node_token, uint8_t status = VIRTIO_BLK_S_OK,
                                uint64_t features = kDefaultFeatures) {
    driver_stopped_ = false;
    TestBlockDriver::backend_status_ = status;
    TestBlockDriver::backend_features_ = features;
    zx::result<> result = driver_test().StartDriverWithCustomStartArgs(
        [&](fdf::DriverStartArgs& args) { args.node_token(std::move(node_token)); });
    ASSERT_EQ(ZX_OK, result.status_value());
  }
  zx::result<> StopDriver() {
    driver_stopped_ = true;
    return driver_test().StopDriver();
  }
  void TearDown() override {
    if (!driver_stopped_) {
      zx::result<> result = StopDriver();
      ASSERT_EQ(ZX_OK, result.status_value());
    }
  }
  fdf_testing::BackgroundDriverTest<TestConfig>& driver_test() { return driver_test_; }

  zx::result<std::unique_ptr<block_client::RemoteBlockDevice>> CreateClient() {
    auto [volume_client, volume_server] = fidl::Endpoints<fuchsia_storage_block::Block>::Create();
    driver_test().RunInDriverContext([&](TestBlockDriver& driver) {
      driver.block_device().ServeRequests(std::move(volume_server));
    });
    return block_client::RemoteBlockDevice::Create(std::move(volume_client));
  }

  struct ExpectedInspectCounters {
    uint64_t read_ops = 0;
    uint64_t write_ops = 0;
    uint64_t flush_ops = 0;
    uint64_t trim_ops = 0;
    uint64_t read_kib = 0;
    uint64_t write_kib = 0;
    uint64_t flush_kib = 0;
    uint64_t trim_kib = 0;
    uint64_t read_errors = 0;
    uint64_t write_errors = 0;
    uint64_t flush_errors = 0;
    uint64_t trim_errors = 0;
  };

  void CheckInspectCounters(const ExpectedInspectCounters& expected) {
    driver_test().RunInDriverContext([&](TestBlockDriver& driver) {
      fpromise::result<inspect::Hierarchy> hierarchy =
          fpromise::run_single_threaded(inspect::ReadFromInspector(driver.inspector()));
      ASSERT_TRUE(hierarchy.is_ok());
      const auto* node = hierarchy.value().GetByPath({"virtio_block"});
      ASSERT_NE(node, nullptr);

      auto get_uint = [&](const char* name) -> uint64_t {
        const auto* prop = node->node().get_property<inspect::UintPropertyValue>(name);
        EXPECT_NE(prop, nullptr);
        return prop ? prop->value() : UINT64_MAX;
      };

      EXPECT_EQ(get_uint("block.read.count"), expected.read_ops);
      EXPECT_EQ(get_uint("block.write.count"), expected.write_ops);
      EXPECT_EQ(get_uint("block.flush.count"), expected.flush_ops);
      EXPECT_EQ(get_uint("block.trim.count"), expected.trim_ops);
      EXPECT_EQ(get_uint("block.read.kib"), expected.read_kib);
      EXPECT_EQ(get_uint("block.write.kib"), expected.write_kib);
      EXPECT_EQ(get_uint("block.flush.kib"), expected.flush_kib);
      EXPECT_EQ(get_uint("block.trim.kib"), expected.trim_kib);
      EXPECT_EQ(get_uint("block.read.errors"), expected.read_errors);
      EXPECT_EQ(get_uint("block.write.errors"), expected.write_errors);
      EXPECT_EQ(get_uint("block.flush.errors"), expected.flush_errors);
      EXPECT_EQ(get_uint("block.trim.errors"), expected.trim_errors);
    });
  }

  void IssueAllOpTypes(block_client::RemoteBlockDevice& client, vmoid_t vmoid,
                       zx_status_t expected_status, uint32_t read_len = 1, uint32_t write_len = 1,
                       uint32_t trim_len = 1) {
    BlockFifoRequest reqs[] = {
        {.command = {.opcode = BLOCK_OPCODE_WRITE}, .vmoid = vmoid, .length = write_len},
        {.command = {.opcode = BLOCK_OPCODE_READ}, .vmoid = vmoid, .length = read_len},
        {.command = {.opcode = BLOCK_OPCODE_FLUSH}},
        {.command = {.opcode = BLOCK_OPCODE_TRIM}, .length = trim_len},
    };
    for (BlockFifoRequest& req : reqs) {
      EXPECT_EQ(client.FifoTransaction(&req, 1), expected_status);
    }
  }

  void StartDriverWithClient(std::unique_ptr<block_client::RemoteBlockDevice>* out_client,
                             vmoid_t* out_vmoid) {
    StartDriver();
    zx::result client = CreateClient();
    ASSERT_OK(client);
    zx::vmo vmo;
    ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));
    storage::Vmoid owned_vmoid;
    ASSERT_OK(client.value()->BlockAttachVmo(vmo, &owned_vmoid));
    *out_client = std::move(client.value());
    *out_vmoid = owned_vmoid.TakeId();
  }

 private:
  fdf_testing::BackgroundDriverTest<TestConfig> driver_test_;
  bool driver_stopped_ = false;
};

TEST_F(BlockDriverTest, QueueOne) {
  StartDriver();

  zx::result client = CreateClient();
  ASSERT_OK(client);

  fuchsia_storage_block::wire::BlockInfo info;
  ASSERT_OK(client.value()->BlockGetInfo(&info));
  const size_t kLen = info.max_transfer_size + kBlkSize;
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(kLen, 0, &vmo));

  storage::Vmoid owned_vmoid;
  EXPECT_OK(client.value()->BlockAttachVmo(vmo, &owned_vmoid));
  vmoid_t vmoid = owned_vmoid.TakeId();

  BlockFifoRequest request = {.command = {.opcode = BLOCK_OPCODE_READ},
                              .vmoid = vmoid,
                              .length = 0,
                              .vmo_offset = kVmoOffsetBlocks,
                              .dev_offset = 0};
  ASSERT_EQ(ZX_ERR_INVALID_ARGS, client.value()->FifoTransaction(&request, 1));

  request.length = kCapacity + 1;
  ASSERT_EQ(ZX_ERR_OUT_OF_RANGE, client.value()->FifoTransaction(&request, 1));
}

TEST_F(BlockDriverTest, CheckQuery) {
  StartDriver();

  zx::result client = CreateClient();
  ASSERT_OK(client);

  fuchsia_storage_block::wire::BlockInfo info;
  ASSERT_OK(client.value()->BlockGetInfo(&info));
  ASSERT_EQ(info.block_size, kBlkSize);
  ASSERT_EQ(info.block_count, kCapacity);
  ASSERT_GE(info.max_transfer_size, zx_system_get_page_size());
}

TEST_F(BlockDriverTest, ReadOk) {
  StartDriver();

  zx::result client = CreateClient();
  ASSERT_OK(client);

  fuchsia_storage_block::wire::BlockInfo info;
  ASSERT_OK(client.value()->BlockGetInfo(&info));

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));

  storage::Vmoid owned_vmoid;
  EXPECT_OK(client.value()->BlockAttachVmo(vmo, &owned_vmoid));
  vmoid_t vmoid = owned_vmoid.TakeId();

  BlockFifoRequest request = {.command = {.opcode = BLOCK_OPCODE_READ},
                              .vmoid = vmoid,
                              .length = 1,
                              .vmo_offset = kVmoOffsetBlocks,
                              .dev_offset = 0};

  EXPECT_OK(client.value()->FifoTransaction(&request, 1));
}

TEST_F(BlockDriverTest, ReadError) {
  StartDriver(VIRTIO_BLK_S_IOERR);

  zx::result client = CreateClient();
  ASSERT_OK(client);

  fuchsia_storage_block::wire::BlockInfo info;
  ASSERT_OK(client.value()->BlockGetInfo(&info));

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));

  storage::Vmoid owned_vmoid;
  EXPECT_OK(client.value()->BlockAttachVmo(vmo, &owned_vmoid));
  vmoid_t vmoid = owned_vmoid.TakeId();

  BlockFifoRequest request = {.command = {.opcode = BLOCK_OPCODE_READ},
                              .vmoid = vmoid,
                              .length = 1,
                              .vmo_offset = kVmoOffsetBlocks,
                              .dev_offset = 0};

  ASSERT_EQ(ZX_ERR_IO, client.value()->FifoTransaction(&request, 1));
}

TEST_F(BlockDriverTest, Trim) {
  StartDriver();

  zx::result client = CreateClient();
  ASSERT_OK(client);

  BlockFifoRequest request = {.command = {.opcode = BLOCK_OPCODE_TRIM},
                              .vmoid = 0,
                              .length = 1,
                              .vmo_offset = 0,
                              .dev_offset = 0};

  EXPECT_OK(client.value()->FifoTransaction(&request, 1));
}

TEST_F(BlockDriverTest, BlockServer) {
  StartDriver();

  auto [volume_client, volume_server] = fidl::Endpoints<fuchsia_storage_block::Block>::Create();
  driver_test().RunInDriverContext([&](TestBlockDriver& driver) {
    driver.block_device().ServeRequests(std::move(volume_server));
  });
  zx::result client = block_client::RemoteBlockDevice::Create(std::move(volume_client));
  ASSERT_OK(client);

  fuchsia_storage_block::wire::BlockInfo info;
  ASSERT_OK(client->BlockGetInfo(&info));
  const size_t kLen = info.max_transfer_size + kBlkSize;
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(kLen, 0, &vmo));

  storage::Vmoid owned_vmoid;
  EXPECT_OK(client->BlockAttachVmo(vmo, &owned_vmoid));

  // It doesn't matter if we leak the ID.
  vmoid_t vmoid = owned_vmoid.TakeId();

  BlockFifoRequest requests[] = {
      {.command = {
           .opcode = BLOCK_OPCODE_WRITE,
       },
       .vmoid = vmoid,
       .length = 3,
       .vmo_offset = 0,
       .dev_offset = 0},
      {.command = {
           .opcode = BLOCK_OPCODE_READ,
       },
       .vmoid = vmoid,
       .length = 3,
       .vmo_offset = 10,
       .dev_offset = 100},
      {.command = {
           .opcode = BLOCK_OPCODE_TRIM,
       },
       .vmoid = 0,
       .length = 3,
       .vmo_offset = 0,
       .dev_offset = 3},
  };

  EXPECT_OK(client->FifoTransaction(requests, 3));

  BlockFifoRequest big_request = {.command = {
                                      .opcode = BLOCK_OPCODE_WRITE,
                                  },
                                  .vmoid = vmoid,
                                  .length = static_cast<uint32_t>(kCapacity),
                                  .vmo_offset = 0,
                                  .dev_offset = 0};

  EXPECT_OK(client->FifoTransaction(&big_request, 1));
}

TEST_F(BlockDriverTest, BarriersOk) {
  StartDriver();

  auto [volume_client, volume_server] = fidl::Endpoints<fuchsia_storage_block::Block>::Create();
  driver_test().RunInDriverContext([&](TestBlockDriver& driver) {
    driver.block_device().ServeRequests(std::move(volume_server));
  });
  zx::result client = block_client::RemoteBlockDevice::Create(std::move(volume_client));
  ASSERT_OK(client);

  fuchsia_storage_block::wire::BlockInfo info;
  ASSERT_OK(client->BlockGetInfo(&info));
  const size_t kLen = info.max_transfer_size + kBlkSize;
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(kLen, 0, &vmo));

  storage::Vmoid owned_vmoid;
  EXPECT_OK(client->BlockAttachVmo(vmo, &owned_vmoid));

  // It doesn't matter if we leak the ID.
  vmoid_t vmoid = owned_vmoid.TakeId();

  BlockFifoRequest requests[] = {
      {.command = {
           .opcode = BLOCK_OPCODE_WRITE,
           .flags = BLOCK_IO_FLAG_PRE_BARRIER,
       },
       .vmoid = vmoid,
       .length = 3,
       .vmo_offset = 0,
       .dev_offset = 0},
  };

  EXPECT_OK(client->FifoTransaction(requests, 1));

  // Pre-barriers are simulated by block_server as a flush followed by a plain write.
  EXPECT_FALSE(info.flags & fuchsia_storage_block::wire::DeviceFlag::kBarrierSupport);
  std::vector<SubmittedRequest> submitted;
  driver_test().RunInDriverContext(
      [&](TestBlockDriver& driver) { submitted = driver.backend().submitted_requests(); });
  ASSERT_EQ(submitted.size(), 2u);
  EXPECT_EQ(submitted[0].type, uint32_t{VIRTIO_BLK_T_FLUSH});
  EXPECT_EQ(submitted[0].sector, 0u);
  EXPECT_EQ(submitted[1].type, uint32_t{VIRTIO_BLK_T_OUT});
  EXPECT_EQ(submitted[1].sector, 0u);
}

TEST_F(BlockDriverTest, BarriersError) {
  StartDriver(VIRTIO_BLK_S_IOERR);

  auto [volume_client, volume_server] = fidl::Endpoints<fuchsia_storage_block::Block>::Create();
  driver_test().RunInDriverContext([&](TestBlockDriver& driver) {
    driver.block_device().ServeRequests(std::move(volume_server));
  });
  zx::result client = block_client::RemoteBlockDevice::Create(std::move(volume_client));
  ASSERT_OK(client);

  fuchsia_storage_block::wire::BlockInfo info;
  ASSERT_OK(client->BlockGetInfo(&info));
  const size_t kLen = info.max_transfer_size + kBlkSize;
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(kLen, 0, &vmo));

  storage::Vmoid owned_vmoid;
  EXPECT_OK(client->BlockAttachVmo(vmo, &owned_vmoid));

  // It doesn't matter if we leak the ID.
  vmoid_t vmoid = owned_vmoid.TakeId();

  BlockFifoRequest requests[] = {
      {.command = {
           .opcode = BLOCK_OPCODE_WRITE,
           .flags = BLOCK_IO_FLAG_PRE_BARRIER,
       },
       .vmoid = vmoid,
       .length = 3,
       .vmo_offset = 0,
       .dev_offset = 0},
  };

  ASSERT_EQ(ZX_ERR_IO, client->FifoTransaction(requests, 1));

  // The write must not be submitted when the simulated pre-flush fails.
  std::vector<SubmittedRequest> submitted;
  driver_test().RunInDriverContext(
      [&](TestBlockDriver& driver) { submitted = driver.backend().submitted_requests(); });
  ASSERT_EQ(submitted.size(), 1u);
  EXPECT_EQ(submitted[0].type, uint32_t{VIRTIO_BLK_T_FLUSH});
  EXPECT_EQ(submitted[0].sector, 0u);
}

TEST_F(BlockDriverTest, FeatureNegotiationIgnoresLegacyBarrier) {
  StartDriver(VIRTIO_BLK_S_OK, VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_FLUSH | VIRTIO_BLK_F_DISCARD |
                                   VIRTIO_BLK_F_BARRIER);

  uint64_t acked = 0;
  driver_test().RunInDriverContext(
      [&](TestBlockDriver& driver) { acked = driver.backend().acked_features(); });
  EXPECT_EQ(acked, VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_FLUSH | VIRTIO_BLK_F_DISCARD);

  zx::result client = CreateClient();
  ASSERT_OK(client);
  fuchsia_storage_block::wire::BlockInfo info;
  ASSERT_OK(client.value()->BlockGetInfo(&info));
  EXPECT_TRUE(info.flags & fuchsia_storage_block::wire::DeviceFlag::kTrimSupport);
  EXPECT_FALSE(info.flags & fuchsia_storage_block::wire::DeviceFlag::kBarrierSupport);

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));
  storage::Vmoid owned_vmoid;
  ASSERT_OK(client.value()->BlockAttachVmo(vmo, &owned_vmoid));

  BlockFifoRequest request = {
      .command = {.opcode = BLOCK_OPCODE_WRITE, .flags = BLOCK_IO_FLAG_PRE_BARRIER},
      .vmoid = owned_vmoid.TakeId(),
      .length = 1,
      .vmo_offset = 0,
      .dev_offset = 0};
  EXPECT_OK(client.value()->FifoTransaction(&request, 1));

  std::vector<SubmittedRequest> submitted;
  driver_test().RunInDriverContext(
      [&](TestBlockDriver& driver) { submitted = driver.backend().submitted_requests(); });
  ASSERT_EQ(submitted.size(), 2u);
  EXPECT_EQ(submitted[0].type, uint32_t{VIRTIO_BLK_T_FLUSH});
  EXPECT_EQ(submitted[0].sector, 0u);
  EXPECT_EQ(submitted[1].type, uint32_t{VIRTIO_BLK_T_OUT});
}

TEST_F(BlockDriverTest, FlushWhenOffered) {
  StartDriver(VIRTIO_BLK_S_OK, VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_FLUSH);

  uint64_t acked = 0;
  driver_test().RunInDriverContext(
      [&](TestBlockDriver& driver) { acked = driver.backend().acked_features(); });
  EXPECT_EQ(acked, VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_FLUSH);

  zx::result client = CreateClient();
  ASSERT_OK(client);

  BlockFifoRequest request = {.command = {.opcode = BLOCK_OPCODE_FLUSH}};
  EXPECT_OK(client.value()->FifoTransaction(&request, 1));

  std::vector<SubmittedRequest> submitted;
  driver_test().RunInDriverContext(
      [&](TestBlockDriver& driver) { submitted = driver.backend().submitted_requests(); });
  ASSERT_EQ(submitted.size(), 1u);
  EXPECT_EQ(submitted[0].type, uint32_t{VIRTIO_BLK_T_FLUSH});
  EXPECT_EQ(submitted[0].sector, 0u);
}

TEST_F(BlockDriverTest, FlushWhenNotOffered) {
  StartDriver(VIRTIO_BLK_S_OK, VIRTIO_F_VERSION_1);

  uint64_t acked = 0;
  driver_test().RunInDriverContext(
      [&](TestBlockDriver& driver) { acked = driver.backend().acked_features(); });
  EXPECT_EQ(acked, VIRTIO_F_VERSION_1);

  zx::result client = CreateClient();
  ASSERT_OK(client);

  BlockFifoRequest flush_req = {.command = {.opcode = BLOCK_OPCODE_FLUSH}};
  EXPECT_OK(client.value()->FifoTransaction(&flush_req, 1));

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));
  storage::Vmoid owned_vmoid;
  ASSERT_OK(client.value()->BlockAttachVmo(vmo, &owned_vmoid));
  vmoid_t vmoid = owned_vmoid.TakeId();

  BlockFifoRequest requests[] = {
      {.command = {.opcode = BLOCK_OPCODE_WRITE},
       .vmoid = vmoid,
       .length = 1,
       .vmo_offset = 0,
       .dev_offset = 0},
      {.command = {.opcode = BLOCK_OPCODE_FLUSH}},
      {.command = {.opcode = BLOCK_OPCODE_WRITE, .flags = BLOCK_IO_FLAG_PRE_BARRIER},
       .vmoid = vmoid,
       .length = 1,
       .vmo_offset = 0,
       .dev_offset = 1},
  };
  for (BlockFifoRequest& request : requests) {
    EXPECT_OK(client.value()->FifoTransaction(&request, 1));
  }

  std::vector<SubmittedRequest> submitted;
  driver_test().RunInDriverContext(
      [&](TestBlockDriver& driver) { submitted = driver.backend().submitted_requests(); });
  ASSERT_NO_FATAL_FAILURE(CheckInspectCounters({.write_ops = 2, .flush_ops = 3, .write_kib = 2}));
  // Without VIRTIO_BLK_F_FLUSH, only the two write requests should be submitted.
  ASSERT_EQ(submitted.size(), 2u);
  EXPECT_EQ(submitted[0].type, uint32_t{VIRTIO_BLK_T_OUT});
  EXPECT_EQ(submitted[0].sector, 0u);
  EXPECT_EQ(submitted[1].type, uint32_t{VIRTIO_BLK_T_OUT});
  EXPECT_EQ(submitted[1].sector, 1u);
}

TEST_F(BlockDriverTest, FlushDoesNotWaitForInFlightWrite) {
  StartDriver();

  zx::result write_client = CreateClient();
  ASSERT_OK(write_client);
  zx::result flush_client = CreateClient();
  ASSERT_OK(flush_client);

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));
  storage::Vmoid owned_vmoid;
  ASSERT_OK(write_client.value()->BlockAttachVmo(vmo, &owned_vmoid));
  vmoid_t vmoid = owned_vmoid.TakeId();

  // Hold the write completion so a write stays in-flight while the flush runs.
  sync_completion_t write_submitted;
  driver_test().RunInDriverContext(
      [&](TestBlockDriver& driver) { driver.backend().HoldNextCompletions(1, &write_submitted); });

  zx_status_t write_status = ZX_ERR_INTERNAL;
  std::thread write_thread([&] {
    BlockFifoRequest write_req = {
        .command = {.opcode = BLOCK_OPCODE_WRITE},
        .vmoid = vmoid,
        .length = 1,
        .vmo_offset = 0,
        .dev_offset = 0,
    };
    write_status = write_client.value()->FifoTransaction(&write_req, 1);
  });

  EXPECT_OK(sync_completion_wait(&write_submitted, ZX_TIME_INFINITE));

  // Flush only flushes already-completed requests and must not block on the in-flight write.
  // Issue a second flush on the same session while the write is still held so we also verify the
  // first flush's SubmitBlockServerRequest() returned instead of blocking after submission.
  BlockFifoRequest flush_req = {.command = {.opcode = BLOCK_OPCODE_FLUSH}};
  EXPECT_OK(flush_client.value()->FifoTransaction(&flush_req, 1));
  EXPECT_OK(flush_client.value()->FifoTransaction(&flush_req, 1));

  std::vector<SubmittedRequest> submitted;
  driver_test().RunInDriverContext(
      [&](TestBlockDriver& driver) { submitted = driver.backend().submitted_requests(); });

  zx::result<> stop_result = StopDriver();
  write_thread.join();
  ASSERT_OK(stop_result);

  ASSERT_EQ(submitted.size(), 3u);
  EXPECT_EQ(submitted[0].type, uint32_t{VIRTIO_BLK_T_OUT});
  EXPECT_EQ(submitted[0].sector, 0u);
  EXPECT_EQ(submitted[1].type, uint32_t{VIRTIO_BLK_T_FLUSH});
  EXPECT_EQ(submitted[2].type, uint32_t{VIRTIO_BLK_T_FLUSH});

  EXPECT_STATUS(write_status, ZX_ERR_IO_NOT_PRESENT);
  ASSERT_NO_FATAL_FAILURE(CheckInspectCounters({.flush_ops = 2}));
}

TEST_F(BlockDriverTest, ShutdownWhileRequestWaitsForRequestSlot) {
  StartDriver();

  zx::result client = CreateClient();
  ASSERT_OK(client);

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));
  storage::Vmoid owned_vmoid;
  ASSERT_OK(client.value()->BlockAttachVmo(vmo, &owned_vmoid));
  vmoid_t vmoid = owned_vmoid.TakeId();

  // Hold the completion of every request slot the driver has.
  sync_completion_t all_slots_in_flight;
  driver_test().RunInDriverContext([&](TestBlockDriver& driver) {
    driver.backend().HoldNextCompletions(kBlkReqCount, &all_slots_in_flight);
  });

  // Submit one more write than the driver has request slots. The device holds every
  // completion, so the last write blocks in AllocateRequestContext() inside OnRequests().
  // This exercises the shutdown path where Release() tears down BlockServer while a session
  // thread still has to take block_server_lock_ to send an error reply.
  zx_status_t io_status = ZX_ERR_INTERNAL;
  std::thread io_thread([&] {
    std::vector<BlockFifoRequest> requests(kBlkReqCount + 1,
                                           BlockFifoRequest{
                                               .command = {.opcode = BLOCK_OPCODE_WRITE},
                                               .vmoid = vmoid,
                                               .length = 1,
                                               .vmo_offset = 0,
                                               .dev_offset = 0,
                                           });
    io_status = client.value()->FifoTransaction(requests.data(), requests.size());
  });

  EXPECT_OK(sync_completion_wait(&all_slots_in_flight, ZX_TIME_INFINITE));

  std::vector<SubmittedRequest> submitted;
  driver_test().RunInDriverContext(
      [&](TestBlockDriver& driver) { submitted = driver.backend().submitted_requests(); });
  EXPECT_EQ(submitted.size(), kBlkReqCount);

  // StopDriver() invokes BlockDriver::Stop() -> BlockDevice::Release(), which destroys
  // backend_ and must complete without deadlocking on block_server_lock_ or txn_lock_.
  zx::result<> stop_result = StopDriver();
  io_thread.join();
  ASSERT_OK(stop_result);

  EXPECT_STATUS(io_status, ZX_ERR_IO_NOT_PRESENT);
  ASSERT_NO_FATAL_FAILURE(CheckInspectCounters({}));
}

TEST_F(BlockDriverTest, NodeToken) {
  zx::event token;
  ASSERT_OK(zx::event::create(0, &token));
  zx::event token_copy;
  ASSERT_OK(token.duplicate(ZX_RIGHT_SAME_RIGHTS, &token_copy));

  StartDriverWithNodeToken(std::move(token));

  zx::result connect_result =
      driver_test().Connect<fuchsia_hardware_block_volume::Service::Token>();
  ASSERT_OK(connect_result);

  fidl::SyncClient<fuchsia_driver_token::NodeToken> client(std::move(connect_result.value()));

  auto get_result = client->Get();

  ASSERT_OK(get_result);

  zx_info_handle_basic_t info1, info2;
  ASSERT_EQ(token_copy.get_info(ZX_INFO_HANDLE_BASIC, &info1, sizeof(info1), nullptr, nullptr),
            ZX_OK);
  ASSERT_EQ(
      get_result->token().get_info(ZX_INFO_HANDLE_BASIC, &info2, sizeof(info2), nullptr, nullptr),
      ZX_OK);
  ASSERT_EQ(info1.koid, info2.koid);
}

TEST_F(BlockDriverTest, UnalignedVmoOffset) {
  StartDriver();

  zx::result client = CreateClient();
  ASSERT_OK(client);

  fuchsia_storage_block::wire::BlockInfo info;
  ASSERT_OK(client.value()->BlockGetInfo(&info));

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(static_cast<uint64_t>(zx_system_get_page_size()) * 2, 0, &vmo));

  storage::Vmoid owned_vmoid;
  EXPECT_OK(client.value()->BlockAttachVmo(vmo, &owned_vmoid));
  vmoid_t vmoid = owned_vmoid.TakeId();

  // Use an offset of 1 block. With kBlkSize=1024, this translates to 1024 byte offset.
  BlockFifoRequest request = {.command = {.opcode = BLOCK_OPCODE_READ},
                              .vmoid = vmoid,
                              .length = 1,
                              .vmo_offset = 1,
                              .dev_offset = 0};

  FakeBackendForBlock::last_data_offset_ = 0xCAFE;

  EXPECT_OK(client.value()->FifoTransaction(&request, 1));

  EXPECT_EQ(FakeBackendForBlock::last_data_offset_, 1024ul);
}

TEST_F(BlockDriverTest, MapperService) {
  StartDriver();

  zx::result connect_result =
      driver_test().Connect<fuchsia_hardware_block_volume::Service::Mapper>();
  ASSERT_OK(connect_result);

  fidl::SyncClient<fuchsia_storage_block::Mapper> client(std::move(connect_result.value()));
  auto [session_client, session_server] =
      fidl::Endpoints<fuchsia_storage_block::MapperSession>::Create();

  zx::vmo mapping_vmo;
  ASSERT_OK(zx::vmo::create(512 * 1024, 0, &mapping_vmo));

  fuchsia_storage_block::MapperOpenSessionRequest request;
  request.session(std::move(session_server));
  request.mapping_vmo(std::move(mapping_vmo));
  auto open_result = client->OpenSession(std::move(request));
  ASSERT_OK(open_result);
}

TEST_F(BlockDriverTest, ConnectMapper) {
  StartDriver();

  auto [volume_client, volume_server] = fidl::Endpoints<fuchsia_storage_block::Block>::Create();
  driver_test().RunInDriverContext([&](TestBlockDriver& driver) {
    driver.block_device().ServeRequests(std::move(volume_server));
  });

  fidl::SyncClient<fuchsia_storage_block::Block> block_client(std::move(volume_client));
  auto [mapper_client, mapper_server] = fidl::Endpoints<fuchsia_storage_block::Mapper>::Create();
  auto connect_result = block_client->ConnectMapper(std::move(mapper_server));
  ASSERT_OK(connect_result);

  auto [session_client, session_server] =
      fidl::Endpoints<fuchsia_storage_block::MapperSession>::Create();

  zx::vmo mapping_vmo;
  ASSERT_OK(zx::vmo::create(512 * 1024, 0, &mapping_vmo));

  fidl::SyncClient<fuchsia_storage_block::Mapper> sync_mapper_client(std::move(mapper_client));
  fuchsia_storage_block::MapperOpenSessionRequest request;
  request.session(std::move(session_server));
  request.mapping_vmo(std::move(mapping_vmo));
  auto open_result = sync_mapper_client->OpenSession(std::move(request));
  ASSERT_OK(open_result);
}

TEST_F(BlockDriverTest, InspectIoCounters) {
  StartDriver();

  zx::result client = CreateClient();
  ASSERT_OK(client);

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size() * 3, 0, &vmo));
  storage::Vmoid owned_vmoid;
  ASSERT_OK(client.value()->BlockAttachVmo(vmo, &owned_vmoid));
  vmoid_t vmoid = owned_vmoid.TakeId();

  IssueAllOpTypes(*client.value(), vmoid, ZX_OK, /*read_len=*/1, /*write_len=*/2, /*trim_len=*/3);

  ASSERT_NO_FATAL_FAILURE(CheckInspectCounters({
      .read_ops = 1,
      .write_ops = 1,
      .flush_ops = 1,
      .trim_ops = 1,
      .read_kib = kBlkSize / 1024,
      .write_kib = (2 * kBlkSize) / 1024,
      .trim_kib = (3 * kBlkSize) / 1024,
  }));
}

TEST_F(BlockDriverTest, InspectIoErrorCounters) {
  StartDriver(VIRTIO_BLK_S_IOERR);

  zx::result client = CreateClient();
  ASSERT_OK(client);

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size() * 2, 0, &vmo));
  storage::Vmoid owned_vmoid;
  ASSERT_OK(client.value()->BlockAttachVmo(vmo, &owned_vmoid));
  vmoid_t vmoid = owned_vmoid.TakeId();

  IssueAllOpTypes(*client.value(), vmoid, ZX_ERR_IO);

  ASSERT_NO_FATAL_FAILURE(CheckInspectCounters({
      .read_errors = 1,
      .write_errors = 1,
      .flush_errors = 1,
      .trim_errors = 1,
  }));
}

TEST_F(BlockDriverTest, InspectExcludedErrorsNotCounted) {
  StartDriver(VIRTIO_BLK_S_UNSUPP);

  zx::result client = CreateClient();
  ASSERT_OK(client);

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size() * 2, 0, &vmo));
  storage::Vmoid owned_vmoid;
  ASSERT_OK(client.value()->BlockAttachVmo(vmo, &owned_vmoid));
  vmoid_t vmoid = owned_vmoid.TakeId();

  IssueAllOpTypes(*client.value(), vmoid, ZX_ERR_NOT_SUPPORTED);

  BlockFifoRequest oob_read_req = {.command = {.opcode = BLOCK_OPCODE_READ},
                                   .vmoid = vmoid,
                                   .length = 1,
                                   .dev_offset = kCapacity};
  EXPECT_EQ(client.value()->FifoTransaction(&oob_read_req, 1), ZX_ERR_OUT_OF_RANGE);

  ASSERT_NO_FATAL_FAILURE(CheckInspectCounters({}));
}

TEST_F(BlockDriverTest, SpuriousNonHeadUsedIdIgnored) {
  std::unique_ptr<block_client::RemoteBlockDevice> client;
  vmoid_t vmoid;
  ASSERT_NO_FATAL_FAILURE(StartDriverWithClient(&client, &vmoid));

  // Inject the active chain's non-head data descriptor before the real head completion so freeing
  // before matching pending_txn_list_ would break the in-flight chain.
  driver_test().RunInDriverContext([](TestBlockDriver& driver) {
    driver.backend().MutateNextChain([&driver](uint16_t head, std::span<vring_desc> descs) {
      driver.backend().PrependSpuriousUsedId(descs[head].next);
    });
  });

  BlockFifoRequest request = {.command = {.opcode = BLOCK_OPCODE_READ},
                              .vmoid = vmoid,
                              .length = 1,
                              .vmo_offset = kVmoOffsetBlocks,
                              .dev_offset = 0};
  EXPECT_OK(client->FifoTransaction(&request, 1));
  EXPECT_OK(client->FifoTransaction(&request, 1));
}

TEST_F(BlockDriverTest, OutOfBoundsChainedDescNextFailsTransaction) {
  std::unique_ptr<block_client::RemoteBlockDevice> client;
  vmoid_t vmoid;
  ASSERT_NO_FATAL_FAILURE(StartDriverWithClient(&client, &vmoid));

  driver_test().RunInDriverContext([](TestBlockDriver& driver) {
    driver.backend().MutateNextChain(
        [](uint16_t head, std::span<vring_desc> descs) { descs[head].next = kRingSize; });
  });

  BlockFifoRequest request = {.command = {.opcode = BLOCK_OPCODE_READ},
                              .vmoid = vmoid,
                              .length = 1,
                              .vmo_offset = kVmoOffsetBlocks,
                              .dev_offset = 0};
  EXPECT_STATUS(client->FifoTransaction(&request, 1), ZX_ERR_IO);
  EXPECT_OK(client->FifoTransaction(&request, 1));
}

TEST_F(BlockDriverTest, CyclicDescChainTerminatesAndFailsTransaction) {
  std::unique_ptr<block_client::RemoteBlockDevice> client;
  vmoid_t vmoid;
  ASSERT_NO_FATAL_FAILURE(StartDriverWithClient(&client, &vmoid));

  driver_test().RunInDriverContext([](TestBlockDriver& driver) {
    driver.backend().MutateNextChain(
        [](uint16_t head, std::span<vring_desc> descs) { descs[head].next = head; });
  });

  BlockFifoRequest request = {.command = {.opcode = BLOCK_OPCODE_READ},
                              .vmoid = vmoid,
                              .length = 1,
                              .vmo_offset = kVmoOffsetBlocks,
                              .dev_offset = 0};
  EXPECT_STATUS(client->FifoTransaction(&request, 1), ZX_ERR_IO);
  EXPECT_OK(client->FifoTransaction(&request, 1));
}

FUCHSIA_DRIVER_EXPORT2(TestBlockDriver);

}  // anonymous namespace
