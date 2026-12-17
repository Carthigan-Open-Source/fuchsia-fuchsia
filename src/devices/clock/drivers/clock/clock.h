// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_CLOCK_DRIVERS_CLOCK_CLOCK_H_
#define SRC_DEVICES_CLOCK_DRIVERS_CLOCK_CLOCK_H_

#include <fidl/fuchsia.hardware.clock/cpp/wire.h>
#include <fidl/fuchsia.hardware.clockimpl/cpp/driver/fidl.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/resource-vote/cpp/node-start-tracker.h>
#include <lib/driver/resource-vote/cpp/vote-set.h>
#include <lib/fit/function.h>
#include <lib/power/state_recorder/cpp/inspect_buffer.h>

#include <deque>
#include <map>
#include <memory>
#include <unordered_map>
#include <unordered_set>

using ByteBuffer = power_observability::internal::TimestampedBuffer<uint8_t>;
using BitBuffer = power_observability::internal::TimestampedBuffer<bool>;

class ClockDriver;

// Per-clock-id vote state shared by all `ClockDevice`s with the same clock id.
//
// `BoolVoteSet` plans are invalidated by any intervening `Commit()` or `Abandon()`, so vote
// operations that may trigger an asynchronous `ClockImpl.Enable`/`Disable` call are serialized
// through this queue. Only accessed on the driver's synchronized dispatcher.
struct ClockVoteState {
  explicit ClockVoteState(std::string resource_name) : votes(std::move(resource_name)) {}

  void Enqueue(fit::closure op);
  void BeginTransition();
  void EndTransition();
  void Drain();

  fdf_resource_vote::BoolVoteSet votes;
  // Set when `ClockImpl.Disable` fails while the aggregate vote remains on, because hardware may
  // already have been gated despite the error (for example, a lost reply or timeout). The next
  // `Enable` sends `ClockImpl.Enable` again even though the aggregate is already on, letting the
  // clock impl apply the hardware enable again.
  bool hardware_state_unknown = false;
  // Extra `ClockImpl.Enable` claims issued while the aggregate was already on to recover from
  // `hardware_state_unknown`. Drained on the next `on -> off` transition before the base disable
  // so refcounted clock impls return to refcount 0.
  //
  // Recovery requires two rules from the clock impl:
  // 1. A failed `Disable` leaves the clock impl's enable count unchanged.
  // 2. An `Enable` for a clock that the clock impl already counts as enabled applies the hardware
  //    enable again.
  uint32_t extra_enable_claims = 0;
  bool transition_in_flight = false;
  bool draining = false;
  bool shutting_down = false;
  std::deque<fit::closure> pending_ops;
};

// Fronts one clock for one consumer node. Every connection gets its own server object owning a
// vote in the clock's `BoolVoteSet` (shared by all `ClockDevice`s with the same clock id), and
// `ClockImpl.Enable`/`Disable` are only forwarded when the aggregate of all votes changes (or to
// recover from an unknown hardware state after a failed disable).
class ClockDevice {
 public:
  using ClockServer = fidl::WireServer<fuchsia_hardware_clock::Clock>;

  // The NodeKey of votes cast through `fuchsia.hardware.clock/DebugService`. Debug connections
  // have no node that could rebind, so their votes are released when the connection closes.
  static constexpr char kDebugNodeKey[] = "debug";

  explicit ClockDevice(const std::shared_ptr<ByteBuffer>& inspect_rate_buffer,
                       const std::shared_ptr<BitBuffer>& inspect_enable_buffer, ClockDriver* parent,
                       ClockVoteState& vote_state, uint32_t id, std::string_view name);

  ~ClockDevice();

  zx_status_t Init(const std::shared_ptr<fdf::Namespace>& incoming,
                   const std::shared_ptr<fdf::OutgoingDirectory>& outgoing, std::string child_name,
                   std::optional<int32_t> node_id,
                   const fidl::ClientEnd<fuchsia_driver_framework::Node>& parent,
                   bool report_initial_conditions);

