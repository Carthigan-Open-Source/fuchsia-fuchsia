// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/power/drivers/fusb302/fusb302-fifos.h"

#include <fidl/fuchsia.hardware.i2c/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/mock-i2c/mock-i2c-gtest.h>
#include <lib/stdcompat/span.h>
#include <lib/zx/result.h>
#include <zircon/errors.h>

#include <cstdint>
#include <optional>
#include <utility>

#include <gtest/gtest.h>

#include "src/devices/power/drivers/fusb302/usb-pd-defs.h"
#include "src/devices/power/drivers/fusb302/usb-pd-message-type.h"
#include "src/devices/power/drivers/fusb302/usb-pd-message.h"
#include "src/lib/testing/predicates/status.h"

namespace fusb302 {

namespace {

// Register addresses from Table 16 "Register Definitions" on page 18 of the
// Rev 5 datasheet.
constexpr int kControl1Address = 0x07;
constexpr int kFifosAddress = 0x43;
constexpr int kStatus0Address = 0x40;
constexpr int kStatus1Address = 0x41;

// Tokens from Table 41 "Tokens used in TxFIFO" on page 29 of the Rev 5
// datasheet.
const uint8_t kTxOnTxToken = 0xa1;
const uint8_t kSync1TxToken = 0x12;
const uint8_t kSync2TxToken = 0x13;
// const uint8_t kSync3TxToken = 0x1b;
// const uint8_t kReset1TxToken = 0x15;
// const uint8_t kReset2TxToken = 0x16;
const uint8_t kPackSymTxToken = 0x80;
const uint8_t kJamCrcTxToken = 0xff;
const uint8_t kEopTxToken = 0x14;
const uint8_t kTxOffTxToken = 0xfe;

// Tokens from Table 42 "Tokens used in RxFIFO" on page 29 of the Rev 5
// datasheet.
constexpr uint8_t kSopRxToken = 0b1110'0000;
constexpr uint8_t kSopPrimeRxToken = 0b1100'0000;

class Fusb302FifosTest : public ::testing::Test {
 public:
  void SetUp() override {
    auto endpoints = fidl::Endpoints<fuchsia_hardware_i2c::Device>::Create();
    mock_i2c_client_ = std::move(endpoints.client);

    EXPECT_OK(loop_.StartThread());
    fidl::BindServer<fuchsia_hardware_i2c::Device>(loop_.dispatcher(), std::move(endpoints.server),
                                                   &mock_i2c_);

    fifos_.emplace(mock_i2c_client_);
  }

  void TearDown() override { mock_i2c_.VerifyAndClear(); }

 protected:
  void MockReceiveFifoEmpty() { mock_i2c_.ExpectWrite({kStatus1Address}).ExpectReadStop({0x20}); }

  void MockReceiveFifoNotEmpty() {
    mock_i2c_.ExpectWrite({kStatus1Address}).ExpectReadStop({0x00});
  }

  void MockTransmitFifoEmpty() { mock_i2c_.ExpectWrite({kStatus1Address}).ExpectReadStop({0x08}); }

  void MockNoBmcTransmissionDetected() {
    mock_i2c_.ExpectWrite({kStatus0Address}).ExpectReadStop({0x80});
  }

  void MockFlushReceiveFifo(uint8_t control1_value = 0x00) {
    mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({control1_value});
    mock_i2c_.ExpectWriteStop({kControl1Address, static_cast<uint8_t>(control1_value | 0x04)});
    mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({control1_value});
  }

