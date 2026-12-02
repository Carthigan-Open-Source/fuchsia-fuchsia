// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <assert.h>
#include <lib/magma_service/test_util/platform_msd_device_helper.h>

#include <limits>

#include <gtest/gtest.h>

#include "src/graphics/drivers/msd-vsi-vip/src/instructions.h"
#include "src/graphics/drivers/msd-vsi-vip/src/msd_vsi_device.h"
#include "src/graphics/drivers/msd-vsi-vip/tests/mock/mock_mapped_batch.h"

static inline uint32_t to_uint32(uint64_t val) {
  assert(val <= std::numeric_limits<uint32_t>::max());
  return static_cast<uint32_t>(val);
}

class TestEvents : public ::testing::Test {
 public:
  static constexpr uint32_t kAddressSpaceIndex = 1;

  void SetUp() override {
    constexpr bool kEnableSuspend = true;
    device_ = MsdVsiDevice::Create(GetTestDeviceHandle(), kEnableSuspend);
    EXPECT_NE(device_, nullptr);

    address_space_owner_ = std::make_unique<AddressSpaceOwner>(device_->GetBusMapper());
    address_space_ = AddressSpace::Create(address_space_owner_.get(), kAddressSpaceIndex);
    EXPECT_NE(address_space_, nullptr);
    device_->page_table_arrays()->AssignAddressSpace(kAddressSpaceIndex, address_space_.get());
    std::weak_ptr<MsdVsiConnection> connection;
    context_ = MsdVsiContext::Create(connection, address_space_, device_->GetRingbuffer());
    EXPECT_NE(context_, nullptr);
  }

 protected:
  // Usually the MsdVsiDevice would be the AddressSpaceOwner, however its implementation
  // of |AddressSpaceReleased| would throw an assert when it attempts to free the page
  // table slot.
  class AddressSpaceOwner : public AddressSpace::Owner {
   public:
    AddressSpaceOwner(magma::PlatformBusMapper* bus_mapper) : bus_mapper_(bus_mapper) {}
    virtual ~AddressSpaceOwner() = default;

    void AddressSpaceReleased(AddressSpace* address_space) override {}

    magma::PlatformBusMapper* GetBusMapper() override { return bus_mapper_; }

   private:
    magma::PlatformBusMapper* bus_mapper_;
  };

  void StopRingbuffer() {
    device_->StopRingbuffer();

    auto start = std::chrono::high_resolution_clock::now();
    while (!device_->IsIdle() && std::chrono::duration_cast<std::chrono::milliseconds>(
                                     std::chrono::high_resolution_clock::now() - start)
                                         .count() < 1000) {
      std::this_thread::sleep_for(std::chrono::milliseconds(1));
    }
    auto reg = registers::IdleState::Get().ReadFrom(device_->register_io());
    EXPECT_EQ(0x7FFFFFFFu, reg.reg_value());
  }

  // The address space owner needs to be destroyed last, as the address space destructor
  // will call into the address space owner, and the device may be the one dropping the
  // last address space reference. Usually this is not an issue as the device would also
  // be the address space owner, but in this case we want to override that functionality.
  std::unique_ptr<AddressSpaceOwner> address_space_owner_;
  std::unique_ptr<MsdVsiDevice> device_;
  std::shared_ptr<AddressSpace> address_space_;
  std::shared_ptr<MsdVsiContext> context_;
};

TEST_F(TestEvents, AllocAndFree) {
  for (unsigned int i = 0; i < 2; i++) {
    uint32_t event_ids[MsdVsiDevice::kNumEvents] = {};
    for (unsigned int j = 0; j < MsdVsiDevice::kNumEvents; j++) {
      ASSERT_TRUE(device_->AllocInterruptEvent(false /* free_on_complete */, &event_ids[j]));
    }
    // We should have no events left.
    uint32_t id;
    ASSERT_FALSE(device_->AllocInterruptEvent(false /* free_on_complete */, &id));

    ASSERT_FALSE(device_->CompleteInterruptEvent(0));  // Not yet submitted.

    for (unsigned int j = 0; j < MsdVsiDevice::kNumEvents; j++) {
      ASSERT_TRUE(device_->FreeInterruptEvent(event_ids[j]));
    }
    ASSERT_FALSE(device_->FreeInterruptEvent(0));    // Already freed.
    ASSERT_FALSE(device_->FreeInterruptEvent(100));  // Out of bounds.
  }
  ASSERT_FALSE(device_->CompleteInterruptEvent(0));  // Not yet allocated.
}

