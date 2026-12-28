// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/display/drivers/coordinator/fence.h"

#include <lib/async-testing/test_loop.h>
#include <lib/async/default.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/zx/counter.h>
#include <lib/zx/event.h>
#include <lib/zx/result.h>
#include <lib/zx/time.h>
#include <zircon/errors.h>
#include <zircon/rights.h>
#include <zircon/syscalls/object.h>
#include <zircon/types.h>

#include <cstdint>
#include <utility>
#include <vector>

#include <fbl/ref_ptr.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/testing/predicates/status.h"

namespace display_coordinator {

class FakeFenceListener : public FenceListener {
 public:
  FakeFenceListener() = default;

  FakeFenceListener(const FakeFenceListener&) = delete;
  FakeFenceListener& operator=(const FakeFenceListener&) = delete;

  ~FakeFenceListener() override = default;

  // `FenceListener`:
  void OnFenceSignaled(Fence& fence) override { signaled_fences_.push_back(&fence); }

  std::vector<Fence*>& signaled_fences() { return signaled_fences_; }

 private:
  std::vector<Fence*> signaled_fences_;
};

class FenceTest : public testing::Test {
 public:
  void SetUp() override {
    static constexpr display::EventId kEventId(1);

    zx::event event;
    ASSERT_OK(zx::event::create(/*options=*/0, &event));
    zx_info_handle_basic_t info{};
    ASSERT_OK(event.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
    fence_event_koid_ = info.koid;

    fence_ = fbl::AdoptRef(
        new Fence(&fence_listener_, driver_dispatcher_->borrow(), kEventId, std::move(event)));
  }

 protected:
  fdf_testing::ScopedGlobalLogger logger_;
  fdf_testing::DriverRuntime driver_runtime_;

  fdf::UnownedSynchronizedDispatcher driver_dispatcher_ = driver_runtime_.GetForegroundDispatcher();

  zx_koid_t fence_event_koid_ = ZX_KOID_INVALID;
  fbl::RefPtr<Fence> fence_;
  FakeFenceListener fence_listener_;
};

TEST_F(FenceTest, WaitOnce) {
  ASSERT_OK(fence_->Wait());

  fence_->Signal();
  driver_runtime_.RunUntilIdle();

  EXPECT_THAT(fence_listener_.signaled_fences(), ::testing::ElementsAre(fence_.get()));
}

TEST_F(FenceTest, WaitWhileWaiting) {
  ASSERT_OK(fence_->Wait());
  ASSERT_OK(fence_->Wait());

  fence_->Signal();
  driver_runtime_.RunUntilIdle();

  EXPECT_THAT(fence_listener_.signaled_fences(), ::testing::ElementsAre(fence_.get()));
}

TEST_F(FenceTest, WaitAfterSignaled) {
  ASSERT_OK(fence_->Wait());

  fence_->Signal();
  driver_runtime_.RunUntilIdle();

  ASSERT_THAT(fence_listener_.signaled_fences(), ::testing::ElementsAre(fence_.get()));
  fence_listener_.signaled_fences().clear();

  ASSERT_OK(fence_->Wait());
  // Imported event fences clear `ZX_EVENT_SIGNALED` on delivery, so re-waiting
  // must stay pending until signaled again.
  driver_runtime_.RunUntilIdle();
  EXPECT_THAT(fence_listener_.signaled_fences(), ::testing::IsEmpty());

  fence_->Signal();
  driver_runtime_.RunUntilIdle();

  EXPECT_THAT(fence_listener_.signaled_fences(), ::testing::ElementsAre(fence_.get()));
}

TEST_F(FenceTest, CreateOneShotEventUnsignaledPreservesSignal) {
  zx::event event;
  ASSERT_OK(zx::event::create(/*options=*/0, &event));

  // Keep `ZX_RIGHT_SIGNAL` on the duplicate so an accidental clear in
  // `OnHandleSignaled()` would succeed and fail the assertion below rather than
  // silently failing with `ZX_ERR_ACCESS_DENIED`.
  zx::event event_duplicate;
  ASSERT_OK(event.duplicate(ZX_RIGHT_SAME_RIGHTS, &event_duplicate));

  zx::result<fbl::RefPtr<Fence>> create_result =
      Fence::CreateOneShot(&fence_listener_, driver_dispatcher_->borrow(),
                           std::move(event_duplicate), ZX_EVENT_SIGNALED);
  ASSERT_OK(create_result);
  fbl::RefPtr<Fence> one_shot_fence = std::move(create_result).value();
  ASSERT_NE(one_shot_fence, nullptr);

  ASSERT_OK(one_shot_fence->Wait());
  driver_runtime_.RunUntilIdle();
  EXPECT_THAT(fence_listener_.signaled_fences(), ::testing::IsEmpty());

  ASSERT_OK(event.signal(/*clear_mask=*/0, /*set_mask=*/ZX_EVENT_SIGNALED));
  driver_runtime_.RunUntilIdle();
  EXPECT_THAT(fence_listener_.signaled_fences(), ::testing::ElementsAre(one_shot_fence.get()));

  // One-shot fences must not clear `ZX_EVENT_SIGNALED`.
  zx_signals_t observed = 0;
  EXPECT_OK(event.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), &observed));
  EXPECT_NE(observed & ZX_EVENT_SIGNALED, 0u);
}

