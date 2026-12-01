// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_LIB_ELFLDLTL_INCLUDE_LIB_ELFLDLTL_INTERNAL_CONST_STRING_H_
#define SRC_LIB_ELFLDLTL_INCLUDE_LIB_ELFLDLTL_INTERNAL_CONST_STRING_H_

#include <algorithm>
#include <array>
#include <cstddef>
#include <span>
#include <string>
#include <string_view>
#include <type_traits>

namespace elfldltl::internal {

using namespace std::literals;

// No constexpr std::to_string, and it doesn't handle non-10 bases anyway.
// C++23 has constexpr std::to_chars for integers, but that doesn't help with
// determining the length of buffer for it to fill.
template <typename T>
consteval std::string ToString(T n, unsigned int base = 10, bool alt = false) {
  std::string str;
  using RawU = std::make_unsigned_t<T>;
  using U = std::make_unsigned_t<decltype(+n)>;
  RawU raw_u = static_cast<RawU>(n);
  if constexpr (std::is_signed_v<T>) {
    if (n < 0) {
      str = '-';
      raw_u = static_cast<RawU>(U{0} - raw_u);
    }
  }
  U un = raw_u;
  if (alt) {
    switch (base) {
      case 8:
        str += '0';
        break;
      case 16:
        str += "0x";
        break;
      default:
        break;
    }
  }
  auto it = str.end();
  do {
    it = str.insert(it, "0123456789abcdef"[un % base]);
    un /= base;
  } while (un > 0);
  return str;
}

// ConstVector<T, N> is used only to define constexpr variables.  It can
// only be constructed one way, and cannot be default-constructed, copied, or
// moved.  The constructor argument is a captureless constexpr lambda of no
// arguments that returns some standard container with value_type = T and
// size() == N.  The deduction guide handles the template parameters as long as
// it returns something container-like.  Once constructed, it acts like a
// std::span<const T, N> that points to a constexpr std::array<T, N>.  The
// actual storage is only unique for the sequence of values, even if multiple
// different lambda arguments produce the same sequence.
template <typename T, size_t N>
class ConstVector : public std::span<const T, N> {
 public:
  ConstVector() = delete;
  ConstVector(const ConstVector&) = delete;
  ConstVector(ConstVector&&) = delete;

  // The argument is a captureless consteval lambda returning std::vector<T>.
  // The actual argument isn't used, since it's not a constant expression.
  // It's just used to deduce the type so constexpr instances can be called.
  template <class Maker>
  explicit consteval ConstVector(Maker) : std::span<const T, N>{kStorage<MakeArray<Maker>()>} {}

 private:
  using StorageArray = std::array<T, N>;

  // This ensures a single instantiation of the actual storage for each unique
  // sequence of values, regardless of how they're computed at compile time.
  template <StorageArray Values>
  static constexpr StorageArray kStorage = Values;

  template <class Maker>
  static consteval StorageArray MakeArray() {
    constexpr Maker maker;  // This can be called in constant expressions.
    static_assert(maker().size() == N);
    // Compute a constexpr object containing the right values.
    StorageArray values{};
    std::ranges::copy(maker(), values.begin());
    return values;
  }
};

// Deduction guide.
template <class Maker>
ConstVector(Maker maker) -> ConstVector<typename decltype(maker())::value_type, Maker{}().size()>;

// ConstString is to string as ConstVector is to vector.  Its constructor
// argument lambda should return some std::basic_string<...> or
// std::basic_string_view<...> type.  When the template arguments are given
// explicitly rather than deduced, it can instead return anything convertible
// to that std::basic_string_view<...> type, such as a string literal.  The
// constructed object is like a string_view rather than a span, but also has a
// c_str() method and guarantees NUL termination like string does.
template <typename CharT = char, class Traits = std::char_traits<CharT>>
class ConstString : public std::basic_string_view<CharT, Traits> {
 public:
  ConstString() = delete;
  ConstString(const ConstString&) = delete;
  ConstString(ConstString&&) = delete;

  template <class Maker>
  explicit consteval ConstString(Maker)
      : ConstString{ConstVector{[] {
          std::basic_string<CharT, Traits> str{std::basic_string_view<CharT, Traits>{Maker{}()}};
          str.push_back(CharT{});
          return str;
        }}} {}

  explicit consteval ConstString(const CharT* str) : std::basic_string_view<CharT, Traits>{str} {}

  constexpr const CharT* c_str() const { return this->data(); }

 private:
  template <size_t N>
  explicit consteval ConstString(const ConstVector<CharT, N>& chars)
      : std::basic_string_view<CharT, Traits>{chars.data(), N - 1} {}
};

// Deduction guide.
template <class Maker>
ConstString(Maker maker)
    -> ConstString<typename decltype(maker())::value_type, typename decltype(maker())::traits_type>;

// Empty wrapper around an elfldltl::ConstexprStringMaker type (which is
// defined in <lib/elfldltl/diagnostics.h>) that acts as a string-literal-like
// argument for Diagnostics reports.  When converted to std::string_view or
// queried via str()/c_str(), it yields a deduplicated static ConstString.
// When handled by PrintfType, Maker{}() is evaluated directly at consteval
// time without ODR-using kValue.
template <class Maker>
struct ConstStringValue {
  static constexpr ConstString<> kValue{Maker{}};

  static constexpr std::string_view str() { return kValue; }
  static constexpr const char* c_str() { return kValue.c_str(); }

  explicit(false) constexpr operator std::string_view() const { return kValue; }
};

}  // namespace elfldltl::internal

#endif  // SRC_LIB_ELFLDLTL_INCLUDE_LIB_ELFLDLTL_INTERNAL_CONST_STRING_H_
