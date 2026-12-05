// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/fake-registers/fake-registers.h>
#include <lib/registers/registers-io.h>

#include <thread>
#include <type_traits>
#include <vector>

#include <gtest/gtest.h>
#include <hwreg/bitfields.h>

#include "src/lib/testing/predicates/status.h"

namespace registers {
namespace {

static_assert(std::is_constructible_v<RegistersIo, const Registers&>);
static_assert(!std::is_constructible_v<RegistersIo, Registers&&>);
static_assert(!std::is_constructible_v<RegistersIo, const Registers&&>);

// Hex layout 0xUUUU'BB10:
//   [3:0]   nibble0  (0x0000'000F)
//   [7:4]   nibble1  (0x0000'00F0)
//   [15:8]  byte1    (0x0000'FF00)
//   [31:16] unowned  (0xFFFF'0000)
class TestReg32 : public hwreg::RegisterBase<TestReg32, uint32_t> {
 public:
  DEF_FIELD(3, 0, nibble0);
  DEF_FIELD(7, 4, nibble1);
  DEF_FIELD(15, 8, byte1);
  DEF_FIELD(31, 16, unowned);
  static auto Get(uint32_t offset = 0x100) { return hwreg::RegisterAddr<TestReg32>(offset); }
};

template <typename IntType>
class SplitWidthReg : public hwreg::RegisterBase<SplitWidthReg<IntType>, IntType> {
 public:
  using SelfType = SplitWidthReg<IntType>;
  static constexpr uint32_t kHalfBits = static_cast<uint32_t>(sizeof(IntType) * 4);
  static constexpr uint32_t kTopBit = static_cast<uint32_t>((sizeof(IntType) * 8) - 1);

  DEF_FIELD(kHalfBits - 1, 0, granted_low);
  DEF_FIELD(kTopBit, kHalfBits, unowned_high);

  static auto Get(uint32_t offset) { return hwreg::RegisterAddr<SelfType>(offset); }
};

class RegistersIoTest : public ::testing::Test {
 public:
  ~RegistersIoTest() override { loop_.Shutdown(); }

 protected:
  void SetUp() override { ASSERT_OK(loop_.StartThread("fake-registers-loop")); }

  void TearDown() override { loop_.Shutdown(); }

  zx::result<Registers> CreateRegisters() {
    zx::result client = fake_registers_.Connect();
    if (client.is_error()) {
      return client.take_error();
    }
    return Registers::Create(std::move(*client));
  }

  fake_registers::FakeRegisters& fake_registers() { return fake_registers_; }

