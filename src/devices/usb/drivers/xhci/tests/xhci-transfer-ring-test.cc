// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/xhci/xhci-transfer-ring.h"

#include <lib/dma-buffer/buffer.h>
#include <zircon/errors.h>
#include <zircon/syscalls.h>
#include <zircon/types.h>

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <memory>
#include <utility>

#include <fake-dma-buffer/fake-dma-buffer.h>
#include <fbl/auto_lock.h>
#include <fbl/intrusive_double_list.h>

#include "src/devices/usb/drivers/xhci/tests/test-env.h"
#include "src/devices/usb/drivers/xhci/xhci-event-ring.h"

namespace usb_xhci {

class TransferRingHarness : public ::testing::Test {
 public:
  void SetUp() override {
    ASSERT_TRUE(driver_test()
                    .StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
                      xhci_config::Config fake_config;
                      fake_config.enable_suspend() = false;
                      args.config(fake_config.ToVmo());
                    })
                    .is_ok());
    ASSERT_OK(driver_test().driver()->TestInit(this));
  }

  void TearDown() override { ASSERT_TRUE(driver_test().StopDriver().is_ok()); }

  fdf_testing::ForegroundDriverTest<EmptyTestConfig>& driver_test() { return driver_test_; }
  TransferRing* ring() { return ring_; }
  void SetRing(TransferRing* ring) { ring_ = ring; }
  EventRing& event_ring() { return event_ring_; }

 private:
  fdf_testing::ForegroundDriverTest<EmptyTestConfig> driver_test_;
  EventRing event_ring_;
  TransferRing* ring_;
};

// UsbXhci Methods
zx::result<> UsbXhci::Init(std::unique_ptr<dma_buffer::BufferFactory> buffer_factory) {
  buffer_factory_ = std::move(buffer_factory);

  fbl::AllocChecker ac;
  interrupters_ = fbl::MakeArray<Interrupter>(&ac, 1);
  if (!ac.check()) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }
  max_slots_ = 32;
  auto device_states = fbl::MakeArray<fbl::RefPtr<DeviceState>>(&ac, max_slots_);
  if (!ac.check()) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }
  for (size_t i = 0; i < max_slots_; i++) {
    device_states[i] = fbl::MakeRefCounted<DeviceState>(static_cast<uint32_t>(i), this);
    fbl::AutoLock l(&device_states[i]->transaction_lock());
    for (size_t c = 0; c < max_slots_; c++) {
      zx_status_t status = device_states[i]->InitEndpoint(
          static_cast<uint8_t>(c), &GetTestHarness<TransferRingHarness>()->event_ring(), nullptr);
      if (status != ZX_OK) {
        return zx::error(status);
      }
    }
  }
  InitDeviceState(std::move(device_states));

  auto state0 = GetDeviceState(0);
  fbl::AutoLock l(&state0->transaction_lock());
  GetTestHarness<TransferRingHarness>()->SetRing(&state0->GetEndpoint(0).transfer_ring());
  return zx::ok();
}

void UsbXhci::UsbHciRequestQueue(usb_request_t* usb_request,
                                 const usb_request_complete_callback_t* complete_cb) {}

uint64_t UsbXhci::UsbHciGetCurrentFrame() { return 0; }

zx_status_t UsbXhci::UsbHciCancelAll(uint32_t device_id, uint8_t ep_address) {
  return ZX_ERR_NOT_SUPPORTED;
}

// EventRing Methods
namespace {
std::atomic<size_t> g_remove_pressure_calls{0};
}  // namespace

zx_status_t EventRing::AddSegmentIfNone() { return ZX_OK; }

// NOLINTNEXTLINE(readability-convert-member-functions-to-static)
void EventRing::RemovePressure() {
  g_remove_pressure_calls.fetch_add(1, std::memory_order_relaxed);
}

TEST_F(TransferRingHarness, EmptyShortTransferTest) {
  auto ring = this->ring();
  ASSERT_EQ(ring->HandleShortPacket(nullptr, 0, nullptr), ZX_ERR_IO);
}

TEST_F(TransferRingHarness, CorruptedTransferRingShortTransferTest) {
  auto ring = this->ring();
  Normal trb;
  {
    auto context = ring->AllocateContext();
    ASSERT_OK(ring->AddTRB(trb, std::move(context)));
  }
  ASSERT_EQ(ring->HandleShortPacket(nullptr, 0, nullptr), ZX_ERR_IO);
  ring->TakePendingTRBs();
}

TEST_F(TransferRingHarness, MultiPageShortTransferTest) {
  constexpr size_t kNumTrbs = 510;
  constexpr size_t kTrbLength = 20;
  constexpr size_t kShortLength = 4;

  auto ring = this->ring();
  TRB* first = nullptr;
  TRB* last;
  for (size_t i = 0; i < kNumTrbs; i++) {
    TRB* ptr;
    ASSERT_OK(ring->AllocateTRB(&ptr, nullptr));
    if (first == nullptr) {
      first = ptr;
    }
    Control::FromTRB(ptr).set_Type(Control::Normal).ToTrb(ptr);
    static_cast<Normal*>(ptr)->set_LENGTH(kTrbLength);
    last = ptr;
  }

  auto ctx = ring->AllocateContext();
  ASSERT_OK(ring->AssignContext(last, ctx, first));
  EXPECT_EQ(ctx, nullptr);

  TRB* last_trb;
  ASSERT_OK(ring->HandleShortPacket(last - 1, kShortLength, &last_trb));
  EXPECT_EQ(last_trb, last);

  std::unique_ptr<TRBContext> context;
  ASSERT_OK(ring->CompleteTRB(last, &context));
  EXPECT_EQ(context->short_transfer_len.value(), ((kNumTrbs - 1) * kTrbLength) - kShortLength);
  EXPECT_EQ(context->first_trb, first);
  EXPECT_EQ(context->trb, last);
}

TEST_F(TransferRingHarness, SetStall) {
  auto ring = this->ring();
  ASSERT_FALSE(ring->stalled());
  ring->set_stall(true);
  ASSERT_TRUE(ring->stalled());
  ring->set_stall(false);
  ASSERT_FALSE(ring->stalled());
}

TEST_F(TransferRingHarness, AllocateContiguousFailsIfNotEnoughContiguousPhysicalMemoryExists) {
  constexpr auto kOverAllocateAmount = 9001;
  auto ring = this->ring();
  ASSERT_EQ(ring->AllocateContiguous(kOverAllocateAmount).error_value(), ZX_ERR_NO_MEMORY);
}

