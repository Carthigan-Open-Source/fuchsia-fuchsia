// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_FIRMWARE_LIB_EFI_STRING_INCLUDE_EFI_STRING_STRING_H_
#define SRC_FIRMWARE_LIB_EFI_STRING_INCLUDE_EFI_STRING_STRING_H_

#include <optional>
#include <string_view>
#include <tuple>

#include <fbl/vector.h>

namespace efi {

// UEFI string class.
//
// UEFI uses UCS-2 (a subset of UTF-16) as its string representation, but many libraries and
// applications use UTF-8. This class helps easily convert between the two formats to bridge
// these gaps.
//
// Additionally, std::string is not available in our EFI environment so this class helps smooth
// over some of the pain points of memory management using other storage classes.
//
// This class stores both the UTF-8 and UCS-2 representation of the string on the heap, so
// should be avoided unless you really do need to convert between both formats. There's also
// currently no support for holding one format as a view, so using this for literals will be
// inefficient as it will allocate heap memory for a duplication of the string literal.
//
// Note: for maximum compatibility this class accepts full UTF-16 as input, but rejects UTF-8 input
// which can't be converted to UCS-2 output to avoid sending invalid strings into the UEFI
// firmware.
//
//   Input format | Valid UCS-2? | Result
//   -------------+--------------+-------------------------------
//   UTF-8        | Yes          | FromUtf8() returns a String
//   UTF-8        | No           | FromUtf8() returns std::nullopt
//   UTF-16       | Yes          | Constructor always succeeds
//   UTF-16       | No           | Constructor always succeeds
//
// The expected usage is that 16-bit strings come from the firmware and will be processed locally
// as UTF-8, so this adds flexibility to receive non-UCS-2 strings. UTF-16 input is stored
// unmodified, so it can be passed back to the firmware exactly as it was received.
//
// Ill-formed input in either format (e.g. invalid UTF-8 sequences or unpaired UTF-16 surrogates)
// is replaced with U+FFFD in the converted representation rather than causing a failure.
class String {
 public:
  // Constructs from UTF-16. This always succeeds.
  //
  // The string_view constructor expects unterminated input, as is generally standard when working
  // with string_views; a null terminator will always be appended to the internal storage.
  //
  // The fbl::Vector<> constructor expects terminated input and does *not* append a terminator
  // internally, since in this case it's expected that the entire null-terminated string resides
  // in the allocated vector. In the spirit of fbl::Vector's care with memory allocation, we do not
  // provide a constructor to implicitly copy a vector; if needed, the caller must copy the vector
  // themselves and move in the copy.
  //
  // The default constructor creates an empty string without allocating.
  String() = default;
  explicit String(std::u16string_view contents);
  explicit String(fbl::Vector<char16_t>&& contents);

  // Constructs from UTF-8. Returns std::nullopt if the string can't be represented in UCS-2.
  //
  // As with the UTF-16 constructors, string_view input is expected to be unterminated and
  // fbl::Vector<> input is expected to be terminated.
  static std::optional<String> FromUtf8(std::string_view contents);
  static std::optional<String> FromUtf8(fbl::Vector<char>&& contents);

  // Copyable and movable.
  //
  // We do allow implicit copies of the full String object, which is a deep copy and will
  // allocate duplicates of the underlying strings. A moved-from String is empty.
  String(const String& other);
  String& operator=(const String& other);
  String(String&& other) = default;
  String& operator=(String&& other) = default;

  // Implicit conversion to string_view.
  //
  // The returned string_view will not include a trailing terminator, but the underlying storage
  // will, making it safe to printf/strcmp/etc.
  operator std::string_view() const {
    return utf8_.is_empty() ? std::string_view("")
                            : std::string_view(utf8_.data(), utf8_.size() - 1);
  }
  operator std::u16string_view() const {
    return ucs2_.is_empty() ? std::u16string_view(u"")
                            : std::u16string_view(ucs2_.data(), ucs2_.size() - 1);
  }

  const char* c_str() const;

  // Moves ownership of the null-terminated UTF8 and UCS2 vectors to the caller.
  // Object is reset to the empty string.
  // Use example:
  // ```
  // auto [name_utf8, name_ucs2] = variable_id.name.TakeData();
  // ```
  std::tuple<fbl::Vector<char>, fbl::Vector<char16_t>> TakeData();

  // Converts between UTF-8 and UCS-2.
  //
  // Standalone conversion functions for cases where we don't need to track both formats
  // persistently, but just need a one-time allocation and conversion.
  //
  // As with construction, the string_view input is not expected to be null-terminated, and a
  // terminator will be automatically appended in the returned storage.
  //
  // ToUtf8() always succeeds. As with FromUtf8(), ToUcs2() returns std::nullopt if the string
  // can't be represented in UCS-2.
  static fbl::Vector<char> ToUtf8(std::u16string_view contents);
  static std::optional<fbl::Vector<char16_t>> ToUcs2(std::string_view contents);

 private:
  String(fbl::Vector<char>&& utf8, fbl::Vector<char16_t>&& ucs2)
      : utf8_(std::move(utf8)), ucs2_(std::move(ucs2)) {}

  fbl::Vector<char> utf8_;
  fbl::Vector<char16_t> ucs2_;
};

// Equality comparison for C-strings, compiler won't implicitly use the string_view conversion.
inline bool operator==(const efi::String& efi_string, const char* c_string) {
  return std::string_view(efi_string).compare(c_string) == 0;
}
inline bool operator==(const efi::String& efi_string, const char16_t* c_string) {
  return std::u16string_view(efi_string).compare(c_string) == 0;
}
inline bool operator!=(const efi::String& efi_string, const char* c_string) {
  return !(efi_string == c_string);
}
inline bool operator!=(const efi::String& efi_string, const char16_t* c_string) {
  return !(efi_string == c_string);
}

// Equality comparison for two efi::Strings.
inline bool operator==(const efi::String& a, const efi::String& b) {
  // We only need to check one of the formats, the other will always be consistent.
  return std::string_view(a) == std::string_view(b);
}
inline bool operator!=(const efi::String& a, const efi::String& b) { return !(a == b); }

}  // namespace efi

#endif  // SRC_FIRMWARE_LIB_EFI_STRING_INCLUDE_EFI_STRING_STRING_H_