  fdf_testing::ScopedGlobalLogger logger_;
  async::Loop loop_{&kAsyncLoopConfigNeverAttachToThread};
  mock_i2c::MockI2cGtest mock_i2c_;
  fidl::ClientEnd<fuchsia_hardware_i2c::Device> mock_i2c_client_;
  std::optional<Fusb302Fifos> fifos_;
};

TEST_F(Fusb302FifosTest, TransmitMessageEncodingForControlMessage) {
  MockTransmitFifoEmpty();
  MockNoBmcTransmissionDetected();

  mock_i2c_.ExpectWriteStop({
      kFifosAddress,
      kSync1TxToken,
      kSync1TxToken,
      kSync1TxToken,
      kSync2TxToken,  // Preamble
      kPackSymTxToken | 2,
      0x61,
      0x05,  // Packet data
      kJamCrcTxToken,
      kEopTxToken,
      kTxOffTxToken,
      kTxOnTxToken,  // Trailer
  });

  usb_pd::Message good_crc(usb_pd::MessageType::kGoodCrc, usb_pd::MessageId(2),
                           usb_pd::PowerRole::kSource, usb_pd::SpecRevision::kRev2,
                           usb_pd::DataRole::kDownstreamFacingPort, {});
  EXPECT_OK(fifos_->TransmitMessage(good_crc));
}

TEST_F(Fusb302FifosTest, TransmitMessageEncodingForDataMessageWithOneObject) {
  MockTransmitFifoEmpty();
  MockNoBmcTransmissionDetected();

  mock_i2c_.ExpectWriteStop({
      kFifosAddress,
      kSync1TxToken,
      kSync1TxToken,
      kSync1TxToken,
      kSync2TxToken,  // Preamble
      kPackSymTxToken | 6,
      0x42,
      0x1a,
      0x2c,
      0xb1,
      0x04,
      0x11,  // Packet data
      kJamCrcTxToken,
      kEopTxToken,
      kTxOffTxToken,
      kTxOnTxToken,  // Trailer
  });

  static constexpr uint32_t kPowerRequestDataObjects[] = {0x1104b12c};
  usb_pd::Message request(usb_pd::MessageType::kRequestPower, usb_pd::MessageId(5),
                          usb_pd::PowerRole::kSink, usb_pd::SpecRevision::kRev2,
                          usb_pd::DataRole::kUpstreamFacingPort, kPowerRequestDataObjects);
  EXPECT_OK(fifos_->TransmitMessage(request));
}

TEST_F(Fusb302FifosTest, TransmitMessageEncodingForDataMessageWithMultipleObjects) {
  MockTransmitFifoEmpty();
  MockNoBmcTransmissionDetected();

  // clang-format off
  mock_i2c_.ExpectWriteStop({
      // Preamble
      kFifosAddress, kSync1TxToken, kSync1TxToken, kSync1TxToken, kSync2TxToken,
      // Packet data
      kPackSymTxToken | 18, 0xa1, 0x4b, 0x2c, 0x91, 0x01, 0x0b, 0x2c, 0xd1, 0x02, 0x00, 0x2c, 0xb1,
      0x04, 0x00, 0x45, 0x41, 0x06, 0x00,
      // Trailer
      kJamCrcTxToken, kEopTxToken, kTxOffTxToken, kTxOnTxToken,
  });
  // clang-format on

  static constexpr uint32_t kPowerDataObjects[] = {0x0b01912c, 0x0002d12c, 0x0004b12c, 0x00064145};
  usb_pd::Message capabilities(usb_pd::MessageType::kSourceCapabilities, usb_pd::MessageId(5),
                               usb_pd::PowerRole::kSource, usb_pd::SpecRevision::kRev3,
                               usb_pd::DataRole::kDownstreamFacingPort, kPowerDataObjects);
  EXPECT_OK(fifos_->TransmitMessage(capabilities));
}

TEST_F(Fusb302FifosTest, TransmitMessageWithNonEmptyFifo) {
  // Transmit FIFO not empty, other status indicators set.
  mock_i2c_.ExpectWrite({kStatus1Address}).ExpectReadStop({0x04});
  mock_i2c_.ExpectWrite({kStatus1Address}).ExpectReadStop({0x20});
  mock_i2c_.ExpectWrite({kStatus1Address}).ExpectReadStop({0x10});

  // Transmit FIFO empty, good to go.
  mock_i2c_.ExpectWrite({kStatus1Address}).ExpectReadStop({0x08});

  MockNoBmcTransmissionDetected();
  mock_i2c_.ExpectWriteStop({
      kFifosAddress,
      kSync1TxToken,
      kSync1TxToken,
      kSync1TxToken,
      kSync2TxToken,  // Preamble
      kPackSymTxToken | 2,
      0x61,
      0x05,  // Packet data
      kJamCrcTxToken,
      kEopTxToken,
      kTxOffTxToken,
      kTxOnTxToken,  // Trailer
  });

  usb_pd::Message good_crc(usb_pd::MessageType::kGoodCrc, usb_pd::MessageId(2),
                           usb_pd::PowerRole::kSource, usb_pd::SpecRevision::kRev2,
                           usb_pd::DataRole::kDownstreamFacingPort, {});
  EXPECT_OK(fifos_->TransmitMessage(good_crc));
}

TEST_F(Fusb302FifosTest, TransmitMessageWithCcActivity) {
  MockTransmitFifoEmpty();

  // CC activity, VBUS power good flicker (so only CC activity is on).
  mock_i2c_.ExpectWrite({kStatus0Address}).ExpectReadStop({0xc0});
  mock_i2c_.ExpectWrite({kStatus0Address}).ExpectReadStop({0x40});
  mock_i2c_.ExpectWrite({kStatus0Address}).ExpectReadStop({0xc0});

  // CC activity gone, good to go.
  mock_i2c_.ExpectWrite({kStatus0Address}).ExpectReadStop({0x80});
  mock_i2c_.ExpectWriteStop({
      kFifosAddress,
      kSync1TxToken,
      kSync1TxToken,
      kSync1TxToken,
      kSync2TxToken,  // Preamble
      kPackSymTxToken | 2,
      0x61,
      0x05,  // Packet data
      kJamCrcTxToken,
      kEopTxToken,
      kTxOffTxToken,
      kTxOnTxToken,  // Trailer
  });

  usb_pd::Message good_crc(usb_pd::MessageType::kGoodCrc, usb_pd::MessageId(2),
                           usb_pd::PowerRole::kSource, usb_pd::SpecRevision::kRev2,
                           usb_pd::DataRole::kDownstreamFacingPort, {});
  EXPECT_OK(fifos_->TransmitMessage(good_crc));
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageEmptyFifo) {
  MockReceiveFifoEmpty();

  zx::result<std::optional<usb_pd::Message>> result = fifos_->ReadReceivedMessage();
  ASSERT_OK(result);
  EXPECT_FALSE(result.value().has_value());
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageDecodingForControlMessage) {
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0x61, 0x05});
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({0xcd, 0xcd, 0xcd, 0xcd});

