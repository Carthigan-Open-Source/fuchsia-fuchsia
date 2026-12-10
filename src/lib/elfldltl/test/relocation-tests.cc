// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/layout.h>
#include <lib/elfldltl/link.h>
#include <lib/elfldltl/machine.h>
#include <lib/elfldltl/memory.h>
#include <lib/elfldltl/relocation.h>
#include <lib/elfldltl/symbol.h>
#include <lib/elfldltl/testing/diagnostics.h>
#include <lib/elfldltl/testing/typed-test.h>
#include <lib/fit/result.h>

#include <algorithm>
#include <array>
#include <concepts>
#include <limits>
#include <span>
#include <vector>

#include <gtest/gtest.h>

namespace {

FORMAT_TYPED_TEST_SUITE(ElfldltlRelocationTests);

TYPED_TEST(ElfldltlRelocationTests, VisitRelativeEmpty) {
  using RelocInfo = elfldltl::RelocationInfo<typename TestFixture::Elf>;
  RelocInfo info;
  size_t count = 0;
  EXPECT_TRUE(info.VisitRelative([&count](auto&& reloc) -> bool {
    ++count;
    return false;
  }));
  EXPECT_EQ(0u, count);
}

template <class RelocInfo>
constexpr typename RelocInfo::size_type RelocOffset(const RelocInfo& info,
                                                    const typename RelocInfo::Rel& reloc) {
  return reloc.offset;
}

template <class RelocInfo>
constexpr typename RelocInfo::size_type RelocOffset(const RelocInfo& info,
                                                    const typename RelocInfo::Rela& reloc) {
  return reloc.offset;
}

template <class RelocInfo>
constexpr typename RelocInfo::size_type RelocOffset(const RelocInfo& info,
                                                    const typename RelocInfo::size_type& reloc) {
  return reloc;
}

template <class RelocInfo>
constexpr typename RelocInfo::Addend RelocAddend(const RelocInfo& info,
                                                 const typename RelocInfo::Rel& reloc) {
  return 0;
}

template <class RelocInfo>
constexpr typename RelocInfo::Addend RelocAddend(const RelocInfo& info,
                                                 const typename RelocInfo::Rela& reloc) {
  return reloc.addend;
}

template <class RelocInfo>
constexpr typename RelocInfo::Addend RelocAddend(const RelocInfo& info,
                                                 const typename RelocInfo::size_type& reloc) {
  return 0;
}

constexpr auto kTestMachine = elfldltl::ElfMachine::kNone;
using TestType = elfldltl::RelocationTraits<kTestMachine>::Type;
constexpr uint32_t kRelativeType = static_cast<uint32_t>(TestType::kRelative);

template <class Elf, bool BadCount = false>
void VisitRelativeRel() {
  using RelocInfo = elfldltl::RelocationInfo<Elf>;
  using Rel = typename RelocInfo::Rel;

  constexpr Rel relocs[] = {
      {8, Rel::MakeInfo(0, kRelativeType)},
      {24, Rel::MakeInfo(0, kRelativeType)},
  };

  RelocInfo info;
  info.set_rel(relocs, BadCount ? 99 : 2);

  EXPECT_TRUE(RelocInfo::template ValidateRelative<kTestMachine>(info.rel_relative()));

  size_t count = 0;
  EXPECT_TRUE(info.VisitRelative([&](auto&& reloc) -> bool {
    auto offset = RelocOffset(info, reloc);
    switch (count++) {
      case 0:
        EXPECT_EQ(8u, offset);
        break;
      case 1:
        EXPECT_EQ(24u, offset);
        break;
    }
    return true;
  }));
  EXPECT_EQ(2u, count);
}

TYPED_TEST(ElfldltlRelocationTests, VisitRelativeRel) {
  VisitRelativeRel<typename TestFixture::Elf>();
}

TYPED_TEST(ElfldltlRelocationTests, VisitRelativeBadRelCount) {
  VisitRelativeRel<typename TestFixture::Elf, true>();
}

template <class Elf, bool BadCount = false>
void VisitRelativeRela() {
  using RelocInfo = elfldltl::RelocationInfo<Elf>;
  using Rela = typename RelocInfo::Rela;

  constexpr Rela relocs[] = {
      {8, Rela::MakeInfo(0, kRelativeType), 0x11111111},
      {24, Rela::MakeInfo(0, kRelativeType), 0x33333333},
  };

  RelocInfo info;
  info.set_rela(relocs, BadCount ? 99 : 2);

  EXPECT_TRUE(RelocInfo::template ValidateRelative<kTestMachine>(info.rela_relative()));

  size_t count = 0;
  EXPECT_TRUE(info.VisitRelative([&](auto&& reloc) -> bool {
    auto offset = RelocOffset(info, reloc);
    auto addend = RelocAddend(info, reloc)();
    switch (count++) {
      case 0:
        EXPECT_EQ(8u, offset);
        EXPECT_EQ(0x11111111, addend);
        break;
      case 1:
        EXPECT_EQ(24u, offset);
        EXPECT_EQ(0x33333333, addend);
        break;
    }
    return true;
  }));
  EXPECT_EQ(2u, count);
}

TYPED_TEST(ElfldltlRelocationTests, VisitRelativeRela) {
  VisitRelativeRela<typename TestFixture::Elf>();
}

TYPED_TEST(ElfldltlRelocationTests, VisitRelativeBadRelaCount) {
  VisitRelativeRela<typename TestFixture::Elf, true>();
}

TYPED_TEST(ElfldltlRelocationTests, VisitRelativeRelrSingle) {
  using RelocInfo = elfldltl::RelocationInfo<typename TestFixture::Elf>;
  using Addr = typename RelocInfo::Addr;

  constexpr Addr relocs[] = {
      8,
  };

  RelocInfo info;
  info.set_relr(relocs);

  EXPECT_TRUE(RelocInfo::ValidateRelative(info.relr()));

  size_t count = 0;
  EXPECT_TRUE(info.VisitRelative([&](auto&& reloc) -> bool {
    auto offset = RelocOffset(info, reloc);
    switch (count++) {
      case 0:
        EXPECT_EQ(8u, offset);
        break;
    }
    return true;
  }));
  EXPECT_EQ(1u, count);
}

TYPED_TEST(ElfldltlRelocationTests, VisitRelativeRelrNoBitmaps) {
  using RelocInfo = elfldltl::RelocationInfo<typename TestFixture::Elf>;
  using Addr = typename RelocInfo::Addr;

  constexpr Addr relocs[] = {
      0x8,
      0x18,
      0x28,
  };

  RelocInfo info;
  info.set_relr(relocs);

  EXPECT_TRUE(RelocInfo::ValidateRelative(info.relr()));

  size_t count = 0;
  EXPECT_TRUE(info.VisitRelative([&](auto&& reloc) -> bool {
    auto offset = RelocOffset(info, reloc);
    switch (count++) {
      case 0:
        EXPECT_EQ(0x8u, offset);
        break;
      case 1:
        EXPECT_EQ(0x18u, offset);
        break;
      case 2:
        EXPECT_EQ(0x28u, offset);
        break;
    }
    return true;
  }));
  EXPECT_EQ(3u, count);
}

TYPED_TEST(ElfldltlRelocationTests, VisitRelativeRelrSingleBitmap) {
  using RelocInfo = elfldltl::RelocationInfo<typename TestFixture::Elf>;
  using Addr = typename RelocInfo::Addr;

  constexpr Addr relocs[] = {
      0x8,
      0b10101,
  };

  RelocInfo info;
  info.set_relr(relocs);

  EXPECT_TRUE(RelocInfo::ValidateRelative(info.relr()));

  size_t count = 0;
  EXPECT_TRUE(info.VisitRelative([&](auto&& reloc) -> bool {
    auto offset = RelocOffset(info, reloc);
    EXPECT_EQ(0x8 + (sizeof(Addr) * 2 * count), offset);
    ++count;
    return true;
  }));
  EXPECT_EQ(3u, count);
}

TYPED_TEST(ElfldltlRelocationTests, VisitRelativeRelrMultipleBitmaps) {
  using RelocInfo = elfldltl::RelocationInfo<typename TestFixture::Elf>;
  using Addr = typename RelocInfo::Addr;
  using size_type = typename RelocInfo::size_type;

  constexpr auto bitmap = [](uint32_t bits) -> size_type {
    if constexpr (sizeof(Addr) == sizeof(uint32_t)) {
      return bits;
    } else {
      return (static_cast<uint64_t>(bits) << 32) | bits;
    }
  };

  constexpr Addr relocs[] = {
      0x8,
      bitmap(0x55555555),
      bitmap(0xaaaaaaaa) | 1,
  };

  RelocInfo info;
  info.set_relr(relocs);

  EXPECT_TRUE(RelocInfo::ValidateRelative(info.relr()));

  size_t count = 0;
  EXPECT_TRUE(info.VisitRelative([&](auto&& reloc) -> bool {
    auto offset = RelocOffset(info, reloc);
    EXPECT_EQ(0x8 + (sizeof(Addr) * 2 * count), offset) << sizeof(Addr) << " * 2 * " << count;
    ++count;
    return true;
  }));

  EXPECT_EQ(static_cast<size_t>(TestFixture::Elf::kAddressBits), count);
}

TYPED_TEST(ElfldltlRelocationTests, VisitSymbolicEmpty) {
  using RelocInfo = elfldltl::RelocationInfo<typename TestFixture::Elf>;
  RelocInfo info;
  size_t count = 0;
  EXPECT_TRUE(info.VisitSymbolic([&count](auto&& reloc) -> bool {
    ++count;
    return false;
  }));
  EXPECT_EQ(0u, count);
}

constexpr uint32_t kAbsoluteType = static_cast<uint32_t>(TestType::kAbsolute);
constexpr uint32_t kPltType = static_cast<uint32_t>(TestType::kPlt);

TYPED_TEST(ElfldltlRelocationTests, VisitSymbolicRel) {
  using Elf = TestFixture::Elf;
  using RelocInfo = elfldltl::RelocationInfo<Elf>;
  using Rel = RelocInfo::Rel;

  constexpr Rel relocs[] = {
      {8, Rel::MakeInfo(0, kRelativeType)},
      {16, Rel::MakeInfo(1, kAbsoluteType)},
      {24, Rel::MakeInfo(2, kAbsoluteType)},
  };

  RelocInfo info;
  info.set_rel(relocs, 1);

  size_t count = 0;
  EXPECT_TRUE(info.VisitSymbolic([&](auto&& reloc) -> bool {
    auto offset = RelocOffset(info, reloc);
    switch (count++) {
      case 0:
        EXPECT_EQ(16u, offset);
        EXPECT_EQ(1u, reloc.symndx());
        break;
      case 1:
        EXPECT_EQ(24u, offset);
        EXPECT_EQ(2u, reloc.symndx());
        break;
      default:
        ADD_FAILURE() << "unexpected relocation #" << count;
        break;
    }
    return true;
  }));
  EXPECT_EQ(2u, count);

  // Returning false stops the walk early.
  count = 0;
  EXPECT_FALSE(info.VisitSymbolic([&](auto&& reloc) -> bool {
    EXPECT_EQ(16u, RelocOffset(info, reloc));
    ++count;
    return false;
  }));
  EXPECT_EQ(1u, count);
}

TYPED_TEST(ElfldltlRelocationTests, VisitSymbolicRela) {
  using Elf = TestFixture::Elf;
  using RelocInfo = elfldltl::RelocationInfo<Elf>;
  using Rela = RelocInfo::Rela;

  constexpr Rela relocs[] = {
      {8, Rela::MakeInfo(0, kRelativeType), 0},
      {16, Rela::MakeInfo(1, kAbsoluteType), 123},
      {24, Rela::MakeInfo(2, kAbsoluteType), 456},
  };

  RelocInfo info;
  info.set_rela(relocs, 1);

  size_t count = 0;
  EXPECT_TRUE(info.VisitSymbolic([&](auto&& reloc) -> bool {
    auto offset = RelocOffset(info, reloc);
    auto addend = RelocAddend(info, reloc)();
    switch (count++) {
      case 0:
        EXPECT_EQ(16u, offset);
        EXPECT_EQ(1u, reloc.symndx());
        EXPECT_EQ(123, addend);
        break;
      case 1:
        EXPECT_EQ(24u, offset);
        EXPECT_EQ(2u, reloc.symndx());
        EXPECT_EQ(456, addend);
        break;
      default:
        ADD_FAILURE() << "unexpected relocation #" << count;
        break;
    }
    return true;
  }));
  EXPECT_EQ(2u, count);

  // Returning false stops the walk early.
  count = 0;
  EXPECT_FALSE(info.VisitSymbolic([&](auto&& reloc) -> bool {
    EXPECT_EQ(16u, RelocOffset(info, reloc));
    ++count;
    return false;
  }));
  EXPECT_EQ(1u, count);
}

TYPED_TEST(ElfldltlRelocationTests, VisitSymbolicJmprelRel) {
  using Elf = TestFixture::Elf;
  using RelocInfo = elfldltl::RelocationInfo<Elf>;
  using Rel = RelocInfo::Rel;

  constexpr Rel jmprel[] = {
      {32, Rel::MakeInfo(3, kPltType)},
      {40, Rel::MakeInfo(4, kPltType)},
  };

  RelocInfo info;
  info.set_jmprel(typename RelocInfo::RelTable{jmprel});

  size_t count = 0;
  EXPECT_TRUE(info.VisitSymbolic([&](auto&& reloc) -> bool {
    auto offset = RelocOffset(info, reloc);
    switch (count++) {
      case 0:
        EXPECT_EQ(32u, offset);
        EXPECT_EQ(3u, reloc.symndx());
        EXPECT_EQ(kPltType, reloc.type());
        break;
      case 1:
        EXPECT_EQ(40u, offset);
        EXPECT_EQ(4u, reloc.symndx());
        EXPECT_EQ(kPltType, reloc.type());
        break;
      default:
        ADD_FAILURE() << "unexpected relocation #" << count;
        break;
    }
    return true;
  }));
  EXPECT_EQ(2u, count);

  // Returning false stops the jmprel walk early.
  count = 0;
  EXPECT_FALSE(info.VisitSymbolic([&](auto&& reloc) -> bool {
    EXPECT_EQ(32u, RelocOffset(info, reloc));
    ++count;
    return false;
  }));
  EXPECT_EQ(1u, count);
}

TYPED_TEST(ElfldltlRelocationTests, VisitSymbolicJmprelRela) {
  using Elf = TestFixture::Elf;
  using RelocInfo = elfldltl::RelocationInfo<Elf>;
  using Rela = RelocInfo::Rela;

  constexpr Rela jmprel[] = {
      {32, Rela::MakeInfo(3, kPltType), 789},
      {40, Rela::MakeInfo(4, kPltType), 1011},
  };

  RelocInfo info;
  info.set_jmprel(typename RelocInfo::RelaTable{jmprel});

  size_t count = 0;
  EXPECT_TRUE(info.VisitSymbolic([&](auto&& reloc) -> bool {
    auto offset = RelocOffset(info, reloc);
    auto addend = RelocAddend(info, reloc)();
    switch (count++) {
      case 0:
        EXPECT_EQ(32u, offset);
        EXPECT_EQ(3u, reloc.symndx());
        EXPECT_EQ(kPltType, reloc.type());
        EXPECT_EQ(789, addend);
        break;
      case 1:
        EXPECT_EQ(40u, offset);
        EXPECT_EQ(4u, reloc.symndx());
        EXPECT_EQ(kPltType, reloc.type());
        EXPECT_EQ(1011, addend);
        break;
      default:
        ADD_FAILURE() << "unexpected relocation #" << count;
        break;
    }
    return true;
  }));
  EXPECT_EQ(2u, count);

  // Returning false stops the jmprel walk early.
  count = 0;
  EXPECT_FALSE(info.VisitSymbolic([&](auto&& reloc) -> bool {
    EXPECT_EQ(32u, RelocOffset(info, reloc));
    ++count;
    return false;
  }));
  EXPECT_EQ(1u, count);
}

template <class Image>
bool AllZero(const Image& image) {
  return std::ranges::all_of(std::as_bytes(std::span(image)),
                             [](std::byte b) { return b == std::byte{0}; });
}

TYPED_TEST(ElfldltlRelocationTests, RelocateRelativeMisaligned) {
  using Elf = typename TestFixture::Elf;
  using RelocInfo = elfldltl::RelocationInfo<Elf>;
  using Addr = typename RelocInfo::Addr;
  using Rel = typename RelocInfo::Rel;
  using Rela = typename RelocInfo::Rela;
  using size_type = typename RelocInfo::size_type;

  constexpr size_type kMisalignedOdd = sizeof(Addr) + 1;
  // Half-word aligned (2 for 32-bit, 4 for 64-bit) checks natural alignment
  // (sizeof(Addr)) even on hosts where alignof(Addr) < sizeof(Addr), and is
  // also even so it is a valid RELR address entry.
  constexpr size_type kMisalignedHalf = sizeof(Addr) + sizeof(Addr) / 2;

  std::array<Addr, 4> image{};
  elfldltl::DirectMemory memory{std::as_writable_bytes(std::span(image)), 0};

  for (size_type offset : {kMisalignedOdd, kMisalignedHalf}) {
    const Rela relocs[] = {
        {offset, Rela::MakeInfo(0, kRelativeType), 0x1234},
    };
    RelocInfo info;
    info.set_rela(relocs, 1);
    elfldltl::testing::ExpectedSingleError diag{"misaligned address in RELATIVE relocation",
                                                elfldltl::FileAddress{offset}};
    elfldltl::RelocateRelative(diag, memory, info, 0x1000);
  }

  for (size_type offset : {kMisalignedOdd, kMisalignedHalf}) {
    const Rel relocs[] = {
        {offset, Rel::MakeInfo(0, kRelativeType)},
    };
    RelocInfo info;
    info.set_rel(relocs, 1);
    elfldltl::testing::ExpectedSingleError diag{"misaligned address in RELATIVE relocation",
                                                elfldltl::FileAddress{offset}};
    elfldltl::RelocateRelative(diag, memory, info, 0x1000);
  }

  {
    constexpr Addr relocs[] = {
        kMisalignedHalf,
    };
    RelocInfo info;
    info.set_relr(relocs);
    elfldltl::testing::ExpectedSingleError diag{"misaligned address in RELATIVE relocation",
                                                elfldltl::FileAddress{kMisalignedHalf}};
    elfldltl::RelocateRelative(diag, memory, info, 0x1000);
  }

  EXPECT_TRUE(AllZero(image));
}

// This satisfies the RelocateSymbolic Definition API, but nothing should use
// it in the test below.
template <class Elf, elfldltl::ElfMachine Machine>
struct UnusedDefinition {
  constexpr bool undefined_weak() const { return false; }
  constexpr const Elf::Sym& symbol() const { return *symbol_; }
  constexpr Elf::size_type bias() const { return 0; }
  constexpr Elf::size_type tls_module_id() const { return 0; }
  constexpr Elf::size_type static_tls_bias() const { return 0; }

