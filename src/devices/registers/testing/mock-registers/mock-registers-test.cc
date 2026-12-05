// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "mock-registers.h"

#include <lib/async-loop/cpp/loop.h>

#include <span>

#include <zxtest/zxtest.h>

namespace mock_registers {

class MockRegistersTest : public zxtest::Test {
 public:
  void SetUp() override {
    loop_.StartThread();

    registers_ = std::make_unique<MockRegisters>(loop_.dispatcher());

    auto [client_end, server_end] = fidl::Endpoints<fuchsia_hardware_registers::Device>::Create();
    registers_->Init(std::move(server_end));
    client_.Bind(std::move(client_end));
  }

  void TearDown() override {
    EXPECT_OK(registers_->VerifyAll());
    loop_.Shutdown();
  }

 protected:
  std::unique_ptr<MockRegisters> registers_;

  fidl::WireSyncClient<fuchsia_hardware_registers::Device> client_;
  async::Loop loop_{&kAsyncLoopConfigNeverAttachToThread};
};

TEST_F(MockRegistersTest, ReadTest) {
  // 8-bit
  registers_->ExpectRead<uint8_t>(0, 1, 2);
  auto read8_res = client_->ReadRegister8(0, 1);
  EXPECT_TRUE(read8_res.ok());
  EXPECT_TRUE(read8_res->is_ok());
  EXPECT_EQ(read8_res->value()->value, 2);

  // 16-bit
  registers_->ExpectRead<uint16_t>(5, 15, 3);
  auto read16_res = client_->ReadRegister16(5, 15);
  EXPECT_TRUE(read16_res.ok());
  EXPECT_TRUE(read16_res->is_ok());
  EXPECT_EQ(read16_res->value()->value, 3);

  // 32-bit
  registers_->ExpectRead<uint32_t>(145, 127, 25);
  auto read32_res = client_->ReadRegister32(145, 127);
  EXPECT_TRUE(read32_res.ok());
  EXPECT_TRUE(read32_res->is_ok());
  EXPECT_EQ(read32_res->value()->value, 25);

  // 64-bit
  registers_->ExpectRead<uint64_t>(325, 54, 136);
  auto read64_res = client_->ReadRegister64(325, 54);
  EXPECT_TRUE(read64_res.ok());
  EXPECT_TRUE(read64_res->is_ok());
  EXPECT_EQ(read64_res->value()->value, 136);

  // Multiple Reads
  registers_->ExpectRead<uint32_t>(25, 63, 46);
  registers_->ExpectRead<uint32_t>(25, 84, 53);
  registers_->ExpectRead<uint32_t>(102, 57, 7);
  registers_->ExpectRead<uint32_t>(3, 24, 299);
  registers_->ExpectRead<uint32_t>(102, 67, 38);
  auto res1 = client_->ReadRegister32(25, 63);
  EXPECT_TRUE(res1.ok());
  EXPECT_TRUE(res1->is_ok());
  EXPECT_EQ(res1->value()->value, 46);
  auto res2 = client_->ReadRegister32(25, 84);
  EXPECT_TRUE(res2.ok());
  EXPECT_TRUE(res2->is_ok());
  EXPECT_EQ(res2->value()->value, 53);
  auto res3 = client_->ReadRegister32(102, 57);
  EXPECT_TRUE(res3.ok());
  EXPECT_TRUE(res3->is_ok());
  EXPECT_EQ(res3->value()->value, 7);
  auto res4 = client_->ReadRegister32(3, 24);
  EXPECT_TRUE(res4.ok());
  EXPECT_TRUE(res4->is_ok());
  EXPECT_EQ(res4->value()->value, 299);
  auto res5 = client_->ReadRegister32(102, 67);
  EXPECT_TRUE(res5.ok());
  EXPECT_TRUE(res5->is_ok());
  EXPECT_EQ(res5->value()->value, 38);
}

TEST_F(MockRegistersTest, WriteTest) {
  // 8-bit
  registers_->ExpectWrite<uint8_t>(0, 1, 2);
  auto write8_res = client_->WriteRegister8(0, 1, 2);
  EXPECT_TRUE(write8_res.ok());
  EXPECT_TRUE(write8_res->is_ok());

  // 16-bit
  registers_->ExpectWrite<uint16_t>(5, 15, 3);
  auto write16_res = client_->WriteRegister16(5, 15, 3);
  EXPECT_TRUE(write16_res.ok());
  EXPECT_TRUE(write16_res->is_ok());

  // 32-bit
  registers_->ExpectWrite<uint32_t>(145, 127, 25);
  auto write32_res = client_->WriteRegister32(145, 127, 25);
  EXPECT_TRUE(write32_res.ok());
  EXPECT_TRUE(write32_res->is_ok());

  // 64-bit
  registers_->ExpectWrite<uint64_t>(325, 54, 136);
  auto write64_res = client_->WriteRegister64(325, 54, 136);
  EXPECT_TRUE(write64_res.ok());
  EXPECT_TRUE(write64_res->is_ok());

  // Multiple Writes
  registers_->ExpectWrite<uint32_t>(25, 63, 46);
  registers_->ExpectWrite<uint32_t>(25, 84, 53);
  registers_->ExpectWrite<uint32_t>(102, 57, 7);
  registers_->ExpectWrite<uint32_t>(3, 24, 299);
  registers_->ExpectWrite<uint32_t>(102, 67, 38);
  auto res1 = client_->WriteRegister32(25, 63, 46);
  EXPECT_TRUE(res1.ok());
  EXPECT_TRUE(res1->is_ok());
  auto res2 = client_->WriteRegister32(25, 84, 53);
  EXPECT_TRUE(res2.ok());
  EXPECT_TRUE(res2->is_ok());
  auto res3 = client_->WriteRegister32(102, 57, 7);
  EXPECT_TRUE(res3.ok());
  EXPECT_TRUE(res3->is_ok());
  auto res4 = client_->WriteRegister32(3, 24, 299);
  EXPECT_TRUE(res4.ok());
  EXPECT_TRUE(res4->is_ok());
  auto res5 = client_->WriteRegister32(102, 67, 38);
  EXPECT_TRUE(res5.ok());
  EXPECT_TRUE(res5->is_ok());
}

namespace {

template <typename T>
struct ExpectedMask {
  uint64_t offset;
  T mask;
  uint32_t count;
};

template <typename T>
void ExpectMasks(const fidl::WireSyncClient<fuchsia_hardware_registers::Device>& client,
                 std::span<const ExpectedMask<T>> expected) {
  auto result = client->GetMasks();
  ASSERT_TRUE(result.ok());
  ASSERT_TRUE(result->is_ok());

  const auto& masks = result->value()->masks;
  ASSERT_EQ(expected.size(), masks.size());
  for (size_t i = 0; i < expected.size(); ++i) {
    ASSERT_TRUE(masks[i].has_offset(), "width=%zu idx=%zu", sizeof(T), i);
    EXPECT_EQ(expected[i].offset, masks[i].offset(), "width=%zu idx=%zu", sizeof(T), i);
    ASSERT_TRUE(masks[i].has_count(), "width=%zu idx=%zu", sizeof(T), i);
    EXPECT_EQ(expected[i].count, masks[i].count(), "width=%zu idx=%zu", sizeof(T), i);
    ASSERT_TRUE(masks[i].has_mask(), "width=%zu idx=%zu", sizeof(T), i);
    if constexpr (std::is_same_v<T, uint8_t>) {
      ASSERT_TRUE(masks[i].mask().is_r8(), "width=%zu idx=%zu", sizeof(T), i);
      EXPECT_EQ(expected[i].mask, masks[i].mask().r8(), "width=%zu idx=%zu", sizeof(T), i);
    } else if constexpr (std::is_same_v<T, uint16_t>) {
      ASSERT_TRUE(masks[i].mask().is_r16(), "width=%zu idx=%zu", sizeof(T), i);
      EXPECT_EQ(expected[i].mask, masks[i].mask().r16(), "width=%zu idx=%zu", sizeof(T), i);
    } else if constexpr (std::is_same_v<T, uint32_t>) {
      ASSERT_TRUE(masks[i].mask().is_r32(), "width=%zu idx=%zu", sizeof(T), i);
      EXPECT_EQ(expected[i].mask, masks[i].mask().r32(), "width=%zu idx=%zu", sizeof(T), i);
    } else if constexpr (std::is_same_v<T, uint64_t>) {
      ASSERT_TRUE(masks[i].mask().is_r64(), "width=%zu idx=%zu", sizeof(T), i);
      EXPECT_EQ(expected[i].mask, masks[i].mask().r64(), "width=%zu idx=%zu", sizeof(T), i);
    }
  }
}

struct IsolatedMock {
  IsolatedMock() {
    loop.StartThread();
    auto [client_end, server_end] = fidl::Endpoints<fuchsia_hardware_registers::Device>::Create();
    mock.Init(std::move(server_end));
    client.Bind(std::move(client_end));
  }

