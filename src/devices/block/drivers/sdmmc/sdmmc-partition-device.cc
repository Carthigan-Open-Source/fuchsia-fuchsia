// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "sdmmc-partition-device.h"

#include <fidl/fuchsia.hardware.block.volume/cpp/wire.h>
#include <fidl/fuchsia.storage.block/cpp/wire.h>
#include <lib/async/cpp/task.h>
#include <lib/ddk/binding_driver.h>
#include <lib/ddk/metadata.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/sync/cpp/completion.h>
#include <string.h>
#include <zircon/hw/gpt.h>
#include <zircon/status.h>

#include <algorithm>
#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <vector>

#include <bind/fuchsia/cpp/bind.h>

#include "sdmmc-block-device.h"
#include "sdmmc-root-device.h"
#include "sdmmc-types.h"

namespace sdmmc {

struct PartitionDevice::InlineEncryptionClientState {
  static constexpr fdf_arena_tag_t kArenaTag = 'SBLK';

  // Returns false if further EvictKeySlot calls on `upstream_client` would be futile
  // (e.g. upstream returned ZX_ERR_NOT_SUPPORTED or closed the channel).
  static bool EvictSlotBestEffort(
      fdf::WireSyncClient<fuchsia_hardware_inlineencryption::DriverDevice>& upstream_client,
      uint8_t slot) {
    fdf::Arena arena(kArenaTag);
    auto result = upstream_client.buffer(arena)->EvictKeySlot(slot);
    if (!result.ok()) {
      if (!result.is_peer_closed()) {
        fdf::warn("Transport error when evicting key slot {}: {}", slot, result.status_string());
      }
      return false;
    }
    if (result->is_error()) {
      if (result->error_value() == ZX_ERR_NOT_SUPPORTED) {
        return false;
      }
      fdf::warn("Failed to evict key slot {}: {}", slot,
                zx_status_get_string(result->error_value()));
    }
    return true;
  }

  void EvictProgrammedSlots() {
    for (uint8_t slot : programmed_slots) {
      if (!EvictSlotBestEffort(upstream_client, slot)) {
        break;
      }
    }
    programmed_slots.clear();
  }

  fdf::WireSyncClient<fuchsia_hardware_inlineencryption::DriverDevice> upstream_client;
  std::vector<uint8_t> programmed_slots;
};

struct PartitionDevice::PendingEvictionGate {
  explicit PendingEvictionGate(async_dispatcher_t* disp) : dispatcher(disp) {}

  std::optional<InlineEncryptionClientState> TakePending(uint64_t eviction_id) {
    std::lock_guard gate_lock(mutex);
    if (auto it = pending.find(eviction_id); it != pending.end()) {
      InlineEncryptionClientState state = std::move(it->second);
      pending.erase(it);
      return state;
    }
    return std::nullopt;
  }

