// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_BIN_DRIVER_MANAGER_MEMORY_ATTRIBUTION_H_
#define SRC_DEVICES_BIN_DRIVER_MANAGER_MEMORY_ATTRIBUTION_H_

#include <fidl/fuchsia.memory.attribution/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/zx/event.h>
#include <lib/zx/result.h>
#include <zircon/types.h>

#include <cstdint>
#include <optional>
#include <unordered_map>
#include <vector>

namespace driver_manager {

// Tracks live driver instances and serves memory attribution updates over
// `fuchsia.memory.attribution/Provider`.
//
// Thread-unsafe: all methods (including construction and destruction) must be called on
// |dispatcher_|. |Publish()| serves at most one active connection at a time; a new incoming
// connection replaces any existing one.
class MemoryAttributor final : public fidl::Server<fuchsia_memory_attribution::Provider> {
 public:
  explicit MemoryAttributor(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  zx::result<> Publish(component::OutgoingDirectory& outgoing);
  void AddDriver(zx::event component_token, zx_koid_t id, zx_koid_t process_koid);
  void RemoveDriver(zx_koid_t id);

  // fidl::Server<fuchsia_memory_attribution::Provider>
  void Get(GetCompleter::Sync& completer) override;

  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_memory_attribution::Provider> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override;

 private:
  struct DriverInfo {
    zx::event component_token;
    zx_koid_t process_koid;
  };

  enum class PendingChange : uint8_t {
    // Driver is not yet known to the consumer; emit Add + Update.
    kAddNew,
    // Driver was previously reported to the consumer and updated/re-added; emit Add + Update,
    // or transition to kRemove if removed before being drained.
    kReplace,
    // Driver was previously reported to the consumer and has been removed; emit Remove.
    kRemove,
  };

  struct ConsumerState {
    std::unordered_map<zx_koid_t, PendingChange> pending_updates;
    std::optional<GetCompleter::Async> pending_completer;
  };

  void OnUnbind(fidl::UnbindInfo info);
  std::vector<fuchsia_memory_attribution::AttributionUpdate> DrainPendingUpdates(
      std::unordered_map<zx_koid_t, PendingChange>& pending_updates);
  void MaybeReply();

  async_dispatcher_t* dispatcher_;
  std::unordered_map<zx_koid_t, DriverInfo> drivers_;
  std::optional<ConsumerState> consumer_;
  // Must be declared last so it tears down the FIDL binding before |consumer_| (and its
  // |pending_completer|) is destroyed.
  std::optional<fidl::ServerBinding<fuchsia_memory_attribution::Provider>> binding_;
};

}  // namespace driver_manager

#endif  // SRC_DEVICES_BIN_DRIVER_MANAGER_MEMORY_ATTRIBUTION_H_
