// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "build/bazel/rules/fidl/tests/banjo/banjo_c_test.h"

#include <fuchsia/hardware/nand/c/banjo.h>

#include <test/banjo/child/c/banjo.h>
#include <test/banjo/parent/c/banjo.h>

typedef struct c_misc_ctx {
  uint32_t base_offset;
  uint32_t version;
} c_misc_ctx_t;

static zx_status_t c_misc_configure(void* ctx, const config_t* cfg, uint32_t* out_applied_id) {
  const c_misc_ctx_t* state = (const c_misc_ctx_t*)ctx;
  if (cfg->item.mode != MODE_FAST || cfg->timeout <= 0) {
    return ZX_ERR_INVALID_ARGS;
  }
  *out_applied_id = cfg->item.id + state->base_offset;
  return ZX_OK;
}

static uint32_t c_misc_get_version(void* ctx) {
  const c_misc_ctx_t* state = (const c_misc_ctx_t*)ctx;
  return state->version;
}

static const misc_protocol_ops_t kCMiscOps = {
    .configure = c_misc_configure,
    .get_version = c_misc_get_version,
};

zx_status_t run_banjo_c_roundtrip(uint32_t input_id, uint32_t* out_applied_id,
                                  uint32_t* out_version) {
  // Also reference an in-tree Banjo C enum constant to verify header inclusion.
  const nand_op_t op = NAND_OP_READ;
  c_misc_ctx_t state = {
      .base_offset = MAX_ITEMS + op,
      .version = 42,
  };
  const misc_protocol_t proto = {
      .ops = &kCMiscOps,
      .ctx = &state,
  };
  const config_t cfg = {
      .item =
          {
              .id = input_id,
              .mode = MODE_FAST,
          },
      .timeout = 100,
  };
  *out_version = misc_get_version(&proto);
  return misc_configure(&proto, &cfg, out_applied_id);
}
