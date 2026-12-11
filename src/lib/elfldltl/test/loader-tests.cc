// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/container.h>
#include <lib/elfldltl/diagnostics.h>
#include <lib/elfldltl/dynamic.h>
#include <lib/elfldltl/link.h>
#include <lib/elfldltl/load.h>
#include <lib/elfldltl/mmap-loader.h>
#include <lib/elfldltl/testing/diagnostics.h>
#include <lib/elfldltl/testing/get-test-data.h>
#include <lib/elfldltl/testing/loader.h>
#include <lib/elfldltl/testing/typed-test.h>
#include <lib/fit/defer.h>
#include <sys/mman.h>

#include <concepts>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "test-data.h"

namespace {

struct LoadOptions {
  bool commit = true;
  bool persist_state = false;
  bool reloc = true;
};

template <class Traits>
class ElfldltlLoaderTests : public elfldltl::testing::LoadTests<Traits> {
 public:
  using Base = elfldltl::testing::LoadTests<Traits>;
  using typename Base::Loader;
  using typename Base::LoadInfo;
  using typename Base::LoadResult;
  using Relro = typename Loader::Relro;
  using Region = typename LoadInfo::Region;

  void TearDown() override {
    // We use the Posix APIs for genericism of the test.
    // The destructors of the various loaders use platform
    // specific APIs.
    if (!mem_.image().empty()) {
      munmap(mem_.image().data(), mem_.image().size());
    }
  }

  void Load(std::string_view so_path, LoadOptions options = {},
            fit::function<void(LoadResult&)> before_load = nullptr, uintptr_t vmar_bias = 0) {
    auto load_args = [vmar_bias]() {
      if constexpr (Traits::kHasMemory) {
        EXPECT_EQ(vmar_bias, 0u);
        return std::make_tuple();
      } else {
        return std::make_tuple(vmar_bias);
      }
    };
    std::optional<LoadResult> result;
    Base::Load(so_path, result, std::make_tuple(), load_args(), std::move(before_load));
    ASSERT_TRUE(result);

    elfldltl::DirectMemory mem;
    if constexpr (Traits::kHasMemory) {
      mem.set_base(result->loader.memory().base());
      mem.set_image(result->loader.memory().image());
    } else {
      const uintptr_t image_start = result->info.vaddr_start() + result->loader.load_bias();
      mem.set_base(result->info.vaddr_start());
      mem.set_image({
          reinterpret_cast<std::byte*>(image_start),
          result->info.vaddr_size(),
      });
    }

    EXPECT_EQ(mem.base(), result->info.vaddr_start());
    EXPECT_EQ(mem.image().size_bytes(), result->info.vaddr_size());
    EXPECT_EQ(reinterpret_cast<uintptr_t>(mem.image().data()),
              result->info.vaddr_start() + result->loader.load_bias());

    auto diag = elfldltl::testing::ExpectOkDiagnostics();
    std::span<const Phdr> phdrs = result->phdrs;
    std::optional<Phdr> ph;
    std::optional<Phdr> relro_phdr;
    elfldltl::DecodePhdrs(diag, phdrs, elfldltl::PhdrDynamicObserver<Elf>(ph),
                          elfldltl::PhdrRelroObserver<Elf>(relro_phdr));
    ASSERT_TRUE(ph);

    auto dyn = mem.ReadArray<Dyn>(ph->vaddr(), ph->filesz() / sizeof(Dyn));
    ASSERT_TRUE(dyn);

    elfldltl::RelocationInfo<Elf> reloc_info;
    ASSERT_TRUE(elfldltl::DecodeDynamic(  //
        diag, mem, *dyn, elfldltl::DynamicRelocationInfoObserver(reloc_info),
        elfldltl::DynamicSymbolInfoObserver(sym_info_)));

    if (options.reloc) {
      uintptr_t bias = reinterpret_cast<uintptr_t>(mem.image().data()) - mem.base();
      ASSERT_TRUE(RelocateRelative(diag, mem, reloc_info, bias));

      auto resolve = [this, bias](const auto& ref,
                                  elfldltl::RelocateTls tls_type) -> fit::result<bool, Definition> {
        EXPECT_EQ(tls_type, elfldltl::RelocateTls::kNone) << "Should not have any tls relocs";
        elfldltl::SymbolName name{sym_info_, ref};
        if (const Sym* sym = name.Lookup(sym_info_)) {
          return fit::ok(Definition{sym, bias});
        }
        ADD_FAILURE() << name << " not found!";
        return fit::error{false};
      };

      ASSERT_TRUE(elfldltl::RelocateSymbolic(mem, diag, reloc_info, sym_info_, bias, resolve));
    }

    entry_ = mem.GetPointer<std::remove_pointer_t<decltype(entry_)>>(result->entry);
    if (options.commit) {
      mem_ = mem;

      Region relro_bounds{};
      relro_phdr_ = relro_phdr;
      if (relro_phdr_) {
        relro_bounds = LoadInfo::RelroBounds(*relro_phdr_, result->loader.page_size());
      }
      relro_ = std::move(result->loader).Commit(relro_bounds);
    }

    if (options.persist_state) {
      loader_opt_ = std::move(result->loader);
    }

    EXPECT_EQ(mem_.image().empty(), !options.commit);
  }