TEST_F(FenceTest, CreateOneShotEventAlreadySignaledReturnsNull) {
  zx::event event;
  ASSERT_OK(zx::event::create(/*options=*/0, &event));
  ASSERT_OK(event.signal(/*clear_mask=*/0, /*set_mask=*/ZX_EVENT_SIGNALED));

  // Keep `ZX_RIGHT_SIGNAL` on the duplicate so an accidental signal clear in
  // `CreateOneShot()` would succeed and fail the assertion below.
  zx::event event_duplicate;
  ASSERT_OK(event.duplicate(ZX_RIGHT_SAME_RIGHTS, &event_duplicate));

  zx::result<fbl::RefPtr<Fence>> create_result =
      Fence::CreateOneShot(&fence_listener_, driver_dispatcher_->borrow(),
                           std::move(event_duplicate), ZX_EVENT_SIGNALED);
  ASSERT_OK(create_result);
  EXPECT_EQ(create_result.value(), nullptr);

  zx_signals_t observed = 0;
  EXPECT_OK(event.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), &observed));
  EXPECT_NE(observed & ZX_EVENT_SIGNALED, 0u);

  zx_info_handle_count_t info{};
  ASSERT_OK(event.get_info(ZX_INFO_HANDLE_COUNT, &info, sizeof(info), nullptr, nullptr));
  EXPECT_EQ(info.handle_count, 1u);
}

TEST_F(FenceTest, CreateOneShotCounterUnsignaledPreservesSignalAndValue) {
  zx::counter counter;
  ASSERT_OK(zx::counter::create(/*options=*/0, &counter));

  // Keep `ZX_RIGHT_SIGNAL` and `ZX_RIGHT_WRITE` on the duplicate so an
  // accidental signal clear or value write would be observable below.
  zx::counter counter_duplicate;
  ASSERT_OK(counter.duplicate(ZX_RIGHT_SAME_RIGHTS, &counter_duplicate));

  zx::result<fbl::RefPtr<Fence>> create_result =
      Fence::CreateOneShot(&fence_listener_, driver_dispatcher_->borrow(),
                           std::move(counter_duplicate), ZX_COUNTER_SIGNALED);
  ASSERT_OK(create_result);
  fbl::RefPtr<Fence> one_shot_fence = std::move(create_result).value();
  ASSERT_NE(one_shot_fence, nullptr);

  ASSERT_OK(one_shot_fence->Wait());
  driver_runtime_.RunUntilIdle();
  EXPECT_THAT(fence_listener_.signaled_fences(), ::testing::IsEmpty());

  // Writing a positive counter value sets `ZX_COUNTER_POSITIVE`, not
  // `ZX_COUNTER_SIGNALED`; the fence must remain pending until signaled.
  constexpr int64_t kTimestamp = 123456789;
  ASSERT_OK(counter.write(kTimestamp));
  driver_runtime_.RunUntilIdle();
  EXPECT_THAT(fence_listener_.signaled_fences(), ::testing::IsEmpty());

  ASSERT_OK(counter.signal(/*clear_mask=*/0, /*set_mask=*/ZX_COUNTER_SIGNALED));
  driver_runtime_.RunUntilIdle();
  EXPECT_THAT(fence_listener_.signaled_fences(), ::testing::ElementsAre(one_shot_fence.get()));

  // One-shot fences must not clear `ZX_COUNTER_SIGNALED` or alter the counter value.
  zx_signals_t observed = 0;
  EXPECT_OK(counter.wait_one(ZX_COUNTER_SIGNALED, zx::time::infinite_past(), &observed));
  EXPECT_NE(observed & ZX_COUNTER_SIGNALED, 0u);
  int64_t read_value = 0;
  ASSERT_OK(counter.read(&read_value));
  EXPECT_EQ(read_value, kTimestamp);
}

