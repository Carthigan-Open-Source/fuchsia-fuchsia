// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_STORAGE_LIB_RAMDEVICE_CLIENT_CPP_INCLUDE_RAMDEVICE_CLIENT_RAMNAND_H_
#define SRC_STORAGE_LIB_RAMDEVICE_CLIENT_CPP_INCLUDE_RAMDEVICE_CLIENT_RAMNAND_H_

#include <fidl/fuchsia.hardware.nand/cpp/wire.h>
#include <fidl/fuchsia.io/cpp/wire.h>
#include <lib/zx/result.h>
#include <zircon/compiler.h>

#include <string>

namespace ramdevice_client {

// A client library for creating, configuring and manipulating ram-nand devices.
class RamNand {
 public:
  // Creates a ram-nand device using fuchsia.hardware.nand.RamNandCtlService in `/svc`.
  static zx::result<RamNand> Create(fuchsia_hardware_nand::wire::RamNandInfo config);

  // Creates a ram-nand device using fuchsia.hardware.nand.RamNandCtlService in `svc_root`.
  static zx::result<RamNand> Create(fidl::UnownedClientEnd<fuchsia_io::Directory> svc_root,
                                    fuchsia_hardware_nand::wire::RamNandInfo config);

  // Not copyable.
  RamNand(const RamNand&) = delete;
  RamNand& operator=(const RamNand&) = delete;

  // Movable.
  RamNand(RamNand&&) noexcept = default;
  RamNand& operator=(RamNand&& other) noexcept;

  ~RamNand();

  // Unlinks the ram-nand device and releases resources. No-op if already reset or moved-from.
  void Reset();

  // Returns the name of the created ram-nand device (e.g. "ram-nand-0").
  const std::string& name() const { return name_; }

 private:
  RamNand(fidl::ClientEnd<fuchsia_hardware_nand::RamNand> ram_nand, std::string name);

  fidl::ClientEnd<fuchsia_hardware_nand::RamNand> ram_nand_;
  std::string name_;
};

}  // namespace ramdevice_client

#endif  // SRC_STORAGE_LIB_RAMDEVICE_CLIENT_CPP_INCLUDE_RAMDEVICE_CLIENT_RAMNAND_H_
