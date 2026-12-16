// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <cstdint>
#include <limits>
#include <type_traits>

#include <custom/test_constants.h>
#include <dml/test_constants_lib.h>
#include <dml/test_constants_transitive_lib.h>

#include <dml/test-constants.no-ns.h>

static_assert(dml::test::SERVICE == "fuchsia.hardware.adcimpl.Service");
static_assert(dml::test::TRANSPORT == "Driver");
static_assert(custom::ns::test::SERVICE == "fuchsia.hardware.adcimpl.Service");
static_assert(custom::ns::child::VALUE == 0x2a);
static_assert(std::is_same_v<decltype(custom::ns::child::U32_MAX), const uint32_t>);
static_assert(custom::ns::child::U32_MAX == std::numeric_limits<uint32_t>::max());
static_assert(std::is_same_v<decltype(custom::ns::child::U64_WIDE), const uint64_t>);
static_assert(custom::ns::child::U64_WIDE == 0x7fffffffffffffffULL);
static_assert(std::is_same_v<decltype(custom::ns::child::I32_MIN), const int32_t>);
static_assert(custom::ns::child::I32_MIN == std::numeric_limits<int32_t>::min());
static_assert(std::is_same_v<decltype(custom::ns::child::I64_MIN), const int64_t>);
static_assert(custom::ns::child::I64_MIN == std::numeric_limits<int64_t>::min());
static_assert(custom::ns::child::FLAG_TRUE);
static_assert(!custom::ns::child::FLAG_FALSE);
static_assert(custom::ns::child::ESCAPED_NUL.size() == 5);
static_assert(custom::ns::child::ESCAPED_NUL[0] == 'a');
static_assert(custom::ns::child::ESCAPED_NUL[1] == 'b');
static_assert(custom::ns::child::ESCAPED_NUL[2] == '\0');
static_assert(custom::ns::child::ESCAPED_NUL[3] == 'c');
static_assert(custom::ns::child::ESCAPED_NUL[4] == 'd');
static_assert(custom::ns::child::TRIGRAPH.size() == 3);
static_assert(custom::ns::child::TRIGRAPH[0] == '?' && custom::ns::child::TRIGRAPH[1] == '?' &&
              custom::ns::child::TRIGRAPH[2] == '=');
static_assert(custom::ns::child::TRIPLE_TRIGRAPH.size() == 4);
static_assert(custom::ns::child::TRIPLE_TRIGRAPH[0] == '?' &&
              custom::ns::child::TRIPLE_TRIGRAPH[1] == '?' &&
              custom::ns::child::TRIPLE_TRIGRAPH[2] == '?' &&
              custom::ns::child::TRIPLE_TRIGRAPH[3] == '=');
static_assert(custom::ns::UPPER_NS::ITEM == 7);
static_assert(custom::ns::std::PLAIN == "ok");
static_assert(transitive::ns::grandchild::LEVEL == 3);
static_assert(transitive::ns::child::VALUE == 0x2a);
static_assert(transitive::ns::test::SERVICE == "fuchsia.hardware.adcimpl.Service");
static_assert(::test::SERVICE == "fuchsia.hardware.adcimpl.Service");
static_assert(::test::TRANSPORT == "Driver");
