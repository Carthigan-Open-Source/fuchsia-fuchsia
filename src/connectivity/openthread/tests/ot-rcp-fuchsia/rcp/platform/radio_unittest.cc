// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Unit tests for the ot-rcp-fuchsia stub radio (radio.cc).
//
// The OpenThread core is not linked: the radio callbacks into the core (otPlatRadioTxStarted,
// otPlatRadioTxDone, otPlatRadioReceiveDone) are faked.

#include <lib/async-testing/test_loop.h>
#include <lib/async/cpp/task.h>
#include <lib/fit/function.h>
#include <zircon/assert.h>

#include <cstdint>
#include <cstring>
#include <optional>
#include <utility>
#include <variant>
#include <vector>

#include <gtest/gtest.h>
#include <openthread/platform/radio.h>

#include "src/connectivity/openthread/tests/ot-rcp-fuchsia/rcp/platform/ieee802154.h"
#include "src/connectivity/openthread/tests/ot-rcp-fuchsia/rcp/platform/platform.h"

namespace {

// Fake OpenThread implementation.

// A frame the radio reported with otPlatRadioReceiveDone(), copied out of the radio's buffer.
struct ReportedFrame {
  std::vector<uint8_t> psdu;
  uint8_t channel;
  int8_t rssi;
  uint8_t lqi;
  uint64_t timestamp;
  bool acked_with_frame_pending = false;

  bool operator==(const ReportedFrame&) const = default;
};

// Records the radio's calls into the (faked) OpenThread SubMac.
struct FakeSubMac {
  int tx_started_calls = 0;
  otRadioFrame* last_started_frame = nullptr;
  int tx_done_calls = 0;
  otRadioFrame* last_done_frame = nullptr;
  otRadioFrame* last_done_ack = nullptr;
  otError last_done_error = OT_ERROR_NONE;
  // Optional action run from within otPlatRadioTxDone(), to exercise re-entry into the radio the
  // way the SubMac does.
  fit::closure on_tx_done;
  std::vector<ReportedFrame> received;
};

FakeSubMac& SubMac() {
  static FakeSubMac sub_mac;
  return sub_mac;
}

}  // namespace

extern "C" {

void otPlatRadioTxStarted(otInstance* aInstance, otRadioFrame* aFrame) {
  EXPECT_NE(aInstance, nullptr);
  FakeSubMac& sub_mac = SubMac();
  sub_mac.tx_started_calls++;
  sub_mac.last_started_frame = aFrame;
  // TxStarted always precedes TxDone for the same transmission.
  EXPECT_EQ(sub_mac.tx_started_calls, sub_mac.tx_done_calls + 1);
}

void otPlatRadioTxDone(otInstance* aInstance, otRadioFrame* aFrame, otRadioFrame* aAckFrame,
                       otError aError) {
  EXPECT_NE(aInstance, nullptr);
  FakeSubMac& sub_mac = SubMac();
  sub_mac.tx_done_calls++;
  sub_mac.last_done_frame = aFrame;
  sub_mac.last_done_ack = aAckFrame;
  sub_mac.last_done_error = aError;
  if (sub_mac.on_tx_done) {
    sub_mac.on_tx_done();
  }
}

void otPlatRadioReceiveDone(otInstance* aInstance, otRadioFrame* aFrame, otError aError) {
  EXPECT_NE(aInstance, nullptr);
  EXPECT_EQ(aError, OT_ERROR_NONE);
  ASSERT_NE(aFrame, nullptr);
  SubMac().received.push_back({
      .psdu = std::vector<uint8_t>(aFrame->mPsdu, aFrame->mPsdu + aFrame->mLength),
      .channel = aFrame->mChannel,
      .rssi = aFrame->mInfo.mRxInfo.mRssi,
      .lqi = aFrame->mInfo.mRxInfo.mLqi,
      .timestamp = aFrame->mInfo.mRxInfo.mTimestamp,
      .acked_with_frame_pending = aFrame->mInfo.mRxInfo.mAckedWithFramePending,
  });
}

}  // extern "C"