  template <typename T>
  T* lookup_sym(elfldltl::SymbolName name) {
    auto* sym = name.Lookup(sym_info_);
    EXPECT_NE(sym, nullptr) << name;
    return mem_.GetPointer<T>(sym->value);
  }

  void protect_relro() {
    ASSERT_TRUE(loader_opt_);
    ASSERT_TRUE(relro_phdr_);
    auto diag = elfldltl::testing::ExpectOkDiagnostics();

    ASSERT_TRUE(std::move(relro_).Commit(diag));
  }

  template <typename T>
  T* entry() const {
    return reinterpret_cast<T*>(entry_);
  }

 private:
  using Elf = elfldltl::Elf<>;
  using Phdr = Elf::Phdr;
  using Dyn = Elf::Dyn;
  using Sym = Elf::Sym;
  using size_type = Elf::size_type;

  struct Definition {
    constexpr bool undefined_weak() const { return false; }

    constexpr const Sym& symbol() const { return *symbol_; }

    constexpr size_type bias() const { return bias_; }

    // These will never actually be called.
    constexpr size_type tls_module_id() const { return 0; }
    constexpr size_type static_tls_bias() const { return 0; }

    template <class Diagnostics>
    constexpr fit::result<bool, typename Elf::TlsDescGot<>> tls_desc(Diagnostics& diag) const {
      return fit::error{false};
    }

    constexpr Elf::TlsDescGot<> tls_desc_undefined_weak() const { return {}; }

    const Sym* symbol_ = nullptr;
    size_type bias_ = 0;
  };

  void (*entry_)() = nullptr;
  elfldltl::DirectMemory mem_;
  Relro relro_;
  elfldltl::SymbolInfo<Elf> sym_info_;