 private:
  async::Loop loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
  fake_registers::FakeRegisters fake_registers_{loop_.dispatcher()};
};

template <typename T>
class RegistersIoWidthTest : public RegistersIoTest {};

using RegisterWidthTypes = ::testing::Types<uint8_t, uint16_t, uint32_t, uint64_t>;
TYPED_TEST_SUITE(RegistersIoWidthTest, RegisterWidthTypes);

TYPED_TEST(RegistersIoWidthTest, RmwUpdatesGrantedHalfAndPreservesUnownedHalf) {
  constexpr uint32_t kHalfBits = static_cast<uint32_t>(sizeof(TypeParam) * 4);
  constexpr uint64_t kOffset = 2 * sizeof(TypeParam);
  constexpr TypeParam kGrant = static_cast<TypeParam>((uint64_t{1} << kHalfBits) - 1);
  constexpr TypeParam kUnowned = static_cast<TypeParam>(0xABCD'EF12ULL) & kGrant;
  constexpr TypeParam kOldLow = static_cast<TypeParam>(0x1234'5678ULL) & kGrant;
  constexpr TypeParam kNewLow = static_cast<TypeParam>(0x9876'5432ULL) & kGrant;

  this->fake_registers().template SetMask<TypeParam>(kOffset, kGrant);
  this->fake_registers().template SetRegister<TypeParam>(
      kOffset, static_cast<TypeParam>(kUnowned << kHalfBits) | kOldLow);

  zx::result registers = this->CreateRegisters();
  ASSERT_OK(registers);

  RegistersIo io(*registers);
  SplitWidthReg<TypeParam>::Get(static_cast<uint32_t>(kOffset))
      .ReadFrom(&io)
      .set_granted_low(kNewLow)
      .WriteTo(&io);
  EXPECT_OK(io.status());

  ASSERT_EQ(this->fake_registers().reads().size(), 1u);
  EXPECT_EQ(this->fake_registers().reads()[0].offset, kOffset);
  EXPECT_EQ(this->fake_registers().reads()[0].mask, kGrant);
  EXPECT_EQ(this->fake_registers().reads()[0].width, sizeof(TypeParam));

  ASSERT_EQ(this->fake_registers().writes().size(), 1u);
  EXPECT_EQ(this->fake_registers().writes()[0].offset, kOffset);
  EXPECT_EQ(this->fake_registers().writes()[0].mask, kGrant);
  EXPECT_EQ(this->fake_registers().writes()[0].value, kNewLow);
  EXPECT_EQ(this->fake_registers().writes()[0].width, sizeof(TypeParam));

  EXPECT_EQ(this->fake_registers().template GetRegister<TypeParam>(kOffset),
            static_cast<TypeParam>(static_cast<TypeParam>(kUnowned << kHalfBits) | kNewLow));
}

template <typename AccessType>
void ExpectAccessWidthRejected(const Registers& registers, uint32_t offset) {
  RegistersIo read_io(registers);
  EXPECT_EQ(SplitWidthReg<AccessType>::Get(offset).ReadFrom(&read_io).reg_value(), 0u);
  EXPECT_STATUS(read_io.status(), ZX_ERR_OUT_OF_RANGE);

  RegistersIo write_io(registers);
  SplitWidthReg<AccessType>::Get(offset).FromValue(0).set_granted_low(1).WriteTo(&write_io);
  EXPECT_STATUS(write_io.status(), ZX_ERR_OUT_OF_RANGE);
}

TYPED_TEST(RegistersIoWidthTest, MismatchedAccessWidthsRejectedWithoutIpc) {
  constexpr uint32_t kOffset = 0x40;
  constexpr uint32_t kHalfBits = static_cast<uint32_t>(sizeof(TypeParam) * 4);
  constexpr TypeParam kGrant = static_cast<TypeParam>((uint64_t{1} << kHalfBits) - 1);

  this->fake_registers().template SetMask<TypeParam>(kOffset, kGrant);

  zx::result registers = this->CreateRegisters();
  ASSERT_OK(registers);

  if constexpr (!std::is_same_v<TypeParam, uint8_t>) {
    ExpectAccessWidthRejected<uint8_t>(*registers, kOffset);
  }
  if constexpr (!std::is_same_v<TypeParam, uint16_t>) {
    ExpectAccessWidthRejected<uint16_t>(*registers, kOffset);
  }
  if constexpr (!std::is_same_v<TypeParam, uint32_t>) {
    ExpectAccessWidthRejected<uint32_t>(*registers, kOffset);
  }
  if constexpr (!std::is_same_v<TypeParam, uint64_t>) {
    ExpectAccessWidthRejected<uint64_t>(*registers, kOffset);
  }

  EXPECT_TRUE(this->fake_registers().reads().empty());
  EXPECT_TRUE(this->fake_registers().writes().empty());
}

TEST_F(RegistersIoTest, CreateRejectsInvalidClientHandle) {
  EXPECT_STATUS(Registers::Create(fidl::ClientEnd<fuchsia_hardware_registers::Device>{}),
                ZX_ERR_BAD_HANDLE);
}

TEST_F(RegistersIoTest, CreatePropagatesGetMasksError) {
  fake_registers().InjectGetMasksError(ZX_ERR_INTERNAL);
  EXPECT_STATUS(CreateRegisters(), ZX_ERR_INTERNAL);
}

TEST_F(RegistersIoTest, CreateRejectsZeroCount) {
  fake_registers().SetMask<uint32_t>(0x100, 0xFFu, /*count=*/0);
  EXPECT_STATUS(CreateRegisters(), ZX_ERR_INVALID_ARGS);
}

TEST_F(RegistersIoTest, CreateRejectsMisalignedOffset) {
  fake_registers().SetMask<uint32_t>(0x102, 0xFFu);
  EXPECT_STATUS(CreateRegisters(), ZX_ERR_INVALID_ARGS);
}

TEST_F(RegistersIoTest, CreateRejectsRangeEndOverflow) {
  fake_registers().SetMask<uint32_t>(0xFFFF'FFFF'FFFF'FFFCULL, 0xFFu, /*count=*/0x4000'0000u);
  EXPECT_STATUS(CreateRegisters(), ZX_ERR_INVALID_ARGS);
}

TEST_F(RegistersIoTest, ReadRegisterAndWriteRegisterReturnStatusDirectly) {
  constexpr uint32_t kOffset = 0x100;
  fake_registers().SetMask<uint32_t>(kOffset, 0x0000'FFFFu);
  fake_registers().SetRegister<uint32_t>(kOffset, 0xABCD'0123u);

  zx::result registers = CreateRegisters();
  ASSERT_OK(registers);

  zx::result<uint32_t> value = registers->ReadRegister<uint32_t>(kOffset);
  ASSERT_OK(value);
  EXPECT_EQ(*value, 0x0000'0123u);

  EXPECT_OK(registers->WriteRegister<uint32_t>(0x0000'4567u, kOffset));
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(kOffset), 0xABCD'4567u);

  // A failed call doesn't affect later calls.
  EXPECT_STATUS(registers->ReadRegister<uint32_t>(0x200), ZX_ERR_OUT_OF_RANGE);
  EXPECT_STATUS(registers->WriteRegister<uint32_t>(0x0001'0000u, kOffset), ZX_ERR_ACCESS_DENIED);
  fake_registers().InjectNextWriteError(ZX_ERR_IO_REFUSED);
  EXPECT_STATUS(registers->WriteRegister<uint32_t>(0x1u, kOffset), ZX_ERR_IO_REFUSED);
  EXPECT_OK(registers->WriteRegister<uint32_t>(0x2u, kOffset));
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(kOffset), 0xABCD'0002u);
}

TEST_F(RegistersIoTest, FluentRmwPreservesUngrantedBits) {
  constexpr uint32_t kOffset = 0x100;
  constexpr uint32_t kGrant = 0x0000'FFFF;
  fake_registers().SetMask<uint32_t>(kOffset, kGrant);
  // Seed register with bits both inside and outside the client's grant: 0xABCD'0123.
  fake_registers().SetRegister<uint32_t>(kOffset, 0xABCD'0123);

  zx::result registers = CreateRegisters();
  ASSERT_OK(registers);

  RegistersIo io(*registers);
  TestReg32::Get(kOffset).ReadFrom(&io).set_nibble1(0x4).set_byte1(0x56).WriteTo(&io);
  EXPECT_OK(io.status());

  ASSERT_EQ(fake_registers().reads().size(), 1u);
  EXPECT_EQ(fake_registers().reads()[0].offset, kOffset);
  EXPECT_EQ(fake_registers().reads()[0].mask, kGrant);

  ASSERT_EQ(fake_registers().writes().size(), 1u);
  EXPECT_EQ(fake_registers().writes()[0].offset, kOffset);
  EXPECT_EQ(fake_registers().writes()[0].mask, kGrant);
  EXPECT_EQ(fake_registers().writes()[0].value, 0x0000'5643u);

  // Unowned upper bits (0xABCD'0000) and unmodified nibble0 (0x3) remain intact.
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(kOffset), 0xABCD'5643u);
}

TEST_F(RegistersIoTest, ConsecutiveWritesBothUseGrantMask) {
  constexpr uint32_t kOffset = 0x100;
  constexpr uint32_t kGrant = 0x0000'FFFFu;
  fake_registers().SetMask<uint32_t>(kOffset, kGrant);
  fake_registers().SetRegister<uint32_t>(kOffset, 0xABCD'0123u);

  zx::result registers = CreateRegisters();
  ASSERT_OK(registers);

  RegistersIo io(*registers);
  auto reg = TestReg32::Get(kOffset).ReadFrom(&io);
  reg.set_nibble1(0x4).WriteTo(&io);
  reg.set_byte1(0x56).WriteTo(&io);
  EXPECT_OK(io.status());

  ASSERT_EQ(fake_registers().reads().size(), 1u);
  ASSERT_EQ(fake_registers().writes().size(), 2u);

  EXPECT_EQ(fake_registers().writes()[0].offset, kOffset);
  EXPECT_EQ(fake_registers().writes()[0].mask, kGrant);
  EXPECT_EQ(fake_registers().writes()[0].value, 0x0000'0143u);

  EXPECT_EQ(fake_registers().writes()[1].offset, kOffset);
  EXPECT_EQ(fake_registers().writes()[1].mask, kGrant);
  EXPECT_EQ(fake_registers().writes()[1].value, 0x0000'5643u);
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(kOffset), 0xABCD'5643u);
}

TEST_F(RegistersIoTest, GrantLookupCoversCountAndNonOverlappingRangesAndRejectsOutOfBounds) {
  fake_registers().SetMask<uint32_t>(0x100, 0x0000'000Fu, /*count=*/3);
  fake_registers().SetMask<uint32_t>(0x200, 0x0000'00F0u, /*count=*/1);

  zx::result registers = CreateRegisters();
  ASSERT_OK(registers);

  {
    RegistersIo io(*registers);
    TestReg32::Get(0x100).FromValue(0).set_nibble0(1).WriteTo(&io);
    TestReg32::Get(0x104).FromValue(0).set_nibble0(2).WriteTo(&io);
    TestReg32::Get(0x108).FromValue(0).set_nibble0(3).WriteTo(&io);
    TestReg32::Get(0x200).FromValue(0).set_nibble1(4).WriteTo(&io);
    EXPECT_OK(io.status());
  }
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(0x100), 0x1u);
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(0x104), 0x2u);
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(0x108), 0x3u);
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(0x200), 0x40u);

  const uint32_t kInvalidOffsets[] = {0x0FC, 0x102, 0x10C, 0x180, 0x204};
  for (uint32_t bad_offset : kInvalidOffsets) {
    SCOPED_TRACE(bad_offset);
    RegistersIo read_io(*registers);
    EXPECT_EQ(TestReg32::Get(bad_offset).ReadFrom(&read_io).reg_value(), 0u);
    EXPECT_STATUS(read_io.status(), ZX_ERR_OUT_OF_RANGE);

    RegistersIo write_io(*registers);
    TestReg32::Get(bad_offset).FromValue(0).set_nibble0(1).WriteTo(&write_io);
    EXPECT_STATUS(write_io.status(), ZX_ERR_OUT_OF_RANGE);
  }

  EXPECT_TRUE(fake_registers().reads().empty());
  EXPECT_EQ(fake_registers().writes().size(), 4u);
}

TEST_F(RegistersIoTest, ModifyingBitsOutsideGrantLatchesAccessDenied) {
  constexpr uint32_t kOffset = 0x100;
  fake_registers().SetMask<uint32_t>(kOffset, 0x0000'FFFFu);
  fake_registers().SetRegister<uint32_t>(kOffset, 0x1111'0000u);

  zx::result registers = CreateRegisters();
  ASSERT_OK(registers);

  // RMW touching bits 31..16 (outside grant 0x0000FFFF) is dropped client-side.
  RegistersIo rmw_io(*registers);
  TestReg32::Get(kOffset).ReadFrom(&rmw_io).set_unowned(0x2222).WriteTo(&rmw_io);
  EXPECT_STATUS(rmw_io.status(), ZX_ERR_ACCESS_DENIED);
  EXPECT_TRUE(fake_registers().writes().empty());
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(kOffset), 0x1111'0000u);

  // FromValue write touching bits 31..16 is also dropped client-side.
  RegistersIo write_io(*registers);
  TestReg32::Get(kOffset).FromValue(0).set_unowned(0x0001).WriteTo(&write_io);
  EXPECT_STATUS(write_io.status(), ZX_ERR_ACCESS_DENIED);
  EXPECT_TRUE(fake_registers().writes().empty());
}

TEST_F(RegistersIoTest, ReadFailureDropsSubsequentWritesOnSameInstanceOnly) {
  constexpr uint32_t kOffset = 0x100;
  constexpr uint32_t kGrant = 0x0000'FFFFu;
  fake_registers().SetMask<uint32_t>(kOffset, kGrant);
  fake_registers().SetRegister<uint32_t>(kOffset, 0xABCD'0000u);
  fake_registers().InjectNextReadError(ZX_ERR_IO);

  zx::result registers = CreateRegisters();
  ASSERT_OK(registers);

  RegistersIo failed_io(*registers);
  auto reg = TestReg32::Get(kOffset).ReadFrom(&failed_io);
  reg.set_nibble0(1).WriteTo(&failed_io);
  reg.set_nibble1(3).WriteTo(&failed_io);
  TestReg32::Get(kOffset).FromValue(0).set_byte1(0x10).WriteTo(&failed_io);
  EXPECT_STATUS(failed_io.status(), ZX_ERR_IO);
  EXPECT_TRUE(fake_registers().writes().empty());
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(kOffset), 0xABCD'0000u);

  // The error stays latched on the failed instance, and a new instance on the same Registers
  // starts without it.
  RegistersIo io(*registers);
  TestReg32::Get(kOffset).FromValue(0).set_nibble0(1).set_byte1(0x42).WriteTo(&io);
  EXPECT_OK(io.status());
  EXPECT_STATUS(failed_io.status(), ZX_ERR_IO);
  ASSERT_EQ(fake_registers().writes().size(), 1u);
  EXPECT_EQ(fake_registers().writes()[0].offset, kOffset);
  EXPECT_EQ(fake_registers().writes()[0].mask, kGrant);
  EXPECT_EQ(fake_registers().writes()[0].value, 0x0000'4201u);
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(kOffset), 0xABCD'4201u);
}

TEST_F(RegistersIoTest, WriteFailurePreservesFirstLatchedErrorAcrossSubsequentOps) {
  constexpr uint32_t kOffset = 0x100;
  constexpr uint32_t kGrant = 0x0000'FFFFu;
  fake_registers().SetMask<uint32_t>(kOffset, kGrant);
  fake_registers().SetRegister<uint32_t>(kOffset, 0xABCD'0000u);
  fake_registers().InjectNextWriteError(ZX_ERR_IO_REFUSED);

  zx::result registers = CreateRegisters();
  ASSERT_OK(registers);

  RegistersIo io(*registers);
  TestReg32::Get(kOffset).FromValue(0).set_nibble0(1).WriteTo(&io);
  EXPECT_STATUS(io.status(), ZX_ERR_IO_REFUSED);
  ASSERT_EQ(fake_registers().writes().size(), 1u);

  // Subsequent reads and writes (even if another error or out-of-range offset is hit) are dropped
  // without IPC and do not overwrite the first latched error.
  fake_registers().InjectNextReadError(ZX_ERR_TIMED_OUT);
  EXPECT_EQ(TestReg32::Get(kOffset).ReadFrom(&io).reg_value(), 0u);
  TestReg32::Get(0x200).FromValue(0).set_nibble0(1).WriteTo(&io);
  EXPECT_STATUS(io.status(), ZX_ERR_IO_REFUSED);
  EXPECT_TRUE(fake_registers().reads().empty());
  EXPECT_EQ(fake_registers().writes().size(), 1u);
}

TEST_F(RegistersIoTest, ReadOnlyBitsPreservedOnFullRegisterWrite) {
  constexpr uint32_t kOffset = 0x100;
  constexpr uint32_t kGrant = 0xFFFF'FFFFu;
  constexpr uint32_t kReadOnlyMask = 0xC000'0000u;
  fake_registers().SetMask<uint32_t>(kOffset, kGrant);
  fake_registers().SetReadOnlyMask<uint32_t>(kOffset, kReadOnlyMask);
  fake_registers().SetRegister<uint32_t>(kOffset, kReadOnlyMask);

  zx::result registers = CreateRegisters();
  ASSERT_OK(registers);

  RegistersIo io(*registers);
  TestReg32::Get(kOffset).FromValue(0x1234'5678u).WriteTo(&io);
  EXPECT_OK(io.status());

  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(kOffset), 0xD234'5678u);
}

TEST_F(RegistersIoTest, ThreadsShareRegistersWithSeparateRegistersIo) {
  constexpr size_t kThreads = 4;
  constexpr size_t kIterations = 50;
  constexpr uint32_t kUngrantedOffset = 0x200;
  for (size_t t = 0; t < kThreads; ++t) {
    const uint32_t offset = static_cast<uint32_t>(0x100 + (t * 4));
    fake_registers().SetMask<uint32_t>(offset, 0xFFFF'FFFFu);
    fake_registers().SetRegister<uint32_t>(offset, 0u);
  }

  zx::result registers = CreateRegisters();
  ASSERT_OK(registers);

  // Every other thread also fails an access on each iteration, which must not disturb the
  // read-modify-writes the other threads make through the same Registers.
  std::vector<std::thread> workers;
  workers.reserve(kThreads);
  for (size_t t = 0; t < kThreads; ++t) {
    workers.emplace_back([&registers, t] {
      const uint32_t offset = static_cast<uint32_t>(0x100 + (t * 4));
      for (size_t iter = 0; iter < kIterations; ++iter) {
        if (t % 2 == 0) {
          RegistersIo failed_io(*registers);
          TestReg32::Get(kUngrantedOffset).FromValue(1).WriteTo(&failed_io);
          EXPECT_STATUS(failed_io.status(), ZX_ERR_OUT_OF_RANGE);
        }
        RegistersIo io(*registers);
        auto reg = TestReg32::Get(offset).ReadFrom(&io);
        reg.set_reg_value(reg.reg_value() + 1).WriteTo(&io);
        EXPECT_OK(io.status());
      }
    });
  }
  for (std::thread& worker : workers) {
    worker.join();
  }

  for (size_t t = 0; t < kThreads; ++t) {
    const uint32_t offset = static_cast<uint32_t>(0x100 + (t * 4));
    EXPECT_EQ(fake_registers().GetRegister<uint32_t>(offset), kIterations);
  }
}

TEST(FakeRegistersLifetimeTest, DestroyingFakeBeforeLoopShutdownIsSafe) {
  async::Loop loop{&kAsyncLoopConfigNoAttachToCurrentThread};
  ASSERT_OK(loop.StartThread("fake-registers-lifetime"));
  fidl::ClientEnd<fuchsia_hardware_registers::Device> client;
  {
    fake_registers::FakeRegisters fake{loop.dispatcher()};
    fake.SetMask<uint32_t>(0x100, 0xFFFFu);
    zx::result connected = fake.Connect();
    ASSERT_OK(connected);
    client = std::move(*connected);
  }
  fidl::WireSyncClient sync_client(std::move(client));
  ASSERT_TRUE(sync_client->GetMasks().ok());
}

}  // namespace
}  // namespace registers