  async_dispatcher_t* const dispatcher;
  std::mutex mutex;
  bool stopped TA_GUARDED(mutex) = false;
  uint64_t next_id TA_GUARDED(mutex) = 0;
  std::map<uint64_t, InlineEncryptionClientState> pending TA_GUARDED(mutex);
};

class PartitionDevice::InlineEncryptionConnection
    : public fidl::WireServer<fuchsia_hardware_inlineencryption::Device> {
 public:
  InlineEncryptionConnection(
      PartitionDevice& partition,
      fidl::ServerEnd<fuchsia_hardware_inlineencryption::Device> server_end,
      fdf::ClientEnd<fuchsia_hardware_inlineencryption::DriverDevice> upstream_client)
      : partition_(partition),
        state_{.upstream_client =
                   fdf::WireSyncClient<fuchsia_hardware_inlineencryption::DriverDevice>(
                       std::move(upstream_client))} {
    ZX_DEBUG_ASSERT(state_.upstream_client.is_valid());
    binding_.emplace(fdf::Dispatcher::GetCurrent()->async_dispatcher(), std::move(server_end), this,
                     std::mem_fn(&InlineEncryptionConnection::OnFidlClosed));
  }

  // Unbinds the downstream channel without running `OnFidlClosed`, preserving `upstream_client`
  // and `programmed_slots` until `EvictProgrammedSlots()` runs after block I/O drains.
  void UnbindDownstream() { binding_.reset(); }

  InlineEncryptionClientState TakeState() { return std::move(state_); }

  void ProgramKey(ProgramKeyRequestView request, ProgramKeyCompleter::Sync& completer) override {
    fdf::Arena arena(InlineEncryptionClientState::kArenaTag);
    auto result = state_.upstream_client.buffer(arena)->ProgramKeySlot(request->wrapped_key,
                                                                       request->data_unit_size);
    if (!result.ok()) {
      fdf::error("Transport error when sending ProgramKeySlot: {}", result.status_string());
      completer.ReplyError(result.status());
      return;
    }
    if (result->is_error()) {
      const zx_status_t err = result->error_value();
      if (err == ZX_ERR_NO_RESOURCES) {
        fdf::debug("ProgramKeySlot exhausted hardware slots");
      } else {
        fdf::warn("ProgramKeySlot failed: {}", zx_status_get_string(err));
      }
      completer.ReplyError(err);
      return;
    }

    const uint8_t slot = result->value()->slot;
    zx::result<zx::eventpair> key_token = partition_.RegisterKeySlot(slot);
    if (key_token.is_error()) {
      fdf::error("Failed to register key slot {}: {}", slot, key_token);
      InlineEncryptionClientState::EvictSlotBestEffort(state_.upstream_client, slot);
      completer.ReplyError(key_token.error_value());
      return;
    }

    if (!std::ranges::contains(state_.programmed_slots, slot)) {
      state_.programmed_slots.push_back(slot);
    }
    completer.ReplySuccess(std::move(key_token.value()));
  }

  void DeriveRawSecret(DeriveRawSecretRequestView request,
                       DeriveRawSecretCompleter::Sync& completer) override {
    fdf::Arena arena(InlineEncryptionClientState::kArenaTag);
    auto result = state_.upstream_client.buffer(arena)->DeriveRawSecret(request->wrapped_key);
    if (!result.ok()) {
      fdf::error("Transport error when sending DeriveRawSecret: {}", result.status_string());
      completer.ReplyError(result.status());
      return;
    }
    if (result->is_error()) {
      fdf::warn("DeriveRawSecret failed: {}", zx_status_get_string(result->error_value()));
      completer.ReplyError(result->error_value());
      return;
    }
    completer.ReplySuccess(result->value()->secret);
  }

 private:
  void OnFidlClosed(fidl::UnbindInfo info) {
    if (info.is_dispatcher_shutdown()) {
      partition_.RemoveInlineEncryptionConnection(this);
      return;
    }
    InlineEncryptionClientState state = std::move(state_);
    PartitionDevice& partition = partition_;
    partition.RemoveInlineEncryptionConnection(this);
    // Revoke session authorization and wait for any in-flight encrypted requests to finish before
    // evicting keyslots or closing `upstream_client`.
    partition.RevokeAndEvictSlots(std::move(state));
  }

  PartitionDevice& partition_;
  InlineEncryptionClientState state_;
  // Must be declared last so the binding is destroyed before any state it accesses.
  std::optional<fidl::ServerBinding<fuchsia_hardware_inlineencryption::Device>> binding_;
};

PartitionDevice::PartitionDevice(SdmmcBlockDevice* sdmmc_parent,
                                 const fuchsia_storage_block::wire::BlockInfo& block_info,
                                 EmmcPartition partition)
    : sdmmc_parent_(sdmmc_parent),
      block_info_(block_info),
      partition_(partition),
      eviction_gate_(std::make_shared<PendingEvictionGate>(
          sdmmc_parent_->parent()->driver_async_dispatcher())) {
  block_server::PartitionInfo info{
      .device_flags = static_cast<uint32_t>(block_info.flags),
      .block_count = block_info.block_count,
      .block_size = block_info.block_size,
      .max_transfer_size = block_info.max_transfer_size,
  };
  switch (partition_) {
    case USER_DATA_PARTITION: {
      // For compatibility with the old implementation, don't give 'user' a visible name/guid.
      partition_name_ = "user";
      break;
    }
    case BOOT_PARTITION_1: {
      partition_name_ = "boot1";
      info.name = partition_name_;
      const uint8_t guid[16] = GUID_EMMC_BOOT1_VALUE;
      std::copy_n(guid, sizeof(guid), std::begin(info.type_guid));
      break;
    }
    case BOOT_PARTITION_2: {
      partition_name_ = "boot2";
      info.name = partition_name_;
      const uint8_t guid[16] = GUID_EMMC_BOOT2_VALUE;
      std::copy_n(guid, sizeof(guid), std::begin(info.type_guid));
      break;
    }
    default:
      // partition_name_ is left empty, which causes PartitionDevice::AddDevice() to return an
      // error.
      break;
  }
  block_server_.emplace(info, this);
}

PartitionDevice::~PartitionDevice() {
  stopping_ = true;
  for (auto& connection : inline_encryption_connections_) {
    connection->UnbindDownstream();
  }
  libsync::Completion stopped;
  StopBlockServer([&stopped]() { stopped.Signal(); });
  stopped.Wait();
  DrainInlineEncryptionForDestruction();
}

zx_status_t PartitionDevice::AddDevice() {
  if (!partition_name_) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  auto [controller_client_end, controller_server_end] =
      fidl::Endpoints<fuchsia_driver_framework::NodeController>::Create();

  controller_.Bind(std::move(controller_client_end));

  fidl::Arena arena;

  const auto args = fuchsia_driver_framework::wire::NodeAddArgs::Builder(arena)
                        .name(arena, partition_name_)
                        .Build();

  auto result = sdmmc_parent_->block_node()->AddChild(args, std::move(controller_server_end), {});
  if (!result.ok()) {
    fdf::error("Failed to add child partition device: {}", result.status_string());
    return result.status();
  }

  auto handlers = fuchsia_hardware_block_volume::Service::InstanceHandler({
      .volume =
          [this](fidl::ServerEnd<fuchsia_storage_block::Block> server_end) {
            fbl::AutoLock lock(&lock_);
            if (block_server_)
              block_server_->Serve(std::move(server_end));
          },
      .token =
          [this](fidl::ServerEnd<fuchsia_driver_token::NodeToken> server_end) {
            fidl::BindServer(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                             std::move(server_end), this);
          },
  });

  if (partition_ == USER_DATA_PARTITION && sdmmc_parent_->SupportsInlineEncryption()) {
    zx::result result = handlers.add_inline_encryption(
        [this](fidl::ServerEnd<fuchsia_hardware_inlineencryption::Device> server_end) {
          BindInlineEncryptionConnection(std::move(server_end));
        });
    ZX_ASSERT(result.is_ok());
  }

  if (zx::result result = sdmmc_parent_->parent()
                              ->driver_outgoing()
                              ->AddService<fuchsia_hardware_block_volume::Service>(
                                  std::move(handlers), partition_name_);
      result.is_error()) {
    fdf::error("Failed to add service instance for '{}': {}", partition_name_, result);
    return result.status_value();
  }

  return ZX_OK;
}

fdf::Logger& PartitionDevice::logger() const { return sdmmc_parent_->logger(); }

void PartitionDevice::StopBlockServer(fit::callback<void()> callback) {
  bool invoke_now = false;
  {
    fbl::AutoLock lock(&lock_);
    if (!block_server_) {
      invoke_now = true;
    } else {
      stop_callbacks_.push_back(std::move(callback));
      if (!block_server_stopping_) {
        block_server_stopping_ = true;
        block_server_->DestroyAsync([this]() {
          std::vector<fit::callback<void()>> callbacks;
          {
            fbl::AutoLock lock(&lock_);
            block_server_.reset();
            callbacks = std::move(stop_callbacks_);
          }
          for (auto& cb : callbacks) {
            cb();
          }
        });
      }
    }
  }
  if (invoke_now) {
    callback();
  }
}

void PartitionDevice::OnRequests(cpp20::span<block_server::Request> requests) {
  sdmmc_parent_->OnRequests(*this, requests);
}

void PartitionDevice::SendReply(block_server::RequestId request, zx::result<> status) {
  fbl::AutoLock lock(&lock_);
  ZX_DEBUG_ASSERT(block_server_);
  if (block_server_) {
    block_server_->SendReply(request, status);
  }
}

zx::result<zx::eventpair> PartitionDevice::RegisterKeySlot(uint8_t hw_slot) {
  if (partition_ != USER_DATA_PARTITION) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }
  fbl::AutoLock lock(&lock_);
  if (!block_server_) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  return block_server_->RegisterKeySlot(hw_slot);
}

