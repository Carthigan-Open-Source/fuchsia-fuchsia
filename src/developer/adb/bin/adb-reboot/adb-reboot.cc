// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "adb-reboot.h"

#include <fidl/fuchsia.hardware.adb/cpp/wire.h>
#include <fidl/fuchsia.hardware.power.statecontrol/cpp/wire.h>
#include <fidl/fuchsia.storage.block/cpp/wire.h>
#include <lib/android_bootloader_message/cpp/android_bootloader_message.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async/cpp/task.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/time.h>
#include <stdio.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <bit>
#include <cstdint>
#include <cstring>
#include <optional>
#include <string>
#include <vector>

#include <fbl/algorithm.h>

#include "src/storage/lib/block_client/cpp/reader_writer.h"
#include "src/storage/lib/block_client/cpp/remote_block_device.h"

namespace adb_reboot {
namespace {

constexpr zx::duration kMiscProbeTimeout = zx::sec(1);

// Probe GetInfo() with a bounded deadline because fshost's StagedPublisher keeps /misc open and
// queues pipelined requests indefinitely when misc is configured in fshost but absent from the
// on-disk GPT.
zx::result<uint32_t> ProbeMiscBlockSize(const std::string& path) {
  zx::result probe_end = component::Connect<fuchsia_storage_block::Block>(path);
  if (probe_end.is_error()) {
    FX_LOGS(ERROR) << "Failed to connect to block volume: " << probe_end.status_string();
    return probe_end.take_error();
  }

  std::optional<zx::result<uint32_t>> block_size_result;
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  fidl::WireClient<fuchsia_storage_block::Block> probe_client(std::move(*probe_end),
                                                              loop.dispatcher());
  probe_client->GetInfo().Then(
      [&loop,
       &block_size_result](fidl::WireUnownedResult<fuchsia_storage_block::Block::GetInfo>& result) {
        if (!result.ok()) {
          block_size_result = zx::error(result.status());
        } else if (result->is_error()) {
          block_size_result = zx::error(result->error_value());
        } else {
          block_size_result = zx::ok(result->value()->info.block_size);
        }
        loop.Quit();
      });
  const zx_status_t run_status = loop.Run(zx::deadline_after(kMiscProbeTimeout));
  probe_client = {};
  loop.Shutdown();

  if (!block_size_result.has_value()) {
    const zx_status_t status = run_status == ZX_OK ? ZX_ERR_TIMED_OUT : run_status;
    FX_LOGS(ERROR) << "Timed out probing /misc block device: " << zx_status_get_string(status);
    return zx::error(status);
  }
  if (block_size_result->is_error()) {
    FX_LOGS(ERROR) << "Failed to get block info: " << block_size_result->status_string();
    return block_size_result->take_error();
  }
  return *block_size_result;
}

}  // namespace

zx_status_t WriteBootloaderMessage(std::string arg) {
  std::optional message = android_bootloader_message::RecoveryMessage("--" + arg);
  if (!message) {
    FX_LOGS(ERROR) << "Recovery option is too long: " << arg;
    return ZX_ERR_INVALID_ARGS;
  }

  std::string path =
      std::string("/misc/") + fidl::DiscoverableProtocolName<fuchsia_storage_block::Block>;
  zx::result block_size = ProbeMiscBlockSize(path);
  if (block_size.is_error()) {
    return block_size.status_value();
  }
  if (!std::has_single_bit(*block_size)) {
    FX_LOGS(ERROR) << "Invalid block size: " << *block_size;
    return ZX_ERR_INVALID_ARGS;
  }

  zx::result<fidl::ClientEnd<fuchsia_storage_block::Block>> client_end =
      component::Connect<fuchsia_storage_block::Block>(path);
  if (client_end.is_error()) {
    FX_LOGS(ERROR) << "Failed to connect to block volume: " << client_end.status_string();
    return client_end.status_value();
  }

  zx::result device_result = block_client::RemoteBlockDevice::Create(std::move(client_end.value()));
  if (device_result.is_error()) {
    FX_LOGS(ERROR) << "Failed to create remote block device: " << device_result.status_string();
    return device_result.status_value();
  }
  std::unique_ptr<block_client::RemoteBlockDevice> device = std::move(device_result.value());
  block_client::ReaderWriter reader_writer(*device);
  const size_t write_size = fbl::round_up(sizeof(*message), static_cast<size_t>(*block_size));
  if (write_size == sizeof(*message)) {
    if (zx_status_t status = reader_writer.Write(0, sizeof(*message), &*message); status != ZX_OK) {
      FX_LOGS(ERROR) << "Failed to write misc block: " << zx_status_get_string(status);
      return status;
    }
  } else {
    std::vector<uint8_t> buf(write_size);
    if (zx_status_t status = reader_writer.Read(0, buf.size(), buf.data()); status != ZX_OK) {
      FX_LOGS(ERROR) << "Failed to read misc block: " << zx_status_get_string(status);
      return status;
    }
    std::memcpy(buf.data(), &*message, sizeof(*message));
    if (zx_status_t status = reader_writer.Write(0, buf.size(), buf.data()); status != ZX_OK) {
      FX_LOGS(ERROR) << "Failed to write misc block: " << zx_status_get_string(status);
      return status;
    }
  }

  BlockFifoRequest flush_request = {
      .command = {.opcode = BLOCK_OPCODE_FLUSH, .flags = 0},
      .vmoid = BLOCK_VMOID_INVALID,
  };
  if (zx_status_t status = device->FifoTransaction(&flush_request, 1); status != ZX_OK) {
    FX_LOGS(ERROR) << "Failed to flush misc block device: " << zx_status_get_string(status);
    return status;
  }
  return ZX_OK;
}

void AdbReboot::ConnectToService(ConnectToServiceRequestView request,
                                 ConnectToServiceCompleter::Sync& completer) {
  auto status = Reboot({std::string(request->args.get())});
  if (status != ZX_OK) {
    completer.ReplyError(status);
    return;
  }
  completer.ReplySuccess();
}

zx_status_t AdbReboot::Reboot(std::optional<std::string> args) {
  zx_status_t status = ZX_OK;

  FX_LOGS(INFO) << "adb reboot " << args.value_or("");
  if (args->empty() || args.value().empty()) {
    status = ScheduleReboot(fuchsia_hardware_power_statecontrol::ShutdownAction::kReboot);
  } else if (args.value() == "bootloader") {
    status =
        ScheduleReboot(fuchsia_hardware_power_statecontrol::ShutdownAction::kRebootToBootloader);
  } else if (args.value() == "recovery") {
    status = ScheduleReboot(fuchsia_hardware_power_statecontrol::ShutdownAction::kRebootToRecovery);
  } else if (args.value() == "fastboot" || args.value() == "sideload" ||
             args.value() == "sideload-auto-reboot") {
    // Reference implementation in system/core/init/reboot.cpp
    status = WriteBootloaderMessage(args.value() == "sideload-auto-reboot" ? "sideload_auto_reboot"
                                                                           : args.value());
    if (status != ZX_OK) {
      FX_LOGS(ERROR) << "Failed to write bootloader message: " << zx_status_get_string(status);
      return status;
    }
    status = ScheduleReboot(fuchsia_hardware_power_statecontrol::ShutdownAction::kRebootToRecovery);
  } else {
    FX_LOGS(ERROR) << "Error: Invalid args for adb reboot: " << args.value();
    status = ZX_ERR_INVALID_ARGS;
  }

  return status;
}

zx_status_t AdbReboot::ScheduleReboot(
    const fuchsia_hardware_power_statecontrol::ShutdownAction action) {
  auto client_end = component::ConnectAt<fuchsia_hardware_power_statecontrol::Admin>(svc_);
  if (client_end.is_error()) {
    FX_LOGS(ERROR) << "Could not connect to hardware power state control: "
                   << client_end.status_string();
    return client_end.status_value();
  }

  fidl::WireSyncClient<fuchsia_hardware_power_statecontrol::Admin> reboot_client(
      std::move(*client_end));

  // Post task on dispatcher so that reboot occurs after replying to adb command.
  return async::PostTask(dispatcher_, [action, client = std::move(reboot_client)]() mutable {
    fuchsia_hardware_power_statecontrol::ShutdownReason reasons[1] = {
        fuchsia_hardware_power_statecontrol::ShutdownReason::kDeveloperRequest};
    auto reasons_view =
        fidl::VectorView<fuchsia_hardware_power_statecontrol::ShutdownReason>::FromExternal(
            reasons);

    fidl::Arena arena;
    auto builder = fuchsia_hardware_power_statecontrol::wire::ShutdownOptions::Builder(arena)
                       .action(action)
                       .reasons(reasons_view);

    auto response = client->Shutdown(builder.Build());
    if (response.status() != ZX_OK) {
      // Note: This warning might be triggered in tests when the realm builder shuts down power
      // statecontrol instance before the adb-reboot instance, which is fine.
      FX_LOGS(WARNING) << "Reboot: " << response.status_string();
    } else if (response->is_error()) {
      FX_LOGS(WARNING) << "Reboot: " << response->error_value();
    }
  });
}

}  // namespace adb_reboot