  template <class Diagnostics>
  constexpr fit::result<bool, typename Elf::template TlsDescGot<Machine>> tls_desc(
      Diagnostics& diag) const {
    return fit::error{false};
  }

  constexpr Elf::template TlsDescGot<Machine> tls_desc_undefined_weak() const { return {}; }

  const Elf::Sym* symbol_ = nullptr;
};

TYPED_TEST(ElfldltlRelocationTests, RelocateSymbolicMisaligned) {
  using Elf = typename TestFixture::Elf;
  using RelocInfo = elfldltl::RelocationInfo<Elf>;
  using Addr = typename RelocInfo::Addr;
  using Rela = typename RelocInfo::Rela;
  using size_type = typename RelocInfo::size_type;
  using Sym = typename Elf::Sym;
  using Definition = UnusedDefinition<Elf, kTestMachine>;

  constexpr size_type kMisalignedOdd = sizeof(Addr) + 1;
  constexpr size_type kMisalignedHalf = sizeof(Addr) + sizeof(Addr) / 2;
  constexpr uint32_t kAbsoluteType = static_cast<uint32_t>(TestType::kAbsolute);

  std::array<Addr, 4> image{};
  elfldltl::DirectMemory memory{std::as_writable_bytes(std::span(image)), 0};

  elfldltl::SymbolInfo<Elf> symbol_info;
  auto resolve = [](const Sym& sym, elfldltl::RelocateTls tls) -> fit::result<bool, Definition> {
    ADD_FAILURE() << "misaligned relocation should not be resolved";
    return fit::error{false};
  };

  for (size_type offset : {kMisalignedOdd, kMisalignedHalf}) {
    const Rela relocs[] = {
        {offset, Rela::MakeInfo(0, kAbsoluteType), 0x1234},
    };
    RelocInfo info;
    info.set_rela(relocs, 0);

    elfldltl::testing::ExpectedSingleError diag{"misaligned address in relocation",
                                                elfldltl::FileAddress{offset}};
    elfldltl::RelocateSymbolic<kTestMachine>(memory, diag, info, symbol_info, 0x1000, resolve);
  }

  {
    constexpr uint32_t kNoneType = static_cast<uint32_t>(TestType::kNone);
    const Rela relocs[] = {
        {kMisalignedOdd, Rela::MakeInfo(0, kNoneType), 0},
    };
    RelocInfo info;
    info.set_rela(relocs, 0);

    elfldltl::testing::ExpectedSingleError diag{"R_*_NONE relocation record encountered"};
    elfldltl::RelocateSymbolic<kTestMachine>(memory, diag, info, symbol_info, 0x1000, resolve);
  }

  EXPECT_TRUE(AllZero(image));
}

template <class Elf>
class RecordingMemory : public elfldltl::DirectMemory {
 public:
  using size_type = Elf::size_type;

