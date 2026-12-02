// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/ddk/binding_driver.h>
#include <lib/ddk/debug.h>
#include <lib/ddk/device.h>
#include <lib/ddk/driver.h>

#include <iterator>

#include <bind/fuchsia/cpp/bind.h>

namespace {

zx_status_t v1_bind(void* ctx, zx_device_t* dev) {
  zxlogf(INFO, "v1_bind");

  struct GenericProtocol {
    const void* ops;
    void* ctx;
  };
  GenericProtocol proto;
  zx_status_t status = device_get_protocol(dev, 0, &proto);
  if (status != ZX_OK) {
    return status;
  }

  zx_device_str_prop_t str_props[] = {
      zx_device_str_prop_t{
          .key = bind_fuchsia::COMPATIBLE,
          .property_value = str_prop_str_val("fuchsia,interop-leaf"),
      },
  };
  device_add_args_t args{
      .name = "leaf",
      .str_props = str_props,
      .str_prop_count = std::size(str_props),
  };
  zx_device_t* out = nullptr;
  return device_add(dev, &args, &out);
}

constexpr zx_driver_ops_t driver_ops = [] {
  zx_driver_ops_t ops = {};
  ops.version = DRIVER_OPS_VERSION;
  ops.bind = v1_bind;
  return ops;
}();

}  // namespace

ZIRCON_DRIVER(v1, driver_ops, "zircon", "0.1");
