// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/power/drivers/fusb302/fusb302-fifos.h"

#include <fidl/fuchsia.hardware.i2c/cpp/wire.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fidl/cpp/wire/arena.h>
#include <lib/stdcompat/span.h>
#include <lib/zx/result.h>
#include <lib/zx/time.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/status.h>

#include <algorithm>
#include <cstdint>
#include <optional>
#include <type_traits>
#include <utility>

#include <fbl/string_buffer.h>

#include "src/devices/power/drivers/fusb302/registers.h"
#include "src/devices/power/drivers/fusb302/usb-pd-defs.h"
#include "src/devices/power/drivers/fusb302/usb-pd-message-type.h"
#include "src/devices/power/drivers/fusb302/usb-pd-message.h"

namespace fusb302 {

namespace {

// Validates that a PD 3.1 Extended Message Header describes a well-formed
// chunked message whose wire framing matches `data_object_count` (per
// usbpd3.1 6.2.1.2 "Extended Message Header").
bool IsValidChunkedExtendedHeader(uint16_t ext_header, uint16_t data_object_count) {
  constexpr uint16_t kExtendedHeaderChunkedBit = 1u << 15;
  constexpr uint16_t kExtendedHeaderRequestChunkBit = 1u << 10;
  constexpr uint16_t kMaxExtendedDataSize = 260;
  constexpr uint16_t kMaxChunkDataBytes = 26;

  if ((ext_header & kExtendedHeaderChunkedBit) == 0) {
    return false;
  }

  const uint16_t chunk_number = static_cast<uint16_t>((ext_header >> 11) & 0xfu);
  const bool request_chunk = (ext_header & kExtendedHeaderRequestChunkBit) != 0;
  const uint16_t data_size = static_cast<uint16_t>(ext_header & 0x1ffu);

  if (request_chunk) {
    return data_size == 0 && data_object_count == 1;
  }
  if (data_size > kMaxExtendedDataSize) {
    return false;
  }
  if (data_size == 0) {
    return chunk_number == 0 && data_object_count == 1;
  }
  const uint16_t chunk_offset = static_cast<uint16_t>(chunk_number * kMaxChunkDataBytes);
  if (chunk_offset >= data_size) {
    return false;
  }
  const uint16_t chunk_bytes =
      std::min<uint16_t>(kMaxChunkDataBytes, static_cast<uint16_t>(data_size - chunk_offset));
  // 2-byte Extended Message Header + chunk payload bytes, padded to 4-byte DOs.
  const uint8_t expected_data_objects = static_cast<uint8_t>((2 + chunk_bytes + 3) / 4);
  return data_object_count == expected_data_objects;
}

}  // namespace

Fusb302Fifos::Fusb302Fifos(fidl::ClientEnd<fuchsia_hardware_i2c::Device>& i2c_channel)
    : i2c_(i2c_channel) {}

static_assert(std::is_trivially_destructible_v<Fusb302Fifos>,
              "Move non-trivial destructors outside the header");

void Fusb302Fifos::FlushReceiveFifo() {
  rx_fifo_flush_state_ = RxFifoFlushState::kWritePending;
  [[maybe_unused]] zx::result<> flush_result = CompletePendingReceiveFlush();
}

zx::result<> Fusb302Fifos::CompletePendingReceiveFlush() {
  if (rx_fifo_flush_state_ == RxFifoFlushState::kWritePending) {
    zx::result<> flush_result = Control1Reg::ReadModifyWrite(
        i2c_, [](Control1Reg& control1) { control1.set_rx_flush(true); });
    if (flush_result.is_error()) {
      fdf::error("Failed to flush Receiver FIFO: {}", flush_result);
      return flush_result;
    }
    rx_fifo_flush_state_ = RxFifoFlushState::kWaitForClear;
  }

  if (rx_fifo_flush_state_ == RxFifoFlushState::kWaitForClear) {
    // Wait for the self-clearing rx_flush bit to return to 0.
    constexpr int kMaxRxFlushPollAttempts = 10;
    for (int retry_count = 0; retry_count < kMaxRxFlushPollAttempts; ++retry_count) {
      zx::result<Control1Reg> control1 = Control1Reg::TryReadFrom(i2c_);
      if (control1.is_error()) {
        fdf::error("Failed to poll Receiver FIFO flush completion: {}", control1.status_string());
        return control1.take_error();
      }
      if (!control1->rx_flush()) {
        rx_fifo_flush_state_ = RxFifoFlushState::kClean;
        return zx::ok();
      }
      if (retry_count + 1 < kMaxRxFlushPollAttempts) {
        zx::nanosleep(zx::deadline_after(zx::usec(10)));
      }
    }

    fdf::error("Timed out waiting for Receiver FIFO flush");
    return zx::error(ZX_ERR_TIMED_OUT);
  }

  return zx::ok();
}

zx::result<std::optional<usb_pd::Message>> Fusb302Fifos::ReadReceivedMessage() {
  if (rx_fifo_flush_state_ != RxFifoFlushState::kClean) {
    zx::result<> flush_result = CompletePendingReceiveFlush();
    if (flush_result.is_error()) {
      return flush_result.take_error();
    }
  }

  auto status1 = Status1Reg::ReadFrom(i2c_);
  if (status1.rx_empty()) {
    return zx::ok(std::nullopt);
  }

  // Every message has an SOP token and a header.
  uint8_t message_start_bytes[3];
  zx::result<> result = FifoI2cRead(message_start_bytes);
  if (result.is_error()) {
    // Deliberately flush on I2C read errors: once a FIFO read transaction fails,
    // we cannot tell how many bytes the FUSB302 shifted out of the RX FIFO, so
    // continuing risks misparsing mid-packet bytes as SOP tokens. This trades
    // away potential recovery on a non-consuming glitch (and drops any trailing
    // hardware-GoodCRC'd packets behind it) to guarantee FIFO alignment.
    fdf::error("Failed to read packet start from Fifos register: {}; flushing RX FIFO", result);
    FlushReceiveFifo();
    return result.take_error();
  }
  fdf::trace("Received SOP token and header bytes - 0x{:02x} 0x{:02x} 0x{:02x}",
             message_start_bytes[0], message_start_bytes[1], message_start_bytes[2]);

  const ReceiveTokenType token_type = FifosReg::AsReceiveTokenType(message_start_bytes[0]);
  if (token_type == ReceiveTokenType::kUndocumented) {
    fdf::error(
        "Receive FIFO produced undocumented SOP token: 0x{:02x} "
        "(header bytes: 0x{:02x} 0x{:02x}); flushing RX FIFO",
        message_start_bytes[0], message_start_bytes[1], message_start_bytes[2]);
    FlushReceiveFifo();
    return zx::error(ZX_ERR_INTERNAL);
  }

  const uint16_t raw_header =
      static_cast<uint16_t>(message_start_bytes[1] | (message_start_bytes[2] << 8));
  usb_pd::Header header =
      usb_pd::Header::CreateFromBytes(message_start_bytes[1], message_start_bytes[2]);
  if (header.is_extended() && header.data_object_count() == 0) {
    // Unchunked extended PD messages encode their byte length in the Extended
    // Message Header rather than `data_object_count()` (and can overflow the
    // 80-byte RX FIFO). Flush the RX FIFO because packet boundaries are
    // unknown; this deliberately accepts losing any trailing hardware-GoodCRC'd
    // packets in the RX FIFO to prevent spoofed packets from leftover bytes.
    fdf::warn(
        "Receive FIFO produced unchunked extended PD message - token: {}, header: 0x{:04x}, "
        "0 data objects, message ID: {}; flushing RX FIFO",
        ReceiveTokenTypeToString(token_type), raw_header,
        static_cast<uint8_t>(header.message_id()));
    FlushReceiveFifo();
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  if (header.is_extended()) {
    fdf::trace("Received extended header - 0x{:04x}, {} data objects, message ID: {}", raw_header,
               header.data_object_count(), static_cast<uint8_t>(header.message_id()));
  } else {
    fdf::trace("Received header - {}, {} data objects, message ID: {}, extended: no",
               usb_pd::MessageTypeToString(header.message_type()), header.data_object_count(),
               static_cast<uint8_t>(header.message_id()));
  }

  // Read the data objects and CRC.
  static constexpr int kCrcSize = 4;
  ZX_DEBUG_ASSERT(header.data_object_count() <= usb_pd::Header::kMaxDataObjectCount);

  // The CRC size matches the data object size.
  std::array<uint32_t, usb_pd::Message::kMaxPayloadBytes + 1> data_objects;
  int16_t payload_size = header.payload_bytes();
  int16_t payload_plus_crc_size = static_cast<int16_t>(payload_size + kCrcSize);
  result = FifoI2cRead(
      cpp20::span(reinterpret_cast<uint8_t*>(data_objects.data()), payload_plus_crc_size));
  if (result.is_error()) {
    // Deliberately flush on mid-packet I2C read errors because the FIFO read
    // pointer position is unknown after a failed transfer.
    fdf::error("Failed to read packet data from Fifos register: {}; flushing RX FIFO", result);
    FlushReceiveFifo();
    return result.take_error();
  }

  if (header.is_extended()) {
    // USB PD 3.1 6.2.1.2 "Extended Message Header": verify Chunked == 1 and
    // that Request Chunk, Chunk Number, and Data Size match
    // `data_object_count()`. Well-formed chunked extended messages carry
    // exactly `data_object_count() * 4` payload bytes + 4-byte CRC, so we have
    // drained this packet cleanly without disturbing trailing RX FIFO packets.
    // Otherwise treat the packet as unchunked/malformed with unknown framing
    // and flush the RX FIFO.
    const uint16_t ext_header = static_cast<uint16_t>(data_objects[0] & 0xffffu);
    if (!IsValidChunkedExtendedHeader(ext_header, header.data_object_count())) {
      fdf::warn(
          "Receive FIFO produced unchunked or malformed extended PD message - token: {}, "
          "header: 0x{:04x}, {} data objects, ext_header: 0x{:04x}, message ID: {}; "
          "flushing RX FIFO",
          ReceiveTokenTypeToString(token_type), raw_header, header.data_object_count(), ext_header,
          static_cast<uint8_t>(header.message_id()));
      FlushReceiveFifo();
      return zx::error(ZX_ERR_NOT_SUPPORTED);
    }
  }

  if (fdf::Logger::GlobalInstance()->GetSeverity() <= FUCHSIA_LOG_TRACE) {
    static constexpr int kMaxStringSize = usb_pd::Header::kMaxDataObjectCount * 11;
    fbl::StringBuffer<kMaxStringSize> data_objects_string;
    for (size_t i = 0; i < header.data_object_count(); ++i) {
      data_objects_string.AppendPrintf("0x%08x ", data_objects[i]);
    }
    fdf::trace("Received {} data objects - {}", header.data_object_count(),
               data_objects_string.c_str());
  }

  // The CRC was already checked by the PD layer in the FUSB302. We ignore it
  // after logging (in case it aids debugging).
  fdf::trace("Received CRC - 0x{:08x}", data_objects[header.data_object_count()]);

  // This driver does not currently support Cable Plug communications.
  if (token_type != ReceiveTokenType::kSop) {
    fdf::warn("Dropping non-SOP token type {}", ReceiveTokenTypeToString(token_type));
    return zx::ok(std::nullopt);
  }

  return zx::ok(
      usb_pd::Message(header, cpp20::span(data_objects.data(), header.data_object_count())));
}

zx::result<> Fusb302Fifos::FifoI2cRead(cpp20::span<uint8_t> read_output) {
  uint8_t i2c_address = static_cast<uint8_t>(FifosReg::Get().addr());

  fidl::Arena arena;
  fidl::VectorView<fuchsia_hardware_i2c::wire::Transaction> transactions(arena, 2);
  transactions[0] = fuchsia_hardware_i2c::wire::Transaction::Builder(arena)
                        .data_transfer(fuchsia_hardware_i2c::wire::DataTransfer::WithWriteData(
                            arena, fidl::VectorView<uint8_t>::FromExternal(&i2c_address, 1)))
                        .Build();
  transactions[1] = fuchsia_hardware_i2c::wire::Transaction::Builder(arena)
                        .data_transfer(fuchsia_hardware_i2c::wire::DataTransfer::WithReadSize(
                            static_cast<uint32_t>(read_output.size())))
                        .Build();

  auto response = fidl::WireCall(i2c_)->Transfer(transactions);
  if (!response.ok()) {
    return zx::error_result(response.status());
  }
  if (response.value().is_error()) {
    return zx::error_result(response.value().error_value());
  }
  if (response.value().value()->read_data.size() != 1) {
    fdf::error("I2C Read request succeeded, but returned an incorrect item count");
    return zx::error_result(ZX_ERR_BAD_STATE);
  }
  if (response.value().value()->read_data[0].size() != read_output.size()) {
    fdf::error("I2C Read request succeeded, but returned an incorrect byte count");
    return zx::error_result(ZX_ERR_BAD_STATE);
  }

  std::copy(response->value()->read_data[0].begin(), response->value()->read_data[0].end(),
            read_output.begin());
  return zx::ok();
}

namespace {

// Counts the bytes needed by FUSB302's transmitter FIFO to send a message.
size_t SerializedMessageSize(const usb_pd::Message& message) {
  // Overhead: 4 tokens for ordered set, packet data token, CRC token, end of packet token.
  return message.header().message_bytes() + 7;
}

// Writes the bytes needed by FUSB302's transmitter FIFO to send a message.
void SerializeMessage(const usb_pd::Message& message, cpp20::span<uint8_t> output_bytes) {
  ZX_DEBUG_ASSERT(output_bytes.size() == SerializedMessageSize(message));

  // SOP (Start of Packet) ordered set.
  //
  // usbpd3.1 5.6.1.2.1 "Start of Packet Sequence (SOP)"
  output_bytes[0] = TransmitToken::kSync1;
  output_bytes[1] = TransmitToken::kSync1;
  output_bytes[2] = TransmitToken::kSync1;
  output_bytes[3] = TransmitToken::kSync2;

  // Data marker and packet header.
  output_bytes[4] = TransmitToken::PacketData(message.header().message_bytes());
  std::tie(output_bytes[5], output_bytes[6]) = message.header().bytes();

  // Data objects.

  // The cast will not overflow (causing UB) because the maximum message size is
  // less than 100 bytes.
  const int32_t message_payload_bytes = static_cast<int32_t>(message.data_objects().size_bytes());
  std::memcpy(&output_bytes[7], message.data_objects().data(), message_payload_bytes);

  // Packet trailer - CRC, EOP, transmitter power management.
  output_bytes[7 + message_payload_bytes] = TransmitToken::kInsertCrc;
  output_bytes[8 + message_payload_bytes] = TransmitToken::kEop;
}

}  // namespace

zx::result<> Fusb302Fifos::TransmitMessage(const usb_pd::Message& main_message) {
  if (rx_fifo_flush_state_ != RxFifoFlushState::kClean) {
    // Even though the TX FIFO is independent hardware, complete any pending RX
    // FIFO flush before transmitting: otherwise a deferred RX flush on the next
    // ReadReceivedMessage() can discard the peer's GoodCRC reply for this
    // transmission and wedge Fusb302Protocol::transmission_state_ at kPending.
    zx::result<> flush_result = CompletePendingReceiveFlush();
    if (flush_result.is_error()) {
      fdf::error("Aborting TX of {} (MessageID {}): pending RX FIFO flush failed: {}",
                 usb_pd::MessageTypeToString(main_message.header().message_type()),
                 static_cast<uint8_t>(main_message.header().message_id()), flush_result);
      return flush_result.take_error();
    }
  }

  static constexpr size_t kI2cHeaderSize = 1;
  static constexpr size_t kMaxMessageSerializedSize = 7 + usb_pd::Message::kMaxMessageBytes;
  static constexpr size_t kTransmitterOnOffSize = 2;
  uint8_t i2c_write_bytes[kI2cHeaderSize + kMaxMessageSerializedSize + kTransmitterOnOffSize];

  i2c_write_bytes[0] = static_cast<uint8_t>(FifosReg::Get().addr());
  size_t i2c_write_offset = kI2cHeaderSize;

  fdf::trace("Transmitting header - {}, {} data objects, message ID: {}, extended: {} ",
             usb_pd::MessageTypeToString(main_message.header().message_type()),
             main_message.header().data_object_count(),
             static_cast<uint8_t>(main_message.header().message_id()),
             main_message.header().is_extended() ? "yes" : "no");

  if (fdf::Logger::GlobalInstance()->GetSeverity() <= FUCHSIA_LOG_TRACE) {
    static constexpr int kMaxStringSize = usb_pd::Header::kMaxDataObjectCount * 11;
    fbl::StringBuffer<kMaxStringSize> data_objects_string;
    for (size_t i = 0; i < main_message.header().data_object_count(); ++i) {
      data_objects_string.AppendPrintf("0x%08x ", main_message.data_objects()[i]);
    }
    fdf::trace("Transmitting {} data objects - {}", main_message.header().data_object_count(),
               data_objects_string.c_str());
  }

  const size_t message_size = SerializedMessageSize(main_message);
  SerializeMessage(main_message,
                   cpp20::span<uint8_t>(&i2c_write_bytes[i2c_write_offset], message_size));
  i2c_write_offset += message_size;

  i2c_write_bytes[i2c_write_offset] = TransmitToken::kTxOff;
  i2c_write_bytes[i2c_write_offset + 1] = TransmitToken::kTxOn;
  i2c_write_offset += 2;

  if (fdf::Logger::GlobalInstance()->GetSeverity() <= FUCHSIA_LOG_TRACE) {
    static constexpr int kMaxStringSize = sizeof(i2c_write_bytes) * 3;
    fbl::StringBuffer<kMaxStringSize> fifo_bytes_string;
    for (size_t i = 0; i < i2c_write_offset; ++i) {
      fifo_bytes_string.AppendPrintf("%02x ", i2c_write_bytes[i]);
    }
    fdf::trace("I2C write bytes - {}", fifo_bytes_string.c_str());
  }

  zx::result<> result = FifoI2cWrite(cpp20::span(i2c_write_bytes, i2c_write_offset));
  if (result.is_error()) {
    auto control0 = Control0Reg::ReadFrom(i2c_);
    zx_status_t status = control0.set_tx_flush(true).WriteTo(i2c_);
    if (status != ZX_OK) {
      fdf::error("Failed to flush Transmitter FIFO after I/O error: {}",
                 zx_status_get_string(status));
    }
  }
  return result;
}

zx::result<> Fusb302Fifos::FifoI2cWrite(cpp20::span<uint8_t> i2c_write_bytes) {
  ZX_DEBUG_ASSERT(!i2c_write_bytes.empty());
  ZX_DEBUG_ASSERT(i2c_write_bytes[0] == FifosReg::Get().addr());

  // Experiments show that we may get I2C timeouts if we try to write to the
  // transmitter FIFO when the BMC PHY is already transmitting a message.
  //
  // FUSB302 drivers that use automated GoodCRC replies don't need this
  // check, because they never transmit two messages back-to-back.
  while (!Status1Reg::ReadFrom(i2c_).tx_empty()) {
    zx::nanosleep(zx::deadline_after(zx::usec(10)));
  }

  // Make sure we're not transmitting at the same time as the port partner.
  // This check needs to happen after any FDF_LOG().
  //
  // FUSB302 drivers that use automated GoodCRC replies don't need this check,
  // because they only use the transmitter FIFO when it's clearly their turn to
  // transfer. GoodCRC replies can overlap with retransmission attempts.
  while (Status0Reg::ReadFrom(i2c_).activity()) {
    zx::nanosleep(zx::deadline_after(zx::usec(10)));
  }

  auto write_data =
      fidl::VectorView<uint8_t>::FromExternal(i2c_write_bytes.data(), i2c_write_bytes.size());

  fidl::Arena arena;
  fidl::VectorView<fuchsia_hardware_i2c::wire::Transaction> transactions(arena, 1);
  transactions[0] =
      fuchsia_hardware_i2c::wire::Transaction::Builder(arena)
          .data_transfer(fuchsia_hardware_i2c::wire::DataTransfer::WithWriteData(arena, write_data))
          .Build();

  auto response = fidl::WireCall(i2c_)->Transfer(transactions);
  if (!response.ok()) {
    return zx::error_result(response.status());
  }
  if (response.value().is_error()) {
    return zx::error_result(response.value().error_value());
  }
  return zx::ok();
}

}  // namespace fusb302
