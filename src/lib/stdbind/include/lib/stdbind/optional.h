// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_LIB_STDBIND_INCLUDE_LIB_STDBIND_OPTIONAL_H_
#define SRC_LIB_STDBIND_INCLUDE_LIB_STDBIND_OPTIONAL_H_

#include <cassert>
#include <compare>
#include <cstdint>
#include <memory>
#include <optional>
#include <type_traits>
#include <utility>

namespace stdbind {

// An ABI-stable, standard-layout adapter for `std::optional<T>`, designed for
// FFI interoperability with the Rust `stdbind::Optional<T>`.
//
// Note for FFI callers: bindgen emits opaque `Copy` bindings without `Drop`, so
// dropping a `stdbind::Optional<T>` in Rust will not automatically run C++
// `~T()` for non-trivially-destructible `T`; Rust callers must explicitly run
// matching destruction before disengaging the optional. In addition, zero-sized
// types differ in size between C++ (`sizeof == 1`) and Rust (`size_of == 0`).
template <typename T>
class optional {
 public:
  static_assert(std::is_standard_layout_v<T>,
                "stdbind::optional<T> requires a standard-layout type");

  constexpr optional() noexcept : tag_(Tag::kNone), empty_{} {}
  constexpr optional(std::nullopt_t) noexcept : tag_(Tag::kNone), empty_{} {}

  template <typename U = T>
    requires(!std::is_same_v<std::remove_cvref_t<U>, optional> &&
             !std::is_same_v<std::remove_cvref_t<U>, std::optional<T>> &&
             !std::is_same_v<std::remove_cvref_t<U>, std::nullopt_t> &&
             std::is_constructible_v<T, U>)
  explicit(!std::is_convertible_v<U, T>) constexpr optional(U&& val) noexcept(
      std::is_nothrow_constructible_v<T, U>)
      : tag_(Tag::kSome), value_(std::forward<U>(val)) {}

  explicit constexpr optional(const std::optional<T>& opt) noexcept(
      std::is_nothrow_copy_constructible_v<T>)
    requires(std::is_copy_constructible_v<T>)
      : tag_(Tag::kNone), empty_{} {
    if (opt.has_value()) {
      std::construct_at(std::addressof(value_), *opt);
      tag_ = Tag::kSome;
    }
  }

  explicit constexpr optional(std::optional<T>&& opt) noexcept(
      std::is_nothrow_move_constructible_v<T>)
    requires(std::is_move_constructible_v<T>)
      : tag_(Tag::kNone), empty_{} {
    if (opt.has_value()) {
      std::construct_at(std::addressof(value_), *std::move(opt));
      tag_ = Tag::kSome;
    }
  }

  constexpr optional(const optional&)
    requires(std::is_trivially_copy_constructible_v<T>)
  = default;

  constexpr optional(const optional& other) noexcept(std::is_nothrow_copy_constructible_v<T>)
    requires(std::is_copy_constructible_v<T> && !std::is_trivially_copy_constructible_v<T>)
      : tag_(Tag::kNone), empty_{} {
    if (other.tag_ == Tag::kSome) {
      std::construct_at(std::addressof(value_), other.value_);
      tag_ = Tag::kSome;
    }
  }

  constexpr optional(optional&&)
    requires(std::is_trivially_move_constructible_v<T>)
  = default;

  constexpr optional(optional&& other) noexcept(std::is_nothrow_move_constructible_v<T>)
    requires(std::is_move_constructible_v<T> && !std::is_trivially_move_constructible_v<T>)
      : tag_(Tag::kNone), empty_{} {
    if (other.tag_ == Tag::kSome) {
      std::construct_at(std::addressof(value_), std::move(other.value_));
      tag_ = Tag::kSome;
    }
  }

  constexpr optional& operator=(const optional&)
    requires(std::is_trivially_copy_assignable_v<T> && std::is_trivially_copy_constructible_v<T> &&
             std::is_trivially_destructible_v<T>)
  = default;

  constexpr optional& operator=(const optional& other) noexcept(
      std::is_nothrow_copy_constructible_v<T> && std::is_nothrow_copy_assignable_v<T>)
    requires(std::is_copy_constructible_v<T> && std::is_copy_assignable_v<T> &&
             !(std::is_trivially_copy_assignable_v<T> &&
               std::is_trivially_copy_constructible_v<T> && std::is_trivially_destructible_v<T>))
  {
    if (this == &other) {
      return *this;
    }
    if (other.tag_ == Tag::kSome) {
      AssignValue(other.value_);
    } else {
      reset();
    }
    return *this;
  }

  constexpr optional& operator=(optional&&)
    requires(std::is_trivially_move_assignable_v<T> && std::is_trivially_move_constructible_v<T> &&
             std::is_trivially_destructible_v<T>)
  = default;