TEST_F(FenceTest, CreateOneShotCounterAlreadySignaledReturnsNull) {
  zx::counter counter;
  ASSERT_OK(zx::counter::create(/*options=*/0, &counter));
  constexpr int64_t kTimestamp = 987654321;
  ASSERT_OK(counter.write(kTimestamp));
  ASSERT_OK(counter.signal(/*clear_mask=*/0, /*set_mask=*/ZX_COUNTER_SIGNALED));

  // Keep `ZX_RIGHT_SIGNAL` and `ZX_RIGHT_WRITE` on the duplicate so an
  // accidental signal clear or value write would be observable below.
  zx::counter counter_duplicate;
  ASSERT_OK(counter.duplicate(ZX_RIGHT_SAME_RIGHTS, &counter_duplicate));

  zx::result<fbl::RefPtr<Fence>> create_result =
      Fence::CreateOneShot(&fence_listener_, driver_dispatcher_->borrow(),
                           std::move(counter_duplicate), ZX_COUNTER_SIGNALED);
  ASSERT_OK(create_result);
  EXPECT_EQ(create_result.value(), nullptr);

  zx_signals_t observed = 0;
  EXPECT_OK(counter.wait_one(ZX_COUNTER_SIGNALED, zx::time::infinite_past(), &observed));
  EXPECT_NE(observed & ZX_COUNTER_SIGNALED, 0u);

  int64_t read_value = 0;
  ASSERT_OK(counter.read(&read_value));
  EXPECT_EQ(read_value, kTimestamp);

  zx_info_handle_count_t info{};
  ASSERT_OK(counter.get_info(ZX_INFO_HANDLE_COUNT, &info, sizeof(info), nullptr, nullptr));
  EXPECT_EQ(info.handle_count, 1u);
}

TEST_F(FenceTest, CreateOneShotWaitOnlyHandlesSucceed) {
  {
    zx::event event;
    ASSERT_OK(zx::event::create(/*options=*/0, &event));
    zx::event wait_only_event;
    ASSERT_OK(event.duplicate(ZX_RIGHT_WAIT, &wait_only_event));

    zx::result<fbl::RefPtr<Fence>> create_result =
        Fence::CreateOneShot(&fence_listener_, driver_dispatcher_->borrow(),
                             std::move(wait_only_event), ZX_EVENT_SIGNALED);
    ASSERT_OK(create_result);
    fbl::RefPtr<Fence> one_shot_fence = std::move(create_result).value();
    ASSERT_NE(one_shot_fence, nullptr);

    ASSERT_OK(one_shot_fence->Wait());
    ASSERT_OK(event.signal(/*clear_mask=*/0, /*set_mask=*/ZX_EVENT_SIGNALED));
    driver_runtime_.RunUntilIdle();
    EXPECT_THAT(fence_listener_.signaled_fences(), ::testing::ElementsAre(one_shot_fence.get()));

    zx_signals_t observed = 0;
    EXPECT_OK(event.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), &observed));
    EXPECT_NE(observed & ZX_EVENT_SIGNALED, 0u);
    fence_listener_.signaled_fences().clear();
  }

  {
    zx::counter counter;
    ASSERT_OK(zx::counter::create(/*options=*/0, &counter));
    zx::counter wait_only_counter;
    ASSERT_OK(counter.duplicate(ZX_RIGHT_WAIT, &wait_only_counter));

    zx::result<fbl::RefPtr<Fence>> create_result =
        Fence::CreateOneShot(&fence_listener_, driver_dispatcher_->borrow(),
                             std::move(wait_only_counter), ZX_COUNTER_SIGNALED);
    ASSERT_OK(create_result);
    fbl::RefPtr<Fence> one_shot_fence = std::move(create_result).value();
    ASSERT_NE(one_shot_fence, nullptr);

    ASSERT_OK(one_shot_fence->Wait());
    ASSERT_OK(counter.signal(/*clear_mask=*/0, /*set_mask=*/ZX_COUNTER_SIGNALED));
    driver_runtime_.RunUntilIdle();
    EXPECT_THAT(fence_listener_.signaled_fences(), ::testing::ElementsAre(one_shot_fence.get()));

    zx_signals_t observed = 0;
    EXPECT_OK(counter.wait_one(ZX_COUNTER_SIGNALED, zx::time::infinite_past(), &observed));
    EXPECT_NE(observed & ZX_COUNTER_SIGNALED, 0u);
  }
}