namespace ot_rcp {
namespace {

constexpr uint32_t kNodeId = 7;
constexpr uint8_t kChannel = 15;

// Sequence number of the frames PrepareFrame() builds.
constexpr uint8_t kTxSeq = 0x37;

// Length of a minimal data frame: 9-byte MHR (FCF 2, sequence 1, destination PAN ID 2,
// short destination 2, short source 2) + 5-byte payload + 2-byte FCS.
constexpr uint16_t kFrameLength = 16;

// `otInstance` is only passed by platform code.
otInstance* FakeInstance() {
  static uint64_t storage;
  return reinterpret_cast<otInstance*>(&storage);
}

// A fake RadioMedium for tests that do not care about the medium.
//
// Like the real medium (RfsimClient), whose `done` runs from a FIDL reply, this fake never calls
// `done` before `Transmit` returns: it posts `done` to the dispatcher, so the medium replies on the
// next loop iteration and the test never has to drive it by hand.
//
// It never delivers frames to the radio: `SetReceiver` ignores the receiver.
class AutoReplyMedium : public RadioMedium {
 public:
  explicit AutoReplyMedium(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  void Transmit(const MediumFrame& frame, int8_t tx_power_dbm, DoneFn done) override {
    ASSERT_EQ(async::PostTask(dispatcher_, [done = std::move(done)]() mutable { done(0); }), ZX_OK);
  }
  void SetReceiver(RadioReceiver* receiver) override {}

 private:
  async_dispatcher_t* const dispatcher_;
};

class RadioTest : public ::testing::Test {
 protected:
  void SetUp() override {
    SubMac() = FakeSubMac();
    platform_.emplace(loop_.dispatcher(), kNodeId, auto_reply_medium_);
  }

  void TearDown() override { platform_.reset(); }

  // Brings the radio to the Receive state
  void EnableAndReceive() {
    ASSERT_EQ(otPlatRadioEnable(FakeInstance()), OT_ERROR_NONE);
    ASSERT_EQ(otPlatRadioReceive(FakeInstance(), kChannel), OT_ERROR_NONE);
    ASSERT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_RECEIVE);
  }

  // Fills the radio's transmit buffer with a minimal data frame (short addresses, PAN ID
  // compression) and returns it.
  otRadioFrame* PrepareFrame(bool ack_request) {
    otRadioFrame* frame = otPlatRadioGetTransmitBuffer(FakeInstance());
    frame->mChannel = kChannel;
    frame->mLength = kFrameLength;
    frame->mPsdu[0] = kFcfTypeData | kFcfPanIdCompression | (ack_request ? kFcfAckRequest : 0);
    frame->mPsdu[1] = kFcfDstAddrShort | kFcfVersion2003 | kFcfSrcAddrShort;
    frame->mPsdu[2] = kTxSeq;
    return frame;
  }

  async::TestLoop loop_;
  AutoReplyMedium auto_reply_medium_{loop_.dispatcher()};
  // Declared after `loop_` and `auto_reply_medium_` so that it is destroyed first, even if
  // TearDown() does not run.
  std::optional<Platform> platform_;
};

// State machine

TEST_F(RadioTest, StartsDisabledAndEnableMovesToSleep) {
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_DISABLED);
  EXPECT_FALSE(otPlatRadioIsEnabled(FakeInstance()));

  EXPECT_EQ(otPlatRadioEnable(FakeInstance()), OT_ERROR_NONE);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_SLEEP);
  EXPECT_TRUE(otPlatRadioIsEnabled(FakeInstance()));

  // Enabling an enabled radio keeps its current state.
  EXPECT_EQ(otPlatRadioReceive(FakeInstance(), kChannel), OT_ERROR_NONE);
  EXPECT_EQ(otPlatRadioEnable(FakeInstance()), OT_ERROR_NONE);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_RECEIVE);
}

TEST_F(RadioTest, ReceiveAndSleepRequireEnabledRadio) {
  EXPECT_EQ(otPlatRadioReceive(FakeInstance(), kChannel), OT_ERROR_INVALID_STATE);
  EXPECT_EQ(otPlatRadioSleep(FakeInstance()), OT_ERROR_INVALID_STATE);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_DISABLED);
}

TEST_F(RadioTest, SleepAndReceiveAlternate) {
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  EXPECT_EQ(otPlatRadioSleep(FakeInstance()), OT_ERROR_NONE);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_SLEEP);
  EXPECT_EQ(otPlatRadioReceive(FakeInstance(), kChannel), OT_ERROR_NONE);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_RECEIVE);
}

