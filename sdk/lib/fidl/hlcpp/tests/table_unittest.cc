// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/test/misc/cpp/fidl.h>
#include <lib/fidl/cpp/comparison.h>
#include <lib/fidl/cpp/decoder.h>
#include <zircon/fidl.h>

#ifdef __Fuchsia__
#include <fidl/test/handles/cpp/fidl.h>
#include <lib/zx/channel.h>
#include <lib/zx/event.h>
#include <lib/zx/handle.h>
#include <zircon/errors.h>
#include <zircon/rights.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/object.h>
#include <zircon/types.h>
#endif  // __Fuchsia__

#include <zxtest/zxtest.h>

namespace fidl {
namespace {

TEST(Table, IsEmpty) {
  test::misc::SimpleTable input;
  EXPECT_TRUE(input.IsEmpty());
  input.set_x(42);
  EXPECT_FALSE(input.IsEmpty());
}

TEST(Table, ChainSimpleSetters) {
  // Chain setters of simple types.
  test::misc::SimpleTable simple;
  simple.set_x(10);
  simple.set_y(20);
  EXPECT_EQ(10, simple.x());
  EXPECT_EQ(20, simple.y());

  // Chaining the setters gives you the same result:
  EXPECT_TRUE(fidl::Equals(simple, test::misc::SimpleTable().set_x(10).set_y(20)));
}

TEST(Table, ChainComplexSetters) {
  test::misc::SimpleTable simple;
  simple.set_x(10);

  test::misc::SampleUnion u1, u2;
  u1.set_i(32);
  u1.Clone(&u2);

  test::misc::ComplexTable table;
  table.set_simple(std::move(simple));
  table.set_u(std::move(u1));
  table.set_strings({"a", "b"});

  EXPECT_TRUE(fidl::Equals(table, test::misc::ComplexTable()
                                      .set_simple(std::move(test::misc::SimpleTable().set_x(10)))
                                      .set_u(std::move(u2))
                                      .set_strings({"a", "b"})));
}

#ifndef __Fuchsia__
TEST(Table, SkipUnknownHandlesInEnvelopeIsNoOpOnHost) {
  Decoder decoder(HLCPPIncomingBody{});
  fidl_envelope_t envelope = {};
  envelope.num_handles = 1;
  decoder.SkipUnknownHandlesInEnvelope(&envelope);
}
#endif  // !__Fuchsia__

#ifdef __Fuchsia__
TEST(Table, DecodeValueTableUnknownHandlesClosesDroppedHandles) {
  using test::handles::ValueTableThenResourceTable;

  zx::event h0, h1, h3, h4;
  zx::channel h2, h2_peer;
  ASSERT_OK(zx::event::create(0, &h0));
  ASSERT_OK(zx::event::create(0, &h1));
  ASSERT_OK(zx::channel::create(0, &h2, &h2_peer));
  ASSERT_OK(zx::event::create(0, &h3));
  ASSERT_OK(zx::event::create(0, &h4));

  zx_info_handle_basic_t h2_info = {};
  ASSERT_OK(h2.get_info(ZX_INFO_HANDLE_BASIC, &h2_info, sizeof(h2_info), nullptr, nullptr));

  const zx_handle_t raw0 = h0.release();
  const zx_handle_t raw1 = h1.release();
  const zx_handle_t raw2 = h2.release();
  const zx_handle_t raw3 = h3.release();
  const zx_handle_t raw4 = h4.release();

  zx_handle_info_t handle_infos[] = {
      {.handle = raw0, .type = ZX_OBJ_TYPE_EVENT, .rights = ZX_DEFAULT_EVENT_RIGHTS, .unused = 0},
      {.handle = raw1, .type = ZX_OBJ_TYPE_EVENT, .rights = ZX_DEFAULT_EVENT_RIGHTS, .unused = 0},
      {.handle = raw2,
       .type = ZX_OBJ_TYPE_CHANNEL,
       .rights = ZX_DEFAULT_CHANNEL_RIGHTS,
       .unused = 0},
      {.handle = raw3, .type = ZX_OBJ_TYPE_EVENT, .rights = ZX_DEFAULT_EVENT_RIGHTS, .unused = 0},
      {.handle = raw4, .type = ZX_OBJ_TYPE_EVENT, .rights = ZX_DEFAULT_EVENT_RIGHTS, .unused = 0},
  };

  // clang-format off
  alignas(FIDL_ALIGNMENT) uint8_t bytes[] = {
      // first (SimpleValueTable) header: max_ordinal=6, present.
      0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
      0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
      // second (SimpleResourceTable) header: max_ordinal=3, present.
      0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
      0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
      // first envelopes:
      // 1: x = 42 (out-of-line, 8 bytes, 0 handles)
      0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
      // 2: unknown out-of-line envelope carrying raw0
      0x08, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
      // 3-5: absent
      0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
      0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
      0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
      // 6: unknown inline envelope carrying raw1
      0xff, 0xff, 0xff, 0xff, 0x01, 0x00, 0x01, 0x00,
      // first out-of-line payloads: x=42, then raw0 placeholder + padding
      0x2a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
      0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00,
      // second envelopes:
      // 1: f = raw2 (inline, 1 handle)
      0xff, 0xff, 0xff, 0xff, 0x01, 0x00, 0x01, 0x00,
      // 2: unknown inline envelope carrying raw3
      0xff, 0xff, 0xff, 0xff, 0x01, 0x00, 0x01, 0x00,
      // 3: unknown out-of-line envelope carrying raw4
      0x08, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
      // second out-of-line payload: raw4 placeholder + padding
      0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00,
  };
  // clang-format on

  HLCPPIncomingBody body(BytePart::WrapFull(bytes), HandleInfoPart::WrapFull(handle_infos));
  const char* error_msg = nullptr;
  ASSERT_OK(body.Decode(internal::WireFormatMetadataForVersion(internal::WireFormatVersion::kV2),
                        ValueTableThenResourceTable::FidlType, &error_msg),
            "%s", error_msg);

  Decoder decoder(std::move(body));
  {
    ValueTableThenResourceTable decoded;
    ValueTableThenResourceTable::Decode(&decoder, &decoded, 0);

    ASSERT_TRUE(decoded.first.has_x());
    EXPECT_EQ(42, decoded.first.x());
    ASSERT_TRUE(decoded.second.has_f());
    EXPECT_EQ(raw2, decoded.second.f().get());

    zx_info_handle_basic_t decoded_info = {};
    ASSERT_OK(decoded.second.f().get_info(ZX_INFO_HANDLE_BASIC, &decoded_info, sizeof(decoded_info),
                                          nullptr, nullptr));
    EXPECT_EQ(h2_info.koid, decoded_info.koid);
    EXPECT_OK(zx_object_get_info(raw2, ZX_INFO_HANDLE_VALID, nullptr, 0, nullptr, nullptr));

    // All dropped unknown handles (from both the value table and the resource table) must be
    // closed immediately rather than leaked, leaving the known handle untouched.
    for (zx_handle_t dropped : {raw0, raw1, raw3, raw4}) {
      EXPECT_EQ(ZX_ERR_BAD_HANDLE,
                zx_object_get_info(dropped, ZX_INFO_HANDLE_VALID, nullptr, 0, nullptr, nullptr));
    }
  }
  EXPECT_EQ(ZX_ERR_BAD_HANDLE,
            zx_object_get_info(raw2, ZX_INFO_HANDLE_VALID, nullptr, 0, nullptr, nullptr));
}

TEST(Table, DecoderUnknownHandleBounds) {
  auto make_envelope = [](uint16_t num_handles) {
    fidl_envelope_t envelope = {};
    envelope.num_handles = num_handles;
    return envelope;
  };

  // Skipping zero handles on an empty handle buffer is allowed.
  {
    Decoder decoder(HLCPPIncomingBody{});
    fidl_envelope_t zero = make_envelope(0);
    decoder.SkipUnknownHandlesInEnvelope(&zero);
  }

  // Advancing exactly to capacity succeeds (with actual == 0, matching post-Decode state).
  {
    zx_handle_info_t handle_infos[2] = {};
    Decoder decoder(HLCPPIncomingBody(BytePart(), HandleInfoPart(handle_infos, 2, 0)));
    fidl_envelope_t one = make_envelope(1);
    fidl_envelope_t zero = make_envelope(0);
    decoder.SkipUnknownHandlesInEnvelope(&one);
    decoder.SkipUnknownHandlesInEnvelope(&one);
    decoder.SkipUnknownHandlesInEnvelope(&zero);
  }

  // Keep all ASSERT_DEATH lambdas allocation-free because zxtest exits the crashing thread
  // without unwinding stack frames.
  ASSERT_DEATH([&]() {
    Decoder decoder(HLCPPIncomingBody{});
    fidl_envelope_t one = make_envelope(1);
    decoder.SkipUnknownHandlesInEnvelope(&one);
  });

  ASSERT_DEATH([&]() {
    zx_handle_info_t handle_infos[2] = {};
    Decoder decoder(HLCPPIncomingBody(BytePart(), HandleInfoPart(handle_infos, 2, 0)));
    fidl_envelope_t one = make_envelope(1);
    fidl_envelope_t two = make_envelope(2);
    decoder.SkipUnknownHandlesInEnvelope(&one);
    decoder.SkipUnknownHandlesInEnvelope(&two);
  });

  ASSERT_DEATH([]() {
    Decoder decoder(HLCPPIncomingBody{});
    decoder.ClaimUnknownHandle();
  });

  ASSERT_DEATH([&]() {
    zx_handle_info_t handle_infos[2] = {};
    Decoder decoder(HLCPPIncomingBody(BytePart(), HandleInfoPart(handle_infos, 2, 0)));
    fidl_envelope_t two = make_envelope(2);
    decoder.SkipUnknownHandlesInEnvelope(&two);
    decoder.ClaimUnknownHandle();
  });

  // Exercise the handle_index_ <= capacity() guard when handle_index_ already exceeds capacity().
  ASSERT_DEATH([&]() {
    alignas(FIDL_ALIGNMENT) zx_handle_t raw = 1;
    Decoder decoder(HLCPPIncomingBody(
        BytePart(reinterpret_cast<uint8_t*>(&raw), sizeof(raw), sizeof(raw)), HandleInfoPart()));
    zx::handle decoded;
    decoder.DecodeHandle(&decoded, 0);
    static_cast<void>(decoded.release());
    fidl_envelope_t zero = make_envelope(0);
    decoder.SkipUnknownHandlesInEnvelope(&zero);
  });
}
#endif  // __Fuchsia__

}  // namespace
}  // namespace fidl