  std::string_view child_name() const;
  void ReleaseLeftovers(zx::time_monotonic arm_time);

  void Shutdown();

 private:
  class Connection;

  // Binds a new connection whose vote is attributed to `node_key`.
  void Bind(async_dispatcher_t* dispatcher,
            fidl::ServerEnd<fuchsia_hardware_clock::Clock> server_end, std::string node_key,
            fdf_resource_vote::CloseBehavior close_behavior);
  void OnConnectionClosed(Connection* connection);

  // Sends `ClockImpl.Enable` or `ClockImpl.Disable` to the clock impl while holding the per-clock
  // transition slot in `vote_state_`. Called on aggregate edges and when sending `Enable` again to
  // recover from an unknown hardware state.
  void SetHardwareEnabled(bool enabled, fit::callback<void(zx_status_t)> callback);
  void DrainExtraClaimsAndDisable(fit::callback<void(zx_status_t)> finish);

  // fuchsia.hardware.clock/Clock protocol implementation, on behalf of a connection.
  void Enable(const fdf_resource_vote::Vote& vote, ClockServer::EnableCompleter::Sync& completer);
  void Disable(const fdf_resource_vote::Vote& vote, ClockServer::DisableCompleter::Sync& completer);
  void IsEnabled(ClockServer::IsEnabledCompleter::Sync& completer);
  void SetRate(ClockServer::SetRateRequestView request,
               ClockServer::SetRateCompleter::Sync& completer);
  void QuerySupportedRate(ClockServer::QuerySupportedRateRequestView request,
                          ClockServer::QuerySupportedRateCompleter::Sync& completer);
  void GetRate(ClockServer::GetRateCompleter::Sync& completer);
  void SetInput(ClockServer::SetInputRequestView request,
                ClockServer::SetInputCompleter::Sync& completer);
  void GetNumInputs(ClockServer::GetNumInputsCompleter::Sync& completer);
  void GetInput(ClockServer::GetInputCompleter::Sync& completer);
  void GetProperties(ClockServer::GetPropertiesCompleter::Sync& completer);

  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_hardware_clock::Clock> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer);

  std::shared_ptr<ByteBuffer> inspect_rate_buffer_;
  std::shared_ptr<BitBuffer> inspect_enable_buffer_;
  ClockDriver* parent_;
  // Owned by `parent_`, which outlives this device.
  ClockVoteState& vote_state_;
  const uint32_t id_;
  std::string name_;

  std::string child_name_;

  std::unordered_map<Connection*, std::unique_ptr<Connection>> connections_;
  // Destroyed before `connections_` so pending `.Then(...)` callbacks cannot touch torn-down
  // connections, and after `bindings_` so server completers in dropped callbacks observe unbind.
  fdf::WireClient<fuchsia_hardware_clockimpl::ClockImpl> clock_impl_;
  // Unbound explicitly in `ClockDriver::Stop()` via `Shutdown()` (`RemoveAll()`) before
  // pending vote operations are dropped, and destroyed before `clock_impl_` and `connections_`.
  // Removing or destroying bindings suppresses their close handlers, so shutdown neither
  // releases debug votes nor orphans live votes.
  fidl::ServerBindingGroup<fuchsia_hardware_clock::Clock> bindings_;
};

class ClockDriver : public fdf::DriverBase2 {
 public:
  static constexpr char kDriverName[] = "clock";

  // The name of the hold that keeps a clock enabled by the init steps (or found enabled at start)
  // on until it is released.
  static constexpr char kBootHoldName[] = "boot";

  using fdf::DriverBase2::AddChild;

  explicit ClockDriver() : fdf::DriverBase2(kDriverName) {}

  zx::result<> Start(fdf::DriverContext context) override;

  void Stop(fdf::StopCompleter completer) override;

  fpromise::promise<inspect::Inspector> PowerObservabilityInspectCallback();