  zx::result<std::optional<usb_pd::Message>> result = fifos_->ReadReceivedMessage();
  ASSERT_OK(result);
  ASSERT_TRUE(result.value().has_value());

  EXPECT_FALSE(result->header().is_extended());
  EXPECT_EQ(usb_pd::MessageId(2), result->header().message_id());
  EXPECT_EQ(usb_pd::PowerRole::kSource, result->header().power_role());
  EXPECT_EQ(usb_pd::SpecRevision::kRev2, result->header().spec_revision());
  EXPECT_EQ(usb_pd::DataRole::kDownstreamFacingPort, result->header().data_role());
  EXPECT_EQ(usb_pd::MessageType::kGoodCrc, result->header().message_type());
}

TEST_F(Fusb302FifosTest, RedReceivedMessageDecodingforDataMessageWithOneObject) {
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0x42, 0x1a});
  mock_i2c_.ExpectWrite({kFifosAddress})
      .ExpectReadStop({
          0x2c,
          0xb1,
          0x04,
          0x11,  // Packet data
          0xcd,
          0xcd,
          0xcd,
          0xcd,  // Ignored CRC
      });

  zx::result<std::optional<usb_pd::Message>> result = fifos_->ReadReceivedMessage();
  ASSERT_OK(result);
  ASSERT_TRUE(result.value().has_value());

  EXPECT_FALSE(result->header().is_extended());
  EXPECT_EQ(usb_pd::MessageId(5), result->header().message_id());
  EXPECT_EQ(usb_pd::PowerRole::kSink, result->header().power_role());
  EXPECT_EQ(usb_pd::SpecRevision::kRev2, result->header().spec_revision());
  EXPECT_EQ(usb_pd::DataRole::kUpstreamFacingPort, result->header().data_role());
  EXPECT_EQ(usb_pd::MessageType::kRequestPower, result->header().message_type());

  ASSERT_EQ(1u, result->data_objects().size());
  EXPECT_EQ(0x1104b12cu, result->data_objects()[0]);
}

