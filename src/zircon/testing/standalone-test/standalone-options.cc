// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/standalone-test/standalone.h>
#include <lib/zbitl/view.h>
#include <lib/zbitl/vmo.h>
#include <zircon/assert.h>
#include <zircon/syscalls.h>

#include <optional>
#include <string>
#include <string_view>

#include "boot_options_ffi.h"

namespace standalone {
namespace {

BootOptions ParseBootOptions() {
  zx::unowned_vmo boot_options_vmo = GetVmo("boot-options.txt");
  ZX_ASSERT(boot_options_vmo->is_valid());
  uint64_t boot_options_size;
  zx_status_t status = boot_options_vmo->get_prop_content_size(&boot_options_size);
  ZX_ASSERT(status == ZX_OK);
  std::string boot_options_str(boot_options_size, '\0');
  status = boot_options_vmo->read(boot_options_str.data(), 0, boot_options_str.size());
  ZX_ASSERT(status == ZX_OK);

  StandaloneBootOptionsFfi ffi = {};
  ZX_ASSERT(
      rust_standalone_parse_boot_options(boot_options_str.data(), boot_options_str.size(), &ffi));

  BootOptions parsed = {
      .always_use_next_vdso = ffi.always_use_next_vdso,
      .lockup_detector_heartbeat_period_ms = ffi.lockup_detector_heartbeat_period_ms,
      .lockup_detector_fair_starvation_threshold_ms =
          ffi.lockup_detector_fair_starvation_threshold_ms,
      .lockup_detector_fair_starvation_exception = ffi.lockup_detector_fair_starvation_exception,
      .lockup_detector_fair_starvation_relief_ms = ffi.lockup_detector_fair_starvation_relief_ms,
      .lockup_detector_fair_starvation_relief_percent =
          ffi.lockup_detector_fair_starvation_relief_percent,
      .lockup_detector_fair_starvation_relief_window_ms =
          ffi.lockup_detector_fair_starvation_relief_window_ms,
  };
  if (ffi.has_test_ram_reserve) {
    parsed.test_ram_reserve = RamReservation{
        .paddr = ffi.has_test_ram_reserve_paddr ? std::optional{ffi.test_ram_reserve_paddr}
                                                : std::nullopt,
        .size = ffi.test_ram_reserve_size,
    };
  }
  return parsed;
}

}  // namespace

void GetOptions(std::initializer_list<std::reference_wrapper<Option>> opts) {
  zbitl::View zbi(GetVmo(std::string("zbi")));
  for (auto [header, payload] : zbi) {
    if (header->type == ZBI_TYPE_CMDLINE) {
      std::string str(header->length, '\0');
      zx_status_t status = zbi.storage()->read(str.data(), payload, str.size());
      ZX_ASSERT(status == ZX_OK);

      constexpr std::string_view kWhitespace(" \n\r\t\0", 5);
      std::string_view rest = str;
      while (!rest.empty()) {
        size_t start = rest.find_first_not_of(kWhitespace);
        if (start == std::string_view::npos) {
          break;
        }
        rest.remove_prefix(start);
        size_t end = rest.find_first_of(kWhitespace);
        std::string_view word = rest.substr(0, end);
        for (Option& opt : opts) {
          if (word.starts_with(opt.prefix)) {
            opt.option = word;
          }
        }
        rest.remove_prefix(word.size());
      }
    }
  }
  zbi.ignore_error();
}

const BootOptions& GetBootOptions() {
  // Collect the options on the first call and just return the reference later.
  static const BootOptions boot_options = ParseBootOptions();
  return boot_options;
}

}  // namespace standalone
