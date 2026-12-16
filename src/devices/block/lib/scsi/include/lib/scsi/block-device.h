// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_BLOCK_LIB_SCSI_INCLUDE_LIB_SCSI_BLOCK_DEVICE_H_
#define SRC_DEVICES_BLOCK_LIB_SCSI_INCLUDE_LIB_SCSI_BLOCK_DEVICE_H_

#include <fidl/fuchsia.driver.token/cpp/fidl.h>
#include <fidl/fuchsia.hardware.block.volume/cpp/wire.h>
#include <lib/driver/compat/cpp/compat.h>
#include <lib/driver/component/cpp/driver_base.h>
#include <lib/fdf/dispatcher.h>
#include <lib/fit/function.h>
#include <lib/scsi/controller.h>
#include <lib/sync/cpp/completion.h>
#include <stdint.h>

#include <mutex>
#include <optional>
#include <utility>
#include <vector>

#include <fbl/string_printf.h>

#include "src/storage/lib/block_server/block_server.h"

namespace scsi {

struct DeviceOptions {
  static DeviceOptions Default() {
    return DeviceOptions(/*check_unmap_support=*/false, /*use_mode_sense_6*/ true,
                         /*use_read_write_12*/ false);
  }

  explicit DeviceOptions(bool check_unmap_support, bool use_mode_sense_6, bool use_read_write_12)
      : check_unmap_support(check_unmap_support),
        use_mode_sense_6(use_mode_sense_6),
        use_read_write_12(use_read_write_12) {}
  DeviceOptions() = delete;

