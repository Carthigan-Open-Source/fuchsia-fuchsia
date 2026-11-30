// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/arch/asm.h>

#include "new-delete.h"

// Define strong hidden aliases for the throwing replaceable operator new /
// operator new[] overloads pointing to a single stub that references an
// intentionally undefined poison symbol (`libc_forbids_throwing_operator_new`).
//
// Why this is needed and why it lives in assembly rather than C++:
// - Production libc links static libc++ in non-hwasan variants (providing weak
//   hidden throwing operator new) and libclang_rt.{asan,hwasan}.so in
//   sanitizer variants (exporting weak default throwing operator new). Simply
//   omitting throwing overloads would therefore link silently against those
//   weak definitions instead of failing, and in sanitizer builds would
//   reintroduce dynamic relocations and alloc/dealloc mismatches.
// - `.function` places `forbid_throwing_new` in its own GC-eligible `.text`
//   section group so `--gc-sections` drops it with zero byte overhead when
//   none of the aliases are referenced, while any accidental call to throwing
//   `operator new` or `operator new[]` retains the section and triggers
//   `--no-undefined`.
// - Keeping this stub in a native ELF object (rather than C++ LTO bitcode)
//   prevents ThinLTO/LTO symbol resolution from rejecting the unreferenced
//   poison symbol before dead-code elimination and `--gc-sections` run.

.function forbid_throwing_new, scope=local, cfi=none
  .dc.a libc_forbids_throwing_operator_new
.end_function

.alias LIBC_OPERATOR_NEW_THROWING, forbid_throwing_new
.alias LIBC_OPERATOR_NEW_ARRAY_THROWING, forbid_throwing_new
.alias LIBC_OPERATOR_NEW_ALIGNED_THROWING, forbid_throwing_new
.alias LIBC_OPERATOR_NEW_ARRAY_ALIGNED_THROWING, forbid_throwing_new