TEST_F(TestEvents, WriteSameEvent) {
  // We need to load the address space as we are writing to the ringbuffer directly,
  // rather than via SubmitCommandBuffer.
  ASSERT_TRUE(device_->LoadInitialAddressSpace(context_, kAddressSpaceIndex));
  ASSERT_TRUE(device_->StartRingbuffer(context_));

  uint32_t event_id;
  ASSERT_TRUE(device_->AllocInterruptEvent(false /* free_on_complete */, &event_id));

  auto mapped_batch = std::make_unique<MockMappedBatch>(nullptr);
  ASSERT_TRUE(device_->WriteInterruptEvent(event_id, std::move(mapped_batch), address_space_));

  // Writing the event again should fail as it is still pending.
  mapped_batch = std::make_unique<MockMappedBatch>(nullptr);
  ASSERT_FALSE(device_->WriteInterruptEvent(event_id, std::move(mapped_batch), address_space_));

  ASSERT_TRUE(device_->CompleteInterruptEvent(event_id));

  // Now that the event completed, writing should succeed.
  mapped_batch = std::make_unique<MockMappedBatch>(nullptr);
  ASSERT_TRUE(device_->WriteInterruptEvent(event_id, std::move(mapped_batch), address_space_));
}

TEST_F(TestEvents, WriteUnorderedEventIds) {
  // We need to load the address space as we are writing to the ringbuffer directly,
  // rather than via SubmitCommandBuffer.
  ASSERT_TRUE(device_->LoadInitialAddressSpace(context_, kAddressSpaceIndex));
  ASSERT_TRUE(device_->StartRingbuffer(context_));

  auto& ringbuffer = device_->ringbuffer_;
  uint64_t rb_gpu_addr;
  ASSERT_TRUE(context_->exec_address_space()->GetRingbufferGpuAddress(&rb_gpu_addr));

  // Allocate the maximum number of interrupt events, and corresponding semaphores.
  uint32_t event_ids[MsdVsiDevice::kNumEvents] = {};
  std::unique_ptr<magma::PlatformSemaphore> semaphores[MsdVsiDevice::kNumEvents] = {};
  for (unsigned int i = 0; i < MsdVsiDevice::kNumEvents; i++) {
    ASSERT_TRUE(device_->AllocInterruptEvent(true /* free_on_complete */, &event_ids[i]));
    auto semaphore = magma::PlatformSemaphore::Create();
    ASSERT_NE(semaphore, nullptr);
    semaphores[i] = std::move(semaphore);
  }

  uint32_t prev_wait_link = ringbuffer->SubtractOffset(kWaitLinkDwords * sizeof(uint32_t));
  // We will link to the end of the ringbuffer, where we are adding new events.
  uint32_t rb_link_addr = to_uint32(rb_gpu_addr) + ringbuffer->tail();

  // Write event ids in reverse order, so we can test when it does not match batch sequence order.
  for (unsigned i = MsdVsiDevice::kNumEvents; i-- > 0;) {
    auto copy = semaphores[i]->Clone();
    ASSERT_NE(copy, nullptr);
    auto mapped_batch = std::make_unique<MockMappedBatch>(std::move(copy));
    ASSERT_TRUE(
        device_->WriteInterruptEvent(event_ids[i], std::move(mapped_batch), address_space_));
  }

  ASSERT_TRUE(device_->AddRingbufferWaitLink());

  // Link the ringbuffer to the newly written events.
  uint32_t num_new_rb_instructions = MsdVsiDevice::kNumEvents + 2;  // Add 2 for WAIT-LINK.
  device_->LinkRingbuffer(prev_wait_link, rb_link_addr, num_new_rb_instructions /* prefetch */);

  // Start the device thread.
  device_->StartDeviceThread();

  constexpr uint64_t kTimeoutMs = 5000;
  for (unsigned int j = 0; j < MsdVsiDevice::kNumEvents; j++) {
    ASSERT_EQ(MAGMA_STATUS_OK, semaphores[j]->Wait(kTimeoutMs).get());
  }

  StopRingbuffer();
}

