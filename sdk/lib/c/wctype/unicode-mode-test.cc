// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "../test/unittest.h"
#include "src/__support/wctype_utils.h"
#include "src/wctype/iswalpha.h"
#include "src/wctype/iswupper.h"
#include "src/wctype/towlower.h"
#include "src/wctype/towupper.h"

// Fuchsia libc's wchar_t is 32-bit Unicode and UTF-8 is the only multibyte
// encoding, so the llvm-libc wctype code must be configured for full Unicode
// classification rather than its ASCII-only mode.  The upstream llvm-libc
// tests check both modes, so they don't catch a misconfiguration.
static_assert(LIBC_CONF_WCTYPE_MODE == LIBC_WCTYPE_MODE_UTF8);

namespace {

TEST(LlvmLibcWctypeUnicodeMode, Classification) {
  EXPECT_NE(LIBC_NAMESPACE::iswalpha(L'\u00e1'), 0);  // a with acute accent
  EXPECT_NE(LIBC_NAMESPACE::iswalpha(L'\u03a9'), 0);  // Greek capital omega
  EXPECT_NE(LIBC_NAMESPACE::iswupper(L'\u00c1'), 0);  // A with acute accent
}

TEST(LlvmLibcWctypeUnicodeMode, CaseConversion) {
  EXPECT_EQ(LIBC_NAMESPACE::towupper(L'\u00e1'), static_cast<wint_t>(L'\u00c1'));
  EXPECT_EQ(LIBC_NAMESPACE::towlower(L'\u03a9'), static_cast<wint_t>(L'\u03c9'));
}

}  // namespace
