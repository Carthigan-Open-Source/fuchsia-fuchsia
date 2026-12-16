// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "ftdi-i2c.h"

#include <lib/async/cpp/task.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <lib/sync/completion.h>
#include <zircon/assert.h>
#include <zircon/status.h>

#include <atomic>
#include <cstring>
#include <memory>
#include <vector>

namespace ftdi_mpsse {

zx_status_t FtdiI2c::Enable() {
  zx_status_t status = mpsse_.Sync();
  if (status != ZX_OK) {
    fdf::error("ftdi_i2c: mpsse failed to sync: {}", zx_status_get_string(status));
    return status;
  }
  status = mpsse_.FlushGpio();
  if (status != ZX_OK) {
    fdf::error("ftdi_i2c: mpsse failed flush GPIO: {}", zx_status_get_string(status));
    return status;
  }

  status = mpsse_.SetClock(false, true, 100000);
  if (status != ZX_OK) {
    return status;
  }

  // Enable drive-zero mode -- this means sending 0 to GPIO drives outputs low
  // and sending 1 drives them with tri-state. This matches the I2C protocol
  // and lets multiple devices share the bus.
  uint8_t buf[3] = {kFtdiCommandDriveZeroMode, 0x07, 0x00};
  status = mpsse_.Write(buf, sizeof(buf));
  if (status != ZX_OK) {
    return status;
  }

  std::vector<uint8_t> buffer(6);
  size_t bytes_written;
  status = WriteIdleToBuf(0, &buffer, &bytes_written);
  if (status != ZX_OK) {
    return status;
  }
  return mpsse_.Write(buffer.data(), buffer.size());
}

zx::result<> FtdiI2c::Start(
    fdf::OutgoingDirectory& outgoing, async_dispatcher_t* driver_dispatcher,
    fit::callback<void(zx_status_t, std::vector<fuchsia_driver_framework::Offer>)>
        on_enable_complete,
    fit::callback<void()> on_shutdown) {
  std::vector<fuchsia_hardware_i2c_businfo::I2CChannel> i2c_channels;
  i2c_channels.reserve(i2c_devices_.size());
  for (const auto& i2c_device : i2c_devices_) {
    i2c_channels.emplace_back(fuchsia_hardware_i2c_businfo::I2CChannel{
        {.address = static_cast<uint16_t>(i2c_device.address)}});
  }
  fuchsia_hardware_i2c_businfo::I2CBusMetadata metadata{{
      .channels = std::move(i2c_channels),
      .bus_id = 0,
  }};

  if (zx::result<> result = metadata_server_.Serve(outgoing, driver_dispatcher, metadata);
      result.is_error()) {
    fdf::error("Failed to serve I2C metadata: {}", result);
    return result.take_error();
  }
  auto remove_metadata = fit::defer([&outgoing] {
    [[maybe_unused]] zx::result<> res = outgoing.component().RemoveService(
        fuchsia_hardware_i2c_businfo::I2CBusMetadata::kSerializableName,
        ftdi_serial::FtdiDevice::kI2cChildName);
  });

  {
    fuchsia_hardware_i2cimpl::Service::InstanceHandler handler({
        .device = [this](fdf::ServerEnd<fuchsia_hardware_i2cimpl::Device> server_end) {
          async::PostTask(i2c_dispatcher_.async_dispatcher(),
                          [this, server_end = std::move(server_end)] mutable {
                            bindings_.AddBinding(i2c_dispatcher_.get(), std::move(server_end), this,
                                                 fidl::kIgnoreBindingClosure);
                          });
        },
    });
    zx::result<> result = outgoing.AddService<fuchsia_hardware_i2cimpl::Service>(
        std::move(handler), ftdi_serial::FtdiDevice::kI2cChildName);
    if (result.is_error()) {
      fdf::error("AddService for i2cimpl failed: {}", result);
      return result.take_error();
    }
  }
  auto remove_i2cimpl = fit::defer([&outgoing] {
    [[maybe_unused]] zx::result<> res = outgoing.RemoveService<fuchsia_hardware_i2cimpl::Service>(
        ftdi_serial::FtdiDevice::kI2cChildName);
  });

  struct ShutdownState {
    sync_completion_t done{};
    std::atomic<bool> suppress_callback{false};
  };
  auto shutdown_state = std::make_shared<ShutdownState>();

  zx::result dispatcher = fdf::SynchronizedDispatcher::Create(
      fdf::SynchronizedDispatcher::Options::kAllowSyncCalls, ftdi_serial::FtdiDevice::kI2cChildName,
      [shutdown_state, on_shutdown = std::move(on_shutdown)](fdf_dispatcher_t*) mutable {
        if (!shutdown_state->suppress_callback.load() && on_shutdown) {
          on_shutdown();
        }
        sync_completion_signal(&shutdown_state->done);
      });
  if (dispatcher.is_error()) {
    fdf::error("Failed to create I2C dispatcher: {}", dispatcher);
    return dispatcher.take_error();
  }
  i2c_dispatcher_ = std::move(*dispatcher);

  std::vector<fuchsia_driver_framework::Offer> offers;
  offers.push_back(
      fdf::MakeOffer2<fuchsia_hardware_i2cimpl::Service>(ftdi_serial::FtdiDevice::kI2cChildName));
  if (std::optional offer = metadata_server_.CreateOffer(); offer.has_value()) {
    offers.push_back(std::move(*offer));
  }

  zx_status_t post_status = async::PostTask(
      i2c_dispatcher_.async_dispatcher(),
      [this, driver_dispatcher, on_enable_complete = std::move(on_enable_complete),
       offers = std::move(offers)] mutable {
        zx_status_t enable_status = Enable();
        async::PostTask(driver_dispatcher, [on_enable_complete = std::move(on_enable_complete),
                                            offers = std::move(offers), enable_status] mutable {
          if (on_enable_complete) {
            on_enable_complete(enable_status, std::move(offers));
          }
        });
      });
  if (post_status != ZX_OK) {
    fdf::error("Failed to post I2C enable task: {}", zx_status_get_string(post_status));
    shutdown_state->suppress_callback.store(true);
    i2c_dispatcher_.ShutdownAsync();
    sync_completion_wait(&shutdown_state->done, ZX_TIME_INFINITE);
    return zx::error(post_status);
  }

  remove_i2cimpl.cancel();
  remove_metadata.cancel();
  return zx::ok();
}

void FtdiI2c::ShutdownAsync() {
  if (i2c_dispatcher_.get() != nullptr) {
    i2c_dispatcher_.ShutdownAsync();
  }
}

// This adds the command to set SCL and SDA high into buffer. It must be called
// at least once for initial setup.
zx_status_t FtdiI2c::WriteIdleToBuf(size_t index, std::vector<uint8_t>* buffer,
                                    size_t* bytes_written) {
  mpsse_.SetGpio(pin_layout_.scl, Mpsse::Direction::OUT, Mpsse::Level::HIGH);
  mpsse_.SetGpio(pin_layout_.sda_out, Mpsse::Direction::OUT, Mpsse::Level::HIGH);
  mpsse_.SetGpio(pin_layout_.sda_in, Mpsse::Direction::IN, Mpsse::Level::LOW);
  mpsse_.GpioWriteCommandToBuffer(index, buffer, bytes_written);
  return ZX_OK;
}

// This adds the command to write one byte over I2C into the buffer.
void FtdiI2c::WriteI2CByteWriteToBuf(size_t index, uint8_t byte, std::vector<uint8_t>* buffer,
                                     size_t* bytes_written) {
  size_t new_index = index;
  (*buffer)[new_index++] = kI2cWriteCommandByte1;
  (*buffer)[new_index++] = kI2cWriteCommandByte2;
  (*buffer)[new_index++] = kI2cWriteCommandByte3;
  (*buffer)[new_index++] = byte;

  mpsse_.SetGpio(pin_layout_.scl, Mpsse::Direction::OUT, Mpsse::Level::LOW);
  mpsse_.SetGpio(pin_layout_.sda_out, Mpsse::Direction::OUT, Mpsse::Level::HIGH);
  size_t temp_written = 0;
  mpsse_.GpioWriteCommandToBuffer(new_index, buffer, &temp_written);
  new_index += temp_written;

  // Read bit for ACK/NAK.
  (*buffer)[new_index++] = kI2cReadAckCommandByte1;
  (*buffer)[new_index++] = kI2cReadAckCommandByte2;
  *bytes_written = new_index - index;
}

void FtdiI2c::WriteI2CByteReadToBuf(size_t index, bool final_byte, std::vector<uint8_t>* buffer,
                                    size_t* bytes_written) {
  size_t temp_written = 0;
  size_t new_index = index;
  if (final_byte) {
    std::memcpy(buffer->data() + new_index, kI2cReadFinalByteCommand,
                sizeof(kI2cReadFinalByteCommand));
    new_index += sizeof(kI2cReadFinalByteCommand);
  } else {
    std::memcpy(buffer->data() + new_index, kI2cReadOneByteCommand, sizeof(kI2cReadOneByteCommand));
    new_index += sizeof(kI2cReadOneByteCommand);
  }
  mpsse_.SetGpio(pin_layout_.scl, Mpsse::Direction::OUT, Mpsse::Level::LOW);
  mpsse_.SetGpio(pin_layout_.sda_out, Mpsse::Direction::OUT, Mpsse::Level::HIGH);
  mpsse_.GpioWriteCommandToBuffer(new_index, buffer, &temp_written);
  new_index += temp_written;
  *bytes_written = new_index - index;
}

zx_status_t FtdiI2c::Transact(uint8_t bus_address, std::vector<uint8_t> write_data,
                              std::vector<uint8_t>* read_data) {
  size_t transaction_size;
  size_t expected_reads = 0;
  size_t read_size = (read_data == nullptr) ? 0 : read_data->size();
  bool is_read = (read_size != 0);
  if (!is_read) {
    transaction_size =
        kI2cNumCommandBytesPerFullWrite + (kI2cNumCommandBytesPerWriteByte * write_data.size());
  } else {
    transaction_size = kI2cNumCommandBytesPerFullReadWrite +
                       (kI2cNumCommandBytesPerWriteByte * write_data.size()) +
                       (kI2cNumCommandBytesPerReadByte * read_size);
  }

  std::vector<uint8_t> transaction(transaction_size);
  size_t transaction_index = 0;
  size_t bytes_written = 0;

  zx_status_t status = WriteIdleToBuf(transaction_index, &transaction, &bytes_written);
  if (status != ZX_OK) {
    return status;
  }
  transaction_index += bytes_written;

  status = WriteTransactionStartToBuf(transaction_index, &transaction, &bytes_written);
  if (status != ZX_OK) {
    return status;
  }
  transaction_index += bytes_written;

  auto it = write_data.begin();
  it = write_data.insert(it, static_cast<uint8_t>(bus_address << 1));

  for (size_t i = 0; i < write_data.size(); i++) {
    WriteI2CByteWriteToBuf(transaction_index, write_data[i], &transaction, &bytes_written);
    transaction_index += bytes_written;
    expected_reads++;
  }

  status = WriteTransactionEndToBuf(transaction_index, &transaction, &bytes_written);
  if (status != ZX_OK) {
    return status;
  }
  transaction_index += bytes_written;

  if (is_read) {
    status = WriteIdleToBuf(transaction_index, &transaction, &bytes_written);
    if (status != ZX_OK) {
      return status;
    }
    transaction_index += bytes_written;

    status = WriteTransactionStartToBuf(transaction_index, &transaction, &bytes_written);
    if (status != ZX_OK) {
      return status;
    }
    transaction_index += bytes_written;

    WriteI2CByteWriteToBuf(transaction_index,
                           static_cast<uint8_t>((static_cast<uint32_t>(bus_address) << 1u) | 0x1u),
                           &transaction, &bytes_written);
    transaction_index += bytes_written;
    expected_reads++;

    // Send the read commands.
    for (size_t i = 0; i < read_size; i++) {
      WriteI2CByteReadToBuf(transaction_index, (i == (read_size - 1)), &transaction,
                            &bytes_written);
      transaction_index += bytes_written;
      expected_reads++;
    }

    status = WriteTransactionEndToBuf(transaction_index, &transaction, &bytes_written);
    if (status != ZX_OK) {
      return status;
    }
    transaction_index += bytes_written;
  }

  // Ask for response immediately.
  transaction[transaction_index++] = kI2cCommandFinishTransaction;

  if (transaction_index != transaction.size()) {
    return ZX_ERR_INTERNAL;
  }

  status = mpsse_.Write(transaction.data(), transaction.size());
  if (status != ZX_OK) {
    return status;
  }

  std::vector<uint8_t> response(expected_reads);
  status = mpsse_.Read(response.data(), response.size());
  if (status != ZX_OK) {
    return status;
  }

  // Check each response byte to see if its an ACK (zero) or NACK (non-zero).
  for (size_t i = 0; i < response.size() - read_size; i++) {
    if ((response[i] & 0x1) != 0) {
      fdf::info("Ftdi-i2c: Received NACK on byte {} (data={})", i, response[i]);
      return ZX_ERR_INTERNAL;
    }
  }

  // Copy the read information.
  if (read_size) {
    std::memcpy(read_data->data(), response.data() + (response.size() - read_size), read_size);
  }

  return ZX_OK;
}

zx_status_t FtdiI2c::Ping(uint8_t bus_address) {
  std::vector<uint8_t> data(1);
  data[0] = 0x00;
  return Transact(bus_address, data, nullptr);
}

// This adds the command to transition SCL from high to low.
zx_status_t FtdiI2c::WriteTransactionStartToBuf(size_t index, std::vector<uint8_t>* buffer,
                                                size_t* bytes_written) {
  size_t sub_written = 0;
  *bytes_written = 0;

  mpsse_.SetGpio(pin_layout_.scl, Mpsse::Direction::OUT, Mpsse::Level::HIGH);
  mpsse_.SetGpio(pin_layout_.sda_out, Mpsse::Direction::OUT, Mpsse::Level::LOW);
  mpsse_.GpioWriteCommandToBuffer(index + *bytes_written, buffer, &sub_written);
  *bytes_written += sub_written;

  mpsse_.SetGpio(pin_layout_.scl, Mpsse::Direction::OUT, Mpsse::Level::LOW);
  mpsse_.SetGpio(pin_layout_.sda_out, Mpsse::Direction::OUT, Mpsse::Level::LOW);
  mpsse_.GpioWriteCommandToBuffer(index + *bytes_written, buffer, &sub_written);
  *bytes_written += sub_written;

  return ZX_OK;
}

zx_status_t FtdiI2c::WriteTransactionEndToBuf(size_t index, std::vector<uint8_t>* buffer,
                                              size_t* bytes_written) {
  size_t sub_written = 0;
  *bytes_written = 0;

  mpsse_.SetGpio(pin_layout_.scl, Mpsse::Direction::OUT, Mpsse::Level::LOW);
  mpsse_.SetGpio(pin_layout_.sda_out, Mpsse::Direction::OUT, Mpsse::Level::LOW);
  mpsse_.GpioWriteCommandToBuffer(index + *bytes_written, buffer, &sub_written);
  *bytes_written += sub_written;

  mpsse_.SetGpio(pin_layout_.scl, Mpsse::Direction::OUT, Mpsse::Level::HIGH);
  mpsse_.SetGpio(pin_layout_.sda_out, Mpsse::Direction::OUT, Mpsse::Level::LOW);
  mpsse_.GpioWriteCommandToBuffer(index + *bytes_written, buffer, &sub_written);
  *bytes_written += sub_written;

  mpsse_.SetGpio(pin_layout_.scl, Mpsse::Direction::OUT, Mpsse::Level::HIGH);
  mpsse_.SetGpio(pin_layout_.sda_out, Mpsse::Direction::OUT, Mpsse::Level::HIGH);
  mpsse_.GpioWriteCommandToBuffer(index + *bytes_written, buffer, &sub_written);
  *bytes_written += sub_written;

  return ZX_OK;
}

void FtdiI2c::Transact(TransactRequestView request, fdf::Arena& arena,
                       TransactCompleter::Sync& completer) {
  zx_status_t status;
  std::vector<uint8_t> write_data(kFtdiI2cMaxTransferSize);
  std::vector<uint8_t> read_data(kFtdiI2cMaxTransferSize);
  std::vector<fuchsia_hardware_i2cimpl::wire::ReadData> out;
  size_t total_read_bytes = 0;
  size_t total_write_bytes = 0;
  size_t last_stopped_op = 0;
  for (size_t i = 0; i < request->op.size(); i++) {
    if (request->op[i].type.is_read_size()) {
      total_read_bytes += request->op[i].type.read_size();
    } else if (request->op[i].type.is_write_data()) {
      size_t copy_amt = request->op[i].type.write_data().size();
      uint8_t* data_buffer = request->op[i].type.write_data().data();
      size_t data_buffer_index = 0;
      while (copy_amt--) {
        if (total_write_bytes == kFtdiI2cMaxTransferSize) {
          return completer.buffer(arena).ReplyError(ZX_ERR_INTERNAL);
        }
        write_data[total_write_bytes++] = data_buffer[data_buffer_index++];
      }
    } else {
      ZX_ASSERT_MSG(false, "Unknown i2cimpl transfer type");
    }

    if (request->op[i].stop) {
      write_data.resize(total_write_bytes);
      read_data.resize(total_read_bytes);
      status = Transact(static_cast<uint8_t>(request->op[i].address), write_data, &read_data);
      if (status != ZX_OK) {
        fdf::error("I2c transact failed: {}", zx_status_get_string(status));
        return completer.buffer(arena).ReplyError(status);
      }

      if (total_read_bytes > 0) {
        size_t read_back_index = 0;
        for (size_t j = last_stopped_op + 1; j <= i; j++) {
          if (request->op[j].type.is_read_size()) {
            out.emplace_back().data = fidl::VectorView<uint8_t>(
                arena, read_data.data() + read_back_index,
                read_data.data() + read_back_index + request->op[j].type.read_size());
            read_back_index += request->op[j].type.read_size();
          }
        }
      }

      // Reset the write_data for the next transaction.
      write_data.resize(kFtdiI2cMaxTransferSize);
      read_data.resize(kFtdiI2cMaxTransferSize);
      total_write_bytes = 0;

      // Reset the read data for the next transaction.
      total_read_bytes = 0;

      last_stopped_op = i;
    }
  }

  completer.buffer(arena).ReplySuccess(
      fidl::VectorView<fuchsia_hardware_i2cimpl::wire::ReadData>::FromExternal(out));
}

void FtdiI2c::handle_unknown_method(
    fidl::UnknownMethodMetadata<fuchsia_hardware_i2cimpl::Device> metadata,
    fidl::UnknownMethodCompleter::Sync& completer) {
  fdf::error("Unknown method {}", metadata.method_ordinal);
}

}  // namespace ftdi_mpsse