TEST_F(TransferRingHarness, AllocateContiguousAllocatesContiguousBlocks) {
  auto ring = this->ring();
  constexpr size_t kContiguousCount = 42;
  constexpr size_t kIterationCount = 512;
  for (size_t i = 0; i < kIterationCount; i++) {
    auto result = ring->AllocateContiguous(kContiguousCount);
    ASSERT_TRUE(result.is_ok());
    ASSERT_EQ(result->trbs.size(), kContiguousCount);
    auto trb_start = result->trbs.data();
    for (size_t c = 0; c < kContiguousCount; c++) {
      ASSERT_NE(Control::FromTRB(trb_start + c).Type(), Control::Link);
    }
  }
}

TEST_F(TransferRingHarness, CanHandleConsecutiveLinks) {
  auto ring = this->ring();
  const size_t trb_per_segment = zx_system_get_page_size() / sizeof(TRB);
  // 1 TRB is the link TRB, and TransferRing::AllocInternal() will allocate if there's not 2
  // available TRBs.
  const size_t trb_per_segment_no_alloc = trb_per_segment - 3;
  std::deque<TRB*> pending_trbs;
  // Fill up a segment.
  for (size_t i = 0; i < trb_per_segment_no_alloc; i++) {
    auto context = ring->AllocateContext();
    TRBContext* ref = context.get();
    ASSERT_OK(ring->AddTRB(TRB(), std::move(context)));

    pending_trbs.emplace_back(ref->trb);
  }

  // Move the dequeue pointer forward two steps, to TRB 2.
  for (size_t i = 0; i < 3; i++) {
    std::unique_ptr<TRBContext> ctx;
    ring->CompleteTRB(pending_trbs.front(), &ctx);
    pending_trbs.pop_front();
  }

  // Finish filling up the segment. This will allocate a new link TRB (TRB 0) and we'll start
  // filling up a new segment.
  for (size_t i = 0; i < 4; i++) {
    auto context = ring->AllocateContext();
    TRBContext* ref = context.get();
    ASSERT_OK(ring->AddTRB(TRB(), std::move(context)));

    pending_trbs.emplace_back(ref->trb);
  }

  // Move the dequeue pointer forward again - to TRB 3.
  for (size_t i = 0; i < 1; i++) {
    std::unique_ptr<TRBContext> ctx;
    ring->CompleteTRB(pending_trbs.front(), &ctx);
    pending_trbs.pop_front();
  }

  // This will allocate a new link TRB at 1.
  for (size_t i = 0; i < trb_per_segment_no_alloc; i++) {
    auto context = ring->AllocateContext();
    TRBContext* ref = context.get();
    ASSERT_OK(ring->AddTRB(TRB(), std::move(context)));

    pending_trbs.emplace_back(ref->trb);
  }

  // At this stage, we have 3 TRB segments.
  // Segment 0 looks like this:
  // 0 // link to seg#1,0
  // 1 // link to seg#2,0
  // ...
  // 255 // link to seg#0,0
  //
  // Segment 1 looks like this:
  // 0
  // ...
  // 255 // link to seg#0,1
  //
  // Segment 2 looks like this:
  // 0
  // ...
  // 255 // link to seg#1,2
  //
  // Notice that there are two consecutive links here - one between seg#1,255 -> seg#0,1 and then
  // seg#0,1 -> seg#2,0.

  // Clean up all the pending TRBs.
  while (!pending_trbs.empty()) {
    std::unique_ptr<TRBContext> ctx;
    ASSERT_OK(ring->CompleteTRB(pending_trbs.front(), &ctx));
    pending_trbs.pop_front();
  }

  // Move through, allocating and deallocating TRBs.
  // This will eventually hit the consecutive links.
  for (size_t i = 0; i < 3 * trb_per_segment; i++) {
    auto context = ring->AllocateContext();
    TRBContext* ref = context.get();
    ASSERT_OK(ring->AddTRB(TRB(), std::move(context)));
    std::unique_ptr<TRBContext> ctx;
    ASSERT_OK(ring->CompleteTRB(ref->trb, &ctx));
  }
}

TEST_F(TransferRingHarness, Peek) {
  auto ring = this->ring();
  TRB* trb;
  ring->AllocateTRB(&trb, nullptr);
  auto result = ring->PeekCommandRingControlRegister(0);
  ASSERT_EQ(trb + 1, ring->PhysToVirt(result->PTR()));
  ASSERT_TRUE(result->RCS());
}

TEST_F(TransferRingHarness, PhysToVirtUnmappedAddressReturnsNullptr) {
  auto ring = this->ring();
  EXPECT_EQ(ring->PhysToVirt(0), nullptr);
  EXPECT_EQ(ring->PhysToVirt(0xdeadbeefdeadbeefULL), nullptr);
  EXPECT_EQ(ring->PhysToVirt(UINT64_MAX), nullptr);
}

TEST_F(TransferRingHarness, VirtToPhysUnmappedAddressReturnsZero) {
  auto ring = this->ring();
  TRB stack_trb{};
  EXPECT_EQ(ring->VirtToPhys(nullptr), 0u);
  EXPECT_EQ(ring->VirtToPhys(&stack_trb), 0u);
}

TEST_F(TransferRingHarness, CompleteTRBWithUnmappedPhysAddressFails) {
  auto ring = this->ring();
  Normal trb;
  auto context = ring->AllocateContext();
  ASSERT_OK(ring->AddTRB(trb, std::move(context)));

  TRB* unmapped_trb = ring->PhysToVirt(0xdeadbeefdeadbeefULL);
  ASSERT_EQ(unmapped_trb, nullptr);

  std::unique_ptr<TRBContext> completed_context;
  EXPECT_EQ(ring->CompleteTRB(unmapped_trb, &completed_context), ZX_ERR_IO);
  EXPECT_NE(completed_context, nullptr);
}

