// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_C_COMPILER_NEW_DELETE_H_
#define LIB_C_COMPILER_NEW_DELETE_H_

// Itanium C++ ABI mangling for `size_t`: `m` (`unsigned long`) on LP64, `j`
// (`unsigned int`) on ILP32.
#if __SIZE_WIDTH__ == 64
#define NEW_DELETE_SIZE_MANGLE m
#elif __SIZE_WIDTH__ == 32
#define NEW_DELETE_SIZE_MANGLE j
#else
#error "Unsupported __SIZE_WIDTH__"
#endif

#define NEW_DELETE_PASTE_HELPER(a, b, c) a##b##c
#define NEW_DELETE_PASTE(a, b, c) NEW_DELETE_PASTE_HELPER(a, b, c)
#define NEW_DELETE_SIZED(prefix, suffix) NEW_DELETE_PASTE(prefix, NEW_DELETE_SIZE_MANGLE, suffix)

// Mangled names of the throwing replaceable operator new / operator new[]
// overloads forbidden at link time by forbid-throwing-new.S:
//   operator new(size_t)
//   operator new[](size_t)
//   operator new(size_t, std::align_val_t)
//   operator new[](size_t, std::align_val_t)
#define LIBC_OPERATOR_NEW_THROWING NEW_DELETE_SIZED(_Znw, )
#define LIBC_OPERATOR_NEW_ARRAY_THROWING NEW_DELETE_SIZED(_Zna, )
#define LIBC_OPERATOR_NEW_ALIGNED_THROWING NEW_DELETE_SIZED(_Znw, St11align_val_t)
#define LIBC_OPERATOR_NEW_ARRAY_ALIGNED_THROWING NEW_DELETE_SIZED(_Zna, St11align_val_t)

// Mangled names of the non-throwing replaceable operator new / operator new[]
// and all replaceable operator delete / operator delete[] overloads defined in
// new-delete.cc:
//   operator new(size_t, const std::nothrow_t&)
//   operator new(size_t, std::align_val_t, const std::nothrow_t&)
//   operator new[](size_t, const std::nothrow_t&)
//   operator new[](size_t, std::align_val_t, const std::nothrow_t&)
//   operator delete(void*)
//   operator delete(void*, size_t)
//   operator delete(void*, std::align_val_t)
//   operator delete(void*, size_t, std::align_val_t)
//   operator delete(void*, const std::nothrow_t&)
//   operator delete(void*, std::align_val_t, const std::nothrow_t&)
//   operator delete[](void*)
//   operator delete[](void*, size_t)
//   operator delete[](void*, std::align_val_t)
//   operator delete[](void*, size_t, std::align_val_t)
//   operator delete[](void*, const std::nothrow_t&)
//   operator delete[](void*, std::align_val_t, const std::nothrow_t&)
#define LIBC_NEW_DELETE_SYMBOLS(MACRO)                         \
  MACRO(NEW_DELETE_SIZED(_Znw, RKSt9nothrow_t))                \
  MACRO(NEW_DELETE_SIZED(_Znw, St11align_val_tRKSt9nothrow_t)) \
  MACRO(NEW_DELETE_SIZED(_Zna, RKSt9nothrow_t))                \
  MACRO(NEW_DELETE_SIZED(_Zna, St11align_val_tRKSt9nothrow_t)) \
  MACRO(_ZdlPv)                                                \
  MACRO(NEW_DELETE_SIZED(_ZdlPv, ))                            \
  MACRO(_ZdlPvSt11align_val_t)                                 \
  MACRO(NEW_DELETE_SIZED(_ZdlPv, St11align_val_t))             \
  MACRO(_ZdlPvRKSt9nothrow_t)                                  \
  MACRO(_ZdlPvSt11align_val_tRKSt9nothrow_t)                   \
  MACRO(_ZdaPv)                                                \
  MACRO(NEW_DELETE_SIZED(_ZdaPv, ))                            \
  MACRO(_ZdaPvSt11align_val_t)                                 \
  MACRO(NEW_DELETE_SIZED(_ZdaPv, St11align_val_t))             \
  MACRO(_ZdaPvRKSt9nothrow_t)                                  \
  MACRO(_ZdaPvSt11align_val_tRKSt9nothrow_t)

#endif  // LIB_C_COMPILER_NEW_DELETE_H_