// Disable from Transmit is covered by DisableDuringTransmitDropsCompletion.
TEST_F(RadioTest, DisableReturnsToDisabledFromSleepAndReceive) {
  ASSERT_EQ(otPlatRadioEnable(FakeInstance()), OT_ERROR_NONE);
  ASSERT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_SLEEP);
  EXPECT_EQ(otPlatRadioDisable(FakeInstance()), OT_ERROR_NONE);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_DISABLED);
  EXPECT_FALSE(otPlatRadioIsEnabled(FakeInstance()));

  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  EXPECT_EQ(otPlatRadioDisable(FakeInstance()), OT_ERROR_NONE);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_DISABLED);
  EXPECT_FALSE(otPlatRadioIsEnabled(FakeInstance()));
}

// Transmit

TEST_F(RadioTest, TransmitRequiresReceiveState) {
  otRadioFrame* frame = PrepareFrame(/*ack_request=*/false);

  EXPECT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_INVALID_STATE);  // Disabled.
  ASSERT_EQ(otPlatRadioEnable(FakeInstance()), OT_ERROR_NONE);
  EXPECT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_INVALID_STATE);  // Sleep.

  loop_.RunUntilIdle();
  EXPECT_EQ(SubMac().tx_started_calls, 0);
  EXPECT_EQ(SubMac().tx_done_calls, 0);
}

// OpenThread always transmits the frame obtained from otPlatRadioGetTransmitBuffer().
TEST_F(RadioTest, TransmitRejectsForeignFrame) {
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  uint8_t psdu[OT_RADIO_FRAME_MAX_SIZE] = {};
  otRadioFrame foreign = {};
  foreign.mPsdu = psdu;
  foreign.mLength = kFrameLength;
  foreign.mChannel = kChannel;

  EXPECT_EQ(otPlatRadioTransmit(FakeInstance(), &foreign), OT_ERROR_INVALID_STATE);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_RECEIVE);
}

TEST_F(RadioTest, TransmitOneFrame) {
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  otRadioFrame* frame = PrepareFrame(/*ack_request=*/false);

  ASSERT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_NONE);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_TRANSMIT);
  EXPECT_EQ(SubMac().tx_started_calls, 0);
  EXPECT_EQ(SubMac().tx_done_calls, 0);

  loop_.RunUntilIdle();
  EXPECT_EQ(SubMac().tx_started_calls, 1);
  EXPECT_EQ(SubMac().last_started_frame, frame);
  EXPECT_EQ(SubMac().tx_done_calls, 1);
  EXPECT_EQ(SubMac().last_done_frame, frame);
  EXPECT_EQ(SubMac().last_done_ack, nullptr);
  EXPECT_EQ(SubMac().last_done_error, OT_ERROR_NONE);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_RECEIVE);
}

TEST_F(RadioTest, TransmitWhileTransmittingIsRejected) {
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  otRadioFrame* frame = PrepareFrame(/*ack_request=*/false);

  ASSERT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_NONE);
  EXPECT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_INVALID_STATE);

  loop_.RunUntilIdle();
  EXPECT_EQ(SubMac().tx_started_calls, 1);
  EXPECT_EQ(SubMac().tx_done_calls, 1);
}

TEST_F(RadioTest, DisableDuringTransmitDropsCompletion) {
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  otRadioFrame* frame = PrepareFrame(/*ack_request=*/false);
  ASSERT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_NONE);

  EXPECT_EQ(otPlatRadioDisable(FakeInstance()), OT_ERROR_NONE);
  loop_.RunUntilIdle();
  EXPECT_EQ(SubMac().tx_started_calls, 0);
  EXPECT_EQ(SubMac().tx_done_calls, 0);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_DISABLED);

  // The radio is usable again afterwards.
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  ASSERT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_NONE);
  loop_.RunUntilIdle();
  EXPECT_EQ(SubMac().tx_done_calls, 1);
}

TEST_F(RadioTest, TransmitFromWithinTxDoneIsAccepted) {
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  otRadioFrame* frame = PrepareFrame(/*ack_request=*/true);
  SubMac().on_tx_done = [frame] {
    if (SubMac().tx_done_calls == 1) {
      EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_RECEIVE);
      EXPECT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_NONE);
    }
  };

  ASSERT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_NONE);
  loop_.RunUntilIdle();
  EXPECT_EQ(SubMac().tx_started_calls, 2);
  EXPECT_EQ(SubMac().tx_done_calls, 2);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_RECEIVE);
}

// Interaction with the RadioMedium

