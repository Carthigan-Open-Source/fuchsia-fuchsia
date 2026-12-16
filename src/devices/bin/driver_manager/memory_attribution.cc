// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/bin/driver_manager/memory_attribution.h"

#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <cstddef>
#include <functional>
#include <string_view>
#include <utility>

#include "src/devices/lib/log/log.h"

namespace driver_manager {

namespace fma = fuchsia_memory_attribution;

namespace {

// Conservative FIDL wire v2 size budgets for splitting Provider::Get responses to stay within
// ZX_CHANNEL_MAX_MSG_BYTES (65536) and ZX_CHANNEL_MAX_MSG_HANDLES (64):
//  - Fixed response overhead: 16B message header + 16B result union + 16B ProviderGetResponse
//    table header + 8B table envelope + 16B attributions vector header = 72B actual (256B budget).
//  - Add + Update pair (emitted atomically for kAddNew/kReplace):
//      Add: 16B union + 16B NewPrincipal table header + 24B envelopes + 8B identifier
//           + 16B Description union (event handle inlined in envelope) = 80B actual, 1 handle.
//      Update: 16B union + 16B UpdatedPrincipal table header + 16B envelopes + 8B identifier
//              + 16B Resources union + 16B Data vector header + 16B Resource union
//              + 8B kernel_object = 112B actual.
//      Total = 192B actual (320B budget), 1 handle; 64 pairs fit in 20,736B and 64 handles.
//  - Remove: 16B union + 8B identifier = 24B actual (64B budget), 0 handles.
constexpr size_t kResponseHeaderBytes = 256;
constexpr size_t kAddAndUpdateBytes = 320;
constexpr uint32_t kAddAndUpdateHandles = 1;
constexpr size_t kRemoveBytes = 64;

static_assert(kResponseHeaderBytes + kAddAndUpdateBytes <= ZX_CHANNEL_MAX_MSG_BYTES);
static_assert(kAddAndUpdateHandles <= ZX_CHANNEL_MAX_MSG_HANDLES);
static_assert(kResponseHeaderBytes + kRemoveBytes <= ZX_CHANNEL_MAX_MSG_BYTES);

}  // namespace

zx::result<> MemoryAttributor::Publish(component::OutgoingDirectory& outgoing) {
  return outgoing.AddUnmanagedProtocol<fma::Provider>(
      [this](fidl::ServerEnd<fma::Provider> request) {
        if (binding_.has_value()) {
          fdf_log::warn(
              "Replacing existing fuchsia.memory.attribution/Provider connection with new "
              "connection");
          binding_->Close(ZX_ERR_CANCELED);
          binding_.reset();
          consumer_.reset();
        }
        binding_.emplace(dispatcher_, std::move(request), this,
                         std::mem_fn(&MemoryAttributor::OnUnbind));
      });
}

void MemoryAttributor::AddDriver(zx::event component_token, zx_koid_t id, zx_koid_t process_koid) {
  if (id == ZX_KOID_INVALID || !component_token.is_valid()) {
    fdf_log::error("Ignoring invalid driver attribution entry for id {}", id);
    return;
  }

  auto [_, inserted_driver] =
      drivers_.insert_or_assign(id, DriverInfo{
                                        .component_token = std::move(component_token),
                                        .process_koid = process_koid,
                                    });
  if (!consumer_.has_value()) {
    return;
  }

  auto [it, inserted] = consumer_->pending_updates.emplace(
      id, inserted_driver ? PendingChange::kAddNew : PendingChange::kReplace);
  if (!inserted && it->second != PendingChange::kAddNew) {
    it->second = PendingChange::kReplace;
  }

  MaybeReply();
}

void MemoryAttributor::RemoveDriver(zx_koid_t id) {
  if (drivers_.erase(id) == 0 || !consumer_.has_value()) {
    return;
  }

  auto& pending_updates = consumer_->pending_updates;
  auto [it, inserted] = pending_updates.emplace(id, PendingChange::kRemove);
  if (!inserted) {
    if (it->second == PendingChange::kAddNew) {
      pending_updates.erase(it);
      return;
    }
    it->second = PendingChange::kRemove;
  }

  MaybeReply();
}

void MemoryAttributor::Get(GetCompleter::Sync& completer) {
  if (consumer_.has_value() && consumer_->pending_completer.has_value()) {
    // Close |pending_completer| before resetting |consumer_| so ~CompleterBase() does not report
    // AbandonedAsyncReply before SyncTransaction::Close transitions the binding lifecycle,
    // ensuring the ZX_ERR_BAD_STATE epitaph is written.
    consumer_->pending_completer->Close(ZX_ERR_BAD_STATE);
    completer.Close(ZX_ERR_BAD_STATE);
    consumer_.reset();
    return;
  }

  if (!consumer_.has_value()) {
    ConsumerState& consumer = consumer_.emplace();
    consumer.pending_updates.reserve(drivers_.size());
    for (const auto& [id, _] : drivers_) {
      consumer.pending_updates.emplace(id, PendingChange::kAddNew);
    }
  }

  ConsumerState& consumer = *consumer_;
  if (auto updates = DrainPendingUpdates(consumer.pending_updates); !updates.empty()) {
    completer.Reply(zx::ok(fma::ProviderGetResponse{{
        .attributions = std::move(updates),
    }}));
    return;
  }

  consumer.pending_completer = completer.ToAsync();
}

void MemoryAttributor::handle_unknown_method(fidl::UnknownMethodMetadata<fma::Provider> metadata,
                                             fidl::UnknownMethodCompleter::Sync& completer) {
  std::string_view method_type;
  switch (metadata.unknown_method_type) {
    case fidl::UnknownMethodType::kOneWay:
      method_type = "one-way";
      break;
    case fidl::UnknownMethodType::kTwoWay:
      method_type = "two-way";
      break;
  }

  fdf_log::warn("fuchsia.memory.attribution/Provider received unknown {} method. Ordinal: {}",
                method_type, metadata.method_ordinal);
}

void MemoryAttributor::OnUnbind(fidl::UnbindInfo info) {
  if (!info.is_user_initiated() && !info.is_peer_closed()) {
    fdf_log::warn("fuchsia.memory.attribution/Provider unbound unexpectedly: {}",
                  info.FormatDescription());
  }
  binding_.reset();
  consumer_.reset();
}

std::vector<fma::AttributionUpdate> MemoryAttributor::DrainPendingUpdates(
    std::unordered_map<zx_koid_t, PendingChange>& pending_updates) {
  std::vector<fma::AttributionUpdate> updates;
  size_t bytes = kResponseHeaderBytes;
  uint32_t handles = 0;

  for (auto it = pending_updates.begin(); it != pending_updates.end();) {
    const zx_koid_t id = it->first;
    const PendingChange change = it->second;

    if (change == PendingChange::kRemove) {
      if (bytes + kRemoveBytes > ZX_CHANNEL_MAX_MSG_BYTES) {
        break;
      }
      updates.emplace_back(fma::AttributionUpdate::WithRemove(id));
      bytes += kRemoveBytes;
      it = pending_updates.erase(it);
      continue;
    }

    if (bytes + kAddAndUpdateBytes > ZX_CHANNEL_MAX_MSG_BYTES ||
        handles + kAddAndUpdateHandles > ZX_CHANNEL_MAX_MSG_HANDLES) {
      break;
    }

    auto driver_it = drivers_.find(id);
    ZX_ASSERT(driver_it != drivers_.end());

    zx::event token_dup;
    if (zx_status_t status =
            driver_it->second.component_token.duplicate(ZX_RIGHT_SAME_RIGHTS, &token_dup);
        status != ZX_OK) {
      fdf_log::error("Failed to duplicate component token for driver {}: {}", id,
                     zx_status_get_string(status));
      drivers_.erase(driver_it);
      if (change == PendingChange::kAddNew) {
        it = pending_updates.erase(it);
      } else {
        // The consumer still has the previous principal for |id|; emit Remove instead.
        it->second = PendingChange::kRemove;
      }
      continue;
    }

    updates.emplace_back(fma::AttributionUpdate::WithAdd({{
        .identifier = id,
        .description = fma::Description::WithComponent(std::move(token_dup)),
        .principal_type = fma::PrincipalType::kRunnable,
    }}));
    updates.emplace_back(fma::AttributionUpdate::WithUpdate({{
        .identifier = id,
        .resources = fma::Resources::WithData(fma::Data{{
            .resources =
                std::vector{fma::Resource::WithKernelObject(driver_it->second.process_koid)},
        }}),
    }}));
    bytes += kAddAndUpdateBytes;
    handles += kAddAndUpdateHandles;
    it = pending_updates.erase(it);
  }

  return updates;
}

void MemoryAttributor::MaybeReply() {
  if (!consumer_.has_value() || !consumer_->pending_completer.has_value()) {
    return;
  }
  ConsumerState& consumer = *consumer_;
  auto updates = DrainPendingUpdates(consumer.pending_updates);
  if (updates.empty()) {
    return;
  }
  if (auto completer = std::exchange(consumer.pending_completer, std::nullopt);
      completer.has_value()) {
    completer->Reply(zx::ok(fma::ProviderGetResponse{{
        .attributions = std::move(updates),
    }}));
  }
}

}  // namespace driver_manager
