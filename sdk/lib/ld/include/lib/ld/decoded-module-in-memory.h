// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_LD_DECODED_MODULE_IN_MEMORY_H_
#define LIB_LD_DECODED_MODULE_IN_MEMORY_H_

#include <lib/elfldltl/layout.h>
#include <lib/elfldltl/load.h>
#include <lib/elfldltl/memory.h>
#include <lib/elfldltl/relocation.h>
#include <lib/elfldltl/soname.h>
#include <lib/elfldltl/static-vector.h>
#include <lib/fit/result.h>

#include <concepts>
#include <type_traits>

#include "decoded-module.h"
#include "load.h"

namespace ld {

// This API is met by classes in <lib/elfldltl/mmap-loader.h> and
// <lib/elfldltl/vmar-loader.h> to map an ELF module into memory.  Some
// Diagnostics API and some elfldltl::LoadInfo type are used along

template <class Loader, class Elf, class Diagnostics, class LoadInfo>
concept LoaderApi = requires(Loader loader, Diagnostics& diag,  //
                             const LoadInfo& load_info) {
  requires elfldltl::ElfApi<Elf>;

  // This is the type passed to Load() representing the underlying file.
  typename Loader::LoadFile;

  // Returns the system page size that will be used for ELF mapping.
  { loader.page_size() } -> std::convertible_to<typename Elf::size_type>;

  {
    // Maps segments into the address space according to load_info.
    loader.Load(diag, load_info, std::declval<typename Loader::LoadFile>())
  } -> std::convertible_to<bool>;

  // After successful Load(), returns the load bias chosen.
  { loader.load_bias() } -> std::convertible_to<typename Elf::size_type>;

  // After successful Load(), Returns a Memory API object.
  { loader.memory() } -> elfldltl::MemoryReader<typename Elf::size_type, typename Elf::Phdr>;
};

// The regular elfldltl File API is used for loading, but also requires the
// borrow() method for the underlying file to pass the corresponding Loader.
template <class File, class Elf, class Loader, class PhdrAllocator>
concept LoaderFileApi = requires(const File& file) {
  requires elfldltl::FileApiForLoad<File, Elf, PhdrAllocator>;

  { file.borrow() } -> std::convertible_to<typename Loader::LoadFile>;
};

// This matches some fit::result<Error, File> of a LoaderFileApi.  The last
// parameter is optional to require a particular Error type.
template <typename T, class Elf, class Loader, class PhdrAllocator, typename Error = void>
concept LoaderFileResultApi = requires {
  typename T::error_type;
  typename T::value_type;
  requires std::same_as<T, fit::result<typename T::error_type,  //
                                       typename T::value_type>>;
  requires LoaderFileApi<typename T::value_type, Elf, Loader, PhdrAllocator>;
  requires std::is_void_v<Error> || std::same_as<Error, typename T::error_type>;
};

// This is a subclass of ld::DecodedModule specifically for decoding a module
// by loading it with a LoaderApi object, and then decoding its metadata
// segments in place in the current process's own memory.  The LoadFromFile
// method uses the Loader and File template APIs to populate load_info() and
// the vaddr / phdrs parts of module().

template <class ElfLayout = elfldltl::Elf<>,
          template <typename> class SegmentContainer =
              elfldltl::StaticVector<kMaxSegments>::Container,
          AbiModuleInline InlineModule = AbiModuleInline::kNo,
          DecodedModuleRelocInfo WithRelocInfo = DecodedModuleRelocInfo::kYes,
          template <class SegmentType> class SegmentWrapper = elfldltl::NoSegmentWrapper>
class DecodedModuleInMemory : public DecodedModule<ElfLayout, SegmentContainer, InlineModule,
                                                   WithRelocInfo, SegmentWrapper> {
 public:
  using Base =
      DecodedModule<ElfLayout, SegmentContainer, InlineModule, WithRelocInfo, SegmentWrapper>;

  using typename Base::Dyn;
  using typename Base::Ehdr;
  using typename Base::Elf;
  using typename Base::LoadInfo;
  using typename Base::Module;
  using typename Base::Phdr;
  using typename Base::size_type;
  using Region = LoadInfo::Region;

  // This is the successful return value of DecodeFromMemory, below.  Some
  // or all of these things may be useless to some callers, but the startup
  // dynamic linker uses each in some cases.
  struct DecodeResult {
    std::span<const Dyn> dynamic;  // PT_DYNAMIC contents in memory.
    size_type entry = 0;           // e_entry entry point, needs load bias.
    std::optional<size_type> stack_size;
  };

  // This PhdrAllocator for LoadFromFile (below) reads the phdrs into a buffer
  // inside the allocator object, so the allocator object must outlive the
  // headers that LoadFromFile returns.  That buffer only has room for
  // kMaxPhdrs in total, so use a separate one for each LoadFromFile call.
  using FixedPhdrAllocator = elfldltl::BufferArrayFromFile<Phdr, kMaxPhdrs>;

  // Set when the PT_GNU_RELRO phdr is seen by set_relro or DecodeFromMemory.
  // If no such phdr is seen, this will be empty.  It can be passed directly to
  // the Loader::Commit method.  Note these are the unadjusted module-relative
  // vaddr bounds without the load bias applied.
  constexpr const Region& relro_bounds() const { return relro_bounds_; }

  constexpr void set_relro(const std::optional<Phdr>& relro_phdr, size_t page_size) {
    relro_bounds_ = this->load_info().RelroBounds(relro_phdr, page_size);
  }

  // This uses Loader API and File API objects to get the file's memory image
  // set up, which populates load_info().  This must be called after
  // HasModule() is true, so it can initialize the module() fields for phdrs
  // and vaddr bounds.  It returns the elfldltl::LoadHeadersFromFile return
  // value, so the ehdr and phdrs can be examined further.  (Note that
  // module().phdrs might validly be empty, so the returned phdrs buffer should
  // be used for further decoding.)  The File object should no longer be needed
  // after this, so it can be passed as an rvalue and consumed if convenient.
  // As long as the PhdrAllocator object does not own the allocations it
  // returns, then it can be a consumed rvalue too.  There is no default
  // PhdrAllocator: the caller decides where the phdrs are stored, e.g. in a
  // FixedPhdrAllocator object that outlives the return value.
  template <class Diagnostics, class Loader, class File, typename PhdrAllocator,
            class... PhdrObservers>
    requires(LoaderApi<Loader, Elf, Diagnostics, LoadInfo> &&
             LoaderFileApi<File, Elf, Loader, PhdrAllocator>)
  constexpr auto LoadFromFile(Diagnostics& diag, Loader& loader, File&& file,
                              PhdrAllocator&& phdr_allocator,
                              PhdrObservers&&... phdr_observers)
      -> decltype(elfldltl::LoadHeadersFromFile<Elf>(  //
          diag, file, std::forward<PhdrAllocator>(phdr_allocator))) {
    assert(this->HasModule());

    // Read the file header and program headers into stack buffers.
    auto headers =
        elfldltl::LoadHeadersFromFile<Elf>(diag, file, std::forward<PhdrAllocator>(phdr_allocator));
    if (headers) [[likely]] {
      auto& [ehdr_owner, phdrs_owner] = *headers;
      const Ehdr& ehdr = ehdr_owner;
      const std::span<const Phdr> phdrs = phdrs_owner;

      // Decode phdrs just to fill load_info().  There will need to be another
      // pass over the phdrs after the image is mapped in, because metadata
      // segments like notes refer to data in memory and it's not there yet.
      // So everything else can wait until then.  With that, load_info() has
      // enough information to actually load the file.  Once the segments are
      // in all memory, then a metadata phdr can be decoded via its vaddr.
      if (elfldltl::DecodePhdrs(diag, phdrs, this->load_info().GetPhdrObserver(loader.page_size()),
                                std::forward<PhdrObservers>(phdr_observers)...) &&
          loader.Load(diag, this->load_info(), file.borrow())) [[likely]] {
        // Update the module to reflect the runtime vaddr bounds.
        SetModuleVaddrBounds(this->module(), this->load_info(), loader.load_bias());

        // Update the module to point to the phdrs in memory.  Note that the
        // rest of the decoding still uses the original phdrs buffer in the
        // return value just in case the phdrs aren't in the memory image.
        SetModulePhdrs(this->module(), ehdr, this->load_info(), loader.memory());
      } else {
        headers.reset();
      }
    }

    // All return paths return the single named `headers` object so NRVO
    // constructs it in the caller's slot without copying the Ehdr.
    return headers;
  }

  // After the module's image is in memory via LoadFromFile, this decodes the
  // phdrs for everything else but the PT_LOADs for load_info(), already filled
  // by LoadFromFile.  Now module() is getting filled in with direct pointers
  // into the loaded image.  If it has a PT_TLS, max_tls_modid will be
  // incremented to set module().tls_modid.  The reloc_info() and module() data
  // is filled from the PT_DYNAMIC, but additional observer objects for
  // elfldltl::DecodeDynamic can be passed for e.g. DT_NEEDED.
  //
  // The return value's `dynamic` member points to the PT_DYNAMIC as read using
  // the Memory object; it also has the stack size request (if any).  The
  // overloads taking `ehdr` or `headers` also fill in the `entry` field with
  // the e_entry header field without load bias adjustment applied.
  template <class Diagnostics, elfldltl::MemoryReader<size_type, std::byte, Dyn> Memory,
            class... DynamicObservers>
  [[nodiscard]] constexpr std::optional<DecodeResult> DecodeFromMemory(  //
      Diagnostics& diag, Memory& memory, size_t page_size, std::span<const Phdr> phdrs,
      size_type& max_tls_modid, DynamicObservers&&... dynamic_observers) {
    // Only dyn_phdr and stack_size need to outlive the phdr-decoding phase
    // below.  The remaining phdr results are scoped inside the block so their
    // stack slots end before DecodeDynamic() runs and can be reused by the
    // dynamic-decoding observers.
    std::optional<Phdr> dyn_phdr;
    std::optional<size_type> stack_size;
    {
      // TODO(https://fxbug.dev/590603785): Group these phdr-only results into a
      // single struct rather than separate locals.  LLVM's StackColoring merges
      // non-overlapping stack allocations 1-to-1 rather than packing multiple
      // simultaneously-live locals into one larger later allocation; grouping
      // them into one 128-byte object lets it overlap 1-to-1 with the larger
      // elfldltl::DynamicRelocationInfoObserver allocated inside
      // DecodeDynamic() after this block ends.
      struct {
        std::optional<Phdr> tls;
        std::optional<Phdr> relro;
      } phdr_info;
      if (!elfldltl::DecodePhdrs(diag, phdrs, elfldltl::PhdrDynamicObserver<Elf>(dyn_phdr),
                                 elfldltl::PhdrRelroObserver<Elf>(phdr_info.relro),
                                 elfldltl::PhdrTlsObserver<Elf>(phdr_info.tls),
                                 elfldltl::PhdrStackObserver<Elf>(stack_size),
                                 PhdrMemoryBuildIdObserver<Elf>(memory, this->module())))
          [[unlikely]] {
        return std::nullopt;
      }

      // Store the PT_GNU_RELRO details so relro_bounds() can be used later.
      set_relro(phdr_info.relro, page_size);

      // If there was a PT_TLS, fill in tls_module() to be published later.
      if (phdr_info.tls && !this->SetTls(diag, memory, page_size, *phdr_info.tls, ++max_tls_modid))
          [[unlikely]] {
        return std::nullopt;
      }
    }

    auto dynamic = this->DecodeDynamic(diag, memory, dyn_phdr,
                                       std::forward<DynamicObservers>(dynamic_observers)...);

    if (dynamic.is_error()) [[unlikely]] {
      return std::nullopt;
    }

    return DecodeResult{
        .dynamic = *dynamic,
        .stack_size = stack_size,
    };
  }

  template <class Diagnostics, elfldltl::MemoryReader<size_type, std::byte, Dyn> Memory,
            class... DynamicObservers>
  [[nodiscard]] constexpr std::optional<DecodeResult> DecodeFromMemory(  //
      Diagnostics& diag, Memory& memory, size_t page_size, const Ehdr& ehdr,
      std::span<const Phdr> phdrs, size_type& max_tls_modid,
      DynamicObservers&&... dynamic_observers) {
    auto result = DecodeFromMemory(diag, memory, page_size, phdrs, max_tls_modid,
                                   std::forward<DynamicObservers>(dynamic_observers)...);
    if (result) [[likely]] {
      result->entry = ehdr.entry;
    }
    return result;
  }

  // This is a shorthand taking the successful return value from LoadFromFile
  // (that is, the std::optional<...>::value_type of that std::optional<...>).
  template <class Diagnostics, elfldltl::MemoryReader<size_type, std::byte, Dyn> Memory,
            class Headers, class... DynamicObservers>
    requires(!std::convertible_to<Headers, std::span<const Phdr>>)
  [[nodiscard]] constexpr std::optional<DecodeResult> DecodeFromMemory(  //
      Diagnostics& diag, Memory& memory, size_t page_size, Headers&& headers,
      size_type& max_tls_modid, DynamicObservers&&... dynamic_observers) {
    auto& [ehdr, phdrs] = headers;
    return DecodeFromMemory(  //
        diag, memory, page_size, ehdr, phdrs, max_tls_modid,
        std::forward<DynamicObservers>(dynamic_observers)...);
  }

  // This consumes some Loader API object by calling its Commit method with the
  // RELRO bounds.  The caller always takes ownership of the module load image
  // mappings that the Loader previously owned.  The returned Loader::Relro
  // object can be used to protect the RELRO region or can be explicitly
  // discarded to (on Fuchsia) prevent further protection changes.
  template <class Loader>
  [[nodiscard]] constexpr auto CommitLoader(Loader loader) const {
    return std::move(loader).Commit(relro_bounds());
  }

 private:
  Region relro_bounds_;
};

}  // namespace ld

#endif  // LIB_LD_DECODED_MODULE_IN_MEMORY_H_