// A fake RadioMedium that lets the test decide when the medium replies.
//
// `Transmit` does not call `done`: it keeps ("holds") it until the test calls `Release()`, which
// stands in for the medium's reply arriving. In between, the radio is where it would be while a
// real medium is still busy with the frame: handed over, but not acknowledged yet. A test can act
// in that window (disable the radio, destroy it, ...) and then check what the late reply does.
//
// It also counts the frames it is handed, and fails the test if the radio hands over a second
// frame before the first one's `done` has run: the radio must transmit one frame at a time.
//
// What is handed over (channel, PSDU, power) is checked end to end by
// spinel_device_server_unittest.cc; the tests here cover the timing, which cannot be controlled
// from outside.
//
// It also remembers the receiver the radio registers, so a test can deliver frames to the radio
// as the medium would (see `receiver()`).
class HoldingMedium : public RadioMedium {
 public:
  void Transmit(const MediumFrame& frame, int8_t tx_power_dbm, DoneFn done) override {
    transmissions_++;
    EXPECT_FALSE(pending_done_) << "radio transmitted again before the previous done";
    pending_done_ = std::move(done);
  }
  void SetReceiver(RadioReceiver* receiver) override { receiver_ = receiver; }

  // How many frames the radio has handed over.
  int transmissions() const { return transmissions_; }
  // Whether a frame's `done` is held, i.e. the medium has not replied yet.
  bool holding() const { return static_cast<bool>(pending_done_); }
  // The radio currently registered for received frames, or null.
  RadioReceiver* receiver() const { return receiver_; }

  // Runs the held `done`, as the medium's reply would, with `acks` nodes having acknowledged the
  // frame.
  void Release(uint32_t acks = 0) {
    ASSERT_TRUE(pending_done_) << "nothing to release";
    DoneFn done = std::move(pending_done_);
    done(acks);
  }

 private:
  int transmissions_ = 0;
  DoneFn pending_done_;
  RadioReceiver* receiver_ = nullptr;
};

// Addresses the host gives the radio in the acknowledgment tests.
constexpr otPanId kPanId = 0xface;
constexpr otShortAddress kShortAddress = 0x0001;
constexpr otExtAddress kExtAddress = {{0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88}};

// Short address of another node.
constexpr otShortAddress kOtherShortAddress = 0x0002;

// A frame for the acknowledgment tests. By default it is addressed to the radio and asks for an
// acknowledgment.
struct FrameSpec {
  uint8_t seq = 0;
  std::variant<otShortAddress, otExtAddress> dst = kShortAddress;
  bool ack_request = true;
  // The destination PAN ID.
  otPanId pan_id = kPanId;
  uint8_t type = kFcfTypeData;
  uint8_t version = kFcfVersion2003;
};

// The frame `spec` describes, from short address 0x0009, with no payload and a zero FCS.
std::vector<uint8_t> FrameTo(const FrameSpec& spec) {
  const uint8_t dst_mode =
      std::holds_alternative<otShortAddress>(spec.dst) ? kFcfDstAddrShort : kFcfDstAddrExtended;
  std::vector<uint8_t> psdu = {
      static_cast<uint8_t>(unsigned{spec.type} | kFcfPanIdCompression |
                           (spec.ack_request ? kFcfAckRequest : 0u)),
      static_cast<uint8_t>(unsigned{dst_mode} | spec.version | kFcfSrcAddrShort),
      spec.seq,
      static_cast<uint8_t>(spec.pan_id & 0xffu),
      static_cast<uint8_t>(unsigned{spec.pan_id} >> 8u),
  };
  if (const otShortAddress* dst = std::get_if<otShortAddress>(&spec.dst)) {
    psdu.insert(psdu.end(), {static_cast<uint8_t>(*dst & 0xffu), static_cast<uint8_t>(*dst >> 8u)});
  } else {
    const otExtAddress& ext = std::get<otExtAddress>(spec.dst);
    psdu.insert(psdu.end(), std::begin(ext.m8), std::end(ext.m8));
  }
  // Source address, then FCS.
  psdu.insert(psdu.end(), {0x09, 0x00, 0x00, 0x00});
  return psdu;
}

// `psdu` cut to `size` bytes.
std::vector<uint8_t> Truncated(std::vector<uint8_t> psdu, size_t size) {
  ZX_ASSERT(size < psdu.size());
  psdu.resize(size);
  return psdu;
}