TEST_F(Fusb302FifosTest, RedReceivedMessageDecodingforDataMessageWithMultipleObjects) {
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0xa1, 0x4b});
  mock_i2c_.ExpectWrite({kFifosAddress})
      .ExpectReadStop({
          0x2c, 0x91, 0x01, 0x0b, 0x2c, 0xd1, 0x02, 0x00,
          0x2c, 0xb1, 0x04, 0x00, 0x45, 0x41, 0x06, 0x00,  // Packet data
          0xcd, 0xcd, 0xcd, 0xcd,                          // Ignored CRC
      });

  zx::result<std::optional<usb_pd::Message>> result = fifos_->ReadReceivedMessage();
  ASSERT_OK(result);
  ASSERT_TRUE(result.value().has_value());

  EXPECT_FALSE(result->header().is_extended());
  EXPECT_EQ(usb_pd::MessageId(5), result->header().message_id());
  EXPECT_EQ(usb_pd::PowerRole::kSource, result->header().power_role());
  EXPECT_EQ(usb_pd::SpecRevision::kRev3, result->header().spec_revision());
  EXPECT_EQ(usb_pd::DataRole::kDownstreamFacingPort, result->header().data_role());
  EXPECT_EQ(usb_pd::MessageType::kSourceCapabilities, result->header().message_type());

  ASSERT_EQ(4u, result->data_objects().size());
  EXPECT_EQ(0x0b01912cu, result->data_objects()[0]);
  EXPECT_EQ(0x0002d12cu, result->data_objects()[1]);
  EXPECT_EQ(0x0004b12cu, result->data_objects()[2]);
  EXPECT_EQ(0x00064145u, result->data_objects()[3]);
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageNonSopToken) {
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopPrimeRxToken, 0x61, 0x05});
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({0xcd, 0xcd, 0xcd, 0xcd});

  zx::result<std::optional<usb_pd::Message>> result = fifos_->ReadReceivedMessage();
  ASSERT_OK(result);
  EXPECT_FALSE(result.value().has_value());
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageUndocumentedTokenFlushesRxFifo) {
  MockReceiveFifoNotEmpty();
  // Top 3 bits 0b000 < 0b011 map to ReceiveTokenType::kUndocumented.
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({0x00, 0x61, 0x05});
  // Verify rx_flush (bit 2) is set while preserving other/reserved CONTROL1 bits
  // and polled until it self-clears.
  MockFlushReceiveFifo(0x81);

  zx::result<std::optional<usb_pd::Message>> result = fifos_->ReadReceivedMessage();
  EXPECT_STATUS(result, ZX_ERR_INTERNAL);
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageExtendedMessageFlushesRxFifo) {
  MockReceiveFifoNotEmpty();
  // Extended bit (bit 15) set in header (0x8081) with data_object_count == 0.
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0x81, 0x80});
  MockFlushReceiveFifo();

  zx::result<std::optional<usb_pd::Message>> result = fifos_->ReadReceivedMessage();
  EXPECT_STATUS(result, ZX_ERR_NOT_SUPPORTED);
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageChunkedExtendedMessagePreservesRxFifo) {
  MockReceiveFifoNotEmpty();
  // Extended bit (bit 15) set with data_object_count == 1 (header 0x91a1) and
  // Extended Message Header bit 15 (Chunked) == 1 (0x8002). Must drain the
  // exact 1*4 + 4 bytes without flushing trailing packets.
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0xa1, 0x91});
  mock_i2c_.ExpectWrite({kFifosAddress})
      .ExpectReadStop({0x02, 0x80, 0xaa, 0xbb, 0xcd, 0xcd, 0xcd, 0xcd});

  zx::result<std::optional<usb_pd::Message>> result = fifos_->ReadReceivedMessage();
  ASSERT_OK(result);
  ASSERT_TRUE(result.value().has_value());
  EXPECT_TRUE(result.value()->header().is_extended());
  EXPECT_EQ(1, result.value()->header().data_object_count());
  EXPECT_EQ(usb_pd::MessageId(0), result.value()->header().message_id());

  // Trailing valid packet queued behind the chunked extended message remains intact.
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0x61, 0x05});
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({0xcd, 0xcd, 0xcd, 0xcd});
  zx::result<std::optional<usb_pd::Message>> trailing = fifos_->ReadReceivedMessage();
  ASSERT_OK(trailing);
  ASSERT_TRUE(trailing.value().has_value());
  EXPECT_FALSE(trailing.value()->header().is_extended());
  EXPECT_EQ(usb_pd::MessageType::kGoodCrc, trailing.value()->header().message_type());
  EXPECT_EQ(usb_pd::MessageId(2), trailing.value()->header().message_id());
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageInvalidExtendedHeaderFlushesRxFifo) {
  struct TestCase {
    const char* name;
    uint8_t ext_header_lo;
    uint8_t ext_header_hi;
  };
  constexpr TestCase kCases[] = {
      // Chunked=0 (0x001e) despite non-zero NDO=1: malformed/unchunked framing.
      {"unchunked_with_non_zero_ndo", 0x1e, 0x00},
      // Chunked=1, ChunkNumber=0, RequestChunk=0, DataSize=26 (0x801a) requires
      // 7 data objects, contradicting NDO=1.
      {"chunked_mismatched_data_size", 0x1a, 0x80},
      // Chunked=1, RequestChunk=1 with non-zero DataSize=2 (0x8402) violates
      // USB PD 3.1 6.2.1.2.4.
      {"chunked_invalid_request_chunk", 0x02, 0x84},
  };

  for (const TestCase& tc : kCases) {
    SCOPED_TRACE(tc.name);
    MockReceiveFifoNotEmpty();
    mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0xa1, 0x91});
    mock_i2c_.ExpectWrite({kFifosAddress})
        .ExpectReadStop({tc.ext_header_lo, tc.ext_header_hi, 0xaa, 0xbb, 0xcd, 0xcd, 0xcd, 0xcd});
    MockFlushReceiveFifo();

    zx::result<std::optional<usb_pd::Message>> result = fifos_->ReadReceivedMessage();
    EXPECT_STATUS(result, ZX_ERR_NOT_SUPPORTED);
  }
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageChunkedExtendedRequestChunkPreservesRxFifo) {
  MockReceiveFifoNotEmpty();
  // Extended header 0x8400: Chunked=1, ChunkNumber=0, RequestChunk=1, DataSize=0
  // with NDO=1 is well-formed per USB PD 3.1 6.2.1.2.4.
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0xa1, 0x91});
  mock_i2c_.ExpectWrite({kFifosAddress})
      .ExpectReadStop({0x00, 0x84, 0x00, 0x00, 0xcd, 0xcd, 0xcd, 0xcd});

  zx::result<std::optional<usb_pd::Message>> result = fifos_->ReadReceivedMessage();
  ASSERT_OK(result);
  ASSERT_TRUE(result.value().has_value());
  EXPECT_TRUE(result.value()->header().is_extended());
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageNonSopChunkedExtendedMessageDropsWithoutFlush) {
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopPrimeRxToken, 0xa1, 0x91});
  mock_i2c_.ExpectWrite({kFifosAddress})
      .ExpectReadStop({0x02, 0x80, 0xaa, 0xbb, 0xcd, 0xcd, 0xcd, 0xcd});

  zx::result<std::optional<usb_pd::Message>> result = fifos_->ReadReceivedMessage();
  ASSERT_OK(result);
  EXPECT_FALSE(result.value().has_value());
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageNonSopUnchunkedExtendedWithNonZeroNdoFlushesRxFifo) {
  MockReceiveFifoNotEmpty();
  // Non-SOP (SOP') extended message with NDO=1 and Chunked=0 must flush RX FIFO
  // before the non-SOP drop so leftover payload bytes cannot spoof an SOP token.
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopPrimeRxToken, 0xa1, 0x91});
  mock_i2c_.ExpectWrite({kFifosAddress})
      .ExpectReadStop({0x1e, 0x00, 0xaa, 0xbb, 0xcd, 0xcd, 0xcd, 0xcd});
  MockFlushReceiveFifo();

  zx::result<std::optional<usb_pd::Message>> result = fifos_->ReadReceivedMessage();
  EXPECT_STATUS(result, ZX_ERR_NOT_SUPPORTED);
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageNonSopExtendedMessageFlushesRxFifo) {
  MockReceiveFifoNotEmpty();
  // Non-SOP (SOP') extended message with data_object_count == 0 must flush RX FIFO
  // rather than leaving payload bytes behind that could spoof a subsequent SOP token.
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopPrimeRxToken, 0x81, 0x80});
  MockFlushReceiveFifo(0x01);

  zx::result<std::optional<usb_pd::Message>> result = fifos_->ReadReceivedMessage();
  EXPECT_STATUS(result, ZX_ERR_NOT_SUPPORTED);
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageWaitsForSlowRxFifoFlush) {
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0x81, 0x80});
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x00});
  mock_i2c_.ExpectWriteStop({kControl1Address, 0x04});
  // Hardware keeps rx_flush asserted for two polls before clearing.
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x04});
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x04});
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x00});

  zx::result<std::optional<usb_pd::Message>> result = fifos_->ReadReceivedMessage();
  EXPECT_STATUS(result, ZX_ERR_NOT_SUPPORTED);

  // Subsequent read sees no pending flush and reads Status1 directly.
  MockReceiveFifoEmpty();
  zx::result<std::optional<usb_pd::Message>> next_result = fifos_->ReadReceivedMessage();
  ASSERT_OK(next_result);
  EXPECT_FALSE(next_result.value().has_value());
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageRetriesTimedOutRxFifoFlush) {
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0x81, 0x80});
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x00});
  mock_i2c_.ExpectWriteStop({kControl1Address, 0x04});
  for (int i = 0; i < 10; ++i) {
    mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x04});
  }

  zx::result<std::optional<usb_pd::Message>> first_result = fifos_->ReadReceivedMessage();
  EXPECT_STATUS(first_result, ZX_ERR_NOT_SUPPORTED);

  // If rx_flush is still asserted across all 10 polls on retry, return
  // ZX_ERR_TIMED_OUT without re-writing Control1 or reading Status1.
  for (int i = 0; i < 10; ++i) {
    mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x04});
  }
  zx::result<std::optional<usb_pd::Message>> retry_timeout = fifos_->ReadReceivedMessage();
  EXPECT_STATUS(retry_timeout, ZX_ERR_TIMED_OUT);

  // On the next call, rx_flush was already written so we only poll until it
  // clears (no Control1 write) and then read any newly arrived valid packet.
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x04});
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x00});
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0x61, 0x05});
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({0xcd, 0xcd, 0xcd, 0xcd});

  zx::result<std::optional<usb_pd::Message>> third_result = fifos_->ReadReceivedMessage();
  ASSERT_OK(third_result);
  ASSERT_TRUE(third_result.value().has_value());
  EXPECT_EQ(usb_pd::MessageType::kGoodCrc, third_result.value()->header().message_type());
  EXPECT_EQ(usb_pd::MessageId(2), third_result.value()->header().message_id());
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageRetryAfterFlushPollErrorDoesNotReassertFlush) {
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0x81, 0x80});
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x00});
  mock_i2c_.ExpectWriteStop({kControl1Address, 0x04});
  // Write succeeded, but completion poll fails over I2C.
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x00}, ZX_ERR_IO);

  zx::result<std::optional<usb_pd::Message>> first_result = fifos_->ReadReceivedMessage();
  EXPECT_STATUS(first_result, ZX_ERR_NOT_SUPPORTED);

  // If the poll still fails on retry, propagate ZX_ERR_IO without re-asserting
  // rx_flush or reading Status1.
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x00}, ZX_ERR_IO);
  zx::result<std::optional<usb_pd::Message>> retry_error = fifos_->ReadReceivedMessage();
  EXPECT_STATUS(retry_error, ZX_ERR_IO);

  // Hardware finishes flushing (rx_flush clears to 0) and receives a new valid
  // packet before the retry. Retry must only poll Control1 without re-asserting
  // rx_flush, preserving the newly received packet.
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x00});
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0x61, 0x05});
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({0xcd, 0xcd, 0xcd, 0xcd});

  zx::result<std::optional<usb_pd::Message>> third_result = fifos_->ReadReceivedMessage();
  ASSERT_OK(third_result);
  ASSERT_TRUE(third_result.value().has_value());
  EXPECT_EQ(usb_pd::MessageType::kGoodCrc, third_result.value()->header().message_type());
  EXPECT_EQ(usb_pd::MessageId(2), third_result.value()->header().message_id());
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageFlushWriteErrorRetriesFullFlush) {
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0x81, 0x80});
  // Control1 read succeeds, but writing rx_flush = 1 fails over I2C; state must
  // remain kWritePending so the next call retries the full RMW + poll.
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x00});
  mock_i2c_.ExpectWriteStop({kControl1Address, 0x04}, ZX_ERR_IO);

  zx::result<std::optional<usb_pd::Message>> first_result = fifos_->ReadReceivedMessage();
  EXPECT_STATUS(first_result, ZX_ERR_NOT_SUPPORTED);

  MockFlushReceiveFifo();
  MockReceiveFifoEmpty();
  zx::result<std::optional<usb_pd::Message>> second_result = fifos_->ReadReceivedMessage();
  ASSERT_OK(second_result);
  EXPECT_FALSE(second_result.value().has_value());
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageRetriesFailedFlushBeforeNextRead) {
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0x81, 0x80});
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x00}, ZX_ERR_IO);

  zx::result<std::optional<usb_pd::Message>> first_result = fifos_->ReadReceivedMessage();
  EXPECT_STATUS(first_result, ZX_ERR_NOT_SUPPORTED);

  // If I2C is still failing on the next call, the retry returns the flush error
  // without reading Status1 or Fifos.
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x00}, ZX_ERR_IO);
  zx::result<std::optional<usb_pd::Message>> second_result = fifos_->ReadReceivedMessage();
  EXPECT_STATUS(second_result, ZX_ERR_IO);

  // Once I2C recovers, the pending flush completes before reading Status1.
  MockFlushReceiveFifo();
  MockReceiveFifoEmpty();
  zx::result<std::optional<usb_pd::Message>> third_result = fifos_->ReadReceivedMessage();
  ASSERT_OK(third_result);
  EXPECT_FALSE(third_result.value().has_value());
}

