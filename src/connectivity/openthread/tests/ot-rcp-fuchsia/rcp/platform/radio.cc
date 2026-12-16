// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/openthread/tests/ot-rcp-fuchsia/rcp/platform/radio.h"

#include <endian.h>
#include <lib/syslog/cpp/macros.h>
#include <zircon/assert.h>
#include <zircon/status.h>

#include <algorithm>
#include <array>
#include <cstring>
#include <memory>
#include <optional>
#include <span>
#include <utility>
#include <variant>

#include <openthread/platform/radio.h>

#include "src/connectivity/openthread/tests/ot-rcp-fuchsia/rcp/platform/ieee802154.h"
#include "src/connectivity/openthread/tests/ot-rcp-fuchsia/rcp/platform/platform.h"

namespace ot_rcp {
namespace {

// Frame control field (2), sequence number (1), and FCS (2): the shortest frame worth looking at,
// an Imm-Ack.
constexpr size_t kMinFrameLength = Radio::kImmAckLength;
constexpr size_t kSequenceOffset = 2;
// In a 2003/2006 frame with a destination address, the destination PAN ID follows the sequence
// number, and the destination address follows it: PAN ID compression only omits the source PAN ID.
constexpr size_t kDstPanIdOffset = 3;
constexpr size_t kDstAddrOffset = 5;
constexpr size_t kFcsSize = 2;

uint16_t ReadLittleEndian16(const uint8_t* bytes) {
  return static_cast<uint16_t>(unsigned{bytes[0]} | (unsigned{bytes[1]} << 8u));
}

// The start of an IEEE 802.15.4 frame, as far as acknowledgments are concerned. Refers to the PSDU
// it was parsed from, which must outlive it.
class FrameHeader {
 public:
  // The destination of a frame.
  struct Destination {
    otPanId pan_id;
    std::variant<otShortAddress, otExtAddress> address;  // The extended address is little-endian.
  };

  // Fails if `psdu` is too short to hold a frame control field, a sequence number and an FCS.
  static std::optional<FrameHeader> Parse(std::span<const uint8_t> psdu) {
    if (psdu.size() < kMinFrameLength) {
      return std::nullopt;
    }
    return FrameHeader(psdu);
  }

  uint8_t type() const { return psdu_[0] & kFcfTypeMask; }
  uint8_t version() const { return psdu_[1] & kFcfVersionMask; }
  uint8_t sequence() const { return psdu_[kSequenceOffset]; }
  bool ack_requested() const { return (psdu_[0] & kFcfAckRequest) != 0; }

  // Whether an acknowledgment of the frame would be an Imm-Ack: it asks for one, and is not a 2015
  // frame, which needs an Enh-Ack (not supported yet). Both ends use it, so that a transmitter
  // reports an Imm-Ack only for a frame a receiver would acknowledge.
  bool expects_imm_ack() const { return ack_requested() && version() != kFcfVersion2015; }

  // The destination PAN ID and short or extended address, if the frame has both. Only for
  // 2003/2006 frames: 2015 frames place the PAN IDs by other rules.
  std::optional<Destination> destination() const {
    const uint8_t mode = psdu_[1] & kFcfDstAddrModeMask;
    if (mode != kFcfDstAddrShort && mode != kFcfDstAddrExtended) {
      return std::nullopt;
    }
    const size_t size = mode == kFcfDstAddrShort ? sizeof(otShortAddress) : OT_EXT_ADDRESS_SIZE;
    if (psdu_.size() < kDstAddrOffset + size + kFcsSize) {
      return std::nullopt;
    }
    Destination destination = {.pan_id = ReadLittleEndian16(&psdu_[kDstPanIdOffset])};
    if (mode == kFcfDstAddrShort) {
      destination.address = ReadLittleEndian16(&psdu_[kDstAddrOffset]);
    } else {
      otExtAddress extended_address;
      memcpy(extended_address.m8, &psdu_[kDstAddrOffset], OT_EXT_ADDRESS_SIZE);
      destination.address = extended_address;
    }
    return destination;
  }

 private:
  explicit FrameHeader(std::span<const uint8_t> psdu) : psdu_(psdu) {}