  enum class Op : uint8_t {
    kStoreAddress,
    kStoreAddAddress,
    kStoreValue,
    kStoreAddValue,
  };

  struct Record {
    size_type offset;
    Op op;

    constexpr bool operator==(const Record&) const = default;
  };

  using DirectMemory::DirectMemory;

  template <typename T, std::convertible_to<T> U>
  bool StoreAddress(uintptr_t ptr, U value) {
    records_.push_back({static_cast<size_type>(ptr), Op::kStoreAddress});
    return DirectMemory::StoreAddress<T>(ptr, value);
  }

  template <typename T, std::convertible_to<T> U>
  bool StoreAddAddress(uintptr_t ptr, U value) {
    records_.push_back({static_cast<size_type>(ptr), Op::kStoreAddAddress});
    return DirectMemory::StoreAddAddress<T>(ptr, value);
  }

  template <typename T, std::convertible_to<T> U>
  bool StoreValue(uintptr_t ptr, U value) {
    records_.push_back({static_cast<size_type>(ptr), Op::kStoreValue});
    return DirectMemory::StoreValue<T>(ptr, value);
  }

  template <typename T, std::convertible_to<T> U>
  bool StoreAddValue(uintptr_t ptr, U value) {
    records_.push_back({static_cast<size_type>(ptr), Op::kStoreAddValue});
    return DirectMemory::StoreAddValue<T>(ptr, value);
  }