class RadioMediumTest : public RadioTest {
 protected:
  void SetUp() override {
    SubMac() = FakeSubMac();
    platform_.emplace(loop_.dispatcher(), kNodeId, medium_);
  }

  // Delivers `psdu` to the radio as the medium would, and returns whether the radio acknowledged
  // it.
  bool Deliver(uint8_t channel, const std::vector<uint8_t>& psdu, int8_t rssi_dbm = -60,
               uint8_t lqi = 255) {
    ZX_ASSERT(medium_.receiver() != nullptr);
    return medium_.receiver()->HandleReceivedFrame({
        .frame = {.channel = channel, .psdu = psdu},
        .rssi_dbm = rssi_dbm,
        .lqi = lqi,
    });
  }

  // A minimal data frame (see PrepareFrame) with sequence number `seq` and a zero FCS.
  static std::vector<uint8_t> DataFrame(uint8_t seq) {
    std::vector<uint8_t> psdu(kFrameLength, 0);
    psdu[0] = kFcfTypeData | kFcfPanIdCompression;
    psdu[1] = kFcfDstAddrShort | kFcfVersion2003 | kFcfSrcAddrShort;
    psdu[2] = seq;
    return psdu;
  }

  // Gives the radio the addresses the host would, and starts a frame of `kTxSeq` and `version`
  // that asks for an acknowledgment, which the medium then holds.
  void StartTransmitWithAckRequest(uint8_t version = kFcfVersion2003) {
    otPlatRadioSetPanId(FakeInstance(), kPanId);
    otPlatRadioSetShortAddress(FakeInstance(), kShortAddress);
    otPlatRadioSetExtendedAddress(FakeInstance(), &kExtAddress);
    ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
    otRadioFrame* frame = PrepareFrame(/*ack_request=*/true);
    frame->mPsdu[1] = static_cast<uint8_t>(unsigned{kFcfDstAddrShort} | version | kFcfSrcAddrShort);
    ASSERT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_NONE);
    loop_.RunUntilIdle();
    ASSERT_TRUE(medium_.holding());
  }

  // Outlives `platform_`, which TearDown() resets.
  HoldingMedium medium_;
};

// TxDone is the medium's reply: it does not come before the medium has run `done`, and the radio
// stays in Transmit (refusing another frame) until then.
TEST_F(RadioMediumTest, TxDoneWaitsForMedium) {
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  otRadioFrame* frame = PrepareFrame(/*ack_request=*/false);
  ASSERT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_NONE);
  loop_.RunUntilIdle();

  EXPECT_EQ(medium_.transmissions(), 1);
  EXPECT_TRUE(medium_.holding());
  EXPECT_EQ(SubMac().tx_started_calls, 1);
  EXPECT_EQ(SubMac().tx_done_calls, 0);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_TRANSMIT);
  EXPECT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_INVALID_STATE);

  ASSERT_NO_FATAL_FAILURE(medium_.Release());
  EXPECT_EQ(SubMac().tx_done_calls, 1);
  EXPECT_EQ(SubMac().last_done_frame, frame);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_RECEIVE);

  // And the next frame goes out.
  ASSERT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_NONE);
  loop_.RunUntilIdle();
  EXPECT_EQ(medium_.transmissions(), 2);
  ASSERT_NO_FATAL_FAILURE(medium_.Release());
  EXPECT_EQ(SubMac().tx_done_calls, 2);
}

// Disable() during a transmission drops it, whether the transmit task has not run yet or the
// medium already holds the frame: the medium does not see the frame in the first case, the late
// `done` reports no TxDone in the second, and neither disturbs the transmission after it.
TEST_F(RadioMediumTest, DisableDuringTransmitDropsTheFrameAndItsCompletion) {
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  otRadioFrame* frame = PrepareFrame(/*ack_request=*/false);

  // Disabled before the transmit task runs: the frame never reaches the medium.
  ASSERT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_NONE);
  ASSERT_EQ(otPlatRadioDisable(FakeInstance()), OT_ERROR_NONE);
  loop_.RunUntilIdle();
  EXPECT_EQ(medium_.transmissions(), 0);
  EXPECT_EQ(SubMac().tx_done_calls, 0);

  // Disabled while the medium holds the frame: its late `done` reports nothing.
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  ASSERT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_NONE);
  loop_.RunUntilIdle();
  EXPECT_EQ(medium_.transmissions(), 1);
  ASSERT_TRUE(medium_.holding());
  ASSERT_EQ(otPlatRadioDisable(FakeInstance()), OT_ERROR_NONE);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_DISABLED);
  ASSERT_NO_FATAL_FAILURE(medium_.Release());  // The medium replies to the abandoned frame.
  EXPECT_EQ(SubMac().tx_done_calls, 0);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_DISABLED);

  // A new transmission has its own completion. The abandoned one had a TxStarted and, correctly,
  // no TxDone; reset the fake so its started/done pairing check applies to the new one only.
  SubMac() = FakeSubMac();
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  ASSERT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_NONE);
  loop_.RunUntilIdle();
  EXPECT_EQ(medium_.transmissions(), 2);
  ASSERT_NO_FATAL_FAILURE(medium_.Release());
  EXPECT_EQ(SubMac().tx_done_calls, 1);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_RECEIVE);
}

