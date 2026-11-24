// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_NAND_DRIVERS_RAM_NAND_RAM_NAND_CTL_H_
#define SRC_DEVICES_NAND_DRIVERS_RAM_NAND_RAM_NAND_CTL_H_

#include <fidl/fuchsia.hardware.nand/cpp/fidl.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <zircon/types.h>

#include <unordered_map>

#include "ram-nand.h"

namespace ram_nand {

class RamNandCtl : public fdf::DriverBase2,
                   public fidl::WireServer<fuchsia_hardware_nand::RamNandCtl> {
 public:
  static constexpr std::string_view kDriverName = "ram_nand";
  static constexpr std::string_view kChildNodeName = "nand-ctl";

  explicit RamNandCtl() : fdf::DriverBase2(kDriverName) {}

  // fdf::DriverBase2 implementation.
  zx::result<> Start(fdf::DriverContext context) override;

  // fidl::WireServer<fuchsia_hardware_nand::RamNandCtl> implementation.
  void Create(CreateRequestView request, CreateCompleter::Sync& completer) override;

 protected:
  const std::shared_ptr<fdf::Namespace>& incoming() const { return incoming_; }

 private:
  std::shared_ptr<fdf::Namespace> incoming_;
  std::optional<std::string> node_name_;

  NandDevice::Id next_device_id_ = 0;
  std::unordered_map<NandDevice::Id, std::unique_ptr<NandDevice>> devices_;

  fdf::OwnedChildNode child_;
  fidl::ServerBindingGroup<fuchsia_hardware_nand::RamNandCtl> bindings_;
};

}  // namespace ram_nand

#endif  // SRC_DEVICES_NAND_DRIVERS_RAM_NAND_RAM_NAND_CTL_H_
