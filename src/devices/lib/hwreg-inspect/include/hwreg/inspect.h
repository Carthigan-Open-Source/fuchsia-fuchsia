// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_LIB_HWREG_INSPECT_INCLUDE_HWREG_INSPECT_H_
#define SRC_DEVICES_LIB_HWREG_INSPECT_INCLUDE_HWREG_INSPECT_H_

#include <lib/inspect/cpp/vmo/types.h>

#include <cstdint>
#include <string_view>
#include <utility>

#include <hwreg/bitfields.h>

namespace hwreg_inspect {

// Records an already-read hwreg register and its named bitfields as a child node
// named |name| under |parent|.
//
// Drivers call Record() in three places:
//  - At driver start, for static registers such as version or capability registers.
//  - Inside a lazy Inspect node callback, for live hardware state.
//  - On an error path, to capture register state before recovery resets the device.
//
// Each call appends a new child whose lifetime is tied to |parent|. On error
// paths, pass a per-event parent such as an inspect::BoundedListNode entry so
// repeated recovery does not accumulate duplicate sibling nodes.
//
// Record() does not read hardware; the driver reads the register first and passes
// the value in, keeping power, clock, and locking checks in the driver. Because it
// operates on the register value, it works with hwreg::RegisterBase as well as
// derived bus bases such as hwreg::I2cRegisterBase and hwreg::SpmiRegisterBase.
//
// The register class must pass hwreg::EnablePrinter as the third template argument
// of hwreg::RegisterBase (enforced by RegType::ForEachField).
//
// Inspect layout written under |parent|/|name|:
//  - "raw" (Uint): the full register value (reg.reg_value()).
//  - Named 1-bit fields (bit_high_incl == bit_low): Bool property.
//  - Named wider fields (bit_high_incl > bit_low): Uint property.
//  - The value of a field is its bits shifted down to bit 0. That holds for a field
//    declared with DEF_UNSHIFTED_FIELD too, whose accessor returns the bits in place.
//  - Reserved-zero fields (DEF_RSVDZ_BIT, DEF_RSVDZ_FIELD) are skipped.
//  - Undefined bits are not given separate properties; they remain in "raw".
//  - A field named "raw" is skipped so the node keeps a single "raw" Uint property.
//
// Recording a single register:
//   hwreg_inspect::Record(root, "GCTL", GCTL::Get().ReadFrom(mmio));
//
// Recording an indexed register (one child node per index):
//   root.RecordChild("ChannelReg", [&](inspect::Node& node) {
//     for (uint32_t i = 0; i < kChannelCount; ++i) {
//       hwreg_inspect::Record(node, std::to_string(i), ChannelReg::Get(i).ReadFrom(mmio));
//     }
//   });
template <typename RegType>
void Record(inspect::Node& parent, std::string_view name, const RegType& reg) {
  parent.AtomicUpdate([&](inspect::Node& node) {
    inspect::Node child = node.CreateChild(name);
    if (!child) {
      return;
    }
    child.RecordUint("raw", static_cast<uint64_t>(reg.reg_value()));
    reg.ForEachField(
        [&child](const char* field_name, auto value, uint32_t bit_high_incl, uint32_t bit_low) {
          if (field_name == nullptr) {
            return;
          }
          std::string_view field_view(field_name);
          if (field_view == "raw") {
            return;
          }
          if (bit_high_incl == bit_low) {
            child.RecordBool(field_view, value != 0);
          } else {
            child.RecordUint(field_view, static_cast<uint64_t>(value));
          }
        });
    node.Record(std::move(child));
  });
}

}  // namespace hwreg_inspect

#endif  // SRC_DEVICES_LIB_HWREG_INSPECT_INCLUDE_HWREG_INSPECT_H_