void PartitionDevice::BeginStopInlineEncryption() {
  ZX_DEBUG_ASSERT(fdf::Dispatcher::GetCurrent()->async_dispatcher() == eviction_gate_->dispatcher);
  stopping_ = true;
  for (auto& connection : inline_encryption_connections_) {
    connection->UnbindDownstream();
  }
}

void PartitionDevice::CloseInlineEncryptionConnections() {
  ZX_DEBUG_ASSERT(fdf::Dispatcher::GetCurrent()->async_dispatcher() == eviction_gate_->dispatcher);
  DrainInlineEncryptionForDestruction();
}

void PartitionDevice::DrainInlineEncryptionForDestruction() {
  ZX_DEBUG_ASSERT(fdf::Dispatcher::GetCurrent()->async_dispatcher() == eviction_gate_->dispatcher ||
                  fdf::Dispatcher::GetCurrent()->async_dispatcher() == nullptr);
  stopping_ = true;
  auto connections = std::move(inline_encryption_connections_);

  std::vector<InlineEncryptionClientState> pending_states;
  {
    std::lock_guard gate_lock(eviction_gate_->mutex);
    eviction_gate_->stopped = true;
    pending_states.reserve(eviction_gate_->pending.size() + connections.size());
    for (auto& [_, state] : eviction_gate_->pending) {
      pending_states.push_back(std::move(state));
    }
    eviction_gate_->pending.clear();
  }
  for (auto& connection : connections) {
    pending_states.push_back(connection->TakeState());
  }
  // `StopBlockServer()` has already finished before draining runs, so no encrypted I/O can still
  // be in flight. Driver-transport FIDL calls require an active fdf dispatcher context; if the
  // dispatcher is already torn down (`~PartitionDevice()` after dispatcher shutdown), dropping
  // `pending_states` still closes any remaining upstream `DriverDevice` handles.
  if (fdf::Dispatcher::GetCurrent()->get() != nullptr) {
    for (auto& state : pending_states) {
      state.EvictProgrammedSlots();
    }
  }
}

