// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/bin/vulkan_loader/magma_device.h"

#include <lib/component/incoming/cpp/service.h>
#include <lib/fdio/directory.h>
#include <lib/fit/thread_checker.h>
#include <lib/syslog/cpp/macros.h>

#include "src/graphics/bin/vulkan_loader/app.h"
#include "src/storage/lib/vfs/cpp/service.h"

// static
zx::result<std::unique_ptr<MagmaDevice>> MagmaDevice::Create(
    LoaderApp* app, const fidl::ClientEnd<fuchsia_io::Directory>& dir, const std::string& name,
    inspect::Node* parent, fbl::RefPtr<fs::PseudoDir> magma_dir, std::string service_path,
    std::string instance_name, bool is_trusted) {
  std::unique_ptr<MagmaDevice> device(new MagmaDevice(
      app, std::move(magma_dir), std::move(service_path), std::move(instance_name), is_trusted));
  if (zx::result status = device->Initialize(dir, name, parent); status.is_error()) {
    return status.take_error();
  }
  return zx::ok(std::move(device));
}

MagmaDevice::~MagmaDevice() {
  FIT_DCHECK_IS_THREAD_VALID(main_thread_);
  if (added_to_magma_dir_) {
    magma_dir_->RemoveEntry(instance_name_);
  }
}

zx::result<> MagmaDevice::Initialize(const fidl::ClientEnd<fuchsia_io::Directory>& dir,
                                     const std::string& name, inspect::Node* parent) {
  FIT_DCHECK_IS_THREAD_VALID(main_thread_);
  node() = parent->CreateChild((is_trusted_ ? "trusted-magma-" : "magma-") + name);
  icd_list_.Initialize(&node());
  auto pending_action_token = app()->GetPendingActionToken();

  zx::result client_end = component::ConnectAt<fuchsia_gpu_magma::IcdLoaderDevice>(dir, name);
  if (client_end.is_error()) {
    FX_LOGS(ERROR) << "Failed to connect to ICD loader device: " << client_end.status_string();
    return client_end.take_error();
  }

  device_ = fidl::WireClient(std::move(*client_end), app()->dispatcher(), this);

  device_->GetIcdList().Then(
      [this, pending_action_token = std::move(pending_action_token)](
          fidl::WireUnownedResult<fuchsia_gpu_magma::IcdLoaderDevice::GetIcdList>& result) mutable {
        FIT_DCHECK_IS_THREAD_VALID(main_thread_);
        auto token = std::move(pending_action_token);
        if (!result.ok()) {
          FX_LOGS(ERROR) << "GetIcdList transport error: " << result.error();
          return;  // Device will be removed by `on_fidl_error`.
        }
        bool supports_vulkan = false;
        uint32_t i = 0;
        for (auto& icd : result->icd_list) {
          if (!icd.has_component_url()) {
            FX_LOGS(ERROR) << "ICD missing component URL";
            continue;
          }
          if (!icd.has_flags()) {
            FX_LOGS(ERROR) << "ICD missing flags";
            continue;
          }
          std::string component_url(icd.component_url().get());
          auto data = node().CreateChild(std::to_string(i++));
          data.RecordString("component_url", component_url);
          data.RecordUint("flags", static_cast<uint32_t>(icd.flags()));
          if (icd.flags() & fuchsia_gpu_magma::wire::IcdFlags::kSupportsVulkan) {
            supports_vulkan = true;
            zx::result icd_component = app()->CreateIcdComponent(component_url);
            if (icd_component.is_error()) {
              FX_LOGS(ERROR) << "Failed to create ICD component: " << icd_component.status_string();
              continue;
            }
            icd_list_.Add(std::move(*icd_component));
          }

          icds().push_back(std::move(data));
        }
        if (magma_dir_) {
          if (!supports_vulkan) {
            FX_LOGS(INFO) << "Excluding non-Vulkan " << (is_trusted_ ? "trusted " : "")
                          << "magma device " << instance_name_;
            app()->RemoveDevice(this);
            return;
          }
          auto instance_dir = fbl::MakeRefCounted<fs::PseudoDir>();
          std::string device_path = service_path_ + "/" + instance_name_ + "/device";
          zx_status_t add_device_status = instance_dir->AddEntry(
              "device", fbl::MakeRefCounted<fs::Service>(
                            [device_path = std::move(device_path)](zx::channel channel) {
                              return fdio_service_connect(device_path.c_str(), channel.release());
                            }));
          if (add_device_status != ZX_OK) {
            FX_PLOGS(ERROR, add_device_status)
                << "Failed to add device entry for magma device " << instance_name_;
            app()->RemoveDevice(this);
            return;
          }
          zx_status_t add_status = magma_dir_->AddEntry(instance_name_, std::move(instance_dir));
          if (add_status != ZX_OK) {
            FX_PLOGS(ERROR, add_status)
                << "Failed to add magma device " << instance_name_ << " to device fs";
            app()->RemoveDevice(this);
            return;
          }
          added_to_magma_dir_ = true;
        }
      });

  return zx::ok();
}

void MagmaDevice::on_fidl_error(fidl::UnbindInfo unbind_info) { app()->RemoveDevice(this); }