  std::span<const uint8_t> psdu_;
};

// Whether a radio with `config` acknowledges `frame`: a 2003/2006 data or MAC command frame that
// asks for an acknowledgment and is addressed to that radio alone.
bool ShouldAck(const FrameHeader& frame, const Radio::Config& config) {
  if ((frame.type() != kFcfTypeData && frame.type() != kFcfTypeCommand) ||
      !frame.expects_imm_ack()) {
    return false;
  }
  const std::optional<FrameHeader::Destination> destination = frame.destination();
  if (!destination.has_value() ||
      (destination->pan_id != OT_PANID_BROADCAST && destination->pan_id != config.pan_id)) {
    return false;
  }
  if (const otExtAddress* extended = std::get_if<otExtAddress>(&destination->address)) {
    return memcmp(extended->m8, config.extended_address.m8, OT_EXT_ADDRESS_SIZE) == 0;
  }
  const otShortAddress short_address = std::get<otShortAddress>(destination->address);
  return short_address == config.short_address && short_address != OT_RADIO_BROADCAST_SHORT_ADDR &&
         short_address != OT_RADIO_INVALID_SHORT_ADDR;
}

// The Imm-Ack of `frame`, which echoes its frame version and sequence number, with Frame Pending
// set (see otPlatRadioEnableSrcMatch()). Its FCS is left zero: nothing in OpenThread or the
// medium checks it.
std::array<uint8_t, Radio::kImmAckLength> ImmAckFor(const FrameHeader& frame) {
  return {
      kFcfTypeAck | kFcfFramePending, frame.version(), frame.sequence(), 0, 0,
  };
}

}  // namespace

Radio::Radio(async_dispatcher_t* dispatcher, RadioMedium& medium)
    : dispatcher_(dispatcher), medium_(medium) {
  tx_frame_.mPsdu = tx_psdu_;
  tx_task_.set_handler([this] { CompleteTransmit(); });
  medium_.SetReceiver(this);
}

Radio::~Radio() { medium_.SetReceiver(nullptr); }

void Radio::GetIeeeEui64(uint8_t* eui64) const {
  // The EUI-64 is laid out most significant byte first.
  const uint64_t eui64_be = htobe64(Platform::Get().eui64());
  static_assert(sizeof(eui64_be) == OT_EXT_ADDRESS_SIZE);
  memcpy(eui64, &eui64_be, sizeof(eui64_be));
}

// The radio reports whether a transmitted frame was acknowledged itself, from the medium's reply,
// so SubMac must not apply its own acknowledgment timeout (`SubMac::kAckTimeout`), which a delivery
// through the medium can exceed.
otRadioCaps Radio::GetCaps() const { return OT_RADIO_CAPS_ACK_TIMEOUT; }

otError Radio::Enable() {
  if (config_.state == OT_RADIO_STATE_DISABLED) {
    config_.state = OT_RADIO_STATE_SLEEP;
  }
  return OT_ERROR_NONE;
}

otError Radio::Disable() {
  AbortTransmit();
  config_.state = OT_RADIO_STATE_DISABLED;
  instance_ = nullptr;
  return OT_ERROR_NONE;
}

otError Radio::Sleep() {
  if (config_.state == OT_RADIO_STATE_DISABLED) {
    return OT_ERROR_INVALID_STATE;
  }
  if (config_.state == OT_RADIO_STATE_TRANSMIT) {
    return OT_ERROR_BUSY;
  }
  config_.state = OT_RADIO_STATE_SLEEP;
  return OT_ERROR_NONE;
}

otError Radio::Receive(otInstance* instance, uint8_t channel) {
  ZX_ASSERT(instance != nullptr);
  if (config_.state == OT_RADIO_STATE_DISABLED || config_.state == OT_RADIO_STATE_TRANSMIT) {
    return OT_ERROR_INVALID_STATE;
  }
  instance_ = instance;
  receive_channel_ = channel;
  config_.state = OT_RADIO_STATE_RECEIVE;
  return OT_ERROR_NONE;
}

otError Radio::Transmit(otInstance* instance, otRadioFrame* frame) {
  ZX_ASSERT(instance != nullptr);
  if (config_.state != OT_RADIO_STATE_RECEIVE || frame != &tx_frame_) {
    return OT_ERROR_INVALID_STATE;
  }
  zx_status_t status = tx_task_.Post(dispatcher_);
  if (status != ZX_OK) {
    FX_LOGS(ERROR) << "Failed to post radio transmit task: " << zx_status_get_string(status);
    return OT_ERROR_FAILED;
  }
  config_.state = OT_RADIO_STATE_TRANSMIT;
  tx_instance_ = instance;
  return OT_ERROR_NONE;
}

bool Radio::HandleReceivedFrame(const ReceivedFrame& received) {
  const uint8_t channel = received.frame.channel;
  const std::span<const uint8_t> psdu = received.frame.psdu;
  // The radio listens in Receive, and keeps listening while it transmits, on the transmit channel:
  // otherwise two nodes transmitting to each other at the same time would drop each other's
  // frames, and both fail with NO_ACK.
  const bool transmitting = config_.state == OT_RADIO_STATE_TRANSMIT;
  const bool listening = config_.state == OT_RADIO_STATE_RECEIVE || transmitting;
  const uint8_t listen_channel = transmitting ? tx_frame_.mChannel : receive_channel_;
  if (!listening || channel != listen_channel) {
    // OpenThread has the receiver off (Sleep, Disabled) or tuned to another channel, so the frame
    // is not heard, as on a real radio, and so not acknowledged. The host discards the frames it
    // gets while it has the radio asleep anyway (`RadioSpinel::RadioReceive()`), so acknowledging
    // them would report deliveries that did not happen.
    //
    // A node that keeps its receiver on when idle listens on its network's channel from the moment
    // it joins the network, except while OpenThread tunes to other channels: scans, and the channel
    // monitor's sample of a few channels every few seconds. A frame addressed to this radio that
    // is dropped makes its sender fail with NO_ACK and retransmit, hence the warning.
    const std::optional<FrameHeader> header = FrameHeader::Parse(psdu);
    if (header.has_value() && ShouldAck(*header, config_)) {
      FX_LOGS(WARNING) << "Dropping a frame addressed to this radio, whose sender gets NO_ACK: "
                       << psdu.size() << " bytes on channel " << static_cast<int>(channel)
                       << ", radio state " << static_cast<int>(config_.state)
                       << ", receive channel " << static_cast<int>(listen_channel);
    } else {
      FX_LOGS(DEBUG) << "Not receiving on channel " << static_cast<int>(channel) << ": dropping a "
                     << psdu.size() << " byte frame";
    }
    return false;
  }
  const std::optional<FrameHeader> header = FrameHeader::Parse(psdu);
  if (!header.has_value() || psdu.size() > OT_RADIO_FRAME_MAX_SIZE) {
    FX_LOGS(WARNING) << "Dropping a received frame of invalid length " << psdu.size();
    return false;
  }
  if (header->type() == kFcfTypeAck) {
    // Acknowledgments do not cross the medium: transmitters learn them from
    // `MediumTransmitter.Transmit`.
    FX_LOGS(DEBUG) << "Dropping a received acknowledgment";
    return false;
  }

  ZX_ASSERT(instance_ != nullptr);
  std::ranges::copy(psdu, rx_psdu_);
  // Always with Frame Pending: see otPlatRadioEnableSrcMatch().
  const bool acked = ShouldAck(*header, config_);
  // Assigned whole, so that nothing is left over from the previous frame.
  rx_frame_ = {
      .mPsdu = rx_psdu_,
      .mLength = static_cast<uint16_t>(psdu.size()),
      .mChannel = channel,
      .mInfo =
          {
              .mRxInfo =
                  {
                      .mTimestamp = Platform::Get().NowMicros(),
                      .mRssi = received.rssi_dbm,
                      .mLqi = received.lqi,
                      .mAckedWithFramePending = acked,
                  },
          },
  };
  otPlatRadioReceiveDone(instance_, &rx_frame_, OT_ERROR_NONE);
  return acked;
}

otError Radio::GetCoexMetrics(otRadioCoexMetrics* metrics) const {
  if (metrics == nullptr) {
    return OT_ERROR_INVALID_ARGS;
  }
  memset(metrics, 0, sizeof(*metrics));
  return OT_ERROR_NONE;
}

otError Radio::SetCoexEnabled(bool enabled) {
  config_.coex_enabled = enabled;
  return OT_ERROR_NONE;
}

otError Radio::GetTransmitPower(int8_t* power) const {
  if (power == nullptr) {
    return OT_ERROR_INVALID_ARGS;
  }
  *power = config_.tx_power;
  return OT_ERROR_NONE;
}

otError Radio::SetTransmitPower(int8_t power) {
  config_.tx_power = power;
  return OT_ERROR_NONE;
}

otError Radio::GetCcaEnergyDetectThreshold(int8_t* threshold) const {
  if (threshold == nullptr) {
    return OT_ERROR_INVALID_ARGS;
  }
  *threshold = config_.cca_threshold;
  return OT_ERROR_NONE;
}

otError Radio::SetCcaEnergyDetectThreshold(int8_t threshold) {
  config_.cca_threshold = threshold;
  return OT_ERROR_NONE;
}

void Radio::AbortTransmit() {
  tx_task_.Cancel();
  tx_instance_ = nullptr;
  // Expire the token so the medium's pending `done` callback for this transmission, if any, is
  // ignored.
  tx_token_.reset();
}

void Radio::CompleteTransmit() {
  otInstance* instance = tx_instance_;
  otRadioFrame* frame = &tx_frame_;
  if (instance == nullptr || config_.state != OT_RADIO_STATE_TRANSMIT) {
    return;
  }

  otPlatRadioTxStarted(instance, frame);

  tx_token_ = std::make_shared<TxToken>();
  ZX_ASSERT_MSG(frame->mLength <= OT_RADIO_FRAME_MAX_SIZE, "frame length %u exceeds %d",
                frame->mLength, OT_RADIO_FRAME_MAX_SIZE);
  // The medium calls `done` on a later loop iteration, and the completion is reported from
  // OnMediumDone.
  medium_.Transmit({.channel = frame->mChannel, .psdu = {frame->mPsdu, frame->mLength}},
                   config_.tx_power,
                   [this, token = std::weak_ptr<TxToken>(tx_token_)](uint32_t acks) {
                     // `tx_token_` holds the only strong reference to the token, and everything
                     // runs on one dispatcher. An expired token means the transmission was
                     // aborted or the radio destroyed, so `this` must not be touched.
                     if (std::shared_ptr<TxToken> alive = token.lock()) {
                       OnMediumDone(alive, acks);
                     }
                   });
}

void Radio::OnMediumDone(const std::shared_ptr<TxToken>& token, uint32_t acks) {
  // A token is replaced only after the previous one was released by completion or abort, so a
  // live token is always the current one.
  ZX_ASSERT(token != nullptr);
  ZX_ASSERT(token == tx_token_);
  tx_token_.reset();

  otInstance* instance = tx_instance_;
  otRadioFrame* frame = &tx_frame_;
  ZX_ASSERT(instance != nullptr);
  ZX_ASSERT_MSG(config_.state == OT_RADIO_STATE_TRANSMIT, "radio state %d",
                static_cast<int>(config_.state));
  // A frame that asks for an acknowledgment fails unless some node acknowledged it. A 2015 frame
  // always fails, since it would need an Enh-Ack, which is not supported yet.
  //
  // The acknowledgment reported to OpenThread is synthesized here, not received: no acknowledgment
  // frame crosses the medium, so that the radio layer (acknowledgment frames and their timing)
  // need not be simulated. This relies on every node on the medium being an ot-rcp-fuchsia, which
  // does the same: it answers the medium's delivery with whether it acknowledges the frame (see
  // HandleReceivedFrame()), and drops acknowledgment frames.
  const std::optional<FrameHeader> header = FrameHeader::Parse({frame->mPsdu, frame->mLength});
  otRadioFrame* ack = nullptr;
  otError error = OT_ERROR_NONE;
  if (header.has_value() && header->ack_requested()) {
    if (header->expects_imm_ack() && acks > 0) {
      std::ranges::copy(ImmAckFor(*header), ack_psdu_);
      // Assigned whole, so that nothing is left over from the previous acknowledgment. The radio
      // cannot measure the signal of the node that acknowledged, so the RSSI is invalid, and
      // OpenThread takes the neighbor's link quality only from the frames it receives from it.
      ack_frame_ = {
          .mPsdu = ack_psdu_,
          .mLength = kImmAckLength,
          .mChannel = frame->mChannel,
          .mInfo =
              {
                  .mRxInfo =
                      {
                          .mTimestamp = Platform::Get().NowMicros(),
                          .mRssi = OT_RADIO_RSSI_INVALID,
                          .mLqi = OT_RADIO_LQI_NONE,
                      },
              },
      };
      ack = &ack_frame_;
    } else {
      error = OT_ERROR_NO_ACK;
    }
  }
  // Move to Receive, on the channel just transmitted on, before reporting completion: OpenThread
  // may start another transmission, or switch channel, from within `otPlatRadioTxDone()`. The RCP's
  // SubMac expects the radio to stay on the transmit channel, and switches to the frame's
  // `mRxChannelAfterTxDone` itself, only when it differs (see `SubMac::HandleTransmitDone()`).
  receive_channel_ = frame->mChannel;
  config_.state = OT_RADIO_STATE_RECEIVE;
  tx_instance_ = nullptr;
  otPlatRadioTxDone(instance, frame, ack, error);
}

}  // namespace ot_rcp