  const std::vector<Record>& records() const { return records_; }
  void clear_records() { records_.clear(); }

 private:
  std::vector<Record> records_;
};

TYPED_TEST(ElfldltlRelocationTests, RelocateRelativeStoreMethods) {
  using Elf = TestFixture::Elf;
  using RelocInfo = elfldltl::RelocationInfo<Elf>;
  using Addr = RelocInfo::Addr;
  using Rel = RelocInfo::Rel;
  using Rela = RelocInfo::Rela;
  using size_type = RelocInfo::size_type;
  using Op = RecordingMemory<Elf>::Op;
  using Record = RecordingMemory<Elf>::Record;

  constexpr size_type kBias = 0x10000;
  std::array<Addr, 4> image = {0, 0x20, 0x30, 0};
  RecordingMemory<Elf> memory{std::as_writable_bytes(std::span(image)), 0};
  auto diag = elfldltl::testing::ExpectOkDiagnostics();

  const Rela rela[] = {{0, Rela::MakeInfo(0, kRelativeType), 0x10}};
  const Rel rel[] = {{sizeof(Addr), Rel::MakeInfo(0, kRelativeType)}};
  constexpr Addr relr[] = {2 * sizeof(Addr)};

  RelocInfo info;
  info.set_rela(rela, 1);
  info.set_rel(rel, 1);
  info.set_relr(relr);
  ASSERT_TRUE(elfldltl::RelocateRelative(diag, memory, info, kBias));

  EXPECT_EQ(image[0](), kBias + 0x10);
  EXPECT_EQ(image[1](), kBias + 0x20);
  EXPECT_EQ(image[2](), kBias + 0x30);

  const std::vector<Record> expected = {
      // VisitRelative visits REL, then RELA, then RELR.
      {sizeof(Addr), Op::kStoreAddAddress},
      {0, Op::kStoreAddress},
      {2 * sizeof(Addr), Op::kStoreAddAddress},
  };
  EXPECT_EQ(memory.records(), expected);
}

template <class Elf, elfldltl::ElfMachine Machine>
struct StoreMethodDefinition {
  constexpr bool undefined_weak() const { return weak_; }
  constexpr const Elf::Sym& symbol() const { return *symbol_; }
  constexpr Elf::size_type bias() const { return bias_; }
  constexpr Elf::size_type tls_module_id() const { return 3; }
  constexpr Elf::size_type static_tls_bias() const { return 0x40; }

