// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <string_view>

#include <efi/string/string.h>
#include <fbl/vector.h>
#include <gtest/gtest.h>

namespace fbl {

template <typename T>
inline bool operator==(const Vector<T>& a, const Vector<T>& b) {
  return std::equal(a.begin(), a.end(), b.begin(), b.end());
}

template <typename T>
inline bool operator!=(const Vector<T>& a, const Vector<T>& b) {
  return !(a == b);
}

}  // namespace fbl

namespace {

using namespace std::string_view_literals;

TEST(String, ConstructDefault) {
  efi::String string;

  ASSERT_TRUE(string.IsValid());
  ASSERT_EQ(string, "");
  ASSERT_EQ(string, u"");
}

TEST(String, ConstructUtf8) {
  efi::String string("abc 123");

  ASSERT_TRUE(string.IsValid());
  ASSERT_EQ(string, "abc 123");
  ASSERT_EQ(string, u"abc 123");
}

TEST(String, ConstructUtf16) {
  efi::String string(u"abc 123");

  ASSERT_TRUE(string.IsValid());
  ASSERT_EQ(string, "abc 123");
  ASSERT_EQ(string, u"abc 123");
}

TEST(String, ConstructUtf8Vector) {
  fbl::Vector<char> vector{'a', 'b', 'c', ' ', '1', '2', '3', '\0'};
  efi::String string(std::move(vector));

  ASSERT_TRUE(string.IsValid());
  ASSERT_EQ(string, "abc 123");
  ASSERT_EQ(string, u"abc 123");
}

TEST(String, ConstructUtf16Vector) {
  fbl::Vector<char16_t> vector{u'a', u'b', u'c', u' ', u'1', u'2', u'3', u'\0'};
  efi::String string(std::move(vector));

  ASSERT_TRUE(string.IsValid());
  ASSERT_EQ(string, "abc 123");
  ASSERT_EQ(string, u"abc 123");
}

TEST(String, Copy) {
  efi::String original("abc 123");
  efi::String copy(original);

  for (const auto& string : {original, copy}) {
    ASSERT_TRUE(string.IsValid());
    ASSERT_EQ(string, "abc 123");
    ASSERT_EQ(string, u"abc 123");
  }
}

TEST(String, Move) {
  efi::String original("abc 123");
  efi::String final(std::move(original));

  ASSERT_FALSE(original.IsValid());
  ASSERT_TRUE(final.IsValid());
  ASSERT_EQ(final, "abc 123");
  ASSERT_EQ(final, u"abc 123");
}

// Make sure [in]equality operators are defined for String and {String, c-string, string_view}.
TEST(String, Equality) {
  efi::String string("abc 123");
  efi::String same(string);
  efi::String different("foo bar");

  ASSERT_EQ(string, same);
  ASSERT_EQ(string, "abc 123");
  ASSERT_EQ(string, u"abc 123");
  ASSERT_EQ(string, "abc 123"sv);
  ASSERT_EQ(string, u"abc 123"sv);

  ASSERT_NE(string, different);
  ASSERT_NE(string, "foo bar");
  ASSERT_NE(string, u"foo bar");
  ASSERT_NE(string, "foo bar"sv);
  ASSERT_NE(string, u"foo bar"sv);
}

TEST(String, EmbeddedNulls) {
  efi::String string("\0abc\0123\0"sv);

  ASSERT_TRUE(string.IsValid());
  ASSERT_EQ(string, "\0abc\0123\0"sv);
  ASSERT_EQ(string, u"\0abc\0123\0"sv);
}

TEST(String, ToUtf8) {
  ASSERT_EQ(efi::String::ToUtf8(u"abc 123"),
            (fbl::Vector<char>{'a', 'b', 'c', ' ', '1', '2', '3', '\0'}));
}

TEST(String, ToUcs2) {
  ASSERT_EQ(efi::String::ToUcs2("abc 123"),
            (fbl::Vector<char16_t>{u'a', u'b', u'c', u' ', u'1', u'2', u'3', u'\0'}));
}

TEST(String, ConstructUtf8Multibyte) {
  efi::String string("\xC3\xA9 \xE2\x82\xAC");

  ASSERT_TRUE(string.IsValid());
  ASSERT_EQ(string, "\xC3\xA9 \xE2\x82\xAC");
  ASSERT_EQ(string, u"\u00E9 \u20AC");
}

TEST(String, ConstructUtf8NonUcs2) {
  // U+1F600 can't be represented in UCS-2, so must not be passed to UEFI.
  efi::String string("a\xF0\x9F\x98\x80");
  ASSERT_FALSE(string.IsValid());
  ASSERT_EQ(std::string_view(string), ""sv);
  ASSERT_EQ(std::u16string_view(string), u""sv);

  fbl::Vector<char> vector{'a', '\xF0', '\x9F', '\x98', '\x80', '\0'};
  efi::String vector_string(std::move(vector));
  ASSERT_FALSE(vector_string.IsValid());
}

TEST(String, ConstructUtf16SurrogatePair) {
  // UTF-16 input (e.g. from firmware) is accepted as-is even if it isn't UCS-2, and the original
  // UTF-16 is preserved so it can be passed back unchanged.
  efi::String string(u"a\U0001F600");

  ASSERT_TRUE(string.IsValid());
  ASSERT_EQ(string, "a\xF0\x9F\x98\x80");
  ASSERT_EQ(string, u"a\U0001F600");

  efi::String copy(string);
  ASSERT_TRUE(copy.IsValid());
  ASSERT_EQ(copy, u"a\U0001F600");
}

TEST(String, LeadingNonCharacter) {
  // U+FFFE looks like a byte-swapped BOM, but char16_t data is always in host endianness so it
  // must not cause the rest of the string to be byte-swapped.
  efi::String string(u"\uFFFEab");

  ASSERT_TRUE(string.IsValid());
  ASSERT_EQ(string,
            "\xEF\xBF\xBE"
            "ab");
  ASSERT_EQ(string, u"\uFFFEab");

  ASSERT_EQ(efi::String::ToUtf8(u"\uFFFEab"),
            (fbl::Vector<char>{'\xEF', '\xBF', '\xBE', 'a', 'b', '\0'}));
}

TEST(String, ToUcs2Multibyte) {
  ASSERT_EQ(efi::String::ToUcs2("\xC3\xA9"), (fbl::Vector<char16_t>{u'\u00E9', u'\0'}));
}

TEST(String, ToUcs2NonBmp) { ASSERT_TRUE(efi::String::ToUcs2("a\xF0\x9F\x98\x80").is_empty()); }

}  // namespace