  std::optional<typename Traits::Loader> loader_opt_;
  std::optional<Phdr> relro_phdr_;
};

TYPED_TEST_SUITE(ElfldltlLoaderTests, elfldltl::testing::LoaderTypes, elfldltl::testing::TestNames);

TYPED_TEST(ElfldltlLoaderTests, Basic) {
  ASSERT_NO_FATAL_FAILURE(this->Load(kRet24, {.reloc = false}));

  EXPECT_EQ(this->template entry<decltype(Return24)>()(), 24);
}

TYPED_TEST(ElfldltlLoaderTests, UnmapCorrectly) {
  ASSERT_NO_FATAL_FAILURE(this->Load(kRet24, {.commit = false, .reloc = false}));

  EXPECT_DEATH(this->template entry<decltype(Return24)>()(), "");
}

TYPED_TEST(ElfldltlLoaderTests, PersistCorrectly) {
  ASSERT_NO_FATAL_FAILURE(
      this->Load(kRet24, {.commit = false, .persist_state = true, .reloc = false}));

  EXPECT_EQ(this->template entry<decltype(Return24)>()(), 24);
}

TYPED_TEST(ElfldltlLoaderTests, DataSegments) {
  ASSERT_NO_FATAL_FAILURE(this->Load(kNoXSegment));

  TestData* data = this->template entry<TestData>();
  EXPECT_EQ(*data->rodata, 5);
  EXPECT_EQ(*data->data, 18);
  EXPECT_EQ(data->data[kSmallDataCount - 1], 1);
  EXPECT_EQ(*data->bss, 0);

  *data->data = 1;
  *data->bss = 2;
  int* rodata = const_cast<int*>(data->rodata);
  EXPECT_DEATH(*rodata = 3, "");
}

TYPED_TEST(ElfldltlLoaderTests, LargeDataSegment) {
  ASSERT_NO_FATAL_FAILURE(this->Load(kNoXSegmentLargeData));

  TestData* data = this->template entry<TestData>();
  EXPECT_EQ(*data->rodata, 5);
  EXPECT_EQ(*data->data, 18);
  EXPECT_EQ(data->data[kLargeDataCount - 1], 1);
  EXPECT_EQ(*data->bss, 0);

  *data->data = 1;
  data->data[kLargeDataCount - 1] = 9;
  *data->bss = 2;
  int* rodata = const_cast<int*>(data->rodata);
  EXPECT_DEATH(*rodata = 3, "");
}

TYPED_TEST(ElfldltlLoaderTests, LargeBssSegment) {
  ASSERT_NO_FATAL_FAILURE(this->Load(kNoXSegmentLargeBss));

  TestData* data = this->template entry<TestData>();
  EXPECT_EQ(*data->rodata, 5);
  EXPECT_EQ(*data->data, 18);
  EXPECT_EQ(data->data[kSmallDataCount - 1], 1);
  std::span bss(data->bss, kLargeBssCount);
  EXPECT_THAT(bss, testing::Each(testing::Eq(0)));

  *data->data = 1;
  *data->bss = 2;
  int* rodata = const_cast<int*>(data->rodata);
  EXPECT_DEATH(*rodata = 3, "");
}

TYPED_TEST(ElfldltlLoaderTests, ProtectRelroTest) {
  ASSERT_NO_FATAL_FAILURE(this->Load(kRelro, {.persist_state = true}));

  RelroData* data = this->template entry<RelroData>();
  ASSERT_NE(data, nullptr);

  int* volatile relrodata = const_cast<int*>(data->relocated);
  ASSERT_NE(relrodata, nullptr);

  data->relocated = nullptr;
  this->protect_relro();

  ASSERT_EQ(data->relocated, nullptr);
  EXPECT_DEATH(data->relocated = relrodata, "");
}

TYPED_TEST(ElfldltlLoaderTests, BasicSymbol) {
  ASSERT_NO_FATAL_FAILURE(this->Load(kSymbolic));

  constexpr elfldltl::SymbolName kFoo("foo");

  auto* foo_ptr = this->template lookup_sym<decltype(foo)>(kFoo);
  ASSERT_NE(foo_ptr, nullptr);
  EXPECT_EQ(*foo_ptr, 17);
}

TYPED_TEST(ElfldltlLoaderTests, ResolveSymbolic) {
  ASSERT_NO_FATAL_FAILURE(this->Load(kSymbolic));

  EXPECT_EQ(this->template lookup_sym<decltype(NeedsPlt)>(elfldltl::SymbolName{"NeedsPlt"})(), 2);
  EXPECT_EQ(this->template lookup_sym<decltype(NeedsGot)>(elfldltl::SymbolName{"NeedsGot"})(), 3);
}

#ifdef __Fuchsia__
TYPED_TEST(ElfldltlLoaderTests, VmarBias) {
  using Loader = TestFixture::Loader;
  using LoadResult = TestFixture::LoadResult;
  if constexpr (!std::derived_from<Loader, elfldltl::RemoteVmarLoader>) {
    GTEST_SKIP() << "test only applies to RemoteVmarLoader subclasses";
  } else {
    // This is passed to Loader::Allocate() instead of LoadInfo.
    struct VaddrInfo {
      uintptr_t vaddr_start() const { return start_; }
      uintptr_t vaddr_size() const { return size_; }

      uintptr_t start_, size_;
    };
    const size_t vmar_bias = 2 * Loader::page_size();
    auto before_load = [vmar_bias](LoadResult& result) {
      const VaddrInfo allocate_info = {
          // The base address must match the original LoadInfo so that
          // Loader::Allocate() computes the initial load_bias_ properly.
          .start_ = result.info.vaddr_start(),

          // This determines the size of the VMAR allocated, which needs to
          // include the bias space that won't be used by Load().
          .size_ = result.info.vaddr_size() + vmar_bias,
      };
      elfldltl::testing::ExpectOkDiagnostics diag;
      ASSERT_TRUE(result.loader.Allocate(diag, allocate_info));
    };
    ASSERT_NO_FATAL_FAILURE(this->Load(kRet24, {.reloc = false}, before_load, vmar_bias));

    EXPECT_EQ(this->template entry<decltype(Return24)>()(), 24);
  }
}

TEST(ElfldltlLocalVmarLoaderTests, AllocateFailureKeepGoing) {
  const size_t page_size = elfldltl::LocalVmarLoader::page_size();
  zx::vmar small_vmar;
  zx_vaddr_t base = 0;
  ASSERT_EQ(zx::vmar::root_self()->allocate(ZX_VM_CAN_MAP_READ | ZX_VM_CAN_MAP_WRITE |
                                                ZX_VM_CAN_MAP_EXECUTE | ZX_VM_CAN_MAP_SPECIFIC,
                                            0, page_size, &small_vmar, &base),
            ZX_OK);
  auto cleanup = fit::defer([&small_vmar]() { small_vmar.destroy(); });

  zx::vmo vmo;
  ASSERT_EQ(zx::vmo::create(page_size, 0, &vmo), ZX_OK);

  auto make_keep_going = [](size_t& errors) {
    return elfldltl::Diagnostics(
        [&errors](auto&&...) {
          ++errors;
          return true;
        },
        elfldltl::DiagnosticsFlags{.multiple_errors = true});
  };

  using LoadInfo =
      elfldltl::LoadInfo<elfldltl::Elf<>, elfldltl::StdContainer<std::vector>::Container>;
  using Phdr = elfldltl::Elf<>::Phdr;

  // Empty LoadInfo (vaddr_size == 0) fails VMAR allocation with ZX_ERR_INVALID_ARGS.
  {
    LoadInfo empty_info;
    size_t errors = 0;
    auto diag = make_keep_going(errors);
    elfldltl::LocalVmarLoader loader{small_vmar};
    EXPECT_TRUE(loader.Load(diag, empty_info, vmo.borrow()));
    EXPECT_EQ(errors, 1u);
    EXPECT_TRUE(loader.memory().image().empty());
  }

  // Non-empty LoadInfo exceeding the containing VMAR fails with ZX_ERR_NO_RESOURCES.
  {
    LoadInfo big_info;
    Phdr phdr{
        .type = elfldltl::ElfPhdrType::kLoad,
        .offset = 0,
        .vaddr = page_size,
        .filesz = 2 * page_size,
        .memsz = 2 * page_size,
        .align = page_size,
    };
    phdr.flags = Phdr::kRead;
    auto ok_diag = elfldltl::testing::ExpectOkDiagnostics();
    ASSERT_TRUE(elfldltl::DecodePhdrs(ok_diag, std::span<const Phdr>(&phdr, 1),
                                      big_info.GetPhdrObserver(page_size)));
    ASSERT_EQ(big_info.vaddr_start(), page_size);
    ASSERT_EQ(big_info.vaddr_size(), 2 * page_size);

    size_t errors = 0;
    auto diag = make_keep_going(errors);
    elfldltl::LocalVmarLoader loader{small_vmar};
    EXPECT_TRUE(loader.Load(diag, big_info, vmo.borrow()));
    EXPECT_EQ(errors, 1u);
    EXPECT_TRUE(loader.memory().image().empty());
  }
}
#endif

TEST(ElfldltlMmapLoaderCustomMapperTests, ReclaimAndMove) {
  struct Stats {
    size_t reserve_calls = 0;
    size_t reclaim_calls = 0;
    size_t make_readonly_calls = 0;
    int last_reclaim_id = -1;
    int last_readonly_id = -1;
  };

  struct TrackingMmapper : elfldltl::PosixMmapper {
    Stats* stats = nullptr;
    int id = 0;
    int read_error = 0;

    TrackingMmapper() = default;
    TrackingMmapper(Stats* s, int i, int err = 0) : stats(s), id(i), read_error(err) {}
    TrackingMmapper(const TrackingMmapper&) = delete;
    TrackingMmapper& operator=(const TrackingMmapper&) = delete;
    TrackingMmapper(TrackingMmapper&& other) noexcept
        : stats(std::exchange(other.stats, nullptr)),
          id(std::exchange(other.id, -1)),
          read_error(other.read_error) {}
    TrackingMmapper& operator=(TrackingMmapper&& other) noexcept {
      if (this != &other) {
        stats = std::exchange(other.stats, nullptr);
        id = std::exchange(other.id, -1);
        read_error = other.read_error;
      }
      return *this;
    }

    fit::result<int, void*> Reserve(size_t vaddr_size) const {
      EXPECT_NE(stats, nullptr);
      if (stats) {
        ++stats->reserve_calls;
      }
      return elfldltl::PosixMmapper::Reserve(vaddr_size);
    }

    void Reclaim(void* ptr, size_t size) const {
      ASSERT_NE(stats, nullptr);
      ++stats->reclaim_calls;
      stats->last_reclaim_id = id;
      elfldltl::PosixMmapper::Reclaim(ptr, size);
    }

    fit::result<int> ReadFromFile(void* ptr, size_t size, int fd, off_t offset) const {
      if (read_error != 0) {
        return fit::error{read_error};
      }
      return elfldltl::PosixMmapper::ReadFromFile(ptr, size, fd, offset);
    }

    fit::result<int> MakeReadOnly(void* ptr, size_t size) const {
      EXPECT_NE(stats, nullptr);
      if (stats) {
        ++stats->make_readonly_calls;
        stats->last_readonly_id = id;
      }
      return elfldltl::PosixMmapper::MakeReadOnly(ptr, size);
    }
  };
  static_assert(elfldltl::MmapperApi<TrackingMmapper>);

  using Elf = elfldltl::Elf<>;
  using LoadInfo = elfldltl::LoadInfo<Elf, elfldltl::StdContainer<std::vector>::Container>;
  using Phdr = Elf::Phdr;

  const size_t page_size = TrackingMmapper::page_size();
  auto diag = elfldltl::testing::ExpectOkDiagnostics();
  LoadInfo info;
  ASSERT_TRUE(info.AddSegment(diag, page_size,
                              Phdr{
                                  .type = elfldltl::ElfPhdrType::kLoad,
                                  .flags = Phdr::kRead | Phdr::kWrite,
                                  .offset = 0,
                                  .vaddr = 0,
                                  .filesz = 0,
                                  .memsz = page_size * 2,
                              }));

  Stats stats;
  {
    elfldltl::MmapLoader loader1{TrackingMmapper{&stats, 10}};
    ASSERT_TRUE(loader1.Load(diag, info, -1));
    EXPECT_EQ(stats.reserve_calls, 1u);
    EXPECT_EQ(stats.reclaim_calls, 0u);

    // Move-construct preserves mapper state without reclaiming yet.
    elfldltl::MmapLoader loader2{std::move(loader1)};
    EXPECT_EQ(stats.reclaim_calls, 0u);

    // Move-assigning over a live uncommitted loader reclaims its mapping first.
    elfldltl::MmapLoader loader3{TrackingMmapper{&stats, 30}};
    ASSERT_TRUE(loader3.Load(diag, info, -1));
    EXPECT_EQ(stats.reserve_calls, 2u);

    loader2 = std::move(loader3);
    EXPECT_EQ(stats.reclaim_calls, 1u);
    EXPECT_EQ(stats.last_reclaim_id, 10);
  }
  // Destroying uncommitted loader2 calls TrackingMmapper::Reclaim with id 30.
  EXPECT_EQ(stats.reclaim_calls, 2u);
  EXPECT_EQ(stats.last_reclaim_id, 30);

  // Committing moves the mapper into Relro without calling Reclaim on ~MmapLoader.
  void* committed_addr = nullptr;
  {
    elfldltl::MmapLoader loader{TrackingMmapper{&stats, 42}};
    ASSERT_TRUE(loader.Load(diag, info, -1));
    committed_addr = loader.memory().image().data();
    LoadInfo::Region relro{.start = 0, .end = page_size};
    auto relro_cap = std::move(loader).Commit(relro);
    ASSERT_TRUE(std::move(relro_cap).Commit(diag));
    EXPECT_EQ(stats.make_readonly_calls, 1u);
    EXPECT_EQ(stats.last_readonly_id, 42);
  }
  EXPECT_EQ(stats.reclaim_calls, 2u);
  ASSERT_EQ(munmap(committed_addr, info.vaddr_size()), 0);

  // Verify ReadFromFile failure diagnostic formatting on an intersecting page.
  LoadInfo partial_info;
  ASSERT_TRUE(partial_info.AddSegment(diag, page_size,
                                      Phdr{
                                          .type = elfldltl::ElfPhdrType::kLoad,
                                          .flags = Phdr::kRead | Phdr::kWrite,
                                          .offset = page_size,
                                          .vaddr = 0,
                                          .filesz = 16,
                                          .memsz = page_size,
                                      }));
  elfldltl::MmapLoader fail_loader{TrackingMmapper{&stats, 99, EIO}};
  elfldltl::testing::ExpectedSingleError expected{
      "couldn't pread ",         size_t{16}, " bytes", elfldltl::FileOffset{page_size}, ": ",
      elfldltl::PosixError{EIO},
  };
  EXPECT_FALSE(fail_loader.Load(expected, partial_info, -1));
}

}  // namespace
