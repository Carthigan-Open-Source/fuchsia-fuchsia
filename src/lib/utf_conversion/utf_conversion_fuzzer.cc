// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/utf_conversion/utf_conversion.h>
#include <zircon/assert.h>

#include <bit>
#include <cstdint>
#include <cstring>
#include <iterator>
#include <vector>

extern "C" int LLVMFuzzerTestOneInput(const uint8_t* Data, size_t Size) {
  if (Size == 0) {
    return 0;
  }

  // Choose which direction to test.
  const bool from16 = Data[0] != 0;
  ++Data;
  --Size;

  if (from16) {
    // utf16_to_utf8 expects the number of code units.
    // In utf16, a code unit is 2 bytes.
    // Copy into an aligned buffer, since Data + 1 isn't suitably aligned for
    // uint16_t.
    size_t code_units = Size / 2;
    std::vector<uint16_t> src(code_units);
    memcpy(src.data(), Data, code_units * sizeof(uint16_t));
    static uint8_t dstBuffer[4 * 1024 * 1024];
    size_t dst_len = sizeof(dstBuffer);
    utf16_to_utf8(src.data(), code_units, dstBuffer, &dst_len);
    ZX_ASSERT(dst_len <= sizeof(dstBuffer));
  } else {
    static uint16_t dstBuffer[4 * 1024 * 1024];
    size_t dst_len = sizeof(dstBuffer) / 2;
    utf8_to_utf16(Data, Size, dstBuffer, &dst_len);
    ZX_ASSERT(dst_len <= sizeof(dstBuffer) / 2);

    // The UTF16 output is always well-formed (ill-formed input is replaced with
    // U+FFFD), so it must survive a round trip through UTF8 unchanged.  The
    // output is in host endianness, so force that rather than letting a leading
    // U+FFFE be detected as a byte-swapped BOM.
    constexpr uint32_t kHostEndianFlag = std::endian::native == std::endian::big
                                             ? UTF_CONVERT_FLAG_FORCE_BIG_ENDIAN
                                             : UTF_CONVERT_FLAG_FORCE_LITTLE_ENDIAN;
    static uint8_t utf8Buffer[3 * sizeof(dstBuffer) / 2];
    size_t utf8_len = sizeof(utf8Buffer);
    ZX_ASSERT(utf16_to_utf8(dstBuffer, dst_len, utf8Buffer, &utf8_len, kHostEndianFlag) == ZX_OK);
    ZX_ASSERT(utf8_len <= sizeof(utf8Buffer));

    static uint16_t roundTripBuffer[std::size(dstBuffer)];
    size_t round_trip_len = std::size(roundTripBuffer);
    utf8_to_utf16(utf8Buffer, utf8_len, roundTripBuffer, &round_trip_len);
    ZX_ASSERT(round_trip_len == dst_len);
    ZX_ASSERT(memcmp(dstBuffer, roundTripBuffer, dst_len * sizeof(uint16_t)) == 0);
  }

  return 0;
}
