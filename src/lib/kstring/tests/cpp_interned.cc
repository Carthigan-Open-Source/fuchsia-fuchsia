// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fxt/interned_category.h>
#include <lib/fxt/interned_string.h>

#include <cstdint>

extern "C" {

// Returns a non-null, aligned pointer to the immutable `'static` `fxt::InternedString` for
// `"hello"` in `__fxt_interned_string_table`.
const fxt::InternedString* get_cpp_hello_ptr() noexcept {
  using fxt::operator""_intern;
  return &"hello"_intern;
}

uint16_t get_cpp_hello_id() noexcept {
  using fxt::operator""_intern;
  return ("hello"_intern).id();
}

// Returns a non-null, aligned pointer to the immutable `'static` `fxt::InternedString` for
// `"cpp.only.interned"` in `__fxt_interned_string_table` (backed by a `'static` NUL-terminated
// literal of length `<= fxt::InternedString::kMaxStringLength`).
const fxt::InternedString* get_cpp_only_ptr() noexcept {
  using fxt::operator""_intern;
  return &"cpp.only.interned"_intern;
}

uint16_t get_cpp_only_id() noexcept {
  using fxt::operator""_intern;
  return ("cpp.only.interned"_intern).id();
}

const fxt::InternedCategory* get_cpp_category_ptr() noexcept {
  using fxt::operator""_category;
  return &"hello_category"_category;
}

}  // extern "C"