  template <class Diagnostics>
  constexpr fit::result<bool, typename Elf::template TlsDescGot<Machine>> tls_desc(
      Diagnostics&) const {
    return fit::ok(typename Elf::template TlsDescGot<Machine>{
        .function = 0x20000,
        .value = 0x80,
    });
  }

  constexpr Elf::template TlsDescGot<Machine> tls_desc_undefined_weak() const {
    return {.function = 0x20010, .value = 0};
  }

  const Elf::Sym* symbol_ = nullptr;
  Elf::size_type bias_ = 0;
  bool weak_ = false;
};

template <class Elf, elfldltl::ElfMachine Machine>
struct AddendStoreMethodDefinition : public StoreMethodDefinition<Elf, Machine> {
  template <class Diagnostics>
  constexpr fit::result<bool, typename Elf::template TlsDescGot<Machine>> tls_desc(
      Diagnostics&, Elf::Addend addend) const {
    return fit::ok(typename Elf::template TlsDescGot<Machine>{
        .function = 0x20020,
        .value = 0x80 + static_cast<Elf::size_type>(addend()),
    });
  }

  constexpr Elf::template TlsDescGot<Machine> tls_desc_undefined_weak(Elf::Addend addend) const {
    return {.function = 0x20030, .value = static_cast<Elf::size_type>(addend())};
  }
};

TYPED_TEST(ElfldltlRelocationTests, RelocateSymbolicStoreMethods) {
  using Elf = TestFixture::Elf;
  using RelocInfo = elfldltl::RelocationInfo<Elf>;
  using Addr = RelocInfo::Addr;
  using Rel = RelocInfo::Rel;
  using Rela = RelocInfo::Rela;
  using size_type = RelocInfo::size_type;
  using Sym = Elf::Sym;
  using Op = RecordingMemory<Elf>::Op;
  using Record = RecordingMemory<Elf>::Record;
  constexpr auto kMachine = Elf::kClass == elfldltl::ElfClass::k64 ? elfldltl::ElfMachine::kX86_64
                                                                   : elfldltl::ElfMachine::k386;
  using Traits = elfldltl::RelocationTraits<kMachine>;
  using Type = Traits::Type;
  using Definition = StoreMethodDefinition<Elf, kMachine>;
  static_assert(Traits::kGot.has_value());
  static_assert(Traits::kTlsDesc.has_value());
  constexpr uint32_t kGotType = Traits::kGot.value_or(0);
  constexpr uint32_t kTlsDescType = Traits::kTlsDesc.value_or(0);

  // Symbol indices:
  //  0: null
  //  1: defined non-TLS symbol
  //  2: undefined weak non-TLS symbol
  //  3: defined TLS symbol
  //  4: undefined weak TLS symbol
  Sym syms[5]{};
  syms[1].info = Sym::MakeInfo(elfldltl::ElfSymBind::kGlobal, elfldltl::ElfSymType::kObject);
  syms[1].value = 0x100;
  syms[2].info = Sym::MakeInfo(elfldltl::ElfSymBind::kWeak, elfldltl::ElfSymType::kObject);
  syms[3].info = Sym::MakeInfo(elfldltl::ElfSymBind::kGlobal, elfldltl::ElfSymType::kTls);
  syms[3].value = 0x30;
  syms[4].info = Sym::MakeInfo(elfldltl::ElfSymBind::kWeak, elfldltl::ElfSymType::kTls);

  elfldltl::SymbolInfo<Elf> symbol_info;
  symbol_info.set_symtab(syms);

  auto resolve = [&](const Sym& sym, elfldltl::RelocateTls) -> fit::result<bool, Definition> {
    const size_t idx = static_cast<size_t>(&sym - syms);
    switch (idx) {
      case 1:
        return fit::ok(Definition{.symbol_ = &sym, .bias_ = 0x10000});
      case 2:
      case 4:
        return fit::ok(Definition{.weak_ = true});
      case 3:
        return fit::ok(Definition{.symbol_ = &sym, .bias_ = 0x10000});
      default:
        return fit::error{false};
    }
  };

  constexpr size_type kW = sizeof(Addr);
  std::array<Addr, 20> image{};
  image[12] = 0x5;  // In-place addend for REL kAbsolute (defined).
  image[13] = 0x9;  // In-place addend for REL kAbsolute (undefined weak).
  image[14] = 0x2;  // In-place addend for REL kTlsAbsolute.
  image[15] = 0x3;  // In-place addend for REL kTlsRelative.
  image[17] = 0x7;  // In-place addend for REL kTlsDesc value slot.
  RecordingMemory<Elf> memory{std::as_writable_bytes(std::span(image)), 0};
  auto diag = elfldltl::testing::ExpectOkDiagnostics();

  const Rela rela[] = {
      {0 * kW, Rela::MakeInfo(1, static_cast<uint32_t>(Type::kAbsolute)), 4},
      {1 * kW, Rela::MakeInfo(1, static_cast<uint32_t>(Type::kPlt)), 0},
      {2 * kW, Rela::MakeInfo(1, kGotType), 0},
      {3 * kW, Rela::MakeInfo(2, static_cast<uint32_t>(Type::kAbsolute)), 12},
      {4 * kW, Rela::MakeInfo(2, kGotType), 0},
      {5 * kW, Rela::MakeInfo(3, static_cast<uint32_t>(Type::kTlsModule)), 0},
      {6 * kW, Rela::MakeInfo(3, static_cast<uint32_t>(Type::kTlsAbsolute)), 4},
      {7 * kW, Rela::MakeInfo(3, static_cast<uint32_t>(Type::kTlsRelative)), 4},
      {8 * kW, Rela::MakeInfo(3, kTlsDescType), 6},
      {10 * kW, Rela::MakeInfo(4, kTlsDescType), 9},
  };
  const Rel rel[] = {
      {12 * kW, Rel::MakeInfo(1, static_cast<uint32_t>(Type::kAbsolute))},
      {13 * kW, Rel::MakeInfo(2, static_cast<uint32_t>(Type::kAbsolute))},
      {14 * kW, Rel::MakeInfo(3, static_cast<uint32_t>(Type::kTlsAbsolute))},
      {15 * kW, Rel::MakeInfo(3, static_cast<uint32_t>(Type::kTlsRelative))},
      {16 * kW, Rel::MakeInfo(3, kTlsDescType)},
  };

  RelocInfo info;
  info.set_rela(rela, 0);
  info.set_rel(rel, 0);

  ASSERT_TRUE(
      elfldltl::RelocateSymbolic<kMachine>(memory, diag, info, symbol_info, 0x1000, resolve));

  const std::vector<Record> expected = {
      // REL entries are visited before RELA entries.
      {12 * kW, Op::kStoreAddAddress},
      {13 * kW, Op::kStoreAddValue},
      {14 * kW, Op::kStoreAddValue},
      {15 * kW, Op::kStoreAddValue},
      {16 * kW, Op::kStoreAddress},
      {17 * kW, Op::kStoreAddValue},
      // RELA entries.
      {0 * kW, Op::kStoreAddress},
      {1 * kW, Op::kStoreAddress},
      {2 * kW, Op::kStoreAddress},
      {3 * kW, Op::kStoreValue},
      {4 * kW, Op::kStoreValue},
      {5 * kW, Op::kStoreValue},
      {6 * kW, Op::kStoreValue},
      {7 * kW, Op::kStoreValue},
      {8 * kW, Op::kStoreAddress},
      {9 * kW, Op::kStoreValue},
      {10 * kW, Op::kStoreAddress},
      {11 * kW, Op::kStoreValue},
  };
  EXPECT_EQ(memory.records(), expected);
  EXPECT_EQ(image[10](), 0x20010u);
  EXPECT_EQ(image[11](), 9u);
  EXPECT_EQ(image[12](), 0x10105u);
  EXPECT_EQ(image[13](), 9u);
  EXPECT_EQ(image[14](), 0x72u);
  EXPECT_EQ(image[15](), 0x33u);
  EXPECT_EQ(image[16](), 0x20000u);
  EXPECT_EQ(image[17](), 0x87u);

  // Unsorted kRelative in symbolic relocation table emits a warning and StoreAddress.
  {
    memory.clear_records();
    const Rela unsorted_rel[] = {
        {18 * kW, Rela::MakeInfo(0, static_cast<uint32_t>(Type::kRelative)), 0x90},
    };
    RelocInfo unsorted_info;
    unsorted_info.set_rela(unsorted_rel, 0);
    elfldltl::testing::ExpectedSingleError warn_diag{
        "R_*_RELATIVE relocation record not sorted properly"};
    ASSERT_TRUE(elfldltl::RelocateSymbolic<kMachine>(memory, warn_diag, unsorted_info, symbol_info,
                                                     0x1000, resolve));
    const std::vector<Record> expected_rel = {
        {18 * kW, Op::kStoreAddress},
    };
    EXPECT_EQ(memory.records(), expected_rel);
    EXPECT_EQ(image[18](), 0x1090u);
  }

  // Addend-taking tls_desc / tls_desc_undefined_weak callbacks fold the addend
  // themselves, so even REL kTlsDesc stores slot 1 via StoreValue (not
  // StoreAddValue).
  {
    using AddendDefn = AddendStoreMethodDefinition<Elf, kMachine>;
    auto resolve_addend = [&](const Sym& sym,
                              elfldltl::RelocateTls) -> fit::result<bool, AddendDefn> {
      const size_t idx = static_cast<size_t>(&sym - syms);
      switch (idx) {
        case 3:
          return fit::ok(AddendDefn{{.symbol_ = &sym, .bias_ = 0x10000}});
        case 4:
          return fit::ok(AddendDefn{{.weak_ = true}});
        default:
          return fit::error{false};
      }
    };

    std::array<Addr, 8> addend_image{};
    addend_image[1] = 0x5;  // In-place addend for REL defined kTlsDesc.
    addend_image[3] = 0xb;  // In-place addend for REL undefined-weak kTlsDesc.
    RecordingMemory<Elf> addend_memory{std::as_writable_bytes(std::span(addend_image)), 0};

    const Rel addend_rel[] = {
        {0 * kW, Rel::MakeInfo(3, kTlsDescType)},
        {2 * kW, Rel::MakeInfo(4, kTlsDescType)},
    };
    const Rela addend_rela[] = {
        {4 * kW, Rela::MakeInfo(3, kTlsDescType), 0x6},
        {6 * kW, Rela::MakeInfo(4, kTlsDescType), 0xc},
    };
    RelocInfo addend_info;
    addend_info.set_rel(addend_rel, 0);
    addend_info.set_rela(addend_rela, 0);

    ASSERT_TRUE(elfldltl::RelocateSymbolic<kMachine>(addend_memory, diag, addend_info, symbol_info,
                                                     0x1000, resolve_addend));

    const std::vector<Record> expected_addend = {
        // REL entries.
        {0 * kW, Op::kStoreAddress},
        {1 * kW, Op::kStoreValue},
        {2 * kW, Op::kStoreAddress},
        {3 * kW, Op::kStoreValue},
        // RELA entries.
        {4 * kW, Op::kStoreAddress},
        {5 * kW, Op::kStoreValue},
        {6 * kW, Op::kStoreAddress},
        {7 * kW, Op::kStoreValue},
    };
    EXPECT_EQ(addend_memory.records(), expected_addend);
    EXPECT_EQ(addend_image[0](), 0x20020u);
    EXPECT_EQ(addend_image[1](), 0x85u);
    EXPECT_EQ(addend_image[2](), 0x20030u);
    EXPECT_EQ(addend_image[3](), 0xbu);
    EXPECT_EQ(addend_image[4](), 0x20020u);
    EXPECT_EQ(addend_image[5](), 0x86u);
    EXPECT_EQ(addend_image[6](), 0x20030u);
    EXPECT_EQ(addend_image[7](), 0xcu);
  }
}

template <elfldltl::ElfMachine Machine>
constexpr void CheckMachine() {
  using Traits = elfldltl::RelocationTraits<Machine>;

  // Each machine must provide all these as distinct values, and no others.
  // This is mostly just a compile-time test to elicit errors if a Type::kFoo
  // is missing and to get the compiler warnings if any enum constants are
  // omitted from this switch.  The only runtime test is that kNone is zero.
  uint32_t type = 0;
  switch (static_cast<typename Traits::Type>(type)) {
    case Traits::Type::kNone:  // Has value zero on every machine.
      EXPECT_EQ(0u, type);
      break;

      // All other values are machine-dependent.
    case Traits::Type::kRelative:
    case Traits::Type::kAbsolute:
    case Traits::Type::kPlt:
    case Traits::Type::kTlsAbsolute:
    case Traits::Type::kTlsRelative:
    case Traits::Type::kTlsModule:
      FAIL();
      break;

    default:
      if (type == Traits::kGot) {
        FAIL();
        break;
      }

      if (type == Traits::kTlsDesc) {
        FAIL();
        break;
      }
  }
}

template <elfldltl::ElfMachine... Machines>
struct CheckMachines {
  CheckMachines() { (CheckMachine<Machines>(), ...); }
};

TEST(ElfldltlRelocationTests, Machines) { elfldltl::AllSupportedMachines<CheckMachines>(); }

}  // namespace
