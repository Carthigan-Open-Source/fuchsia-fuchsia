// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_CONNECTIVITY_OPENTHREAD_TESTS_OT_RCP_FUCHSIA_RCP_RFSIM_CLIENT_H_
#define SRC_CONNECTIVITY_OPENTHREAD_TESTS_OT_RCP_FUCHSIA_RCP_RFSIM_CLIENT_H_

#include <fidl/test.lowpan.rfsim/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/fit/function.h>

#include <cstdint>
#include <deque>
#include <memory>
#include <optional>

#include "src/connectivity/openthread/tests/ot-rcp-fuchsia/rcp/platform/radio.h"

namespace ot_rcp {

// The node's connection to the simulated rf medium (test.lowpan.rfsim.Medium).
//
// `Attach()` attaches a node to the Medium with a new MediumTransmitter channel and a NodeReceiver
// it serves, and hands over the client once Attach succeeds, so an RfsimClient is always attached.
// From then on:
//  * the radio's transmissions are forwarded over `MediumTransmitter.Transmit`, one at a time:
//    frames handed over while one is outstanding (see `RadioMedium::Transmit`) wait in order, and
//    each `done` runs when the medium replies for its frame, once every node that hears it has
//    answered;
//  * every frame the medium delivers over `NodeReceiver.Deliver` goes to the current receiver, and
//    the reply says whether it acknowledged the frame. The NodeReceiver is served from the first
//    `SetReceiver()` on: until then the medium's deliveries wait in the channel.
class RfsimClient : public RadioMedium,
                    public fidl::AsyncEventHandler<test_lowpan_rfsim::MediumTransmitter>,
                    public fidl::Server<test_lowpan_rfsim::NodeReceiver> {
 public:
  using AttachedFn = fit::callback<void(std::unique_ptr<RfsimClient>)>;

  // Connects to the Medium in the component's namespace and attaches `node_id` asynchronously.
  static void Attach(async_dispatcher_t* dispatcher, uint32_t node_id, AttachedFn on_attached);
  // Same, over an already connected `medium` (e.g. a medium served on the same loop).
  static void Attach(async_dispatcher_t* dispatcher, uint32_t node_id,
                     fidl::ClientEnd<test_lowpan_rfsim::Medium> medium, AttachedFn on_attached);

  ~RfsimClient() override = default;

  RfsimClient(const RfsimClient&) = delete;
  RfsimClient& operator=(const RfsimClient&) = delete;

  // RadioMedium.
  void Transmit(const MediumFrame& frame, int8_t tx_power_dbm, DoneFn done) override;
  // RadioMedium.
  void SetReceiver(RadioReceiver* receiver) override;

  // fidl::AsyncEventHandler<MediumTransmitter>
  void on_fidl_error(fidl::UnbindInfo error) override;

  // test.lowpan.rfsim/NodeReceiver
  void Deliver(DeliverRequest& request, DeliverCompleter::Sync& completer) override;

 private:
  // A frame handed over by `Transmit`.
  struct PendingTransmit {
    test_lowpan_rfsim::Frame frame;
    DoneFn done;
  };

  RfsimClient(async_dispatcher_t* dispatcher, uint32_t node_id);

  // Calls `MediumTransmitter.Transmit` for the oldest pending frame. Only while no other frame is
  // with the medium.
  void TransmitFront();

  async_dispatcher_t* const dispatcher_;
  const uint32_t node_id_;
  // Frames handed over and not replied to yet, oldest first; the front one is with the medium.
  std::deque<PendingTransmit> pending_transmits_;
  RadioReceiver* receiver_ = nullptr;
  // The Medium the node attached to. Closing `transmitter_` detaches the node.
  std::optional<fidl::Client<test_lowpan_rfsim::Medium>> medium_;
  std::optional<fidl::Client<test_lowpan_rfsim::MediumTransmitter>> transmitter_;
  // Served by `receiver_binding_` from the first `SetReceiver()` on.
  fidl::ServerEnd<test_lowpan_rfsim::NodeReceiver> receiver_server_end_;
  std::optional<fidl::ServerBinding<test_lowpan_rfsim::NodeReceiver>> receiver_binding_;
};

}  // namespace ot_rcp

#endif  // SRC_CONNECTIVITY_OPENTHREAD_TESTS_OT_RCP_FUCHSIA_RCP_RFSIM_CLIENT_H_
