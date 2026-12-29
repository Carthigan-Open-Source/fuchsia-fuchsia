// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "usb-audio.h"

#include <string.h>

#include <memory>

#include <fbl/alloc_checker.h>

namespace audio {
namespace usb {

fbl::Array<uint8_t> FetchStringDescriptor(fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> usb,
                                          uint8_t desc_id, uint16_t lang_id,
                                          uint16_t* out_lang_id) {
  const fidl::WireResult res = fidl::WireCall(usb)->GetStringDescriptor(desc_id, lang_id);
  if (!res.ok() || res->is_error()) {
    if (out_lang_id) {
      *out_lang_id = lang_id;
    }
    return fbl::Array<uint8_t>();
  }

  if (out_lang_id) {
    *out_lang_id = res->value()->actual_lang_id;
  }

  const fidl::StringView& str = res->value()->descriptor;
  const size_t buflen = str.size();

  fbl::AllocChecker ac;
  std::unique_ptr<uint8_t[]> mem(new (&ac) uint8_t[buflen + 1]);
  if (!ac.check()) {
    return fbl::Array<uint8_t>();
  }

  if (buflen > 0) {
    ::memcpy(mem.get(), str.data(), buflen);
  }
  mem[buflen] = 0;

  return fbl::Array<uint8_t>(mem.release(), buflen);
}

}  // namespace usb
}  // namespace audio
