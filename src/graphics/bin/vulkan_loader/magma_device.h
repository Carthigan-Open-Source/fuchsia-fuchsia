// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_GRAPHICS_BIN_VULKAN_LOADER_MAGMA_DEVICE_H_
#define SRC_GRAPHICS_BIN_VULKAN_LOADER_MAGMA_DEVICE_H_

#include <fidl/fuchsia.gpu.magma/cpp/wire.h>
#include <lib/fit/thread_checker.h>
#include <lib/inspect/cpp/inspect.h>

#include <string>

#include "src/graphics/bin/vulkan_loader/gpu_device.h"
#include "src/graphics/bin/vulkan_loader/icd_list.h"
#include "src/lib/fxl/macros.h"
#include "src/storage/lib/vfs/cpp/pseudo_dir.h"

class LoaderApp;

// Represents a hardware GPU.
class MagmaDevice : public GpuDevice,
                    public fidl::WireAsyncEventHandler<fuchsia_gpu_magma::IcdLoaderDevice> {
 public:
  static zx::result<std::unique_ptr<MagmaDevice>> Create(
      LoaderApp* app, const fidl::ClientEnd<fuchsia_io::Directory>& dir, const std::string& name,
      inspect::Node* parent, fbl::RefPtr<fs::PseudoDir> magma_dir = nullptr,
      std::string service_path = "", std::string instance_name = "", bool is_trusted = false);

  ~MagmaDevice() override;

  IcdList& icd_list() override { return icd_list_; }

 private:
  void on_fidl_error(fidl::UnbindInfo unbind_info) override;

  MagmaDevice(LoaderApp* app, fbl::RefPtr<fs::PseudoDir> magma_dir, std::string service_path,
              std::string instance_name, bool is_trusted)
      : GpuDevice(app),
        magma_dir_(std::move(magma_dir)),
        service_path_(std::move(service_path)),
        instance_name_(std::move(instance_name)),
        is_trusted_(is_trusted) {}

  zx::result<> Initialize(const fidl::ClientEnd<fuchsia_io::Directory>& dir,
                          const std::string& name, inspect::Node* parent);

  FIT_DECLARE_THREAD_CHECKER(main_thread_)
  IcdList icd_list_;
  // Directory in the loader's device fs (svc/magma) where this device's service instance is
  // exposed if it advertises a Vulkan ICD. May be null in unit tests.
  fbl::RefPtr<fs::PseudoDir> magma_dir_;
  std::string service_path_;
  std::string instance_name_;
  bool is_trusted_ = false;
  bool added_to_magma_dir_ = false;
  fidl::WireClient<fuchsia_gpu_magma::IcdLoaderDevice> device_;

  FXL_DISALLOW_COPY_ASSIGN_AND_MOVE(MagmaDevice);
};

#endif  // SRC_GRAPHICS_BIN_VULKAN_LOADER_MAGMA_DEVICE_H_