  bool check_unmap_support;
  bool use_mode_sense_6;
  bool use_read_write_12;
};

// |BlockDevice| represents a single SCSI direct access block device.
// |BlockDevice| bridges between the Zircon block protocol and SCSI commands/responses.
//
// Threading and lifetime:
// - `Bind()` and `~BlockDevice()` must run on the same synchronized driver dispatcher, which owns
//   `RemoveDevice()`, `driver_outgoing()`, and all FIDL `ServerBindingGroup` members.
// - Every request passed to `OnRequests()` must eventually be completed via
//   `ScsiRequest::Complete()`, and every `Complete()` call must happen-before `~BlockDevice()`.
class BlockDevice : public block_server::DriverInterface,
                    public fidl::Server<fuchsia_driver_token::NodeToken>,
                    public fidl::WireServer<fuchsia_hardware_inlineencryption::Device> {
 public:
  // Public so that we can use make_unique.
  // Clients should use BlockDevice::Bind().
  BlockDevice(Controller* controller, uint8_t target, uint16_t lun, DeviceOptions device_options)
      : controller_(controller), target_(target), lun_(lun), device_options_(device_options) {}

  // Create a BlockDevice at a specific target/lun.
  // |controller| is a pointer to the scsi::Controller this BlockDevice is attached to.
  // |controller| must outlast BlockDevice.
  // This BlockDevice does not take ownership of or any references on |controller|.
  // A |max_transfer_bytes| value of fuchsia_storage_block::wire::kMaxTransferUnbounded implies
  // there is no limit on the transfer size.
  // Returns a BlockDevice* to allow for removal of removable media disks.
  // If `Bind()` fails, the temporary `BlockDevice` is destroyed cleanly without requiring
  // `ShutdownAsync()`. Note that a controller whose `Start()` fails after binding earlier logical
  // units must still call `ShutdownAsync()` on each bound `BlockDevice` before destroying them;
  // TODO(https://fxbug.dev/515114942): handle partial-bind cleanup across multiple LUNs in
  // `Controller::ScanAndBindLogicalUnits()` / driver `Start()`.
  static zx::result<std::unique_ptr<BlockDevice>> Bind(Controller* controller, uint8_t target,
                                                       uint16_t lun, uint32_t max_transfer_bytes,
                                                       DeviceOptions device_options);

  virtual ~BlockDevice();

  // Asynchronously shuts down the block server and invokes `callback` upon completion.
  // This must be called (and its callback waited on) before destroying a bound `BlockDevice`.
  //
  // Callback threading and destruction:
  // - When `block_server_` is active, `callback` may run on a `BlockServer` thread. `BlockDevice`
  //   must be destroyed on the driver dispatcher that ran `AddDevice()` (for example, via
  //   `async::PostTask`), because `~BlockDevice()` runs `RemoveDevice()`, touches
  //   `driver_outgoing()`, and destroys all FIDL `ServerBindingGroup` members. `ShutdownAsync()`
  //   does not automatically post `callback` to that dispatcher because callers such as
  //   `usb-mass-storage` block the driver dispatcher while waiting for `callback`, which would
  //   deadlock.
  // - When `!block_server_` or shutdown is already complete, `callback` runs synchronously inline
  //   on the caller's thread. Callers must not hold any lock that `callback` acquires.
  //
  // Request-completion contract:
  // - Every request passed to `OnRequests()` must eventually be completed via
  //   `ScsiRequest::Complete()`, and every `Complete()` call must happen-before `~BlockDevice()`.
  // - The controller must keep completing accepted requests during shutdown (rejecting them with an
  //   error status is fine) and must quiesce its workers before destroying the `BlockDevice`.
  virtual void ShutdownAsync(fit::callback<void()> callback);

  // Remove this block device.
  void RemoveDevice() {
    if (service_added_) {
      service_added_ = false;
      if (auto& outgoing = controller_->driver_outgoing()) {
        (void)outgoing->RemoveService<fuchsia_hardware_block_volume::Service>(DeviceName().c_str());
      }
    }
    if (node_controller_.is_valid()) {
      auto result = node_controller_->Remove();
      if (!result.ok()) {
        FDF_LOGL(ERROR, logger(), "Failed to call Remove on node controller.");
      }
    }
  }

  fbl::String DeviceName() const {
    return fbl::StringPrintf("scsi-block-device-%u-%u", target_, lun_);
  }
  fbl::String LunName() const { return fbl::StringPrintf("lun%u", lun_); }

  // block_server::DriverInterface implementation
  std::string_view SessionSchedulerRole() const override {
    return controller_->SessionSchedulerRole();
  }
  void OnRequests(std::span<block_server::Request> requests) override;
  fdf::Logger& logger() const override;

  // fuchsia_driver_token::NodeToken implementation
  void Get(GetCompleter::Sync& completer) override;

  // fuchsia_hardware_inlineencryption::Device implementation
  void ProgramKey(ProgramKeyRequestView request, ProgramKeyCompleter::Sync& completer) override;
  void DeriveRawSecret(DeriveRawSecretRequestView request,
                       DeriveRawSecretCompleter::Sync& completer) override;

  uint8_t target() const { return target_; }
  uint16_t lun() const { return lun_; }

  bool removable() const { return removable_; }
  bool dpo_fua_available() const { return dpo_fua_available_; }
  bool write_protected() const { return write_protected_; }
  bool write_cache_enabled() const { return write_cache_enabled_; }
  uint64_t block_count() const { return block_count_; }
  uint32_t block_size_bytes() const { return block_size_bytes_; }
  uint32_t max_transfer_bytes() const { return max_transfer_bytes_; }

  BlockDevice(const BlockDevice&) = delete;
  BlockDevice& operator=(const BlockDevice&) = delete;

  // for test
  DeviceOptions& GetDeviceOptions() { return device_options_; }

  // Exposed for testing
  const std::optional<block_server::BlockServer>& block_server() const { return block_server_; }
  static std::unique_ptr<BlockDevice> CreateForTesting(Controller* controller, uint8_t target,
                                                       uint16_t lun, DeviceOptions device_options,
                                                       uint64_t block_count = 1024,
                                                       uint32_t block_size_bytes = 512) {
    auto dev = std::make_unique<BlockDevice>(controller, target, lun, device_options);
    dev->block_count_ = block_count;
    dev->block_size_bytes_ = block_size_bytes;
    return dev;
  }

 private:
  friend class BlockDeviceTest;

  enum class ShutdownState : uint8_t {
    kRunning,
    kShuttingDown,
    kComplete,
  };

  zx_status_t AddDevice(uint32_t max_transfer_bytes);
  bool IsShuttingDown() {
    std::scoped_lock lock(shutdown_mutex_);
    return shutdown_state_ != ShutdownState::kRunning;
  }

  template <typename Protocol>
  void AddGuardedBinding(fidl::ServerBindingGroup<Protocol>& bindings,
                         fidl::ServerEnd<Protocol> server_end) {
    std::scoped_lock lock(shutdown_mutex_);
    if (shutdown_state_ != ShutdownState::kRunning) {
      return;
    }
    ZX_ASSERT(dispatcher_ != nullptr);
    bindings.AddBinding(fdf_dispatcher_get_async_dispatcher(dispatcher_), std::move(server_end),
                        this, fidl::kIgnoreBindingClosure);
  }

  Controller* const controller_;
  const uint8_t target_;
  const uint16_t lun_;
  uint32_t max_transfer_bytes_ = 0;
  uint32_t max_transfer_blocks_ = 0;

  bool removable_ = false;
  bool dpo_fua_available_ = false;
  bool write_protected_ = false;
  bool write_cache_enabled_ = false;

  bool unmap_command_supported_ = false;

  uint64_t block_count_ = 0;
  uint32_t block_size_bytes_ = 0;

  DeviceOptions device_options_;

  fidl::WireSyncClient<fuchsia_driver_framework::NodeController> node_controller_;
  bool service_added_ = false;

  // Synchronized driver dispatcher captured once in `AddDevice()`. Used for FIDL binding
  // registration and debug-asserted in `~BlockDevice()`. Null for `CreateForTesting()` instances.
  fdf_dispatcher_t* dispatcher_ = nullptr;

  // Set once in `AddDevice()` on the driver dispatcher (after `AddChild()` succeeds, before
  // `AddDevice()` returns). Destroyed only in `~BlockDevice()`. Internally synchronized; never
  // mutated or reset between `AddDevice()` and `~BlockDevice()`. Every `ScsiRequest::Complete()`
  // must happen-before `~BlockDevice()`.
  std::optional<block_server::BlockServer> block_server_;

  // Protects `shutdown_state_` and `shutdown_callbacks_`, and serializes `ShutdownAsync()` against
  // `Serve()`/`ServeMapper()`/`RegisterKeySlot()` and guarded FIDL binding registration. Hot-path
  // `ScsiRequest::Complete()` does not acquire this lock because `block_server_` is never mutated
  // between `AddDevice()` and `~BlockDevice()`, and `BlockServer::DestroyAsync()` drains all FIFO
  // and Mapper requests before its callback fires.
  // Lock order: shutdown_mutex_ -> BlockServer::mutex_.
  std::mutex shutdown_mutex_;
  ShutdownState shutdown_state_ TA_GUARDED(shutdown_mutex_) = ShutdownState::kRunning;
  std::vector<fit::callback<void()>> shutdown_callbacks_ TA_GUARDED(shutdown_mutex_);

  fidl::ServerBindingGroup<fuchsia_driver_token::NodeToken> token_bindings_;
  fidl::ServerBindingGroup<fuchsia_hardware_inlineencryption::Device> inline_encryption_bindings_;

  compat::SyncInitializedDeviceServer compat_server_;
};

}  // namespace scsi

#endif  // SRC_DEVICES_BLOCK_LIB_SCSI_INCLUDE_LIB_SCSI_BLOCK_DEVICE_H_