  ~IsolatedMock() { loop.Shutdown(); }

  async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
  MockRegisters mock{loop.dispatcher()};
  fidl::WireSyncClient<fuchsia_hardware_registers::Device> client;
};

template <typename T>
void VerifyGetMasksForWidth() {
  constexpr T kMask = static_cast<T>(0xFEDC'BA98'7654'3210ULL);
  constexpr uint64_t kOffset = 2 * sizeof(T);
  constexpr uint32_t kCount = 3;

  IsolatedMock env;
  env.mock.SetMask<T>(kOffset, kMask, kCount);

  const ExpectedMask<T> kExpected[] = {
      {.offset = kOffset, .mask = kMask, .count = kCount},
  };
  ASSERT_NO_FATAL_FAILURE(ExpectMasks<T>(env.client, kExpected));
}

template <typename WrongT>
void ExpectMismatchedWidthRejected(
    const fidl::WireSyncClient<fuchsia_hardware_registers::Device>& client, uint64_t offset,
    uint64_t mask, uint64_t value) {
  if constexpr (std::is_same_v<WrongT, uint8_t>) {
    auto r = client->ReadRegister8(offset, static_cast<uint8_t>(mask));
    ASSERT_TRUE(r.ok());
    ASSERT_TRUE(r->is_error());
    EXPECT_EQ(r->error_value(), ZX_ERR_NOT_SUPPORTED);

    auto w =
        client->WriteRegister8(offset, static_cast<uint8_t>(mask), static_cast<uint8_t>(value));
    ASSERT_TRUE(w.ok());
    ASSERT_TRUE(w->is_error());
    EXPECT_EQ(w->error_value(), ZX_ERR_NOT_SUPPORTED);
  } else if constexpr (std::is_same_v<WrongT, uint16_t>) {
    auto r = client->ReadRegister16(offset, static_cast<uint16_t>(mask));
    ASSERT_TRUE(r.ok());
    ASSERT_TRUE(r->is_error());
    EXPECT_EQ(r->error_value(), ZX_ERR_NOT_SUPPORTED);

    auto w =
        client->WriteRegister16(offset, static_cast<uint16_t>(mask), static_cast<uint16_t>(value));
    ASSERT_TRUE(w.ok());
    ASSERT_TRUE(w->is_error());
    EXPECT_EQ(w->error_value(), ZX_ERR_NOT_SUPPORTED);
  } else if constexpr (std::is_same_v<WrongT, uint32_t>) {
    auto r = client->ReadRegister32(offset, static_cast<uint32_t>(mask));
    ASSERT_TRUE(r.ok());
    ASSERT_TRUE(r->is_error());
    EXPECT_EQ(r->error_value(), ZX_ERR_NOT_SUPPORTED);

    auto w =
        client->WriteRegister32(offset, static_cast<uint32_t>(mask), static_cast<uint32_t>(value));
    ASSERT_TRUE(w.ok());
    ASSERT_TRUE(w->is_error());
    EXPECT_EQ(w->error_value(), ZX_ERR_NOT_SUPPORTED);
  } else if constexpr (std::is_same_v<WrongT, uint64_t>) {
    auto r = client->ReadRegister64(offset, mask);
    ASSERT_TRUE(r.ok());
    ASSERT_TRUE(r->is_error());
    EXPECT_EQ(r->error_value(), ZX_ERR_NOT_SUPPORTED);

    auto w = client->WriteRegister64(offset, mask, value);
    ASSERT_TRUE(w.ok());
    ASSERT_TRUE(w->is_error());
    EXPECT_EQ(w->error_value(), ZX_ERR_NOT_SUPPORTED);
  }
}

template <typename T>
void ExpectMatchingWidthSucceeded(
    const fidl::WireSyncClient<fuchsia_hardware_registers::Device>& client, uint64_t offset, T mask,
    T value) {
  if constexpr (std::is_same_v<T, uint8_t>) {
    auto r = client->ReadRegister8(offset, mask);
    ASSERT_TRUE(r.ok());
    ASSERT_TRUE(r->is_ok());
    EXPECT_EQ(r->value()->value, value);

    auto w = client->WriteRegister8(offset, mask, value);
    ASSERT_TRUE(w.ok());
    ASSERT_TRUE(w->is_ok());
  } else if constexpr (std::is_same_v<T, uint16_t>) {
    auto r = client->ReadRegister16(offset, mask);
    ASSERT_TRUE(r.ok());
    ASSERT_TRUE(r->is_ok());
    EXPECT_EQ(r->value()->value, value);

    auto w = client->WriteRegister16(offset, mask, value);
    ASSERT_TRUE(w.ok());
    ASSERT_TRUE(w->is_ok());
  } else if constexpr (std::is_same_v<T, uint32_t>) {
    auto r = client->ReadRegister32(offset, mask);
    ASSERT_TRUE(r.ok());
    ASSERT_TRUE(r->is_ok());
    EXPECT_EQ(r->value()->value, value);

    auto w = client->WriteRegister32(offset, mask, value);
    ASSERT_TRUE(w.ok());
    ASSERT_TRUE(w->is_ok());
  } else if constexpr (std::is_same_v<T, uint64_t>) {
    auto r = client->ReadRegister64(offset, mask);
    ASSERT_TRUE(r.ok());
    ASSERT_TRUE(r->is_ok());
    EXPECT_EQ(r->value()->value, value);

    auto w = client->WriteRegister64(offset, mask, value);
    ASSERT_TRUE(w.ok());
    ASSERT_TRUE(w->is_ok());
  }
}

template <typename T>
void VerifyWidthIsolation() {
  constexpr T kMask = static_cast<T>(0xFEDC'BA98'7654'3210ULL);
  constexpr T kValue = static_cast<T>(0xCAFE'BABE'DEAD'BEEFULL);
  constexpr uint64_t kOffset = 0x00;

  IsolatedMock env;
  env.mock.ExpectRead<T>(kOffset, kMask, kValue);
  env.mock.ExpectWrite<T>(kOffset, kMask, kValue);

  if constexpr (!std::is_same_v<T, uint8_t>) {
    ASSERT_NO_FATAL_FAILURE(
        ExpectMismatchedWidthRejected<uint8_t>(env.client, kOffset, kMask, kValue));
  }
  if constexpr (!std::is_same_v<T, uint16_t>) {
    ASSERT_NO_FATAL_FAILURE(
        ExpectMismatchedWidthRejected<uint16_t>(env.client, kOffset, kMask, kValue));
  }
  if constexpr (!std::is_same_v<T, uint32_t>) {
    ASSERT_NO_FATAL_FAILURE(
        ExpectMismatchedWidthRejected<uint32_t>(env.client, kOffset, kMask, kValue));
  }
  if constexpr (!std::is_same_v<T, uint64_t>) {
    ASSERT_NO_FATAL_FAILURE(
        ExpectMismatchedWidthRejected<uint64_t>(env.client, kOffset, kMask, kValue));
  }

  // Queue must still contain T's expectation.
  EXPECT_EQ(ZX_ERR_INTERNAL, env.mock.VerifyAll());

  // Consume T's read & write.
  ASSERT_NO_FATAL_FAILURE(ExpectMatchingWidthSucceeded<T>(env.client, kOffset, kMask, kValue));

  EXPECT_OK(env.mock.VerifyAll());
}

TEST(MockRegistersGetMasksTest, ReturnsTypedMaskForEachWidth) {
  ASSERT_NO_FATAL_FAILURE(VerifyGetMasksForWidth<uint8_t>());
  ASSERT_NO_FATAL_FAILURE(VerifyGetMasksForWidth<uint16_t>());
  ASSERT_NO_FATAL_FAILURE(VerifyGetMasksForWidth<uint32_t>());
  ASSERT_NO_FATAL_FAILURE(VerifyGetMasksForWidth<uint64_t>());
}

TEST_F(MockRegistersTest, GetMasksSortsOffsetsAndDefaultsCountToOne) {
  registers_->SetMask<uint32_t>(0x20, 0xFFFF'0000);
  registers_->SetMask<uint32_t>(0x08, 0x0000'FFFF, 3);

  const ExpectedMask<uint32_t> kExpected[] = {
      {.offset = 0x08, .mask = 0x0000'FFFF, .count = 3},
      {.offset = 0x20, .mask = 0xFFFF'0000, .count = 1},
  };
  ASSERT_NO_FATAL_FAILURE(ExpectMasks<uint32_t>(client_, kExpected));
}

TEST(MockRegistersWidthQueueTest, MismatchedWidthCallsFailWithoutConsumingQueuedExpectation) {
  ASSERT_NO_FATAL_FAILURE(VerifyWidthIsolation<uint8_t>());
  ASSERT_NO_FATAL_FAILURE(VerifyWidthIsolation<uint16_t>());
  ASSERT_NO_FATAL_FAILURE(VerifyWidthIsolation<uint32_t>());
  ASSERT_NO_FATAL_FAILURE(VerifyWidthIsolation<uint64_t>());
}

TEST_F(MockRegistersTest, SixtyFourBitExpectationsPreserveUpper32Bits) {
  constexpr uint64_t kOffset = 0x00;
  constexpr uint64_t kMask = 0xFEDC'BA98'7654'3210ULL;
  constexpr uint64_t kValue = 0xCAFE'BABE'DEAD'BEEFULL;

  // Queue two 64-bit reads and two 64-bit writes.
  registers_->ExpectRead<uint64_t>(kOffset, kMask, kValue);
  registers_->ExpectRead<uint64_t>(kOffset, kMask, kValue);
  registers_->ExpectWrite<uint64_t>(kOffset, kMask, kValue);
  registers_->ExpectWrite<uint64_t>(kOffset, kMask, kValue);

  // Calls with upper 32 bits zeroed fail with ZX_ERR_INVALID_ARGS, consuming the first expectation.
  auto r_mismatch = client_->ReadRegister64(kOffset, 0x0000'0000'7654'3210ULL);
  ASSERT_TRUE(r_mismatch.ok());
  ASSERT_TRUE(r_mismatch->is_error());
  EXPECT_EQ(r_mismatch->error_value(), ZX_ERR_INVALID_ARGS);

  auto w_mismatch =
      client_->WriteRegister64(kOffset, 0x0000'0000'7654'3210ULL, 0x0000'0000'DEAD'BEEFULL);
  ASSERT_TRUE(w_mismatch.ok());
  ASSERT_TRUE(w_mismatch->is_error());
  EXPECT_EQ(w_mismatch->error_value(), ZX_ERR_INVALID_ARGS);

  // Calls with full 64-bit mask and value succeed, consuming the second expectation.
  auto r_match = client_->ReadRegister64(kOffset, kMask);
  ASSERT_TRUE(r_match.ok());
  ASSERT_TRUE(r_match->is_ok());
  EXPECT_EQ(r_match->value()->value, kValue);

  auto w_match = client_->WriteRegister64(kOffset, kMask, kValue);
  ASSERT_TRUE(w_match.ok());
  ASSERT_TRUE(w_match->is_ok());

  EXPECT_OK(registers_->VerifyAll());
}

}  // namespace

}  // namespace mock_registers