// The medium's `done` arriving after the radio is gone (the platform is re-created on every reset)
// must be harmless.
TEST_F(RadioMediumTest, MediumDoneAfterRadioDestroyedIsIgnored) {
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  otRadioFrame* frame = PrepareFrame(/*ack_request=*/false);
  ASSERT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_NONE);
  loop_.RunUntilIdle();
  ASSERT_TRUE(medium_.holding());

  platform_.reset();
  ASSERT_NO_FATAL_FAILURE(medium_.Release());
  EXPECT_EQ(SubMac().tx_done_calls, 0);
}

// After a transmission the radio keeps receiving on the frame's channel, whatever channel it
// received on before.
TEST_F(RadioMediumTest, ReceivesOnTransmitChannelAfterTxDone) {
  ASSERT_EQ(otPlatRadioEnable(FakeInstance()), OT_ERROR_NONE);
  ASSERT_EQ(otPlatRadioReceive(FakeInstance(), kChannel + 1), OT_ERROR_NONE);

  otRadioFrame* frame = PrepareFrame(/*ack_request=*/false);
  ASSERT_EQ(frame->mChannel, kChannel);
  ASSERT_EQ(otPlatRadioTransmit(FakeInstance(), frame), OT_ERROR_NONE);
  loop_.RunUntilIdle();
  ASSERT_NO_FATAL_FAILURE(medium_.Release());
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_RECEIVE);

  Deliver(kChannel + 1, DataFrame(/*seq=*/1));
  EXPECT_TRUE(SubMac().received.empty());
  Deliver(kChannel, DataFrame(/*seq=*/2));
  EXPECT_EQ(SubMac().received.size(), 1u);
}

// OpenThread's SubMac may switch the receive channel from within otPlatRadioTxDone(); TxDone must
// not overwrite that switch with the transmitted frame's channel.
TEST_F(RadioMediumTest, ReceiveFromWithinTxDoneSwitchesChannel) {
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  SubMac().on_tx_done = [] {
    EXPECT_EQ(otPlatRadioReceive(FakeInstance(), kChannel + 2), OT_ERROR_NONE);
  };

  ASSERT_EQ(otPlatRadioTransmit(FakeInstance(), PrepareFrame(/*ack_request=*/false)),
            OT_ERROR_NONE);
  loop_.RunUntilIdle();
  ASSERT_NO_FATAL_FAILURE(medium_.Release());

  Deliver(kChannel, DataFrame(/*seq=*/1));
  EXPECT_TRUE(SubMac().received.empty());
  Deliver(kChannel + 2, DataFrame(/*seq=*/2));
  EXPECT_EQ(SubMac().received.size(), 1u);
}

// The radio is the medium's receiver for as long as it exists.
TEST_F(RadioMediumTest, RadioIsReceiverWhileItExists) {
  EXPECT_EQ(medium_.receiver(), &Platform::Get().radio());
  platform_.reset();
  EXPECT_EQ(medium_.receiver(), nullptr);
}

TEST_F(RadioMediumTest, ReceivedFrameIsReportedWhileReceivingOnItsChannel) {
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  loop_.AdvanceTimeByEpsilon();
  const uint64_t now = Platform::Get().NowMicros();
  const std::vector<uint8_t> psdu = DataFrame(/*seq=*/7);
  // Not acknowledged: the frame does not ask for an acknowledgment.
  EXPECT_FALSE(Deliver(kChannel, psdu, /*rssi_dbm=*/-42, /*lqi=*/200));

  EXPECT_EQ(SubMac().received, (std::vector<ReportedFrame>{{
                                   .psdu = psdu,
                                   .channel = kChannel,
                                   .rssi = -42,
                                   .lqi = 200,
                                   .timestamp = now,
                               }}));
}