TEST_F(TestEvents, Submit) {
  device_->StartDeviceThread();

  // Each EVENT WAIT LINK takes 24 bytes, so this should test the ringbuffer wrapping ~5 times.
  for (int i = 0; i < 1000; i++) {
    auto semaphore = magma::PlatformSemaphore::Create();
    ASSERT_NE(semaphore, nullptr);

    std::vector<std::shared_ptr<magma::PlatformSemaphore>> wait_semaphores;
    std::vector<std::shared_ptr<magma::PlatformSemaphore>> signal_semaphores;
    signal_semaphores.emplace_back(semaphore->Clone());

    auto batch = std::make_unique<EventBatch>(context_, wait_semaphores, signal_semaphores);
    ASSERT_EQ(MAGMA_STATUS_OK, device_->SubmitBatch(std::move(batch), false /* do_flush */).get());

    constexpr uint64_t kTimeoutMs = 1000;
    ASSERT_EQ(MAGMA_STATUS_OK, semaphore->Wait(kTimeoutMs).get());
  }

  {
    // The ringbuffer should be in WAIT-LINK until we explicitly stop it.
    auto reg = registers::IdleState::Get().ReadFrom(device_->register_io());
    EXPECT_NE(0x7FFFFFFFu, reg.reg_value());
  }

  StopRingbuffer();
}

// Verifies that a pre-reset interrupt packet left queued on device_port_ is safely ignored after
// Reset() and that the interrupt is re-armed for subsequent batches.
TEST_F(TestEvents, StaleInterruptAfterReset) {
  constexpr uint32_t kWaitLinkDwords = 4;

  ASSERT_TRUE(device_->LoadInitialAddressSpace(context_, kAddressSpaceIndex));
  ASSERT_TRUE(device_->StartRingbuffer(context_));

  auto* ringbuffer = device_->ringbuffer_.get();
  uint64_t rb_gpu_addr;
  ASSERT_TRUE(context_->exec_address_space()->GetRingbufferGpuAddress(&rb_gpu_addr));

  uint32_t event_id;
  ASSERT_TRUE(device_->AllocInterruptEvent(true /* free_on_complete */, &event_id));

  uint32_t prev_wait_link = ringbuffer->SubtractOffset(kWaitLinkDwords * sizeof(uint32_t));
  uint32_t rb_link_addr = to_uint32(rb_gpu_addr) + ringbuffer->tail();

  auto stale_semaphore = magma::PlatformSemaphore::Create();
  ASSERT_NE(stale_semaphore, nullptr);
  auto mapped_batch = std::make_unique<MockMappedBatch>(stale_semaphore->Clone());
  ASSERT_TRUE(device_->WriteInterruptEvent(event_id, std::move(mapped_batch), address_space_));
  ASSERT_TRUE(device_->AddRingbufferWaitLink());

  // Link the ringbuffer so hardware executes the EVENT and queues an interrupt packet on
  // device_port_ while the device thread is not running.
  constexpr uint32_t kNumNewInstructions = 1 + 2;  // EVENT + WAIT-LINK.
  device_->LinkRingbuffer(prev_wait_link, rb_link_addr, kNumNewInstructions /* prefetch */);

  // Deterministically wait for the pre-reset interrupt packet on device_port_.
  constexpr uint64_t kTimeoutMs = 1000;
  uint64_t key = 0;
  uint64_t timestamp = 0;
  ASSERT_EQ(MAGMA_STATUS_OK, device_->device_port_->Wait(&key, kTimeoutMs, &timestamp).get());
  ASSERT_EQ(device_->interrupt_->global_id(), key);

  // Reset hardware before handling the pre-reset interrupt packet, clearing hardware IrqAck.
  device_->Reset();

  // Handling the stale packet should see IrqAck == 0, ignore it, and re-arm the interrupt.
  device_->HandleInterrupt(timestamp);
  EXPECT_EQ(1u, device_->num_empty_interrupts_.load());

  // Start the device thread and verify a normal post-reset batch completes on the re-armed IRQ.
  device_->StartDeviceThread();

  auto post_reset_semaphore = magma::PlatformSemaphore::Create();
  ASSERT_NE(post_reset_semaphore, nullptr);
  std::vector<std::shared_ptr<magma::PlatformSemaphore>> wait_semaphores;
  std::vector<std::shared_ptr<magma::PlatformSemaphore>> signal_semaphores;
  signal_semaphores.emplace_back(post_reset_semaphore->Clone());

  auto batch = std::make_unique<EventBatch>(context_, wait_semaphores, signal_semaphores);
  ASSERT_EQ(MAGMA_STATUS_OK, device_->SubmitBatch(std::move(batch), false /* do_flush */).get());

  ASSERT_EQ(MAGMA_STATUS_OK, post_reset_semaphore->Wait(kTimeoutMs).get());

  StopRingbuffer();
}

