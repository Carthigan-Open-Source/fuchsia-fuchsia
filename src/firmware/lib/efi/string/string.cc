// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/utf_conversion/utf_conversion.h>

#include <algorithm>
#include <bit>

#include <efi/string/string.h>

namespace efi {

namespace {

// Creates a duplicate fbl::Vector().
template <typename T>
fbl::Vector<T> Copy(const fbl::Vector<T>& source) {
  fbl::Vector<T> copy;
  copy.resize(source.size());
  std::copy(source.begin(), source.end(), copy.begin());
  return copy;
}

zx_status_t ConvertHelper(const char* source, size_t source_length, char16_t* dest,
                          size_t* dest_length) {
  return utf8_to_utf16(reinterpret_cast<const uint8_t*>(source), source_length,
                       reinterpret_cast<uint16_t*>(dest), dest_length);
}

zx_status_t ConvertHelper(const char16_t* source, size_t source_length, char* dest,
                          size_t* dest_length) {
  // char16_t data is always in host endianness, so don't let utf16_to_utf8() try to detect the
  // byte order from a leading BOM. Otherwise a string starting with U+FFFE would be interpreted
  // as byte-swapped.
  constexpr uint32_t kHostEndianFlag = std::endian::native == std::endian::big
                                           ? UTF_CONVERT_FLAG_FORCE_BIG_ENDIAN
                                           : UTF_CONVERT_FLAG_FORCE_LITTLE_ENDIAN;
  return utf16_to_utf8(reinterpret_cast<const uint16_t*>(source), source_length,
                       reinterpret_cast<uint8_t*>(dest), dest_length, kHostEndianFlag);
}

enum class Term { kOmit, kAdd };

// Converts between UTF-8 and UTF-16 while allocating an appropriately-sized vector.
//
// If |term| is set to kAdd, this allocates an additional terminator character when resizing the
// destination vector so the caller doesn't need to reallocate again.
template <typename From, typename To>
bool Convert(const From* source, size_t source_length, fbl::Vector<To>& dest,
             Term term = Term::kOmit) {
  // Dry-run convert to get required length for dest buffer.
  size_t dest_length = 0;
  zx_status_t res = ConvertHelper(source, source_length, nullptr, &dest_length);
  if (res != ZX_OK) {
    return false;
  }

  // Resize the dest buffer and convert again.
  if (term == Term::kOmit) {
    dest.resize(dest_length);
  } else {
    dest.resize(dest_length + 1);
    dest[dest_length] = 0;
  }
  res = ConvertHelper(source, source_length, dest.begin(), &dest_length);
  if (res != ZX_OK) {
    return false;
  }

  return true;
}

// Wraps Convert(), but on failure, resets both vectors to empty.
template <typename From, typename To>
void ConvertOrErase(fbl::Vector<From>& source, fbl::Vector<To>& dest) {
  if (!Convert(source.data(), source.size(), dest)) {
    source.reset();
    dest.reset();
  }
}

// Returns true if |contents| is valid UCS-2, i.e. contains no UTF-16 surrogates.
//
// UTF-16 output from utf8_to_utf16() never contains unpaired surrogates, so any surrogate here
// came from a code point above U+FFFF, which UCS-2 cannot represent.
bool IsUcs2(const fbl::Vector<char16_t>& contents) {
  return std::ranges::none_of(contents, [](char16_t c) { return (c >= 0xD800) && (c <= 0xDFFF); });
}

}  // namespace

std::optional<String> String::FromUtf8(std::string_view contents) {
  // Copy locally first so we can append the null terminator.
  fbl::Vector<char> utf8;
  utf8.resize(contents.size() + 1);
  std::ranges::copy(contents, utf8.begin());
  utf8[contents.size()] = '\0';

  return FromUtf8(std::move(utf8));
}

std::optional<String> String::FromUtf8(fbl::Vector<char>&& contents) {
  // Reject strings which can't be represented in UCS-2 so we never pass them to UEFI.
  fbl::Vector<char16_t> ucs2;
  if (!Convert(contents.data(), contents.size(), ucs2) || !IsUcs2(ucs2)) {
    return std::nullopt;
  }
  return String(std::move(contents), std::move(ucs2));
}

String::String(std::u16string_view contents) {
  ucs2_.resize(contents.size() + 1);
  std::copy(contents.begin(), contents.end(), ucs2_.begin());
  ucs2_[contents.size()] = u'\0';

  // Conversion from UTF-16 can't fail, but if it somehow did this leaves the empty string.
  ConvertOrErase(ucs2_, utf8_);
}

String::String(fbl::Vector<char16_t>&& contents) : ucs2_(std::move(contents)) {
  ConvertOrErase(ucs2_, utf8_);
}

String::String(const String& other) : utf8_(Copy(other.utf8_)), ucs2_(Copy(other.ucs2_)) {}

String& String::operator=(const String& other) {
  utf8_ = Copy(other.utf8_);
  ucs2_ = Copy(other.ucs2_);
  return *this;
}

fbl::Vector<char> String::ToUtf8(std::u16string_view contents) {
  fbl::Vector<char> result;
  Convert(contents.data(), contents.size(), result, Term::kAdd);
  return result;
}

std::optional<fbl::Vector<char16_t>> String::ToUcs2(std::string_view contents) {
  fbl::Vector<char16_t> result;
  if (!Convert(contents.data(), contents.size(), result, Term::kAdd) || !IsUcs2(result)) {
    return std::nullopt;
  }
  return result;
}

std::tuple<fbl::Vector<char>, fbl::Vector<char16_t>> String::TakeData() {
  // An empty String may not have any storage. Always give the caller null-terminated storage,
  // e.g. so it can be passed directly to UEFI.
  if (utf8_.is_empty() || ucs2_.is_empty()) {
    return std::make_tuple(fbl::Vector<char>{'\0'}, fbl::Vector<char16_t>{u'\0'});
  }
  return std::make_tuple(std::move(utf8_), std::move(ucs2_));
}

const char* String::c_str() const { return utf8_.is_empty() ? "" : utf8_.data(); }

}  // namespace efi