TEST_F(RadioMediumTest, ReceivedFrameIsDroppedUnlessReceivingOnItsChannel) {
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  const std::vector<uint8_t> psdu = DataFrame(/*seq=*/7);

  Deliver(kChannel + 1, psdu);  // Another channel.

  ASSERT_EQ(otPlatRadioSleep(FakeInstance()), OT_ERROR_NONE);
  Deliver(kChannel, psdu);  // Asleep with receive_channel_ == kChannel.

  ASSERT_EQ(otPlatRadioDisable(FakeInstance()), OT_ERROR_NONE);
  Deliver(kChannel, psdu);  // Disabled with receive_channel_ == kChannel.

  EXPECT_TRUE(SubMac().received.empty());
}

TEST_F(RadioMediumTest, ReceivedFrameIsFilteredByTypeAndLength) {
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());
  // Dropped: Imm-Ack (frame type 2), too short (< 5 bytes), and oversized (> 127 bytes).
  Deliver(kChannel, {0x02, 0x00, 0x07, 0x00, 0x00});
  Deliver(kChannel, {});
  Deliver(kChannel, {0x41, 0x88, 0x01, 0x00});
  Deliver(kChannel, std::vector<uint8_t>(OT_RADIO_FRAME_MAX_SIZE + 1, kFcfTypeData));
  EXPECT_TRUE(SubMac().received.empty());

  // Accepted: shortest (5 bytes: FCF 2, sequence 1, FCS 2) and longest (127 bytes) PSDUs.
  const std::vector<uint8_t> min_psdu = {kFcfTypeData, 0x00, 0x09, 0x00, 0x00};
  std::vector<uint8_t> max_psdu = DataFrame(/*seq=*/10);
  max_psdu.resize(OT_RADIO_FRAME_MAX_SIZE, 0xab);
  Deliver(kChannel, min_psdu);
  Deliver(kChannel, max_psdu);
  ASSERT_EQ(SubMac().received.size(), 2u);
  EXPECT_EQ(SubMac().received[0].psdu, min_psdu);
  EXPECT_EQ(SubMac().received[1].psdu, max_psdu);
}

// Every received frame is passed up, but only a 2003/2006 data or MAC command frame that asks for
// an acknowledgment and is addressed to this radio alone is acknowledged, always with Frame
// Pending set: the radio has no source match table.
TEST_F(RadioMediumTest, AcknowledgesFramesAddressedToIt) {
  otPlatRadioSetPanId(FakeInstance(), kPanId);
  otPlatRadioSetShortAddress(FakeInstance(), kShortAddress);
  otPlatRadioSetExtendedAddress(FakeInstance(), &kExtAddress);
  ASSERT_NO_FATAL_FAILURE(EnableAndReceive());

  const struct {
    const char* name;
    std::vector<uint8_t> frame;
    bool acked;
  } cases[] = {
      {.name = "short address", .frame = FrameTo({.seq = 0x01}), .acked = true},
      {
          .name = "extended address",
          .frame = FrameTo({.seq = 0x05, .dst = kExtAddress}),
          .acked = true,
      },
      {
          .name = "broadcast PAN ID",
          .frame = FrameTo({.seq = 0x02, .pan_id = OT_PANID_BROADCAST}),
          .acked = true,
      },
      {
          .name = "2006 frame",
          .frame = FrameTo({.seq = 0x03, .version = kFcfVersion2006}),
          .acked = true,
      },
      {
          .name = "MAC command",
          .frame = FrameTo({.seq = 0x04, .type = kFcfTypeCommand}),
          .acked = true,
      },
      {
          .name = "no acknowledgment requested",
          .frame = FrameTo({.seq = 0x06, .ack_request = false}),
      },
      {.name = "another node", .frame = FrameTo({.seq = 0x07, .dst = kOtherShortAddress})},
      {.name = "another PAN", .frame = FrameTo({.seq = 0x08, .pan_id = 0x1234})},
      {
          .name = "broadcast",
          .frame = FrameTo({.seq = 0x09, .dst = otShortAddress{OT_RADIO_BROADCAST_SHORT_ADDR}}),
      },
      {.name = "2015 frame", .frame = FrameTo({.seq = 0x0a, .version = kFcfVersion2015})},
      // Too short for the destination address and an FCS.
      {.name = "truncated short address", .frame = Truncated(FrameTo({.seq = 0x0e}), 8)},
      {
          .name = "truncated extended address",
          .frame = Truncated(FrameTo({.seq = 0x0f, .dst = kExtAddress}), 14),
      },
  };
  for (const auto& c : cases) {
    SCOPED_TRACE(c.name);
    EXPECT_EQ(Deliver(kChannel, c.frame), c.acked);
    ASSERT_FALSE(SubMac().received.empty());
    EXPECT_EQ(SubMac().received.back().psdu, c.frame);
    EXPECT_EQ(SubMac().received.back().acked_with_frame_pending, c.acked);
  }
  // Acknowledgments go back in the replies to the medium, not over the air.
  EXPECT_EQ(medium_.transmissions(), 0);
}