// Verifies that QuerySram is serialized on the device thread, rejected while hardware events are
// in flight, and succeeds once in-flight work finishes.
TEST_F(TestEvents, QuerySramFailsWhileBatchInflight) {
  if (!device_->HasAxiSram()) {
    GTEST_SKIP();
  }

  constexpr uint32_t kWaitLinkDwords = 4;

  ASSERT_TRUE(device_->LoadInitialAddressSpace(context_, kAddressSpaceIndex));
  ASSERT_TRUE(device_->StartRingbuffer(context_));

  auto* ringbuffer = device_->ringbuffer_.get();
  uint64_t rb_gpu_addr;
  ASSERT_TRUE(context_->exec_address_space()->GetRingbufferGpuAddress(&rb_gpu_addr));

  // Allocate and write an event without linking it yet so it stays in flight while QuerySram runs.
  uint32_t event_id;
  ASSERT_TRUE(device_->AllocInterruptEvent(true /* free_on_complete */, &event_id));

  uint32_t prev_wait_link = ringbuffer->SubtractOffset(kWaitLinkDwords * sizeof(uint32_t));
  uint32_t rb_link_addr = to_uint32(rb_gpu_addr) + ringbuffer->tail();

  auto semaphore = magma::PlatformSemaphore::Create();
  ASSERT_NE(semaphore, nullptr);
  std::vector<std::shared_ptr<magma::PlatformSemaphore>> wait_semaphores;
  std::vector<std::shared_ptr<magma::PlatformSemaphore>> signal_semaphores;
  signal_semaphores.emplace_back(semaphore->Clone());
  auto mapped_batch = std::make_unique<EventBatch>(context_, wait_semaphores, signal_semaphores);
  uint32_t seq_num = device_->sequencer_->next_sequence_number();
  mapped_batch->SetSequenceNumber(seq_num);
  device_->progress_->Submitted(seq_num, std::chrono::steady_clock::now());
  ASSERT_TRUE(device_->WriteInterruptEvent(event_id, std::move(mapped_batch), address_space_));
  ASSERT_TRUE(device_->AddRingbufferWaitLink());

  // Start the device thread so QuerySram dispatches QuerySramRequest onto device_thread_.
  device_->StartDeviceThread();

  zx::vmo sram;
  EXPECT_EQ(MAGMA_STATUS_ACCESS_DENIED, device_->QuerySram(&sram));
  EXPECT_FALSE(sram.is_valid());

  // Link the ringbuffer so hardware executes the event and device_thread_ frees it on interrupt.
  constexpr uint32_t kNumNewInstructions = 1 + 2;  // EVENT + WAIT-LINK.
  device_->LinkRingbuffer(prev_wait_link, rb_link_addr, kNumNewInstructions /* prefetch */);

  constexpr uint64_t kTimeoutMs = 1000;
  ASSERT_EQ(MAGMA_STATUS_OK, semaphore->Wait(kTimeoutMs).get());

  // Once the in-flight event completes, QuerySram should succeed.
  EXPECT_EQ(MAGMA_STATUS_OK, device_->QuerySram(&sram));
  EXPECT_TRUE(sram.is_valid());

  // A second QuerySram while the first VMO is still held should fail, and succeed after release.
  zx::vmo sram2;
  EXPECT_EQ(MAGMA_STATUS_ACCESS_DENIED, device_->QuerySram(&sram2));

  sram.reset();
  EXPECT_EQ(MAGMA_STATUS_OK, device_->QuerySram(&sram2));
  EXPECT_TRUE(sram2.is_valid());

  ASSERT_TRUE(device_->Shutdown());
}

// Verifies that pending and late QuerySram requests fail cleanly when DeviceThreadLoop exits.
TEST_F(TestEvents, QuerySramUnblocksOnShutdown) {
  // Prevent DeviceThreadLoop from processing requests so the queued request is unblocked by the
  // exit handler.
  device_->stop_device_thread_ = true;

  auto sram = std::make_shared<zx::vmo>();
  auto request = std::make_unique<MsdVsiDevice::QuerySramRequest>(sram);
  auto reply = request->GetReply();
  device_->EnqueueDeviceRequest(std::move(request));

  device_->StartDeviceThread();
  EXPECT_EQ(MAGMA_STATUS_INTERNAL_ERROR, reply->Wait().get());
  EXPECT_FALSE(sram->is_valid());

  // A subsequent QuerySram enqueued after DeviceThreadLoop has exited (while device_thread_ is
  // still joinable) must fail immediately rather than blocking.
  zx::vmo late_sram;
  EXPECT_EQ(MAGMA_STATUS_INTERNAL_ERROR, device_->QuerySram(&late_sram));
  EXPECT_FALSE(late_sram.is_valid());
}