TEST_F(Fusb302FifosTest, ReadReceivedMessagePacketStartReadErrorFlushesRxFifo) {
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({0x00, 0x00, 0x00}, ZX_ERR_IO);
  MockFlushReceiveFifo();

  zx::result<std::optional<usb_pd::Message>> result = fifos_->ReadReceivedMessage();
  EXPECT_STATUS(result, ZX_ERR_IO);
}

TEST_F(Fusb302FifosTest, ReadReceivedMessagePacketDataReadErrorFlushesRxFifo) {
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0x42, 0x1a});
  mock_i2c_.ExpectWrite({kFifosAddress})
      .ExpectReadStop({0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00}, ZX_ERR_IO);
  MockFlushReceiveFifo();

  zx::result<std::optional<usb_pd::Message>> result = fifos_->ReadReceivedMessage();
  EXPECT_STATUS(result, ZX_ERR_IO);
}

TEST_F(Fusb302FifosTest, TransmitMessageCompletesPendingRxFifoFlushBeforeTransmitting) {
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0x81, 0x80});
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x00}, ZX_ERR_IO);

  zx::result<std::optional<usb_pd::Message>> read_result = fifos_->ReadReceivedMessage();
  EXPECT_STATUS(read_result, ZX_ERR_NOT_SUPPORTED);

  usb_pd::Message good_crc(usb_pd::MessageType::kGoodCrc, usb_pd::MessageId(2),
                           usb_pd::PowerRole::kSource, usb_pd::SpecRevision::kRev2,
                           usb_pd::DataRole::kDownstreamFacingPort, {});

  // If the pending RX FIFO flush still fails, TransmitMessage() returns the
  // error without writing to the TX FIFO.
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x00}, ZX_ERR_IO);
  EXPECT_STATUS(fifos_->TransmitMessage(good_crc), ZX_ERR_IO);

  // Once I2C recovers, TransmitMessage() flushes the RX FIFO first, then sends
  // the message.
  MockFlushReceiveFifo();
  MockTransmitFifoEmpty();
  MockNoBmcTransmissionDetected();
  mock_i2c_.ExpectWriteStop({
      kFifosAddress,
      kSync1TxToken,
      kSync1TxToken,
      kSync1TxToken,
      kSync2TxToken,
      kPackSymTxToken | 2,
      0x61,
      0x05,
      kJamCrcTxToken,
      kEopTxToken,
      kTxOffTxToken,
      kTxOnTxToken,
  });
  EXPECT_OK(fifos_->TransmitMessage(good_crc));

  // Subsequent read sees no pending flush and reads Status1 directly.
  MockReceiveFifoEmpty();
  zx::result<std::optional<usb_pd::Message>> next_read = fifos_->ReadReceivedMessage();
  ASSERT_OK(next_read);
  EXPECT_FALSE(next_read.value().has_value());
}