  constexpr optional& operator=(optional&& other) noexcept(
      std::is_nothrow_move_constructible_v<T> && std::is_nothrow_move_assignable_v<T>)
    requires(std::is_move_constructible_v<T> && std::is_move_assignable_v<T> &&
             !(std::is_trivially_move_assignable_v<T> &&
               std::is_trivially_move_constructible_v<T> && std::is_trivially_destructible_v<T>))
  {
    if (this == &other) {
      return *this;
    }
    if (other.tag_ == Tag::kSome) {
      AssignValue(std::move(other.value_));
    } else {
      reset();
    }
    return *this;
  }

  constexpr ~optional()
    requires(std::is_trivially_destructible_v<T>)
  = default;

  constexpr ~optional()
    requires(!std::is_trivially_destructible_v<T>)
  {
    reset();
  }

  constexpr void reset() noexcept {
    if (tag_ == Tag::kSome) {
      std::destroy_at(std::addressof(value_));
      std::construct_at(&empty_);
      tag_ = Tag::kNone;
    }
  }

  constexpr optional& operator=(std::nullopt_t) noexcept {
    reset();
    return *this;
  }

  constexpr optional& operator=(const T& val) noexcept(std::is_nothrow_copy_constructible_v<T> &&
                                                       std::is_nothrow_copy_assignable_v<T>)
    requires(std::is_copy_constructible_v<T> && std::is_copy_assignable_v<T>)
  {
    AssignValue(val);
    return *this;
  }

  constexpr optional& operator=(T&& val) noexcept(std::is_nothrow_move_constructible_v<T> &&
                                                  std::is_nothrow_move_assignable_v<T>)
    requires(std::is_move_constructible_v<T> && std::is_move_assignable_v<T>)
  {
    AssignValue(std::move(val));
    return *this;
  }

  constexpr optional& operator=(const std::optional<T>& opt) noexcept(
      std::is_nothrow_copy_constructible_v<T> && std::is_nothrow_copy_assignable_v<T>)
    requires(std::is_copy_constructible_v<T> && std::is_copy_assignable_v<T>)
  {
    if (opt.has_value()) {
      AssignValue(*opt);
    } else {
      reset();
    }
    return *this;
  }

  constexpr optional& operator=(std::optional<T>&& opt) noexcept(
      std::is_nothrow_move_constructible_v<T> && std::is_nothrow_move_assignable_v<T>)
    requires(std::is_move_constructible_v<T> && std::is_move_assignable_v<T>)
  {
    if (opt.has_value()) {
      AssignValue(*std::move(opt));
    } else {
      reset();
    }
    return *this;
  }

  [[nodiscard]] constexpr bool has_value() const noexcept { return tag_ == Tag::kSome; }

  explicit constexpr operator bool() const noexcept { return has_value(); }

  constexpr T& operator*() & noexcept {
    assert(has_value());
    return value_;
  }
  constexpr const T& operator*() const& noexcept {
    assert(has_value());
    return value_;
  }
  constexpr T&& operator*() && noexcept {
    assert(has_value());
    return std::move(value_);
  }
  constexpr const T&& operator*() const&& noexcept {
    assert(has_value());
    return std::move(value_);
  }

  constexpr T* operator->() noexcept {
    assert(has_value());
    return std::addressof(value_);
  }
  constexpr const T* operator->() const noexcept {
    assert(has_value());
    return std::addressof(value_);
  }

  [[nodiscard]] constexpr std::optional<T> to_std() const
      noexcept(std::is_nothrow_copy_constructible_v<T>)
    requires(std::is_copy_constructible_v<T>)
  {
    if (tag_ == Tag::kSome) {
      return value_;
    }
    return std::nullopt;
  }

  explicit constexpr operator std::optional<T>() const
      noexcept(std::is_nothrow_copy_constructible_v<T>)
    requires(std::is_copy_constructible_v<T>)
  {
    return to_std();
  }

  constexpr bool operator==(const optional& other) const noexcept {
    if (tag_ != other.tag_) {
      return false;
    }
    if (tag_ == Tag::kNone) {
      return true;
    }
    return value_ == other.value_;
  }

  constexpr auto operator<=>(const optional& other) const noexcept {
    if (auto cmp = tag_ <=> other.tag_; cmp != 0) {
      return cmp;
    }
    if (tag_ == Tag::kNone) {
      return std::strong_ordering::equal;
    }
    return value_ <=> other.value_;
  }

 private:
  template <typename U>
  constexpr void AssignValue(U&& val) {
    if (tag_ == Tag::kSome) {
      value_ = std::forward<U>(val);
    } else {
      std::construct_at(std::addressof(value_), std::forward<U>(val));
      tag_ = Tag::kSome;
    }
  }

  enum class Tag : uint64_t {
    kNone = 0,
    kSome = 1,
  };

  Tag tag_ = Tag::kNone;
  union {
    struct {
    } empty_{};
    T value_;
  };
};

}  // namespace stdbind

#endif  // SRC_LIB_STDBIND_INCLUDE_LIB_STDBIND_OPTIONAL_H_