namespace {

TEST_F(TransferRingHarness, CompleteCommandTRBDoesNotPopPendingContextOnMismatch) {
  auto ring = this->ring();
  std::unique_ptr<TRBContext> completed_context;
  EXPECT_EQ(ring->CompleteCommandTRB(nullptr, nullptr), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(ring->CompleteCommandTRB(nullptr, &completed_context), ZX_ERR_CANCELED);

  TRB* cmd1_trb = nullptr;
  ASSERT_OK(ring->AllocateTRB(&cmd1_trb, nullptr));
  auto context1 = ring->AllocateContext();
  const TRBContext* expected_ctx1 = context1.get();
  ASSERT_OK(ring->AssignContext(cmd1_trb, context1, cmd1_trb));

  TRB* cmd2_trb = nullptr;
  ASSERT_OK(ring->AllocateTRB(&cmd2_trb, nullptr));
  auto context2 = ring->AllocateContext();
  const TRBContext* expected_ctx2 = context2.get();
  ASSERT_OK(ring->AssignContext(cmd2_trb, context2, cmd2_trb));

  TRB bogus_trb{};
  EXPECT_EQ(ring->CompleteCommandTRB(nullptr, &completed_context), ZX_ERR_IO);
  EXPECT_EQ(completed_context, nullptr);
  EXPECT_EQ(ring->CompleteCommandTRB(&bogus_trb, &completed_context), ZX_ERR_IO);
  EXPECT_EQ(completed_context, nullptr);
  EXPECT_EQ(ring->CompleteCommandTRB(cmd2_trb, &completed_context), ZX_ERR_BAD_STATE);
  EXPECT_EQ(completed_context, nullptr);

  EXPECT_OK(ring->CompleteCommandTRB(cmd1_trb, &completed_context));
  ASSERT_NE(completed_context, nullptr);
  EXPECT_EQ(completed_context.get(), expected_ctx1);
  EXPECT_EQ(completed_context->trb, cmd1_trb);
  completed_context.reset();

  EXPECT_OK(ring->CompleteCommandTRB(cmd2_trb, &completed_context));
  ASSERT_NE(completed_context, nullptr);
  EXPECT_EQ(completed_context.get(), expected_ctx2);
  EXPECT_EQ(completed_context->trb, cmd2_trb);
  completed_context.reset();

  // Verify `CompleteCommandTRB()` advances `dequeue_trb_` so cycling past a
  // segment boundary wraps back to `cmd1_trb` without allocating a segment.
  bool saw_wrap = false;
  const size_t trbs_per_page = zx_system_get_page_size() / sizeof(TRB);
  for (size_t i = 0; i < trbs_per_page; ++i) {
    TRB* trb = nullptr;
    ASSERT_OK(ring->AllocateTRB(&trb, nullptr));
    if (trb == cmd1_trb) {
      saw_wrap = true;
    }
    auto ctx = ring->AllocateContext();
    ASSERT_NE(ctx, nullptr);
    ASSERT_OK(ring->AssignContext(trb, ctx, trb));
    ASSERT_OK(ring->CompleteCommandTRB(trb, &completed_context));
    completed_context.reset();
  }
  EXPECT_TRUE(saw_wrap);
}

TEST_F(TransferRingHarness, CompleteCommandTRBHandlesAddTRBPathWithNullFirstTrb) {
  auto ring = this->ring();
  auto context1 = ring->AllocateContext();
  ASSERT_NE(context1, nullptr);
  const TRBContext* expected_ctx1 = context1.get();
  ASSERT_OK(ring->AddTRB(TRB(), std::move(context1)));
  TRB* cmd1_trb = expected_ctx1->trb;
  ASSERT_NE(cmd1_trb, nullptr);
  EXPECT_EQ(expected_ctx1->first_trb, nullptr);
  EXPECT_EQ(expected_ctx1->setup_trb, nullptr);

  auto context2 = ring->AllocateContext();
  ASSERT_NE(context2, nullptr);
  const TRBContext* expected_ctx2 = context2.get();
  ASSERT_OK(ring->AddTRB(TRB(), std::move(context2)));
  TRB* cmd2_trb = expected_ctx2->trb;
  ASSERT_NE(cmd2_trb, nullptr);
  EXPECT_EQ(expected_ctx2->first_trb, nullptr);
  EXPECT_EQ(expected_ctx2->setup_trb, nullptr);

  std::unique_ptr<TRBContext> completed_context;
  TRB bogus_trb{};
  EXPECT_EQ(ring->CompleteCommandTRB(&bogus_trb, &completed_context), ZX_ERR_IO);
  EXPECT_EQ(completed_context, nullptr);
  EXPECT_EQ(ring->CompleteCommandTRB(cmd2_trb, &completed_context), ZX_ERR_BAD_STATE);
  EXPECT_EQ(completed_context, nullptr);

  ASSERT_OK(ring->CompleteCommandTRB(cmd1_trb, &completed_context));
  EXPECT_EQ(completed_context.get(), expected_ctx1);
  completed_context.reset();

  ASSERT_OK(ring->CompleteCommandTRB(cmd2_trb, &completed_context));
  EXPECT_EQ(completed_context.get(), expected_ctx2);
  completed_context.reset();

  EXPECT_EQ(ring->CompleteCommandTRB(cmd1_trb, &completed_context), ZX_ERR_CANCELED);
}

}  // namespace

TEST_F(TransferRingHarness, First) {
  ContiguousTRBInfo info;
  TRB a;
  TRB b;
  info.trbs = cpp20::span(&a, 1);
  ASSERT_EQ(info.first().data(), &a);
  info.nop = cpp20::span(&b, 1);
  ASSERT_EQ(info.first().data(), &b);
}

namespace {

TEST_F(TransferRingHarness, AllocateContiguousAcrossSegmentWrapPreservesLinkTrb) {
  auto* ring = this->ring();
  const size_t trbs_per_segment = zx_system_get_page_size() / sizeof(TRB);
  // Reserve 1 Link TRB + 2 spare TRBs for AllocInternal growth, leaving 3 usable TRBs before
  // AllocInternal inserts a Link TRB to a newly allocated segment.
  for (size_t i = 0; i < trbs_per_segment - 6; ++i) {
    TRB* trb = nullptr;
    ASSERT_OK(ring->AllocateTRB(&trb, nullptr));
  }

  // Request 5 contiguous TRBs so the allocation pads the 3 remaining TRBs on segment 0 with NOPs,
  // inserts/crosses the Link TRB, and allocates 5 contiguous TRBs on the next segment.
  zx::result<ContiguousTRBInfo> result = ring->AllocateContiguous(5);
  ASSERT_OK(result);
  ASSERT_EQ(result->nop.size(), 3u);
  ASSERT_EQ(result->trbs.size(), 5u);

  for (TRB& nop_trb : result->nop) {
    EXPECT_EQ(Control::FromTRB(&nop_trb).Type(), Control::Nop);
  }
  // Immediately after the NOP span on segment 0 is the Link TRB; it must remain intact.
  TRB* segment_link_trb = result->nop.data() + result->nop.size();
  EXPECT_EQ(Control::FromTRB(segment_link_trb).Type(), Control::Link);
  EXPECT_NE(segment_link_trb->ptr, 0u);

  // None of the contiguous payload TRBs on the new segment should be marked as NOP or Link.
  for (size_t i = 0; i < result->trbs.size(); ++i) {
    if (i > 0) {
      EXPECT_EQ(&result->trbs[i], &result->trbs[i - 1] + 1);
    }
    EXPECT_EQ(Control::FromTRB(&result->trbs[i]).Type(), 0u);
  }
}

TEST_F(TransferRingHarness, AllocateContiguousOverSegmentSizeLeavesRingUsable) {
  auto* ring = this->ring();
  const size_t trbs_per_segment = zx_system_get_page_size() / sizeof(TRB);
  // Since the last TRB in every segment is a Link TRB, trbs_per_segment cannot fit in any single
  // segment and must fail upfront without mutating ring state.
  EXPECT_EQ(ring->AllocateContiguous(trbs_per_segment).error_value(), ZX_ERR_NO_MEMORY);
  EXPECT_EQ(ring->AllocateContiguous(0).error_value(), ZX_ERR_INVALID_ARGS);

  zx::result<ContiguousTRBInfo> valid = ring->AllocateContiguous(4);
  ASSERT_OK(valid);
  EXPECT_TRUE(valid->nop.empty());
  EXPECT_EQ(valid->trbs.size(), 4u);
}

TEST_F(TransferRingHarness, NonCoherentSegmentGrowthMaintainsValidLinkChain) {
  ASSERT_FALSE(driver_test().driver()->HasCoherentState());
  auto* ring = this->ring();
  const size_t trbs_per_segment = zx_system_get_page_size() / sizeof(TRB);

  TransferRing::State start_state = ring->SaveState();
  TRB* first = nullptr;
  TRB* last = nullptr;
  for (size_t i = 0; i < trbs_per_segment + 8; ++i) {
    TRB* current = nullptr;
    ASSERT_OK(ring->AllocateTRB(&current, nullptr));
    if (!first) {
      first = current;
    }
    bool pcs = current->status;
    Control::FromTRB(current).set_Type(Control::Normal).set_Cycle(pcs).ToTrb(current);
    current->status = 0;
    last = current;
  }
  auto ctx = ring->AllocateContext();
  ASSERT_OK(ring->AssignContext(last, ctx, first));
  EXPECT_EQ(ctx, nullptr);
  ring->CommitTransaction(start_state);

  std::unique_ptr<TRBContext> completed;
  ASSERT_OK(ring->CompleteTRB(last, &completed));
}

TEST_F(TransferRingHarness, AssignContextPreservesContextOnTokenMismatch) {
  auto ring = this->ring();
  TRB* trb = nullptr;
  ASSERT_OK(ring->AllocateTRB(&trb, nullptr));
  auto ctx = ring->AllocateContext();
  ASSERT_NE(ctx, nullptr);
  const TRBContext* raw_ctx = ctx.get();
  const uint64_t initial_token = ring->token();
  ctx->token = initial_token + 1;

  EXPECT_STATUS(ring->AssignContext(trb, ctx, trb), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(ctx.get(), raw_ctx);

  std::unique_ptr<TRBContext> null_ctx;
  EXPECT_STATUS(ring->AssignContext(trb, null_ctx, trb), ZX_ERR_INVALID_ARGS);
  EXPECT_TRUE(ring->TakePendingTRBs().is_empty());
}

TEST_F(TransferRingHarness, TakeBuffersAndDeinitIfActiveMovesBuffersAndDeinitializesRing) {
  auto* ring = this->ring();
  ASSERT_TRUE(ring->active());
  ring->set_stall(true);

  // Grow the ring beyond one page so multiple ContiguousBuffer segments are
  // owned by the ring.
  const size_t trbs_per_segment = zx_system_get_page_size() / sizeof(TRB);
  for (size_t i = 0; i < trbs_per_segment + 4; ++i) {
    TRB* trb = nullptr;
    ASSERT_OK(ring->AllocateTRB(&trb, nullptr));
  }

  const size_t before_take = g_remove_pressure_calls.load(std::memory_order_relaxed);
  fbl::DoublyLinkedList<std::unique_ptr<dma_buffer::ContiguousBuffer>> taken;
  ring->TakeBuffersAndDeinitIfActive(&taken);
  EXPECT_FALSE(ring->active());
  EXPECT_FALSE(ring->stalled());
  ASSERT_EQ(taken.size_slow(), 2u);
  const zx_paddr_t first_phys = taken.front().phys();
  EXPECT_EQ(g_remove_pressure_calls.load(std::memory_order_relaxed), before_take + 1u);

  // Calling again on an inactive ring is a no-op (preserving isochronous_ and
  // existing taken buffers).
  ring->SetIsochronous();
  ring->TakeBuffersAndDeinitIfActive(&taken);
  EXPECT_TRUE(ring->IsIsochronous());
  EXPECT_EQ(taken.size_slow(), 2u);
  EXPECT_EQ(g_remove_pressure_calls.load(std::memory_order_relaxed), before_take + 1u);
  EXPECT_OK(ring->DeinitIfActive());

  // Appending from a second active ring into non-empty `taken` preserves prior
  // segments at the front.
  auto second_state = driver_test().driver()->GetDeviceState(1);
  ASSERT_TRUE(second_state);
  TransferRing* second_ring = nullptr;
  {
    fbl::AutoLock _(&second_state->transaction_lock());
    second_ring = &second_state->GetEndpoint(0).transfer_ring();
  }
  ASSERT_TRUE(second_ring->active());
  second_ring->TakeBuffersAndDeinitIfActive(&taken);
  EXPECT_FALSE(second_ring->active());
  EXPECT_EQ(taken.size_slow(), 3u);
  EXPECT_EQ(taken.front().phys(), first_phys);
  EXPECT_EQ(g_remove_pressure_calls.load(std::memory_order_relaxed), before_take + 2u);
}

TEST_F(TransferRingHarness, DeinitIfActiveClearsBuffersAndIsIdempotent) {
  auto* ring = this->ring();
  ASSERT_TRUE(ring->active());
  EXPECT_OK(ring->DeinitIfActive());
  EXPECT_FALSE(ring->active());
  // Calling DeinitIfActive() on an inactive ring returns ZX_OK, whereas
  // Deinit() returns ZX_ERR_BAD_STATE.
  EXPECT_OK(ring->DeinitIfActive());
  EXPECT_STATUS(ring->Deinit(), ZX_ERR_BAD_STATE);

  // Re-initializing and taking buffers yields only the newly allocated segment,
  // confirming DeinitIfActive() cleared the previous segment.
  ASSERT_OK(ring->Init(zx_system_get_page_size(), driver_test().driver()->bti(), &event_ring(),
                       /*is_32bit=*/false, nullptr, driver_test().driver()));
  fbl::DoublyLinkedList<std::unique_ptr<dma_buffer::ContiguousBuffer>> taken;
  ring->TakeBuffersAndDeinitIfActive(&taken);
  EXPECT_EQ(taken.size_slow(), 1u);

  // Deinit() succeeds on an active ring and marks it inactive.
  ASSERT_OK(ring->Init(zx_system_get_page_size(), driver_test().driver()->bti(), &event_ring(),
                       /*is_32bit=*/false, nullptr, driver_test().driver()));
  EXPECT_OK(ring->Deinit());
  EXPECT_FALSE(ring->active());

  TransferRing fresh_ring;
  EXPECT_FALSE(fresh_ring.stalled());
  EXPECT_OK(fresh_ring.DeinitIfActive());
  EXPECT_STATUS(
      fresh_ring.Init(zx_system_get_page_size(), driver_test().driver()->bti(),
                      /*ring=*/nullptr, /*is_32bit=*/false, nullptr, driver_test().driver()),
      ZX_ERR_BAD_STATE);
  EXPECT_FALSE(fresh_ring.active());
}

TEST_F(TransferRingHarness, DetachEventRingSkipsRemovePressureAndBlocksGrowth) {
  auto* ring = this->ring();
  ASSERT_TRUE(ring->active());

  const size_t before_detached = g_remove_pressure_calls.load(std::memory_order_relaxed);
  ring->DetachEventRing();

  // Attempting to expand a detached ring into a new segment fails cleanly
  // instead of dereferencing a null EventRing pointer.
  const size_t trbs_per_segment = zx_system_get_page_size() / sizeof(TRB);
  zx_status_t grow_status = ZX_OK;
  for (size_t i = 0; i < trbs_per_segment + 4; ++i) {
    TRB* trb = nullptr;
    grow_status = ring->AllocateTRB(&trb, nullptr);
    if (grow_status != ZX_OK) {
      break;
    }
  }
  EXPECT_STATUS(grow_status, ZX_ERR_BAD_STATE);

  EXPECT_OK(ring->DeinitIfActive());
  EXPECT_FALSE(ring->active());
  EXPECT_EQ(g_remove_pressure_calls.load(std::memory_order_relaxed), before_detached);

  // Control: an un-detached active ring still decrements EventRing pressure on
  // DeinitIfActive().
  auto control_state = driver_test().driver()->GetDeviceState(1);
  ASSERT_TRUE(control_state);
  TransferRing* control_ring = nullptr;
  {
    fbl::AutoLock _(&control_state->transaction_lock());
    control_ring = &control_state->GetEndpoint(0).transfer_ring();
  }
  ASSERT_TRUE(control_ring->active());
  const size_t before_control = g_remove_pressure_calls.load(std::memory_order_relaxed);
  EXPECT_OK(control_ring->DeinitIfActive());
  EXPECT_EQ(g_remove_pressure_calls.load(std::memory_order_relaxed), before_control + 1u);
}

TEST_F(TransferRingHarness, DestructorWithPendingTRBReleasesSlabContextSafely) {
  // Destroy TransferRing while pending_trbs_ still holds a slab-allocated
  // TRBContext; pending_trbs_ must destruct before trb_context_allocator_
  // (enforced by SlabAllocator's ZX_DEBUG_ASSERT and ASan).
  {
    TransferRing local_ring;
    ASSERT_OK(local_ring.Init(zx_system_get_page_size(), driver_test().driver()->bti(),
                              &event_ring(), /*is_32bit=*/false, nullptr, driver_test().driver()));
    auto context = local_ring.AllocateContext();
    ASSERT_TRUE(context);
    ASSERT_OK(local_ring.AddTRB(TRB(), std::move(context)));
  }
}

TEST_F(TransferRingHarness, PeekEnqueueCommandRingControlRegisterWrapsAndTogglesRcs) {
  TransferRing* ring = this->ring();
  const size_t trb_per_segment = zx_system_get_page_size() / sizeof(TRB);
  const size_t usable_per_segment = trb_per_segment - 1;

  auto initial = ring->PeekEnqueueCommandRingControlRegister(0);
  ASSERT_OK(initial.status_value());
  EXPECT_TRUE(initial->RCS());
  EXPECT_EQ(initial->reg_value() & 0xeULL, 0u);
  TRB* const segment_start = ring->PhysToVirt(initial->PTR());
  ASSERT_NE(segment_start, nullptr);

  // Fill and complete across two full Link-TRB wraps to verify RCS toggles
  // true -> false -> true and PTR() lands on segment_start (not the Link TRB).
  for (bool expected_rcs_after_wrap : {false, true}) {
    for (size_t i = 0; i < usable_per_segment; ++i) {
      auto ctx = ring->AllocateContext();
      ASSERT_NE(ctx, nullptr);
      ASSERT_OK(ring->AddTRB(TRB(), std::move(ctx)));
      std::unique_ptr<TRBContext> completed;
      ASSERT_OK(ring->CompleteTRB(segment_start + i, &completed));
      ASSERT_NE(completed, nullptr);
    }
    auto wrapped = ring->PeekEnqueueCommandRingControlRegister(0);
    ASSERT_OK(wrapped.status_value());
    TRB* const wrapped_trb = ring->PhysToVirt(wrapped->PTR());
    ASSERT_EQ(wrapped_trb, segment_start);
    EXPECT_EQ(wrapped->RCS(), expected_rcs_after_wrap);
    EXPECT_NE(Control::FromTRB(wrapped_trb).Type(), Control::Link);
  }
}

TEST_F(TransferRingHarness, PeekEnqueueCommandRingControlRegisterDoesNotExpandRing) {
  TransferRing* ring = this->ring();
  const size_t trb_per_segment = zx_system_get_page_size() / sizeof(TRB);
  const size_t trb_per_segment_no_alloc = trb_per_segment - 3;

  auto initial = ring->PeekEnqueueCommandRingControlRegister(0);
  ASSERT_OK(initial.status_value());
  TRB* const segment_start = ring->PhysToVirt(initial->PTR());
  ASSERT_NE(segment_start, nullptr);

  // Fill to the expansion threshold without completing TRBs, then detach so any
  // expansion attempt fails with ZX_ERR_BAD_STATE. PeekEnqueue must succeed
  // without mutating or expanding, while PeekCommandRingControlRegister fails.
  for (size_t i = 0; i < trb_per_segment_no_alloc; ++i) {
    auto ctx = ring->AllocateContext();
    ASSERT_NE(ctx, nullptr);
    ASSERT_OK(ring->AddTRB(TRB(), std::move(ctx)));
  }
  ring->DetachEventRing();
  auto at_threshold = ring->PeekEnqueueCommandRingControlRegister(0);
  ASSERT_OK(at_threshold.status_value());
  EXPECT_EQ(ring->PhysToVirt(at_threshold->PTR()), segment_start + trb_per_segment_no_alloc);
  EXPECT_TRUE(at_threshold->RCS());
  EXPECT_STATUS(ring->PeekCommandRingControlRegister(0).status_value(), ZX_ERR_BAD_STATE);
  EXPECT_EQ(ring->TakePendingTRBs().size_slow(), trb_per_segment_no_alloc);
}

TEST_F(TransferRingHarness, PeekEnqueueCommandRingControlRegisterRejectsInvalidStates) {
  TransferRing uninit_ring;
  EXPECT_STATUS(uninit_ring.PeekEnqueueCommandRingControlRegister(0).status_value(),
                ZX_ERR_BAD_STATE);

  TransferRing* ring = this->ring();
  const size_t link_index = (zx_system_get_page_size() / sizeof(TRB)) - 1;
  auto initial = ring->PeekEnqueueCommandRingControlRegister(0);
  ASSERT_OK(initial.status_value());
  TRB* const segment_start = ring->PhysToVirt(initial->PTR());
  ASSERT_NE(segment_start, nullptr);

  // Reject unmapped, misaligned, and Link-TRB enqueue pointers.
  const TransferRing::State saved = ring->SaveState();
  TRB unmapped{};
  ring->Restore(TransferRing::State{.trbs = &unmapped, .pcs = saved.pcs});
  EXPECT_STATUS(ring->PeekEnqueueCommandRingControlRegister(0).status_value(), ZX_ERR_BAD_STATE);

  for (uintptr_t offset : {uintptr_t{1}, uintptr_t{4}, uintptr_t{8}}) {
    ring->Restore(TransferRing::State{
        .trbs = reinterpret_cast<TRB*>(reinterpret_cast<uintptr_t>(saved.trbs) + offset),
        .pcs = saved.pcs});
    EXPECT_STATUS(ring->PeekEnqueueCommandRingControlRegister(0).status_value(), ZX_ERR_BAD_STATE);
  }

  ring->Restore(TransferRing::State{.trbs = segment_start + link_index, .pcs = saved.pcs});
  EXPECT_STATUS(ring->PeekEnqueueCommandRingControlRegister(0).status_value(), ZX_ERR_BAD_STATE);
  ring->Restore(saved);

  ASSERT_OK(ring->Deinit());
  EXPECT_STATUS(ring->PeekEnqueueCommandRingControlRegister(0).status_value(), ZX_ERR_BAD_STATE);
}

TEST_F(TransferRingHarness, AdvanceDequeueIfUnchangedAllowsWrapWithoutExpanding) {
  TransferRing* ring = this->ring();
  const size_t trb_per_segment = zx_system_get_page_size() / sizeof(TRB);
  const size_t trb_per_segment_no_alloc = trb_per_segment - 3;

  auto initial = ring->PeekEnqueueCommandRingControlRegister(0);
  ASSERT_OK(initial.status_value());
  EXPECT_TRUE(ring->IsDequeueAtEnqueueForTesting());
  TRB* const segment_start = ring->PhysToVirt(initial->PTR());
  ASSERT_NE(segment_start, nullptr);

  // Fill to the expansion threshold without completing TRBs, then drain
  // pending contexts as CancelAll does (leaving dequeue_trb_ behind).
  for (size_t i = 0; i < trb_per_segment_no_alloc; ++i) {
    auto ctx = ring->AllocateContext();
    ASSERT_NE(ctx, nullptr);
    ASSERT_OK(ring->AddTRB(TRB(), std::move(ctx)));
  }
  EXPECT_EQ(ring->TakePendingTRBs().size_slow(), trb_per_segment_no_alloc);
  EXPECT_FALSE(ring->IsDequeueAtEnqueueForTesting());

  const uint64_t gen_before = ring->dequeue_generation();
  auto enqueue = ring->PeekEnqueueCommandRingControlRegister(0);
  ASSERT_OK(enqueue.status_value());
  ring->AdvanceDequeueIfUnchanged(gen_before, enqueue->PTR());
  EXPECT_TRUE(ring->IsDequeueAtEnqueueForTesting());
  EXPECT_EQ(ring->dequeue_trb_for_testing(), segment_start + trb_per_segment_no_alloc);
  EXPECT_EQ(ring->dequeue_generation(), gen_before + 1);

  // Adding two more TRBs wraps across the Link TRB onto segment_start with
  // toggled RCS instead of allocating a second segment.
  for (size_t i = 0; i < 2; ++i) {
    auto ctx = ring->AllocateContext();
    ASSERT_NE(ctx, nullptr);
    ASSERT_OK(ring->AddTRB(TRB(), std::move(ctx)));
  }
  auto wrapped = ring->PeekEnqueueCommandRingControlRegister(0);
  ASSERT_OK(wrapped.status_value());
  EXPECT_EQ(ring->PhysToVirt(wrapped->PTR()), segment_start);
  EXPECT_FALSE(wrapped->RCS());
  EXPECT_EQ(ring->TakePendingTRBs().size_slow(), 2u);
}

TEST_F(TransferRingHarness, AdvanceDequeueIfUnchangedIgnoresStaleAndInvalidTargets) {
  TransferRing uninit_ring;
  const uint64_t uninit_gen = uninit_ring.dequeue_generation();
  EXPECT_FALSE(uninit_ring.IsDequeueAtEnqueueForTesting());
  uninit_ring.AdvanceDequeueIfUnchanged(uninit_gen, 0x1000);
  EXPECT_EQ(uninit_ring.dequeue_trb_for_testing(), nullptr);
  EXPECT_EQ(uninit_ring.dequeue_generation(), uninit_gen);

  TransferRing* ring = this->ring();
  const size_t link_index = (zx_system_get_page_size() / sizeof(TRB)) - 1;
  auto initial = ring->PeekEnqueueCommandRingControlRegister(0);
  ASSERT_OK(initial.status_value());
  TRB* const segment_start = ring->PhysToVirt(initial->PTR());
  ASSERT_NE(segment_start, nullptr);

  auto ctx1 = ring->AllocateContext();
  ASSERT_NE(ctx1, nullptr);
  ASSERT_OK(ring->AddTRB(TRB(), std::move(ctx1)));
  auto ctx2 = ring->AllocateContext();
  ASSERT_NE(ctx2, nullptr);
  ASSERT_OK(ring->AddTRB(TRB(), std::move(ctx2)));

  auto enqueue = ring->PeekEnqueueCommandRingControlRegister(0);
  ASSERT_OK(enqueue.status_value());
  const zx_paddr_t link_phys = ring->VirtToPhys(segment_start + link_index);
  ASSERT_NE(link_phys, 0u);
  const uint64_t gen = ring->dequeue_generation();

  // Stale generation, inactive, unmapped, misaligned, Link-TRB, and unchanged
  // targets must all be ignored without bumping dequeue_generation_.
  auto expect_ignored = [&](const char* label, uint64_t expected_gen, zx_paddr_t target_phys) {
    SCOPED_TRACE(label);
    ring->AdvanceDequeueIfUnchanged(expected_gen, target_phys);
    EXPECT_EQ(ring->dequeue_trb_for_testing(), segment_start);
    EXPECT_EQ(ring->dequeue_generation(), gen);
  };
  expect_ignored("gen_minus_1", gen - 1, enqueue->PTR());
  expect_ignored("gen_plus_1", gen + 1, enqueue->PTR());
  expect_ignored("zero_phys", gen, 0);
  expect_ignored("unmapped_phys", gen, 0x1000);
  for (zx_paddr_t offset : {zx_paddr_t{1}, zx_paddr_t{2}, zx_paddr_t{4}, zx_paddr_t{8}}) {
    SCOPED_TRACE(offset);
    expect_ignored("misaligned", gen, enqueue->PTR() + offset);
  }
  expect_ignored("link_trb", gen, link_phys);
  expect_ignored("unchanged_target", gen, initial->PTR());

  const TransferRing::State saved = ring->SaveState();
  ring->Restore(TransferRing::State{.trbs = nullptr, .pcs = saved.pcs});
  expect_ignored("inactive_null_trbs", gen, enqueue->PTR());
  ring->Restore(saved);

  // CompleteTRB, CompleteCommandTRB, TakePendingTRBsUntil, Deinit, and Init
  // each bump dequeue_generation_.
  std::unique_ptr<TRBContext> done1;
  ASSERT_OK(ring->CompleteTRB(segment_start, &done1));
  const uint64_t gen_after_trb = ring->dequeue_generation();
  EXPECT_EQ(gen_after_trb, gen + 1);
  ring->AdvanceDequeueIfUnchanged(gen, enqueue->PTR());
  EXPECT_EQ(ring->dequeue_trb_for_testing(), segment_start);

  std::unique_ptr<TRBContext> done2;
  ASSERT_OK(ring->CompleteCommandTRB(segment_start + 1, &done2));
  const uint64_t gen_after_cmd = ring->dequeue_generation();
  EXPECT_EQ(gen_after_cmd, gen_after_trb + 1);

  EXPECT_TRUE(ring->TakePendingTRBsUntil(segment_start + 2).is_empty());
  const uint64_t gen_after_until = ring->dequeue_generation();
  EXPECT_EQ(gen_after_until, gen_after_cmd + 1);

  ASSERT_OK(ring->Deinit());
  const uint64_t gen_after_deinit = ring->dequeue_generation();
  EXPECT_EQ(gen_after_deinit, gen_after_until + 1);
  ring->AdvanceDequeueIfUnchanged(gen_after_deinit, enqueue->PTR());
  EXPECT_EQ(ring->dequeue_trb_for_testing(), nullptr);
  EXPECT_EQ(ring->dequeue_generation(), gen_after_deinit);

  ASSERT_OK(ring->Init(zx_system_get_page_size(), driver_test().driver()->bti(), &event_ring(),
                       /*is_32bit=*/false, /*mmio=*/nullptr, driver_test().driver()));
  EXPECT_EQ(ring->dequeue_generation(), gen_after_deinit + 1);
}

TEST_F(TransferRingHarness, TakePendingTRBsAdvancesDequeuePointerAndPreservesWrapCycleState) {
  auto ring = this->ring();
  const size_t trb_per_segment = zx_system_get_page_size() / sizeof(TRB);
  const size_t trb_per_segment_no_alloc = trb_per_segment - 3;

  auto initial_peek = ring->PeekEnqueueCommandRingControlRegister(0);
  ASSERT_OK(initial_peek.status_value());
  EXPECT_TRUE(initial_peek->RCS());
  TRB* const segment_start = ring->PhysToVirt(initial_peek->PTR());
  ASSERT_NE(segment_start, nullptr);

  // Fill segment 0 up to the expansion threshold without completing any TRBs.
  for (size_t i = 0; i < trb_per_segment_no_alloc; ++i) {
    auto context = ring->AllocateContext();
    ASSERT_NE(context, nullptr);
    ASSERT_OK(ring->AddTRB(TRB(), std::move(context)));
  }

  // Draining with advance_dequeue=true moves dequeue_trb_ to trbs_ and clears
  // resynchronize_ so the ring wraps across the Link TRB without expanding.
  ring->set_resynchronize(true);
  ASSERT_TRUE(ring->resynchronize());
  const uint64_t gen_before_advance = ring->dequeue_generation();
  EXPECT_EQ(ring->TakePendingTRBs(/*advance_dequeue=*/true).size_slow(), trb_per_segment_no_alloc);
  EXPECT_EQ(ring->dequeue_generation(), gen_before_advance + 1);
  EXPECT_FALSE(ring->resynchronize());
  EXPECT_TRUE(ring->TakePendingTRBs(/*advance_dequeue=*/false).is_empty());
  EXPECT_EQ(ring->dequeue_generation(), gen_before_advance + 1);

  for (size_t i = 0; i < 2; ++i) {
    auto context = ring->AllocateContext();
    ASSERT_NE(context, nullptr);
    ASSERT_OK(ring->AddTRB(TRB(), std::move(context)));
  }
  EXPECT_EQ(ring->TakePendingTRBs(/*advance_dequeue=*/true).size_slow(), 2u);
  EXPECT_TRUE(ring->TakePendingTRBs(/*advance_dequeue=*/false).is_empty());

  auto wrapped_peek = ring->PeekEnqueueCommandRingControlRegister(0);
  ASSERT_OK(wrapped_peek.status_value());
  EXPECT_EQ(ring->PhysToVirt(wrapped_peek->PTR()), segment_start);
  EXPECT_FALSE(wrapped_peek->RCS());

  // Even when pending_trbs_ is already empty (e.g., after CompleteTRB pops the
  // sole TD), TakePendingTRBs(true) advances dequeue_trb_ to trbs_.
  auto solo_ctx = ring->AllocateContext();
  ASSERT_NE(solo_ctx, nullptr);
  ASSERT_OK(ring->AddTRB(TRB(), std::move(solo_ctx)));
  std::unique_ptr<TRBContext> completed;
  ASSERT_OK(ring->CompleteTRB(segment_start, &completed));
  ASSERT_TRUE(ring->TakePendingTRBs(/*advance_dequeue=*/false).is_empty());
  EXPECT_FALSE(ring->IsDequeueAtEnqueueForTesting());
  EXPECT_TRUE(ring->TakePendingTRBs(/*advance_dequeue=*/true).is_empty());
  EXPECT_TRUE(ring->IsDequeueAtEnqueueForTesting());
}

TEST_F(TransferRingHarness,
       TakePendingTRBsWithoutAdvancingDequeuePreservesDequeueAndExpandsOnNextWrap) {
  auto ring = this->ring();
  const size_t trb_per_segment = zx_system_get_page_size() / sizeof(TRB);
  const size_t trb_per_segment_no_alloc = trb_per_segment - 3;

  auto initial_peek = ring->PeekEnqueueCommandRingControlRegister(0);
  ASSERT_OK(initial_peek.status_value());
  TRB* const segment_start = ring->PhysToVirt(initial_peek->PTR());
  ASSERT_NE(segment_start, nullptr);

  for (size_t i = 0; i < trb_per_segment_no_alloc; ++i) {
    auto context = ring->AllocateContext();
    ASSERT_NE(context, nullptr);
    ASSERT_OK(ring->AddTRB(TRB(), std::move(context)));
  }

  // Default advance_dequeue (false) clears resynchronize_ while leaving
  // dequeue_trb_ at segment_start, so adding 2 more TRBs expands into a new
  // segment instead of wrapping.
  ring->set_resynchronize(true);
  ASSERT_TRUE(ring->resynchronize());
  EXPECT_EQ(ring->TakePendingTRBs().size_slow(), trb_per_segment_no_alloc);
  EXPECT_FALSE(ring->resynchronize());
  for (size_t i = 0; i < 2; ++i) {
    auto context = ring->AllocateContext();
    ASSERT_NE(context, nullptr);
    ASSERT_OK(ring->AddTRB(TRB(), std::move(context)));
  }
  EXPECT_EQ(ring->TakePendingTRBs(/*advance_dequeue=*/false).size_slow(), 2u);

  auto expanded_peek = ring->PeekEnqueueCommandRingControlRegister(0);
  ASSERT_OK(expanded_peek.status_value());
  EXPECT_NE(ring->PhysToVirt(expanded_peek->PTR()), segment_start);
  EXPECT_TRUE(expanded_peek->RCS());
}

TEST_F(TransferRingHarness, SetAndTakeResynchronize) {
  TransferRing fresh_ring;
  EXPECT_FALSE(fresh_ring.resynchronize());
  EXPECT_FALSE(fresh_ring.TakeResynchronize());
  EXPECT_FALSE(fresh_ring.IsDequeueAtEnqueueForTesting());

  fresh_ring.set_resynchronize(true);
  ASSERT_TRUE(fresh_ring.resynchronize());
  fresh_ring.set_resynchronize(false);
  EXPECT_FALSE(fresh_ring.resynchronize());

  fresh_ring.set_resynchronize(true);
  ASSERT_TRUE(fresh_ring.resynchronize());
  EXPECT_TRUE(fresh_ring.TakeResynchronize());
  EXPECT_FALSE(fresh_ring.resynchronize());
  EXPECT_FALSE(fresh_ring.TakeResynchronize());
}

TEST_F(TransferRingHarness, LifecycleOperationsResetResynchronize) {
  TransferRing fresh_ring;
  fresh_ring.set_resynchronize(true);
  EXPECT_TRUE(fresh_ring.TakePendingTRBs(/*advance_dequeue=*/true).is_empty());
  EXPECT_FALSE(fresh_ring.resynchronize());
  EXPECT_FALSE(fresh_ring.IsDequeueAtEnqueueForTesting());

  auto* ring = this->ring();
  ring->set_resynchronize(true);
  ASSERT_TRUE(ring->resynchronize());
  ASSERT_OK(ring->Deinit());
  EXPECT_FALSE(ring->resynchronize());

  // Re-Init() after setting resynchronize_ while inactive also clears it.
  ring->set_resynchronize(true);
  ASSERT_TRUE(ring->resynchronize());
  ASSERT_OK(ring->Init(zx_system_get_page_size(), driver_test().driver()->bti(), &event_ring(),
                       /*is_32bit=*/false, /*mmio=*/nullptr, driver_test().driver()));
  EXPECT_FALSE(ring->resynchronize());

  ring->set_resynchronize(true);
  ASSERT_TRUE(ring->resynchronize());
  fbl::DoublyLinkedList<std::unique_ptr<dma_buffer::ContiguousBuffer>> taken;
  ring->TakeBuffersAndDeinitIfActive(&taken);
  EXPECT_FALSE(ring->resynchronize());
  EXPECT_FALSE(taken.is_empty());
}

}  // namespace

}  // namespace usb_xhci