  uint8_t GetDataForRate(uint64_t rate);

  uint64_t GetRateForData(uint8_t data);

  // Returns the votes on `clock_id`, or nullptr if there are none. For tests.
  fdf_resource_vote::BoolVoteSet* GetVotesForTesting(uint32_t clock_id);

  // Returns the number of queued vote operations on `clock_id`. For tests.
  size_t PendingVoteOpsForTesting(uint32_t clock_id);

  // Returns whether `clock_id` has an in-flight hardware transition or queued vote operations.
  // For tests.
  bool HasActiveVoteOpsForTesting(uint32_t clock_id);

  const inspect::Inspector& inspector() const { return component_inspector_->inspector(); }

  fdf_resource_vote::NodeStartTracker& start_tracker() { return *start_tracker_; }

 protected:
 private:
  // Applies the init steps. `boot_claims` receives, per clock id, the number of outstanding
  // `ClockImpl.Enable` calls made by the init steps.
  zx_status_t ConfigureClocks(
      const fuchsia_hardware_clockimpl::InitMetadata& metadata,
      fdf::WireSyncClient<fuchsia_hardware_clockimpl::ClockImpl>& clock_impl,
      std::unordered_set<uint32_t>& reported_initial_conditions,
      std::map<uint32_t, uint32_t>& boot_claims);

  zx_status_t CreateClockDevices(std::unordered_set<uint32_t>& reported_initial_conditions,
                                 const std::shared_ptr<fdf::Namespace>& incoming);

  // Adds a boot hold to every clock that the init steps left enabled, and to every other known
  // clock that the clock impl reports as enabled (claiming it with one `ClockImpl.Enable` first).
  void CreateBootHolds(fdf::WireSyncClient<fuchsia_hardware_clockimpl::ClockImpl>& clock_impl,
                       const std::map<uint32_t, uint32_t>& boot_claims);

  const std::shared_ptr<ByteBuffer>& GetOrCreateRateBuffer(uint32_t clock_id);

  const std::shared_ptr<BitBuffer>& GetOrCreateEnableBuffer(uint32_t clock_id);

  // Returns the votes on `clock_id`, creating them (and their inspect node) if needed.
  ClockVoteState& GetOrCreateVotes(uint32_t clock_id);

  std::unordered_map<uint32_t, std::shared_ptr<ByteBuffer>> inspect_rate_buffers_;
  std::unordered_map<uint32_t, std::shared_ptr<BitBuffer>> inspect_enable_buffers_;
  std::unordered_map<uint32_t, std::string> id_to_name_;
  std::unordered_map<uint64_t, uint8_t> rate_to_index_table_;

  // Parent of the per-clock vote inspect nodes. Declared before `clock_votes_` so that it
  // outlives them.
  inspect::Node clock_votes_node_;
  // Votes per clock id, shared by all `ClockDevice`s for that clock id. Declared before
  // `clock_devices_` so that it outlives them.
  std::map<uint32_t, std::unique_ptr<ClockVoteState>> clock_votes_;
  // The number of `ClockImpl.Enable` calls that the boot hold of each clock id accounts for: the
  // net number of `Enable` init steps (which may be more than one), or 1 for a clock that was
  // claimed because the clock impl reported it enabled. Releasing a boot hold must send this many
  // `ClockImpl.Disable` calls (not just one) to keep the clock impl's refcount balanced.
  std::map<uint32_t, uint32_t> boot_hold_claims_;

  std::vector<std::unique_ptr<ClockDevice>> clock_devices_;
  std::optional<inspect::ComponentInspector> component_inspector_;
  std::unique_ptr<fdf_resource_vote::NodeStartTracker> start_tracker_;
  fidl::ClientEnd<fuchsia_driver_framework::NodeController> clock_init_child_node_;
};

#endif  // SRC_DEVICES_CLOCK_DRIVERS_CLOCK_CLOCK_H_