// See otPlatRadioEnableSrcMatch().
TEST_F(RadioTest, HasNoSourceMatchTable) {
  EXPECT_EQ(otPlatRadioAddSrcMatchShortEntry(FakeInstance(), kShortAddress), OT_ERROR_NO_BUFS);
  EXPECT_EQ(otPlatRadioAddSrcMatchExtEntry(FakeInstance(), &kExtAddress), OT_ERROR_NO_BUFS);
}

// A frame that asks for an acknowledgment succeeds when the medium reports that a node
// acknowledged it, with the Imm-Ack that node would have sent.
TEST_F(RadioMediumTest, AcknowledgedTransmitSucceedsWithImmAck) {
  ASSERT_NO_FATAL_FAILURE(StartTransmitWithAckRequest());
  ASSERT_NO_FATAL_FAILURE(medium_.Release(/*acks=*/1));
  EXPECT_EQ(SubMac().tx_done_calls, 1);
  EXPECT_EQ(SubMac().last_done_error, OT_ERROR_NONE);
  ASSERT_NE(SubMac().last_done_ack, nullptr);
  const otRadioFrame& ack = *SubMac().last_done_ack;
  EXPECT_EQ(
      std::vector<uint8_t>(ack.mPsdu, ack.mPsdu + ack.mLength),
      (std::vector<uint8_t>{kFcfTypeAck | kFcfFramePending, kFcfVersion2003, kTxSeq, 0x00, 0x00}));
  EXPECT_EQ(ack.mChannel, kChannel);
  // The radio cannot measure the acknowledging node's signal.
  EXPECT_EQ(ack.mInfo.mRxInfo.mRssi, OT_RADIO_RSSI_INVALID);
  EXPECT_EQ(ack.mInfo.mRxInfo.mLqi, OT_RADIO_LQI_NONE);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_RECEIVE);
}

TEST_F(RadioMediumTest, UnacknowledgedTransmitFailsWithNoAck) {
  ASSERT_NO_FATAL_FAILURE(StartTransmitWithAckRequest());
  ASSERT_NO_FATAL_FAILURE(medium_.Release(/*acks=*/0));
  EXPECT_EQ(SubMac().tx_done_calls, 1);
  EXPECT_EQ(SubMac().last_done_error, OT_ERROR_NO_ACK);
  EXPECT_EQ(SubMac().last_done_ack, nullptr);
  EXPECT_EQ(otPlatRadioGetState(FakeInstance()), OT_RADIO_STATE_RECEIVE);
}

// While transmitting, the radio receives, and acknowledges, frames on the transmit channel, so that
// two nodes transmitting to each other at once acknowledge each other.
TEST_F(RadioMediumTest, AcknowledgesOnTransmitChannelWhileTransmitting) {
  ASSERT_NO_FATAL_FAILURE(StartTransmitWithAckRequest());
  EXPECT_FALSE(Deliver(kChannel + 1, FrameTo({.seq = 0x51})));
  EXPECT_TRUE(Deliver(kChannel, FrameTo({.seq = 0x52})));
  ASSERT_EQ(SubMac().received.size(), 1u);
  EXPECT_EQ(SubMac().received[0].psdu, FrameTo({.seq = 0x52}));
  EXPECT_EQ(SubMac().tx_done_calls, 0);
  ASSERT_NO_FATAL_FAILURE(medium_.Release(/*acks=*/1));
  EXPECT_EQ(SubMac().last_done_error, OT_ERROR_NONE);
}

}  // namespace
}  // namespace ot_rcp
