// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fuchsia/hardware/nand/cpp/banjo-mock.h>
#include <fuchsia/hardware/nand/cpp/banjo.h>

#include <test/banjo/child/cpp/banjo-mock.h>
#include <test/banjo/child/cpp/banjo.h>
#include <zxtest/zxtest.h>

#include "build/bazel/rules/fidl/tests/banjo/banjo_c_test.h"

inline bool operator==(const item_t& lhs, const item_t& rhs) {
  return lhs.id == rhs.id && lhs.mode == rhs.mode;
}

inline bool operator==(const config_t& lhs, const config_t& rhs) {
  return lhs.item == rhs.item && lhs.timeout == rhs.timeout;
}

inline bool operator==(const nand_operation_t& lhs, const nand_operation_t& rhs) {
  return lhs.command == rhs.command;
}

namespace {

class FakeMiscDevice : public ddk::MiscProtocol<FakeMiscDevice> {
 public:
  misc_protocol_t proto() { return {&misc_protocol_ops_, this}; }

  zx_status_t MiscConfigure(const config_t* cfg, uint32_t* out_applied_id) {
    if (cfg->item.mode != MODE_SAFE) {
      return ZX_ERR_NOT_SUPPORTED;
    }
    *out_applied_id = cfg->item.id + 10;
    return ZX_OK;
  }

  uint32_t MiscGetVersion() { return 7; }
};

TEST(BanjoBindingsTest, CBindingsRoundtrip) {
  uint32_t applied_id = 0;
  uint32_t version = 0;
  ASSERT_OK(run_banjo_c_roundtrip(100, &applied_id, &version));
  EXPECT_EQ(applied_id, 100u + MAX_ITEMS + NAND_OP_READ);
  EXPECT_EQ(version, 42u);
}

TEST(BanjoBindingsTest, CppProtocolAndClient) {
  FakeMiscDevice device;
  const misc_protocol_t proto = device.proto();
  ddk::MiscProtocolClient client(&proto);
  ASSERT_TRUE(client.is_valid());

  const config_t cfg = {
      .item = {.id = 5, .mode = MODE_SAFE},
      .timeout = 250,
  };
  uint32_t applied_id = 0;
  ASSERT_OK(client.Configure(&cfg, &applied_id));
  EXPECT_EQ(applied_id, 15u);
  EXPECT_EQ(client.GetVersion(), 7u);
}

TEST(BanjoBindingsTest, CppMockProtocol) {
  ddk::MockMisc mock_misc;
  const config_t expected_cfg = {
      .item = {.id = 9, .mode = MODE_FAST},
      .timeout = 500,
  };
  mock_misc.ExpectConfigure(ZX_OK, expected_cfg, 99u).ExpectGetVersion(123u);

  ddk::MiscProtocolClient client(mock_misc.GetProto());
  uint32_t applied_id = 0;
  ASSERT_OK(client.Configure(&expected_cfg, &applied_id));
  EXPECT_EQ(applied_id, 99u);
  EXPECT_EQ(client.GetVersion(), 123u);
  ASSERT_NO_FATAL_FAILURE(mock_misc.VerifyAndClear());

  // Also instantiate an in-tree Banjo C++ mock to verify real-world bindings.
  ddk::MockNand mock_nand;
  ASSERT_NOT_NULL(mock_nand.GetProto());
}

}  // namespace
