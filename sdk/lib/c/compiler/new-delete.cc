// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "new-delete.h"

#include <assert.h>
#include <stdlib.h>

#include <bit>
#include <cstddef>
#include <limits>
#include <new>
#include <utility>

// Inside production libc.so, all internal C++ allocation layers must bottom
// out at the interposable C allocator entry points (malloc/aligned_alloc/free)
// so that alternate allocators and sanitizer runtimes intercept libc's
// internal allocations consistently and libc.so never acquires dynamic
// relocations against C++ operator new/delete symbols from sanitizer runtimes.
//
// Throwing operator new / operator new[] overloads are rejected at link time
// by forbid-throwing-new.S (via strong hidden aliases to a stub referencing an
// undefined poison symbol, preempting weak definitions in libc++ and sanitizer
// runtimes): all libc-internal allocations must be fallible (using
// std::nothrow_t{} or fbl::AllocChecker; std::nothrow itself is defined only
// in libc++, which -nostdlib++ builds such as hwasan omit).
//
// TODO(https://fxbug.dev/590565093): Add non-sanitizer unit tests verifying
// the externally observable interposable-malloc contract, align
// include-preempt/src/__support/CPP/new.h with upstream llvm-libc, and revisit
// sanitizer-variant production policy once libc is decoupled from legacy
// ld.so.1 bootstrapping.

void* operator new(size_t size, const std::nothrow_t&) noexcept {
  return ::malloc(size == 0 ? 1 : size);
}

void* operator new(size_t size, std::align_val_t align, const std::nothrow_t&) noexcept {
  const size_t alignment = std::to_underlying(align);
  assert(std::has_single_bit(alignment));
  const size_t align_mask = alignment - 1;
  // C11 aligned_alloc (and sanitizer aligned_alloc checks) require size to be
  // a multiple of alignment. Libc internals are required to use
  // overflow-checking helpers and bail out before calling operator new, so
  // overflowing sizes (such as SIZE_MAX from array-new overflow) must never
  // reach this function even in release (NDEBUG) builds.
  // TODO(https://fxbug.dev/590565093): Audit libc internals for overflow checks.
  assert(size <= std::numeric_limits<size_t>::max() - align_mask);
  const size_t alloc_size = size == 0 ? alignment : (size + align_mask) & ~align_mask;
  return ::aligned_alloc(alignment, alloc_size);
}

void* operator new[](size_t size, const std::nothrow_t& nothrow) noexcept {
  return ::operator new(size, nothrow);
}

void* operator new[](size_t size, std::align_val_t align, const std::nothrow_t& nothrow) noexcept {
  return ::operator new(size, align, nothrow);
}

// Matching throwing operator new / operator new[] definitions are replaced by
// link-time poison stubs in forbid-throwing-new.S, while the unsized and
// sized deallocators below must still be defined here for compiler-emitted
// calls and to preempt sanitizer runtimes.
void operator delete(void* ptr) noexcept { ::free(ptr); }  // NOLINT(misc-new-delete-overloads)

void operator delete(void* ptr, size_t) noexcept {  // NOLINT(misc-new-delete-overloads)
  ::free(ptr);
}

void operator delete(void* ptr, std::align_val_t) noexcept { ::free(ptr); }

void operator delete(void* ptr, size_t, std::align_val_t) noexcept { ::free(ptr); }

void operator delete(void* ptr, const std::nothrow_t&) noexcept { ::free(ptr); }

void operator delete(void* ptr, std::align_val_t, const std::nothrow_t&) noexcept { ::free(ptr); }

void operator delete[](void* ptr) noexcept { ::free(ptr); }  // NOLINT(misc-new-delete-overloads)

void operator delete[](void* ptr, size_t) noexcept {  // NOLINT(misc-new-delete-overloads)
  ::free(ptr);
}

void operator delete[](void* ptr, std::align_val_t) noexcept { ::free(ptr); }

void operator delete[](void* ptr, size_t, std::align_val_t) noexcept { ::free(ptr); }

void operator delete[](void* ptr, const std::nothrow_t&) noexcept { ::free(ptr); }

void operator delete[](void* ptr, std::align_val_t, const std::nothrow_t&) noexcept { ::free(ptr); }

// Because replaceable operator new/delete functions are predeclared by the
// compiler or <new> with default visibility, force all definitions to hidden
// visibility via assembler directives (matching
// //src/lib/trivial-allocator/stub-delete.cc) so both Clang and GCC emit
// hidden symbols without attribute-mismatch diagnostics.
#define HIDDEN_STRINGIFY(name) #name
#define HIDDEN(name) __asm__(".hidden " HIDDEN_STRINGIFY(name));

LIBC_NEW_DELETE_SYMBOLS(HIDDEN)

#undef HIDDEN
#undef HIDDEN_STRINGIFY
