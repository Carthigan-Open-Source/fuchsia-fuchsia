// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/openthread/tests/ot-rcp-fuchsia/rcp/rfsim_client.h"

#include <lib/component/incoming/cpp/protocol.h>
#include <lib/syslog/cpp/macros.h>
#include <zircon/assert.h>

#include <utility>
#include <vector>

namespace ot_rcp {

namespace rfsim = test_lowpan_rfsim;

RfsimClient::RfsimClient(async_dispatcher_t* dispatcher, uint32_t node_id)
    : dispatcher_(dispatcher), node_id_(node_id) {}

void RfsimClient::Attach(async_dispatcher_t* dispatcher, uint32_t node_id, AttachedFn on_attached) {
  zx::result medium_end = component::Connect<rfsim::Medium>();
  FX_CHECK(medium_end.is_ok()) << "Failed to connect to test.lowpan.rfsim.Medium: "
                               << medium_end.status_string();
  Attach(dispatcher, node_id, std::move(*medium_end), std::move(on_attached));
}

void RfsimClient::Attach(async_dispatcher_t* dispatcher, uint32_t node_id,
                         fidl::ClientEnd<rfsim::Medium> medium, AttachedFn on_attached) {
  // The constructor is private, so std::make_unique cannot reach it.
  std::unique_ptr<RfsimClient> client(new RfsimClient(dispatcher, node_id));
  auto [transmitter_client_end, transmitter_server_end] =
      fidl::Endpoints<rfsim::MediumTransmitter>::Create();
  auto [receiver_client_end, receiver_server_end] = fidl::Endpoints<rfsim::NodeReceiver>::Create();
  client->medium_.emplace(std::move(medium), dispatcher);
  client->transmitter_.emplace(std::move(transmitter_client_end), dispatcher, client.get());
  client->receiver_server_end_ = std::move(receiver_server_end);

  RfsimClient& self = *client;
  (*self.medium_)
      ->Attach(rfsim::MediumAttachRequest(node_id, std::move(transmitter_server_end),
                                          std::move(receiver_client_end)))
      .Then([client = std::move(client), on_attached = std::move(on_attached)](
                fidl::Result<rfsim::Medium::Attach>& result) mutable {
        // A medium that is not routed shows up here as PEER_CLOSED.
        FX_CHECK(result.is_ok()) << "test.lowpan.rfsim.Medium/Attach(node " << client->node_id_
                                 << ") failed: " << result.error_value().FormatDescription();
        FX_LOGS(INFO) << "Attached node " << client->node_id_ << " to test.lowpan.rfsim.Medium";
        on_attached(std::move(client));
      });
}

void RfsimClient::SetReceiver(RadioReceiver* receiver) {
  receiver_ = receiver;
  // Served once there is a radio to hand the frames to. The medium may deliver frames as soon as
  // it has attached the node, before the first radio exists: they wait in the channel until then.
  if (receiver_ != nullptr && !receiver_binding_.has_value()) {
    // The medium closes it when the node detaches, which closing `transmitter_` already reports.
    receiver_binding_.emplace(dispatcher_, std::move(receiver_server_end_), this,
                              fidl::kIgnoreBindingClosure);
  }
}

void RfsimClient::Deliver(DeliverRequest& request, DeliverCompleter::Sync& completer) {
  const rfsim::Frame& frame = request.frame();
  // Served only once there is a radio, and a reset replaces the radio within one dispatch.
  ZX_ASSERT(receiver_ != nullptr);
  const bool acked = receiver_->HandleReceivedFrame({
      .frame = {.channel = frame.channel(), .psdu = frame.psdu()},
      .rssi_dbm = request.rssi_dbm(),
      .lqi = request.lqi(),
  });
  completer.Reply({{.acked = acked}});
}

void RfsimClient::Transmit(const MediumFrame& frame, int8_t tx_power_dbm, DoneFn done) {
  pending_transmits_.push_back({
      .frame = rfsim::Frame{{
          .channel = frame.channel,
          .psdu = std::vector<uint8_t>(frame.psdu.begin(), frame.psdu.end()),
          .tx_power_dbm = tx_power_dbm,
      }},
      .done = std::move(done),
  });
  if (pending_transmits_.size() == 1) {
    // No other frame is with the medium: send this one now.
    TransmitFront();
  }
}

void RfsimClient::TransmitFront() {
  (*transmitter_)
      ->Transmit(pending_transmits_.front().frame)
      .Then([this](fidl::Result<rfsim::MediumTransmitter::Transmit>& result) {
        FX_CHECK(result.is_ok()) << "MediumTransmitter.Transmit failed: "
                                 << result.error_value().FormatDescription();
        DoneFn done = std::move(pending_transmits_.front().done);
        pending_transmits_.pop_front();
        if (!pending_transmits_.empty()) {
          TransmitFront();
        }
        // Last: `done` may call Transmit() again, which must find the queue up to date.
        done(result->acks());
      });
}

void RfsimClient::on_fidl_error(fidl::UnbindInfo error) {
  FX_LOGS(FATAL) << "test.lowpan.rfsim.MediumTransmitter channel closed: "
                 << error.FormatDescription();
}

}  // namespace ot_rcp