void PartitionDevice::RevokeAndEvictSlots(InlineEncryptionClientState state) {
  if (state.programmed_slots.empty()) {
    return;
  }
  const std::vector<uint8_t> slots = state.programmed_slots;

  uint64_t eviction_id = 0;
  {
    std::lock_guard gate_lock(eviction_gate_->mutex);
    ZX_DEBUG_ASSERT(!eviction_gate_->stopped);
    eviction_id = ++eviction_gate_->next_id;
    eviction_gate_->pending.emplace(eviction_id, std::move(state));
  }

  auto post_eviction = [gate = eviction_gate_, eviction_id]() {
    std::lock_guard gate_lock(gate->mutex);
    if (gate->stopped || !gate->pending.contains(eviction_id)) {
      return;
    }
    zx_status_t status = async::PostTask(gate->dispatcher, [gate, eviction_id]() {
      if (std::optional<InlineEncryptionClientState> state_to_evict =
              gate->TakePending(eviction_id)) {
        state_to_evict->EvictProgrammedSlots();
      }
    });
    if (status != ZX_OK) {
      // Avoid synchronous driver-transport calls from the callback context;
      // CloseInlineEncryptionConnections() drains remaining states before Stop() finishes.
      fdf::warn("Failed to post inline encryption eviction task: {}", zx_status_get_string(status));
    }
  };

  {
    fbl::AutoLock lock(&lock_);
    if (block_server_) {
      block_server_->RevokeKeySlots(slots, std::move(post_eviction));
      return;
    }
  }
  post_eviction();
}

void PartitionDevice::BindInlineEncryptionConnection(
    fidl::ServerEnd<fuchsia_hardware_inlineencryption::Device> server_end) {
  ZX_DEBUG_ASSERT(partition_ == USER_DATA_PARTITION);
  if (stopping_) {
    server_end.Close(ZX_ERR_BAD_STATE);
    return;
  }
  zx::result upstream_client = sdmmc_parent_->ConnectInlineEncryption();
  if (upstream_client.is_error()) {
    fdf::error("Failed to connect to upstream inline encryption service: {}", upstream_client);
    server_end.Close(upstream_client.status_value());
    return;
  }

  inline_encryption_connections_.emplace_back(std::make_unique<InlineEncryptionConnection>(
      *this, std::move(server_end), std::move(*upstream_client)));
}

void PartitionDevice::RemoveInlineEncryptionConnection(InlineEncryptionConnection* connection) {
  std::erase_if(inline_encryption_connections_,
                [connection](const auto& entry) { return entry.get() == connection; });
}

void PartitionDevice::Get(GetCompleter::Sync& completer) {
  zx::event token = sdmmc_parent_->parent()->node_token();
  if (token.is_valid()) {
    completer.Reply(zx::ok(std::move(token)));
  } else {
    completer.Reply(zx::error(ZX_ERR_NOT_FOUND));
  }
}

}  // namespace sdmmc