TEST_F(Fusb302FifosTest, ReadReceivedMessageSkipsPendingFlushAfterExternalFlush) {
  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0x81, 0x80});
  mock_i2c_.ExpectWrite({kControl1Address}).ExpectReadStop({0x00}, ZX_ERR_IO);

  zx::result<std::optional<usb_pd::Message>> first_result = fifos_->ReadReceivedMessage();
  EXPECT_STATUS(first_result, ZX_ERR_NOT_SUPPORTED);

  // External PHY/PD reset clears the pending flush flag so the next read does
  // not flush and discard valid post-reset packets.
  fifos_->DidFlushReceiveFifo();

  MockReceiveFifoNotEmpty();
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({kSopRxToken, 0x61, 0x05});
  mock_i2c_.ExpectWrite({kFifosAddress}).ExpectReadStop({0xcd, 0xcd, 0xcd, 0xcd});

  zx::result<std::optional<usb_pd::Message>> second_result = fifos_->ReadReceivedMessage();
  ASSERT_OK(second_result);
  ASSERT_TRUE(second_result.value().has_value());
  EXPECT_EQ(usb_pd::MessageType::kGoodCrc, second_result.value()->header().message_type());
  EXPECT_EQ(usb_pd::MessageId(2), second_result.value()->header().message_id());
}

}  // namespace

}  // namespace fusb302