TEST_F(FenceTest, CreateOneShotDestroyedWhileWaitingCancelsWaitAndClosesHandle) {
  zx::event event;
  ASSERT_OK(zx::event::create(/*options=*/0, &event));
  zx::event wait_only_event;
  ASSERT_OK(event.duplicate(ZX_RIGHT_WAIT, &wait_only_event));

  zx::result<fbl::RefPtr<Fence>> create_result =
      Fence::CreateOneShot(&fence_listener_, driver_dispatcher_->borrow(),
                           std::move(wait_only_event), ZX_EVENT_SIGNALED);
  ASSERT_OK(create_result);
  fbl::RefPtr<Fence> one_shot_fence = std::move(create_result).value();
  ASSERT_NE(one_shot_fence, nullptr);

  ASSERT_OK(one_shot_fence->Wait());

  zx_info_handle_count_t info{};
  ASSERT_OK(event.get_info(ZX_INFO_HANDLE_COUNT, &info, sizeof(info), nullptr, nullptr));
  ASSERT_EQ(info.handle_count, 2u);

  one_shot_fence.reset();

  ASSERT_OK(event.get_info(ZX_INFO_HANDLE_COUNT, &info, sizeof(info), nullptr, nullptr));
  EXPECT_EQ(info.handle_count, 1u);

  ASSERT_OK(event.signal(/*clear_mask=*/0, /*set_mask=*/ZX_EVENT_SIGNALED));
  driver_runtime_.RunUntilIdle();
  EXPECT_THAT(fence_listener_.signaled_fences(), ::testing::IsEmpty());
}

TEST_F(FenceTest, CreateOneShotWithoutWaitRightReturnsAccessDenied) {
  zx::event event;
  ASSERT_OK(zx::event::create(/*options=*/0, &event));
  zx::event no_rights_event;
  ASSERT_OK(event.duplicate(ZX_RIGHT_NONE, &no_rights_event));

  zx::result<fbl::RefPtr<Fence>> create_result =
      Fence::CreateOneShot(&fence_listener_, driver_dispatcher_->borrow(),
                           std::move(no_rights_event), ZX_EVENT_SIGNALED);
  EXPECT_STATUS(zx::error(ZX_ERR_ACCESS_DENIED), create_result);
}

TEST_F(FenceTest, GetKoidReturnsAndCachesHandleKoid) {
  ASSERT_NE(fence_event_koid_, ZX_KOID_INVALID);
  EXPECT_EQ(fence_->GetKoidForTesting(), fence_event_koid_);
  EXPECT_EQ(fence_->GetKoidForTesting(), fence_event_koid_);

  {
    zx::event event;
    ASSERT_OK(zx::event::create(/*options=*/0, &event));
    zx_info_handle_basic_t info{};
    ASSERT_OK(event.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
    ASSERT_NE(info.koid, ZX_KOID_INVALID);

    zx::event wait_only_event;
    ASSERT_OK(event.duplicate(ZX_RIGHT_WAIT, &wait_only_event));
    zx::result<fbl::RefPtr<Fence>> create_result =
        Fence::CreateOneShot(&fence_listener_, driver_dispatcher_->borrow(),
                             std::move(wait_only_event), ZX_EVENT_SIGNALED);
    ASSERT_OK(create_result);
    fbl::RefPtr<Fence> one_shot_fence = std::move(create_result).value();
    ASSERT_NE(one_shot_fence, nullptr);

    EXPECT_EQ(one_shot_fence->GetKoidForTesting(), info.koid);
    EXPECT_EQ(one_shot_fence->GetKoidForTesting(), info.koid);
  }

  {
    zx::counter counter;
    ASSERT_OK(zx::counter::create(/*options=*/0, &counter));
    zx_info_handle_basic_t info{};
    ASSERT_OK(counter.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
    ASSERT_NE(info.koid, ZX_KOID_INVALID);

    zx::counter wait_only_counter;
    ASSERT_OK(counter.duplicate(ZX_RIGHT_WAIT, &wait_only_counter));
    zx::result<fbl::RefPtr<Fence>> create_result =
        Fence::CreateOneShot(&fence_listener_, driver_dispatcher_->borrow(),
                             std::move(wait_only_counter), ZX_COUNTER_SIGNALED);
    ASSERT_OK(create_result);
    fbl::RefPtr<Fence> one_shot_fence = std::move(create_result).value();
    ASSERT_NE(one_shot_fence, nullptr);

    EXPECT_EQ(one_shot_fence->GetKoidForTesting(), info.koid);
    EXPECT_EQ(one_shot_fence->GetKoidForTesting(), info.koid);
  }
}

}  // namespace display_coordinator
